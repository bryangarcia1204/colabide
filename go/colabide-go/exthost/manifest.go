package exthost

import (
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
)

// URI en el formato de VS Code ({$mid:1, scheme, path…}).
func FileURI(p string) map[string]any {
	p = filepath.ToSlash(p)
	if runtime.GOOS == "windows" && !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	return map[string]any{"$mid": 1, "scheme": "file", "authority": "", "path": p, "query": "", "fragment": ""}
}

// PathOf: ruta local de una URI que llega del host (sólo scheme file).
func PathOf(raw json.RawMessage) (string, bool) {
	var u struct {
		Scheme string `json:"scheme"`
		Path   string `json:"path"`
	}
	if json.Unmarshal(raw, &u) != nil || (u.Scheme != "file" && u.Scheme != "") || u.Path == "" {
		return "", false
	}
	p := u.Path
	if runtime.GOOS == "windows" && len(p) > 2 && p[0] == '/' && p[2] == ':' {
		p = p[1:]
	}
	return filepath.FromSlash(p), true
}

// Ext: una extensión instalada (su carpeta y su package.json).
type Ext struct {
	Dir      string
	ID       string // publisher.name
	Manifest map[string]any
}

func LoadExt(dir string) (Ext, error) {
	b, err := os.ReadFile(filepath.Join(dir, "package.json"))
	if err != nil {
		return Ext{}, err
	}
	var m map[string]any
	if err := json.Unmarshal(b, &m); err != nil {
		return Ext{}, err
	}
	nls := map[string]string{}
	if nb, err := os.ReadFile(filepath.Join(dir, "package.nls.json")); err == nil {
		var raw map[string]any
		if json.Unmarshal(nb, &raw) == nil {
			for k, v := range raw {
				switch t := v.(type) {
				case string:
					nls[k] = t
				case map[string]any:
					if s, ok := t["message"].(string); ok {
						nls[k] = s
					}
				}
			}
		}
	}
	if len(nls) > 0 {
		m = replaceNLS(m, nls).(map[string]any)
	}
	pub, _ := m["publisher"].(string)
	name, _ := m["name"].(string)
	return Ext{Dir: dir, ID: pub + "." + name, Manifest: m}, nil
}

func replaceNLS(v any, nls map[string]string) any {
	switch t := v.(type) {
	case string:
		if len(t) > 2 && t[0] == '%' && t[len(t)-1] == '%' {
			if s, ok := nls[t[1:len(t)-1]]; ok {
				return s
			}
		}
	case map[string]any:
		for k, x := range t {
			t[k] = replaceNLS(x, nls)
		}
	case []any:
		for i := range t {
			t[i] = replaceNLS(t[i], nls)
		}
	}
	return v
}

func extIdent(id string) map[string]string {
	return map[string]string{"value": id, "_lower": strings.ToLower(id)}
}

// description: IExtensionDescription para el host.
func (e Ext) description() map[string]any {
	d := map[string]any{}
	for k, v := range e.Manifest {
		d[k] = v
	}
	d["identifier"] = extIdent(e.ID)
	d["id"] = e.ID
	d["extensionLocation"] = FileURI(e.Dir)
	d["isBuiltin"] = false
	d["isUserBuiltin"] = false
	d["isUnderDevelopment"] = false
	d["targetPlatform"] = "undefined"
	d["preRelease"] = false
	if _, ok := d["engines"]; !ok {
		d["engines"] = map[string]any{"vscode": "*"}
	}
	return d
}

// ActivationEvents: las declaradas y las implícitas (comandos, lenguajes, vistas…), como VS Code.
func (e Ext) ActivationEvents() []string {
	set := map[string]bool{}
	if a, ok := e.Manifest["activationEvents"].([]any); ok {
		for _, x := range a {
			if s, ok := x.(string); ok {
				set[s] = true
			}
		}
	}
	c, _ := e.Manifest["contributes"].(map[string]any)
	each := func(key, field, prefix string) {
		arr, _ := c[key].([]any)
		for _, x := range arr {
			if o, ok := x.(map[string]any); ok {
				if s, ok := o[field].(string); ok && s != "" {
					set[prefix+s] = true
				}
			}
		}
	}
	if c != nil {
		each("commands", "command", "onCommand:")
		each("languages", "id", "onLanguage:")
		each("customEditors", "viewType", "onCustomEditor:")
		each("authentication", "id", "onAuthenticationRequest:")
		each("debuggers", "type", "onDebugResolve:")
		each("terminal.profiles", "id", "onTerminalProfile:")
		if views, ok := c["views"].(map[string]any); ok {
			for _, arr := range views {
				if a, ok := arr.([]any); ok {
					for _, x := range a {
						if o, ok := x.(map[string]any); ok {
							if s, ok := o["id"].(string); ok {
								set["onView:"+s] = true
							}
						}
					}
				}
			}
		}
		if wv, ok := c["walkthroughs"].([]any); ok {
			for _, x := range wv {
				if o, ok := x.(map[string]any); ok {
					if s, ok := o["id"].(string); ok {
						set["onWalkthrough:"+s] = true
					}
				}
			}
		}
	}
	out := make([]string, 0, len(set))
	for s := range set {
		out = append(out, s)
	}
	sort.Strings(out)
	return out
}

// Defaults: valores por defecto de contributes.configuration (objeto anidado y lista de claves).
func Defaults(exts []Ext) (map[string]any, []string, [][2]any) {
	root := map[string]any{}
	var keys []string
	var scopes [][2]any
	scopeNum := map[string]int{"application": 1, "machine": 2, "window": 3, "resource": 4, "language-overridable": 5, "machine-overridable": 6}
	for _, e := range exts {
		c, _ := e.Manifest["contributes"].(map[string]any)
		if c == nil {
			continue
		}
		var blocks []any
		switch t := c["configuration"].(type) {
		case map[string]any:
			blocks = []any{t}
		case []any:
			blocks = t
		}
		for _, b := range blocks {
			bm, _ := b.(map[string]any)
			props, _ := bm["properties"].(map[string]any)
			for k, p := range props {
				pm, _ := p.(map[string]any)
				keys = append(keys, k)
				if s, ok := pm["scope"].(string); ok {
					scopes = append(scopes, [2]any{k, scopeNum[s]})
				} else {
					scopes = append(scopes, [2]any{k, 3})
				}
				def, has := pm["default"]
				if !has {
					switch pm["type"] {
					case "boolean":
						def = false
					case "string":
						def = ""
					case "array":
						def = []any{}
					case "object":
						def = map[string]any{}
					default:
						def = nil
					}
				}
				setPath(root, k, def)
			}
		}
	}
	sort.Strings(keys)
	return root, keys, scopes
}

func setPath(root map[string]any, key string, v any) {
	parts := strings.Split(key, ".")
	cur := root
	for _, p := range parts[:len(parts)-1] {
		n, ok := cur[p].(map[string]any)
		if !ok {
			n = map[string]any{}
			cur[p] = n
		}
		cur = n
	}
	cur[parts[len(parts)-1]] = v
}

// Nested convierte {"a.b": 1} (settings.json) en {"a": {"b": 1}} y devuelve las claves.
func Nested(flat map[string]any) (map[string]any, []string) {
	root := map[string]any{}
	keys := make([]string, 0, len(flat))
	for k, v := range flat {
		if strings.HasPrefix(k, "[") {
			continue
		}
		setPath(root, k, v)
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return root, keys
}
