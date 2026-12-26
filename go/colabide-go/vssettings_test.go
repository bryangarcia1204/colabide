package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// package.json de ejemplo: configuration como lista de bloques, con nls, enum, mínimo/máximo,
// tipos múltiples, order y ajustes obsoletos.
const pkgEjemplo = `{
  "name": "demo", "publisher": "yo", "engines": {"vscode": "^1.80.0"},
  "contributes": {
    "configuration": [
      {"title": "%cfg.title%", "order": 2, "properties": {
        "demo.zeta": {"type": "string", "default": "z", "description": "%zeta.desc%"},
        "demo.alfa": {"type": "boolean", "default": true, "markdownDescription": "**Alfa** activa"},
        "demo.nivel": {"type": "string", "enum": ["bajo", "alto"], "enumDescriptions": ["poco", "mucho"], "default": "bajo", "order": 1},
        "demo.tam": {"type": "integer", "default": 4, "minimum": 1, "maximum": 8, "scope": "resource"},
        "demo.ruta": {"type": ["string", "null"], "default": null},
        "demo.mix": {"type": ["string", "array"]},
        "demo.viejo": {"type": "boolean", "deprecationMessage": "Usa demo.alfa"}
      }},
      {"title": "Avanzado", "order": 1, "properties": {
        "demo.lista": {"type": "array", "default": ["a"]},
        "demo.obj": {"type": "object"}
      }},
      {"title": "Vacío", "properties": {}}
    ]
  }
}`

func TestParseVSConfigLista(t *testing.T) {
	nls := map[string]string{"cfg.title": "Demo general", "zeta.desc": "La última"}
	secs, err := parseVSConfig([]byte(pkgEjemplo), nls, "yo.demo", "Demo")
	if err != nil {
		t.Fatal(err)
	}
	if len(secs) != 2 {
		t.Fatalf("se esperaban 2 secciones (la vacía no cuenta), hay %d", len(secs))
	}
	if secs[0].Title != "Avanzado" || secs[1].Title != "Demo general" {
		t.Fatalf("orden o título nls de las secciones: %q, %q", secs[0].Title, secs[1].Title)
	}
	gen := secs[1]
	if gen.Props[0].Key != "demo.nivel" {
		t.Fatalf("order=1 va primero, salió %s", gen.Props[0].Key)
	}
	byKey := map[string]vsConfigProp{}
	for _, p := range gen.Props {
		byKey[p.Key] = p
	}
	if p := byKey["demo.alfa"]; p.Type != "boolean" || p.Default != true || p.Description != "**Alfa** activa" {
		t.Fatalf("alfa: %+v", p)
	}
	if p := byKey["demo.zeta"]; p.Description != "La última" {
		t.Fatalf("descripción con nls: %q", p.Description)
	}
	if p := byKey["demo.nivel"]; len(p.Enum) != 2 || p.EnumDescriptions[1] != "mucho" {
		t.Fatalf("enum: %+v", p)
	}
	if p := byKey["demo.tam"]; p.Type != "integer" || p.Minimum == nil || *p.Minimum != 1 || *p.Maximum != 8 || p.Scope != "resource" {
		t.Fatalf("tam: %+v", p)
	}
	if p := byKey["demo.ruta"]; p.Type != "string" {
		t.Fatalf("[string, null] es texto: %+v", p)
	}
	if p := byKey["demo.mix"]; p.Type != "mixed" {
		t.Fatalf("varios tipos = mixed: %+v", p)
	}
	if p := byKey["demo.viejo"]; p.Deprecated != "Usa demo.alfa" || p.Default != false {
		t.Fatalf("obsoleto: %+v", p)
	}
	if p := secs[0].Props[1]; p.Key != "demo.obj" || p.Type != "object" {
		t.Fatalf("objeto sin default: %+v", p)
	}
}

func TestParseVSConfigObjetoYSinAjustes(t *testing.T) {
	pkg := `{"contributes": {"configuration": {"title": "Uno", "properties": {"x.a": {"type": "number", "default": 1.5}}}}}`
	secs, err := parseVSConfig([]byte(pkg), nil, "p.x", "X")
	if err != nil || len(secs) != 1 || secs[0].Props[0].Type != "number" {
		t.Fatalf("objeto suelto: %v %+v", err, secs)
	}
	secs, err = parseVSConfig([]byte(`{"contributes": {"commands": []}}`), nil, "p.x", "X")
	if err != nil || len(secs) != 0 {
		t.Fatalf("sin configuration: %v %+v", err, secs)
	}
	if _, err := parseVSConfig([]byte(`{roto`), nil, "p.x", "X"); err == nil {
		t.Fatal("un package.json roto debe dar error")
	}
}

func TestVSCheckValue(t *testing.T) {
	min, max := 1.0, 8.0
	tam := vsConfigProp{Key: "t", Type: "integer", Minimum: &min, Maximum: &max}
	if vsCheckValue(tam, 4.0) != nil || vsCheckValue(tam, 9.0) == nil || vsCheckValue(tam, 2.5) == nil || vsCheckValue(tam, "4") == nil {
		t.Fatal("entero con límites")
	}
	niv := vsConfigProp{Key: "n", Type: "string", Enum: []any{"bajo", "alto"}}
	if vsCheckValue(niv, "alto") != nil || vsCheckValue(niv, "medio") == nil {
		t.Fatal("enum")
	}
	if vsCheckValue(vsConfigProp{Type: "array"}, []any{"a"}) != nil || vsCheckValue(vsConfigProp{Type: "object"}, []any{}) == nil {
		t.Fatal("array/object")
	}
	if !validSettingKey("python.analysis.typeCheckingMode") || validSettingKey("") || validSettingKey("a\nb") || validSettingKey(strings.Repeat("a", 300)) {
		t.Fatal("validSettingKey")
	}
}

func TestEscrituraAtomicaAjustes(t *testing.T) {
	dir := t.TempDir()
	a := &App{dataDir: dir}
	if err := a.vsSettingsSet("demo.alfa", false); err != nil {
		t.Fatal(err)
	}
	if err := a.vsSettingsSet("demo.tam", 6.0); err != nil {
		t.Fatal(err)
	}
	s := a.vsSettingsRead()
	if s["demo.alfa"] != false || s["demo.tam"] != 6.0 {
		t.Fatalf("leído: %v", s)
	}
	// Quitar = volver al de por defecto.
	if err := a.vsSettingsSet("demo.alfa", nil); err != nil {
		t.Fatal(err)
	}
	if _, ok := a.vsSettingsRead()["demo.alfa"]; ok {
		t.Fatal("no se quitó")
	}
	// Ni temporales sueltos ni permisos abiertos.
	entries, _ := os.ReadDir(dir)
	for _, e := range entries {
		if strings.Contains(e.Name(), ".tmp-") {
			t.Fatalf("quedó un temporal: %s", e.Name())
		}
	}
	if st, _ := os.Stat(a.vsSettingsPath()); st.Mode().Perm() != 0o600 {
		t.Fatalf("permisos: %v", st.Mode().Perm())
	}
	// Un archivo roto no se pisa con uno vacío (se perderían los ajustes del usuario).
	_ = os.WriteFile(a.vsSettingsPath(), []byte("{roto"), 0o600)
	if err := a.vsSettingsSet("x.y", true); err == nil {
		t.Fatal("con el archivo roto debe fallar, no sobrescribirlo")
	}
	if b, _ := os.ReadFile(a.vsSettingsPath()); string(b) != "{roto" {
		t.Fatal("se pisó el archivo roto")
	}
	// Demasiado grande: no se lee.
	big := filepath.Join(dir, "grande.json")
	_ = os.WriteFile(big, make([]byte, vsSettingsMax+1), 0o600)
	if _, err := readSettingsFile(big); err == nil {
		t.Fatal("el límite de tamaño no se aplica")
	}
	// writeFileAtomic sustituye el contenido entero.
	f := filepath.Join(dir, "sub", "a.json")
	if err := writeFileAtomic(f, []byte("uno largo"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := writeFileAtomic(f, []byte("dos"), 0o600); err != nil {
		t.Fatal(err)
	}
	if b, _ := os.ReadFile(f); string(b) != "dos" {
		t.Fatalf("contenido: %q", b)
	}
}

func TestVSConfigSchemaSoloActivadas(t *testing.T) {
	a := &App{dataDir: t.TempDir()}
	mk := func(id, name string) {
		d := filepath.Join(a.vsDir(), id)
		_ = os.MkdirAll(d, 0o755)
		pkg := map[string]any{"name": name, "publisher": "yo", "engines": map[string]any{"vscode": "^1.80.0"},
			"contributes": map[string]any{"configuration": map[string]any{"title": name, "properties": map[string]any{
				name + ".on": map[string]any{"type": "boolean", "default": true, "description": "%d%"}}}}}
		b, _ := json.Marshal(pkg)
		_ = os.WriteFile(filepath.Join(d, "package.json"), b, 0o644)
		_ = os.WriteFile(filepath.Join(d, "package.nls.json"), []byte(`{"d": {"message": "Traducida"}}`), 0o644)
	}
	mk("yo.uno", "uno")
	mk("yo.dos", "dos")
	if err := a.vsSetDisabled("yo.dos", true); err != nil {
		t.Fatal(err)
	}
	secs := a.vsConfigSchema()
	if len(secs) != 1 || secs[0].Ext != "yo.uno" || secs[0].Props[0].Description != "Traducida" {
		t.Fatalf("sólo la activada y con nls: %+v", secs)
	}
}
