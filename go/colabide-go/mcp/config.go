// Package mcp: ColabIDE como host MCP (cliente de servidores MCP por stdio,
// HTTP "streamable" y SSE) y las piezas comunes del servidor MCP propio
// (colabide mcp serve). Sólo biblioteca estándar.
//
// Configuración heredada, sin copiar nada: se leen en cada recarga las de
// ColabIDE, el proyecto (.mcp.json, .vscode/mcp.json), Claude Code
// (~/.claude.json), VS Code (mcp.json del usuario), Claude Desktop y opencode.
// Si dos traen el mismo nombre gana la primera de esa lista.
package mcp

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

// Server es la configuración de un servidor MCP.
type Server struct {
	Name      string            `json:"name"`
	Source    string            `json:"source"`    // colabide | proyecto | claude-code | vscode | claude-desktop | opencode
	Transport string            `json:"transport"` // stdio | http | sse
	Command   string            `json:"command,omitempty"`
	Args      []string          `json:"args,omitempty"`
	Env       map[string]string `json:"env,omitempty"`
	URL       string            `json:"url,omitempty"`
	Headers   map[string]string `json:"headers,omitempty"`
	Disabled  bool              `json:"disabled,omitempty"`
	// Problem: por qué no se puede usar tal cual (p. ej. pide datos a VS Code).
	Problem string `json:"problem,omitempty"`
	// Pending: viene del proyecto y el usuario no lo ha aprobado tal cual está.
	Pending bool `json:"pending,omitempty"`
}

// Paths: dónde buscar (se pueden cambiar en las pruebas).
type Paths struct {
	Home    string
	Config  string // ~/.config
	DataDir string // ~/.colabide/<instancia>
	Project string // carpeta del proyecto abierto (puede ir vacía)
}

func DefaultPaths(dataDir, project string) Paths {
	home, _ := os.UserHomeDir()
	cfg := os.Getenv("XDG_CONFIG_HOME")
	if cfg == "" {
		cfg = filepath.Join(home, ".config")
	}
	return Paths{Home: home, Config: cfg, DataDir: dataDir, Project: project}
}

// readJSON lee JSON o JSONC (comentarios // en su línea, /* */ y comas finales).
func readJSON(path string) (map[string]any, bool) {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, false
	}
	var v map[string]any
	if json.Unmarshal(b, &v) == nil {
		return v, true
	}
	s := stripJSONC(string(b))
	if json.Unmarshal([]byte(s), &v) == nil {
		return v, true
	}
	return nil, false
}

// stripJSONC quita comentarios (fuera de cadenas) y comas antes de } o ].
func stripJSONC(s string) string {
	var out strings.Builder
	inStr, esc := false, false
	for i := 0; i < len(s); i++ {
		c := s[i]
		if inStr {
			out.WriteByte(c)
			if esc {
				esc = false
			} else if c == '\\' {
				esc = true
			} else if c == '"' {
				inStr = false
			}
			continue
		}
		if c == '"' {
			inStr = true
			out.WriteByte(c)
			continue
		}
		if c == '/' && i+1 < len(s) && s[i+1] == '/' {
			for i < len(s) && s[i] != '\n' {
				i++
			}
			out.WriteByte('\n')
			continue
		}
		if c == '/' && i+1 < len(s) && s[i+1] == '*' {
			end := strings.Index(s[i+2:], "*/")
			if end < 0 {
				break
			}
			i += end + 3
			continue
		}
		out.WriteByte(c)
	}
	return regexp.MustCompile(`,(\s*[}\]])`).ReplaceAllString(out.String(), "$1")
}

func str(v any) string {
	s, _ := v.(string)
	return s
}

func strList(v any) []string {
	var out []string
	for _, x := range asList(v) {
		if s, ok := x.(string); ok {
			out = append(out, s)
		}
	}
	return out
}

func asList(v any) []any         { l, _ := v.([]any); return l }
func asMap(v any) map[string]any { m, _ := v.(map[string]any); return m }

func strMap(v any) map[string]string {
	m := asMap(v)
	if m == nil {
		return nil
	}
	out := map[string]string{}
	for k, x := range m {
		if s, ok := x.(string); ok {
			out[k] = s
		}
	}
	return out
}

// fromEntry: formato común (Claude Desktop, Claude Code, .mcp.json, VS Code).
func fromEntry(name, source string, e map[string]any) Server {
	s := Server{Name: name, Source: source, Command: str(e["command"]), Args: strList(e["args"]), Env: strMap(e["env"]),
		URL: str(e["url"]), Headers: strMap(e["headers"])}
	if d, ok := e["disabled"].(bool); ok {
		s.Disabled = d
	}
	switch t := str(e["type"]); {
	case s.Command != "":
		s.Transport = "stdio"
	case t == "sse":
		s.Transport = "sse"
	case s.URL != "":
		s.Transport = "http"
	}
	return s
}

// fromOpencode: {"type":"local","command":["npx","x"],"environment":{}} | {"type":"remote","url":…}
func fromOpencode(name string, e map[string]any) Server {
	s := Server{Name: name, Source: "opencode", Env: strMap(e["environment"]), URL: str(e["url"]), Headers: strMap(e["headers"])}
	if cmd := strList(e["command"]); len(cmd) > 0 {
		s.Command, s.Args, s.Transport = cmd[0], cmd[1:], "stdio"
	} else if s.URL != "" {
		s.Transport = "http"
	}
	if en, ok := e["enabled"].(bool); ok && !en {
		s.Disabled = true
	}
	return s
}

func addAll(out *[]Server, source string, m map[string]any) {
	for name, e := range m {
		if em := asMap(e); em != nil {
			*out = append(*out, fromEntry(name, source, em))
		}
	}
}

// Load junta todas las fuentes. Los servidores que apuntan a ColabIDE (colabide mcp serve) se
// omiten: ColabIDE no se usa a sí mismo.
func Load(p Paths) []Server {
	var all []Server
	if v, ok := readJSON(filepath.Join(p.DataDir, "mcp.json")); ok {
		addAll(&all, "colabide", asMap(v["mcpServers"]))
	}
	if p.Project != "" {
		if v, ok := readJSON(filepath.Join(p.Project, ".mcp.json")); ok {
			addAll(&all, "proyecto", asMap(v["mcpServers"]))
		}
		if v, ok := readJSON(filepath.Join(p.Project, ".vscode", "mcp.json")); ok {
			addAll(&all, "proyecto", asMap(v["servers"]))
		}
	}
	if v, ok := readJSON(filepath.Join(p.Home, ".claude.json")); ok {
		addAll(&all, "claude-code", asMap(v["mcpServers"]))
		if p.Project != "" {
			if pr := asMap(asMap(v["projects"])[p.Project]); pr != nil {
				addAll(&all, "claude-code", asMap(pr["mcpServers"]))
			}
		}
	}
	for _, dir := range []string{"Code", "Code - OSS", "VSCodium"} {
		base := filepath.Join(p.Config, dir, "User")
		if v, ok := readJSON(filepath.Join(base, "mcp.json")); ok {
			addAll(&all, "vscode", asMap(v["servers"]))
		}
		if v, ok := readJSON(filepath.Join(base, "settings.json")); ok {
			addAll(&all, "vscode", asMap(asMap(v["mcp"])["servers"]))
		}
	}
	if v, ok := readJSON(filepath.Join(p.Config, "Claude", "claude_desktop_config.json")); ok {
		addAll(&all, "claude-desktop", asMap(v["mcpServers"]))
	}
	for _, f := range []string{"opencode.json", "opencode.jsonc"} {
		if v, ok := readJSON(filepath.Join(p.Config, "opencode", f)); ok {
			for name, e := range asMap(v["mcp"]) {
				if em := asMap(e); em != nil {
					all = append(all, fromOpencode(name, em))
				}
			}
		}
	}
	seen := map[string]bool{}
	var out []Server
	for _, s := range all {
		if seen[s.Name] || isSelf(s) {
			continue
		}
		seen[s.Name] = true
		if s.Transport == "" {
			s.Problem = "sin command ni url"
		}
		if hasInput(s) {
			s.Problem = "pide datos a VS Code (${input:…}): configúralo en ~/.colabide/…/mcp.json"
		}
		// Un servidor del proyecto ejecuta lo que diga un archivo del repositorio (que pudo
		// cambiar con un pull o un compañero): sólo arranca si el usuario aprobó esa versión.
		if s.Source == "proyecto" && s.Problem == "" && !approved(p, s) {
			s.Problem, s.Pending = "del proyecto y sin aprobar: revisa la orden y pulsa «Aprobar»", true
		}
		out = append(out, s)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

func isSelf(s Server) bool {
	base := filepath.Base(s.Command)
	return (base == "colabide" || base == "colabide.exe") && strings.Contains(strings.Join(s.Args, " "), "mcp serve")
}

func hasInput(s Server) bool {
	check := func(x string) bool { return strings.Contains(x, "${input:") }
	if check(s.Command) || check(s.URL) {
		return true
	}
	for _, a := range s.Args {
		if check(a) {
			return true
		}
	}
	for _, m := range []map[string]string{s.Env, s.Headers} {
		for _, v := range m {
			if check(v) {
				return true
			}
		}
	}
	return false
}

// expand sustituye ${env:X}, ${X} y ${workspaceFolder} (lo que usan VS Code y Claude).
func expand(v, project string) string {
	if !strings.Contains(v, "${") {
		return v
	}
	return regexp.MustCompile(`\$\{(env:)?([A-Za-z_][A-Za-z0-9_]*)\}`).ReplaceAllStringFunc(v, func(m string) string {
		name := strings.TrimSuffix(strings.TrimPrefix(strings.TrimPrefix(m, "${"), "env:"), "}")
		if name == "workspaceFolder" {
			return project
		}
		return os.Getenv(name)
	})
}

// approvalKey: huella de la configuración exacta (orden, argumentos, entorno, URL…) y del proyecto.
func approvalKey(p Paths, s Server) string {
	c := s
	c.Problem, c.Pending, c.Disabled = "", false, false
	b, _ := json.Marshal(struct {
		Project string
		S       Server
	}{p.Project, c})
	h := sha256.Sum256(b)
	return hex.EncodeToString(h[:])
}

func approvedPath(p Paths) string { return filepath.Join(p.DataDir, "mcp-aprobados.json") }

func approved(p Paths, s Server) bool {
	b, err := os.ReadFile(approvedPath(p))
	if err != nil {
		return false
	}
	var list []string
	_ = json.Unmarshal(b, &list)
	k := approvalKey(p, s)
	for _, x := range list {
		if x == k {
			return true
		}
	}
	return false
}

// Approve aprueba la versión actual del servidor del proyecto name. Si el archivo cambia,
// vuelve a pedir aprobación.
func Approve(p Paths, name string) error {
	for _, s := range Load(p) {
		if s.Name != name || s.Source != "proyecto" {
			continue
		}
		var list []string
		if b, err := os.ReadFile(approvedPath(p)); err == nil {
			_ = json.Unmarshal(b, &list)
		}
		list = append(list, approvalKey(p, s))
		b, _ := json.Marshal(list)
		if err := os.MkdirAll(p.DataDir, 0o700); err != nil {
			return err
		}
		return os.WriteFile(approvedPath(p), b, 0o600)
	}
	return os.ErrNotExist
}
