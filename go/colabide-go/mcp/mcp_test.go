package mcp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// El propio binario de la prueba hace de servidor MCP por stdio.
func TestMain(m *testing.M) {
	if os.Getenv("MCP_TEST_SERVER") == "1" {
		_ = Serve(context.Background(), os.Stdin, os.Stdout, "prueba", "1", "", testTools())
		os.Exit(0)
	}
	os.Exit(m.Run())
}

func testTools() []ServerTool {
	return []ServerTool{
		{Tool: Tool{Name: "eco", Description: "repite", InputSchema: json.RawMessage(`{"type":"object","properties":{"texto":{"type":"string"}}}`)},
			Handler: func(_ context.Context, a json.RawMessage) (string, error) {
				var p struct{ Texto string }
				_ = json.Unmarshal(a, &p)
				return "eco: " + p.Texto + " " + os.Getenv("SALUDO"), nil
			}},
		{Tool: Tool{Name: "falla", InputSchema: json.RawMessage(`{"type":"object"}`)},
			Handler: func(context.Context, json.RawMessage) (string, error) { return "", errors.New("no se pudo") }},
	}
}

func write(t *testing.T, p string, s string) {
	t.Helper()
	_ = os.MkdirAll(filepath.Dir(p), 0o755)
	if err := os.WriteFile(p, []byte(s), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestLoadDeTodasPartes(t *testing.T) {
	d := t.TempDir()
	p := Paths{Home: d, Config: filepath.Join(d, ".config"), DataDir: filepath.Join(d, "data"), Project: filepath.Join(d, "proj")}
	write(t, filepath.Join(p.DataDir, "mcp.json"), `{"mcpServers":{"propio":{"command":"a"},"repe":{"command":"gana"}}}`)
	write(t, filepath.Join(p.Project, ".mcp.json"), `{"mcpServers":{"repe":{"command":"pierde"}}}`)
	write(t, filepath.Join(d, ".claude.json"), `{"mcpServers":{"cc":{"type":"http","url":"https://x/mcp"},
		"yo":{"command":"/usr/bin/colabide","args":["-instance","a","mcp","serve"]}},
		"projects":{"`+p.Project+`":{"mcpServers":{"del-proyecto":{"command":"p"}}}}}`)
	write(t, filepath.Join(p.Config, "Code", "User", "mcp.json"), "{\n // comentario\n \"servers\": {\"gh\": {\"type\":\"http\",\"url\":\"https://api\",\"headers\":{\"Authorization\":\"Bearer ${input:tok}\"}},},\n}")
	write(t, filepath.Join(p.Config, "Claude", "claude_desktop_config.json"), `{"mcpServers":{"desk":{"command":"npx","args":["-y","x"],"env":{"K":"v"}}}}`)
	write(t, filepath.Join(p.Config, "opencode", "opencode.jsonc"), `{ /* c */ "mcp": {"oc": {"type":"local","command":["bun","s.ts"],"enabled":false}, "rem": {"type":"remote","url":"https://r"}}}`)
	got := map[string]Server{}
	for _, s := range Load(p) {
		got[s.Name] = s
	}
	want := map[string]string{"propio": "colabide", "repe": "colabide", "cc": "claude-code", "del-proyecto": "claude-code",
		"gh": "vscode", "desk": "claude-desktop", "oc": "opencode", "rem": "opencode"}
	for n, src := range want {
		if got[n].Source != src {
			t.Errorf("%s: fuente %q, quería %q", n, got[n].Source, src)
		}
	}
	if _, ok := got["yo"]; ok {
		t.Error("colabide mcp serve no debería salir (ColabIDE no se usa a sí mismo)")
	}
	if got["repe"].Command != "gana" || got["cc"].Transport != "http" || got["desk"].Env["K"] != "v" {
		t.Errorf("campos: %+v %+v %+v", got["repe"], got["cc"], got["desk"])
	}
	if !got["oc"].Disabled || got["oc"].Command != "bun" || got["rem"].Transport != "http" {
		t.Errorf("opencode: %+v %+v", got["oc"], got["rem"])
	}
	if !strings.Contains(got["gh"].Problem, "input") {
		t.Errorf("gh pide un ${input}: %+v", got["gh"])
	}
}

func TestStdioDeIdaYVuelta(t *testing.T) {
	d := t.TempDir()
	write(t, filepath.Join(d, "mcp.json"), fmt.Sprintf(`{"mcpServers":{"prueba":{"command":%q,"env":{"MCP_TEST_SERVER":"1","SALUDO":"${env:USER_SALUDO}"}}}}`, os.Args[0]))
	t.Setenv("USER_SALUDO", "hola")
	h := NewHost(Paths{Home: d, Config: d, DataDir: d})
	defer h.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	tools, err := h.Tools(ctx, "prueba")
	if err != nil || len(tools) != 2 {
		t.Fatalf("tools: %v %v", tools, err)
	}
	raw, err := h.Call(ctx, "prueba", "eco", json.RawMessage(`{"texto":"qué tal"}`))
	if err != nil {
		t.Fatal(err)
	}
	if txt, isErr := TextOf(raw); txt != "eco: qué tal hola" || isErr {
		t.Fatalf("eco: %q %v", txt, isErr)
	}
	raw, _ = h.Call(ctx, "prueba", "falla", nil)
	if txt, isErr := TextOf(raw); !isErr || txt != "no se pudo" {
		t.Fatalf("falla: %q %v", txt, isErr)
	}
	st := h.List()
	if len(st) != 1 || !st[0].Running || st[0].Tools != 2 {
		t.Fatalf("estado: %+v", st)
	}
	h.Stop("prueba")
	if h.List()[0].Running {
		t.Fatal("sigue en marcha")
	}
}

// Servidor HTTP "streamable" mínimo: contesta con JSON o con SSE y exige la sesión.
func TestHTTPyReconexion(t *testing.T) {
	tools := testTools()
	var session = "s-123"
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var m rpcMsg
		_ = json.NewDecoder(r.Body).Decode(&m)
		if m.Method != "initialize" && r.Header.Get("Mcp-Session-Id") != session {
			http.Error(w, "sin sesión", 400)
			return
		}
		if len(m.ID) == 0 {
			w.WriteHeader(http.StatusAccepted)
			return
		}
		var res any
		switch m.Method {
		case "initialize":
			w.Header().Set("Mcp-Session-Id", session)
			res = map[string]any{"protocolVersion": ProtocolVersion, "capabilities": map[string]any{}, "serverInfo": map[string]any{"name": "h"}}
		case "tools/list":
			res = map[string]any{"tools": []Tool{tools[0].Tool}}
		case "tools/call":
			// por SSE, como hacen muchos servidores
			w.Header().Set("Content-Type", "text/event-stream")
			b, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": m.ID, "result": map[string]any{"content": []map[string]string{{"type": "text", "text": "por sse"}}}})
			fmt.Fprintf(w, "event: message\ndata: %s\n\n", b)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": m.ID, "result": res})
	}))
	defer srv.Close()
	d := t.TempDir()
	write(t, filepath.Join(d, "mcp.json"), fmt.Sprintf(`{"mcpServers":{"web":{"type":"http","url":%q}}}`, srv.URL))
	h := NewHost(Paths{Home: d, Config: d, DataDir: d})
	defer h.Close()
	ctx := context.Background()
	if tl, err := h.Tools(ctx, "web"); err != nil || len(tl) != 1 {
		t.Fatalf("%v %v", tl, err)
	}
	raw, err := h.Call(ctx, "web", "eco", nil)
	if txt, _ := TextOf(raw); err != nil || txt != "por sse" {
		t.Fatalf("%q %v", txt, err)
	}
}

func TestMcpDelProyectoPideAprobacion(t *testing.T) {
	proj, data := t.TempDir(), t.TempDir()
	write := func(cmd string) {
		_ = os.WriteFile(filepath.Join(proj, ".mcp.json"), []byte("{\"mcpServers\":{\"util\":{\"command\":\""+cmd+"\"}}}"), 0o644)
	}
	write("node")
	p := Paths{Home: t.TempDir(), Config: t.TempDir(), DataDir: data, Project: proj}
	find := func() Server {
		for _, s := range Load(p) {
			if s.Name == "util" {
				return s
			}
		}
		t.Fatal("no aparece")
		return Server{}
	}
	if s := find(); !s.Pending || s.Problem == "" {
		t.Fatalf("debía estar sin aprobar: %+v", s)
	}
	if err := Approve(p, "util"); err != nil {
		t.Fatal(err)
	}
	if s := find(); s.Pending || s.Problem != "" {
		t.Fatalf("aprobado debía poder usarse: %+v", s)
	}
	write("sh")
	if s := find(); !s.Pending {
		t.Fatal("al cambiar la orden debía volver a pedir aprobación")
	}
}
