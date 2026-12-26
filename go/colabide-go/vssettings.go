package main

// Ajustes de las extensiones de VS Code para el overlay de Ajustes de la UI:
//   - vscode.config_schema: lee contributes.configuration de cada extensión instalada y
//     activada (objeto o lista de objetos con title y properties) y lo manda a la UI junto
//     con los valores guardados en <datos>/vscode-settings.json.
//   - vscode.config_set: guarda un valor (o lo quita para volver al de por defecto) y, si el
//     host de extensiones está arrancado, se lo pasa en caliente ($acceptConfigurationChanged).
// vscode-settings.json se escribe en un temporal y se renombra encima: un corte de luz no
// deja el archivo a medias.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"unicode"

	"colabide/go/ipc"
)

const (
	vsSettingsMax  = 4 << 20 // vscode-settings.json: más que esto no es un archivo de ajustes
	vsPkgMax       = 8 << 20 // package.json y package.nls.json de una extensión
	vsPropsMax     = 3000    // ajustes por extensión (los de Python o Java rondan los 300)
	vsTextMax      = 2000    // descripción de un ajuste (caracteres)
	vsEnumMax      = 300     // valores de un desplegable
	vsSettingKeyMx = 256     // largo de una clave
)

// vsSettingsMu: una sola escritura a la vez de vscode-settings.json (UI y extensiones).
var vsSettingsMu sync.Mutex

type vsConfigProp struct {
	Key              string   `json:"key"`
	Type             string   `json:"type"` // boolean | number | integer | string | array | object | mixed
	Default          any      `json:"default"`
	Description      string   `json:"description,omitempty"`
	Enum             []any    `json:"enum,omitempty"`
	EnumDescriptions []string `json:"enum_descriptions,omitempty"`
	Minimum          *float64 `json:"minimum,omitempty"`
	Maximum          *float64 `json:"maximum,omitempty"`
	Scope            string   `json:"scope,omitempty"`
	Order            *float64 `json:"order,omitempty"`
	Deprecated       string   `json:"deprecated,omitempty"`
}

type vsConfigSection struct {
	Ext     string         `json:"ext"`
	ExtName string         `json:"ext_name"`
	Title   string         `json:"title"`
	Order   *float64       `json:"order,omitempty"`
	Props   []vsConfigProp `json:"props"`
}

// readFileMax lee un archivo si no pasa de max bytes.
func readFileMax(path string, max int64) ([]byte, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	if st, err := f.Stat(); err == nil && st.Size() > max {
		return nil, fmt.Errorf("%s: demasiado grande (%d bytes, máximo %d)", filepath.Base(path), st.Size(), max)
	}
	b, err := io.ReadAll(io.LimitReader(f, max+1))
	if err != nil {
		return nil, err
	}
	if int64(len(b)) > max {
		return nil, fmt.Errorf("%s: demasiado grande (máximo %d bytes)", filepath.Base(path), max)
	}
	return b, nil
}

// writeFileAtomic escribe en un temporal de la misma carpeta, lo vuelca a disco y lo renombra
// encima del destino: quien lea ve el archivo viejo o el nuevo, nunca uno a medias.
func writeFileAtomic(path string, data []byte, perm os.FileMode) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	f, err := os.CreateTemp(dir, "."+filepath.Base(path)+".tmp-*")
	if err != nil {
		return err
	}
	tmp := f.Name()
	ok := false
	defer func() {
		if !ok {
			_ = os.Remove(tmp)
		}
	}()
	if _, err := f.Write(data); err != nil {
		_ = f.Close()
		return err
	}
	if err := f.Sync(); err != nil {
		_ = f.Close()
		return err
	}
	if err := f.Close(); err != nil {
		return err
	}
	if err := os.Chmod(tmp, perm); err != nil {
		return err
	}
	if err := os.Rename(tmp, path); err != nil {
		return err
	}
	ok = true
	return nil
}

// nlsText resuelve "%clave%" con package.nls.json (si no está, se queda como venía).
func nlsText(v any, nls map[string]string) string {
	s, _ := v.(string)
	if len(s) > 2 && strings.HasPrefix(s, "%") && strings.HasSuffix(s, "%") {
		if t, ok := nls[s[1:len(s)-1]]; ok {
			s = t
		}
	}
	return cutText(s, vsTextMax)
}

func cutText(s string, max int) string {
	r := []rune(s)
	if len(r) > max {
		return string(r[:max]) + "…"
	}
	return s
}

func numPtr(v any) *float64 {
	f, ok := v.(float64)
	if !ok || math.IsNaN(f) || math.IsInf(f, 0) {
		return nil
	}
	return &f
}

// propType: el tipo que decide el control. Con varios tipos (["string","null"]) vale el que no
// es null; si quedan varios, "mixed" (se edita como JSON).
func propType(pm map[string]any) string {
	var types []string
	switch t := pm["type"].(type) {
	case string:
		types = []string{t}
	case []any:
		for _, x := range t {
			if s, ok := x.(string); ok && s != "null" {
				types = append(types, s)
			}
		}
	}
	if len(types) == 1 {
		return types[0]
	}
	if len(types) > 1 {
		return "mixed"
	}
	if _, ok := pm["enum"].([]any); ok {
		return "string"
	}
	switch pm["default"].(type) {
	case bool:
		return "boolean"
	case float64:
		return "number"
	case string:
		return "string"
	case []any:
		return "array"
	case map[string]any:
		return "object"
	}
	return "mixed"
}

// parseVSConfig: las secciones de ajustes de un package.json (contributes.configuration).
func parseVSConfig(pkg []byte, nls map[string]string, extID, extName string) ([]vsConfigSection, error) {
	var raw struct {
		Contributes struct {
			Configuration json.RawMessage `json:"configuration"`
		} `json:"contributes"`
	}
	if err := json.Unmarshal(pkg, &raw); err != nil {
		return nil, fmt.Errorf("package.json: %w", err)
	}
	if len(raw.Contributes.Configuration) == 0 {
		return nil, nil
	}
	var any_ any
	if err := json.Unmarshal(raw.Contributes.Configuration, &any_); err != nil {
		return nil, fmt.Errorf("contributes.configuration: %w", err)
	}
	var blocks []any
	switch t := any_.(type) {
	case map[string]any:
		blocks = []any{t}
	case []any:
		blocks = t
	}
	var out []vsConfigSection
	total := 0
	for _, b := range blocks {
		bm, _ := b.(map[string]any)
		props, _ := bm["properties"].(map[string]any)
		if len(props) == 0 {
			continue
		}
		sec := vsConfigSection{Ext: extID, ExtName: extName, Title: nlsText(bm["title"], nls), Order: numPtr(bm["order"])}
		if sec.Title == "" {
			sec.Title = extName
		}
		for k, p := range props {
			pm, _ := p.(map[string]any)
			if pm == nil || k == "" || len(k) > vsSettingKeyMx {
				continue
			}
			if total >= vsPropsMax {
				break
			}
			total++
			pr := vsConfigProp{Key: k, Type: propType(pm), Default: pm["default"], Scope: str(pm["scope"]), Order: numPtr(pm["order"]),
				Minimum: numPtr(pm["minimum"]), Maximum: numPtr(pm["maximum"])}
			pr.Description = nlsText(pm["markdownDescription"], nls)
			if pr.Description == "" {
				pr.Description = nlsText(pm["description"], nls)
			}
			pr.Deprecated = nlsText(pm["markdownDeprecationMessage"], nls)
			if pr.Deprecated == "" {
				pr.Deprecated = nlsText(pm["deprecationMessage"], nls)
			}
			if en, ok := pm["enum"].([]any); ok {
				if len(en) > vsEnumMax {
					en = en[:vsEnumMax]
				}
				pr.Enum = en
				ed, _ := pm["markdownEnumDescriptions"].([]any)
				if len(ed) == 0 {
					ed, _ = pm["enumDescriptions"].([]any)
				}
				for i := range en {
					d := ""
					if i < len(ed) {
						d = nlsText(ed[i], nls)
					}
					pr.EnumDescriptions = append(pr.EnumDescriptions, d)
				}
			}
			if pr.Default == nil {
				switch pr.Type {
				case "boolean":
					pr.Default = false
				case "string":
					pr.Default = ""
				case "array":
					pr.Default = []any{}
				case "object":
					pr.Default = map[string]any{}
				}
			}
			sec.Props = append(sec.Props, pr)
		}
		// Como VS Code: primero por «order» y luego por clave.
		sort.SliceStable(sec.Props, func(i, j int) bool {
			oi, oj := sec.Props[i].Order, sec.Props[j].Order
			switch {
			case oi != nil && oj != nil && *oi != *oj:
				return *oi < *oj
			case oi != nil && oj == nil:
				return true
			case oi == nil && oj != nil:
				return false
			}
			return sec.Props[i].Key < sec.Props[j].Key
		})
		if len(sec.Props) > 0 {
			out = append(out, sec)
		}
	}
	sort.SliceStable(out, func(i, j int) bool {
		oi, oj := out[i].Order, out[j].Order
		if oi != nil && oj != nil {
			return *oi < *oj
		}
		return oi != nil && oj == nil
	})
	return out, nil
}

// vsConfigSchema: los ajustes de todas las extensiones instaladas y activadas.
func (a *App) vsConfigSchema() []vsConfigSection {
	exts, _ := a.vsInstalled()
	sort.Slice(exts, func(i, j int) bool { return strings.ToLower(exts[i].Name) < strings.ToLower(exts[j].Name) })
	var out []vsConfigSection
	for _, e := range exts {
		if e.Disabled {
			continue
		}
		pkg, err := readFileMax(filepath.Join(e.Dir, "package.json"), vsPkgMax)
		if err != nil {
			continue
		}
		nls := map[string]string{}
		if b, err := readFileMax(filepath.Join(e.Dir, "package.nls.json"), vsPkgMax); err == nil {
			var m map[string]any
			if json.Unmarshal(b, &m) == nil {
				for k, v := range m {
					switch t := v.(type) {
					case string:
						nls[k] = t
					case map[string]any: // {"message": "...", "comment": [...]}
						nls[k] = str(t["message"])
					}
				}
			}
		}
		secs, err := parseVSConfig(pkg, nls, e.ID, e.Name)
		if err != nil {
			continue
		}
		out = append(out, secs...)
	}
	return out
}

func (a *App) vsSettingsPath() string { return filepath.Join(a.dataDir, "vscode-settings.json") }

// vsSettingsRead: los ajustes guardados (vacío si no hay archivo o no se puede leer).
func (a *App) vsSettingsRead() map[string]any {
	s, _ := readSettingsFile(a.vsSettingsPath())
	if s == nil {
		s = map[string]any{}
	}
	return s
}

// readSettingsFile: el JSON de ajustes; un archivo que no existe es un mapa vacío sin error,
// pero uno roto o enorme da error (para no pisarlo con un mapa vacío al guardar).
func readSettingsFile(path string) (map[string]any, error) {
	b, err := readFileMax(path, vsSettingsMax)
	if errors.Is(err, os.ErrNotExist) {
		return map[string]any{}, nil
	}
	if err != nil {
		return nil, err
	}
	s := map[string]any{}
	if len(strings.TrimSpace(string(b))) == 0 {
		return s, nil
	}
	if err := json.Unmarshal(b, &s); err != nil {
		return nil, fmt.Errorf("%s no es JSON válido: %w", filepath.Base(path), err)
	}
	return s, nil
}

// setSettingsFile cambia (o quita, con val == nil) una clave y lo escribe de forma atómica.
func setSettingsFile(path, key string, val any) error {
	s, err := readSettingsFile(path)
	if err != nil {
		return err
	}
	if val == nil {
		delete(s, key)
	} else {
		s[key] = val
	}
	raw, err := json.MarshalIndent(s, "", "  ")
	if err != nil {
		return err
	}
	return writeFileAtomic(path, append(raw, '\n'), 0o600)
}

// vsSettingsSet guarda un ajuste de extensión (val == nil = volver al valor por defecto).
// También en el almacén del host Node sencillo (vscode-storage/settings.json), que lo relee
// en cada getConfiguration, si ya existe.
func (a *App) vsSettingsSet(key string, val any) error {
	vsSettingsMu.Lock()
	defer vsSettingsMu.Unlock()
	if err := setSettingsFile(a.vsSettingsPath(), key, val); err != nil {
		return err
	}
	storage := filepath.Join(a.dataDir, "vscode-storage")
	if st, err := os.Stat(storage); err == nil && st.IsDir() {
		_ = setSettingsFile(filepath.Join(storage, "settings.json"), key, val)
	}
	return nil
}

func validSettingKey(k string) bool {
	if k == "" || len(k) > vsSettingKeyMx {
		return false
	}
	for _, r := range k {
		if unicode.IsControl(r) || r == '"' || r == '\\' {
			return false
		}
	}
	return true
}

// vsCheckValue: que el valor encaje con el tipo declarado (y con mínimo/máximo).
func vsCheckValue(p vsConfigProp, v any) error {
	switch p.Type {
	case "boolean":
		if _, ok := v.(bool); !ok {
			return errors.New("se esperaba sí/no")
		}
	case "number", "integer":
		f, ok := v.(float64)
		if !ok {
			return errors.New("se esperaba un número")
		}
		if p.Type == "integer" && f != math.Trunc(f) {
			return errors.New("se esperaba un número entero")
		}
		if p.Minimum != nil && f < *p.Minimum {
			return fmt.Errorf("el mínimo es %v", *p.Minimum)
		}
		if p.Maximum != nil && f > *p.Maximum {
			return fmt.Errorf("el máximo es %v", *p.Maximum)
		}
	case "string":
		if _, ok := v.(string); !ok {
			return errors.New("se esperaba un texto")
		}
	case "array":
		if _, ok := v.([]any); !ok {
			return errors.New("se esperaba una lista JSON ([…])")
		}
	case "object":
		if _, ok := v.(map[string]any); !ok {
			return errors.New("se esperaba un objeto JSON ({…})")
		}
	}
	if len(p.Enum) > 0 {
		b, _ := json.Marshal(v)
		for _, e := range p.Enum {
			if eb, _ := json.Marshal(e); string(eb) == string(b) {
				return nil
			}
		}
		return errors.New("ese valor no está entre los permitidos")
	}
	return nil
}

func findVSProp(secs []vsConfigSection, key string) (vsConfigProp, bool) {
	for _, s := range secs {
		for _, p := range s.Props {
			if p.Key == key {
				return p, true
			}
		}
	}
	return vsConfigProp{}, false
}

func (a *App) registerVSSettings() {
	h := a.srv.Handle
	h("vscode.config_schema", func(context.Context, json.RawMessage) (any, error) {
		secs := a.vsConfigSchema()
		if secs == nil {
			secs = []vsConfigSection{}
		}
		return map[string]any{"sections": secs, "values": a.vsSettingsRead(), "path": a.vsSettingsPath()}, nil
	})
	h("vscode.config_set", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Key   string          `json:"key"`
			Value json.RawMessage `json:"value"`
			Reset bool            `json:"reset"`
		}](raw)
		if err != nil {
			return nil, err
		}
		if !validSettingKey(p.Key) {
			return nil, errors.New("clave de ajuste no válida")
		}
		var val any
		if !p.Reset && len(p.Value) > 0 {
			if err := json.Unmarshal(p.Value, &val); err != nil {
				return nil, fmt.Errorf("valor no válido: %w", err)
			}
		}
		if val != nil {
			if prop, ok := findVSProp(a.vsConfigSchema(), p.Key); ok {
				if err := vsCheckValue(prop, val); err != nil {
					return nil, fmt.Errorf("%s: %w", p.Key, err)
				}
			}
		}
		if err := a.vsSettingsSet(p.Key, val); err != nil {
			return nil, err
		}
		// En caliente: las extensiones ya arrancadas reciben el cambio al momento.
		live := false
		if host := a.vsxHost(); host != nil && host.M != nil {
			host.M.SetUserSetting(p.Key, val)
			live = true
		}
		return map[string]any{"key": p.Key, "value": val, "live": live}, nil
	})
}
