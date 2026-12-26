package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"colabide/go/ipc"
)

func TestMCPTercerosNombre(t *testing.T) {
	cases := []struct {
		name, server, tool string
		ok                 bool
	}{
		{"mcp__github__create_issue", "github", "create_issue", true},
		{"mcp__fs__read__file", "fs", "read__file", true},
		{"mcp__colabide__edit_file", "", "", false}, // el propio IDE: sin preguntar aquí
		{"Bash", "", "", false},
		{"mcp__solo", "", "", false},
		{"mcp____x", "", "", false},
	}
	for _, c := range cases {
		s, tl, ok := mcpThirdParty(c.name)
		if s != c.server || tl != c.tool || ok != c.ok {
			t.Errorf("%s: %q %q %v", c.name, s, tl, ok)
		}
	}
}

func TestMCPSiemprePorProyecto(t *testing.T) {
	path := filepath.Join(t.TempDir(), "mcp-herramientas.json")
	if len(mcpAlwaysLoad(path, "/p/uno")) != 0 {
		t.Fatal("sin archivo no hay nada aprobado")
	}
	for i := 0; i < 2; i++ { // dos veces: no duplica
		if err := mcpAlwaysSave(path, "/p/uno", "github", "create_issue"); err != nil {
			t.Fatal(err)
		}
	}
	if !mcpAlwaysLoad(path, "/p/uno")[mcpToolKey("github", "create_issue")] {
		t.Fatal("no quedó aprobada")
	}
	if mcpAlwaysLoad(path, "/p/dos")[mcpToolKey("github", "create_issue")] {
		t.Fatal("la aprobación es sólo de su proyecto")
	}
	if mcpAlwaysLoad(path, "/p/uno")[mcpToolKey("github", "delete_repo")] {
		t.Fatal("sólo esa herramienta")
	}
	st, err := os.Stat(path)
	if err != nil || st.Mode().Perm() != 0o600 {
		t.Fatalf("permisos %v %v", st.Mode(), err)
	}
	var all map[string][]string
	b, _ := os.ReadFile(path)
	if json.Unmarshal(b, &all) != nil || len(all["/p/uno"]) != 1 {
		t.Fatalf("archivo: %s", b)
	}
}

func TestMCPDetalleArgumentos(t *testing.T) {
	d := mcpArgsDetail(json.RawMessage(`{"repo":"a/b","title":"Hola"}`))
	if !strings.Contains(d, "\"repo\": \"a/b\"") || !strings.Contains(d, "\n") {
		t.Fatalf("sangrado: %q", d)
	}
	if mcpArgsDetail(json.RawMessage(`{}`)) != "(sin argumentos)" {
		t.Fatal("vacío")
	}
	if got := mcpArgsDetail(json.RawMessage(`no es json`)); got != "no es json" {
		t.Fatalf("no JSON tal cual: %q", got)
	}
}

// Flujo completo: pregunta, «una vez» no se guarda, «siempre» sí y ya no se vuelve a preguntar,
// «Rechazar» no ejecuta y Detener corta la espera.
func TestMCPPreguntaEnElChat(t *testing.T) {
	a := &App{dataDir: t.TempDir(), srv: ipc.NewServer(filepath.Join(t.TempDir(), "x.sock"))}
	in := json.RawMessage(`{"q":"x"}`)
	answer := func(allow, always bool) {
		for i := 0; i < 200; i++ {
			mcpAsk.mu.Lock()
			var req string
			for k := range mcpAsk.pend {
				req = k
			}
			mcpAsk.mu.Unlock()
			if req != "" {
				if !strings.HasPrefix(req, mcpAskPrefix) {
					t.Errorf("prefijo: %s", req)
				}
				if err := mcpAnswerTool(req, allow, always); err != nil {
					t.Error(err)
				}
				return
			}
			time.Sleep(5 * time.Millisecond)
		}
		t.Error("no llegó la pregunta")
	}
	ask := func() (bool, error) { return a.mcpAskTool(context.Background(), 1, "github", "create_issue", in) }

	go answer(true, false)
	if ok, err := ask(); !ok || err != nil {
		t.Fatalf("una vez: %v %v", ok, err)
	}
	if mcpAlwaysLoad(a.mcpToolsFile(), "")[mcpToolKey("github", "create_issue")] {
		t.Fatal("«una vez» no se guarda")
	}
	go answer(false, true)
	if ok, err := ask(); ok || err != nil {
		t.Fatalf("rechazar: %v %v", ok, err)
	}
	if mcpAlwaysLoad(a.mcpToolsFile(), "")[mcpToolKey("github", "create_issue")] {
		t.Fatal("rechazar no aprueba nada")
	}
	go answer(true, true)
	if ok, err := ask(); !ok || err != nil {
		t.Fatalf("siempre: %v %v", ok, err)
	}
	// Ya aprobada siempre: no pregunta (nadie contesta y aun así sigue).
	if ok, err := ask(); !ok || err != nil {
		t.Fatalf("tras «siempre»: %v %v", ok, err)
	}
	// Otra herramienta del mismo servidor sí pregunta; Detener la corta.
	go func() {
		for i := 0; i < 400; i++ {
			mcpAsk.mu.Lock()
			n := len(mcpAsk.pend)
			mcpAsk.mu.Unlock()
			if n > 0 {
				break
			}
			time.Sleep(5 * time.Millisecond)
		}
		mcpDenyAll()
	}()
	if ok, _ := a.mcpAskTool(context.Background(), 1, "github", "delete_repo", in); ok {
		t.Fatal("Detener rechaza lo pendiente")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := a.mcpAskTool(ctx, 1, "github", "otra", in); err == nil {
		t.Fatal("con el turno cancelado devuelve error")
	}
	if err := mcpAnswerTool("mcp:999999", true, false); err == nil {
		t.Fatal("una petición que no existe da error")
	}
}
