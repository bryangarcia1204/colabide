package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestAddToOpencode(t *testing.T) {
	d := t.TempDir()
	cmd := []string{"/x/colabide", "-instance", "a", "mcp", "serve"}
	cases := map[string]string{
		"vacio":     "",
		"sin-mcp":   "{\n  // mi configuración\n  \"model\": \"x\"\n}\n",
		"con-mcp":   "{\n  \"mcp\": {\n    \"otro\": {\"type\": \"remote\", \"url\": \"https://o\"}\n  }\n}",
		"mcp-vacio": "{\"mcp\": {}}",
	}
	for name, in := range cases {
		p := filepath.Join(d, name+".jsonc")
		if in != "" {
			_ = os.WriteFile(p, []byte(in), 0o644)
		}
		changed, err := addToOpencode(p, cmd)
		if err != nil || !changed {
			t.Fatalf("%s: %v %v", name, changed, err)
		}
		b, _ := os.ReadFile(p)
		s := string(b)
		if strings.Contains(in, "// mi configuración") && !strings.Contains(s, "// mi configuración") {
			t.Errorf("%s: se perdió el comentario", name)
		}
		clean := strings.ReplaceAll(s, "// mi configuración", "")
		var v map[string]any
		if err := json.Unmarshal([]byte(clean), &v); err != nil {
			t.Fatalf("%s: no queda JSON válido: %v\n%s", name, err, s)
		}
		m, _ := v["mcp"].(map[string]any)
		if m["colabide"] == nil || (name == "con-mcp" && m["otro"] == nil) {
			t.Fatalf("%s: %s", name, s)
		}
		if again, _ := addToOpencode(p, cmd); again {
			t.Errorf("%s: la segunda vez no debería cambiar nada", name)
		}
	}
}
