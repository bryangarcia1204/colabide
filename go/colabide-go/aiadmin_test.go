package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/anthropics/anthropic-sdk-go/v2"
)

const aiTestKey = "sk-ant-prueba-0000000000-abcd"

func TestAIClavesPrivadasYEnmascaradas(t *testing.T) {
	dir := t.TempDir()
	x := newAIAdmin(dir)
	p, err := x.saveProvider(aiProvider{Kind: aiKindAnthropic, Name: "Mi cuenta"}, aiTestKey, false)
	if err != nil {
		t.Fatal(err)
	}
	fi, err := os.Stat(filepath.Join(dir, "claves.json"))
	if err != nil || fi.Mode().Perm() != 0o600 {
		t.Fatalf("claves.json debe ser 0600: %v %v", fi, err)
	}
	cfg, _ := os.ReadFile(filepath.Join(dir, "config.json"))
	if strings.Contains(string(cfg), aiTestKey) {
		t.Fatal("la clave no puede ir en config.json")
	}
	st, _ := json.Marshal(x.stateJSON())
	if strings.Contains(string(st), aiTestKey) || !strings.Contains(string(st), "…abcd") {
		t.Fatalf("el estado sólo lleva los 4 últimos: %s", st)
	}
	if id, key, _ := x.chatCreds(); id != p.ID || key != aiTestKey {
		t.Fatalf("el chat debe usar este proveedor: %s", id)
	}
	// Al recargar sigue ahí; guardar sin clave la conserva; clear_key la borra.
	y := newAIAdmin(dir)
	if _, err := y.saveProvider(aiProvider{ID: p.ID, Kind: aiKindAnthropic, Name: "Otro nombre"}, "", false); err != nil {
		t.Fatal(err)
	}
	if y.keys[p.ID] != aiTestKey {
		t.Fatal("guardar sin clave debe conservar la anterior")
	}
	if _, err := y.saveProvider(aiProvider{ID: p.ID, Kind: aiKindAnthropic}, "", true); err != nil {
		t.Fatal(err)
	}
	if id, _, _ := y.chatCreds(); id != aiEnvID {
		t.Fatalf("sin clave se vuelve a las credenciales del entorno: %s", id)
	}
	if err := y.removeProvider(p.ID); err != nil || len(y.provs) != 0 {
		t.Fatalf("baja: %v %d", err, len(y.provs))
	}
	if aiMask("corta") != "…" || aiMask("") != "" {
		t.Fatal("una clave corta no se enseña")
	}
	if _, err := y.saveProvider(aiProvider{Kind: "raro"}, "", false); err == nil {
		t.Fatal("tipo desconocido")
	}
	if _, err := y.saveProvider(aiProvider{Kind: aiKindOpenAI}, "con espacio", false); err == nil {
		t.Fatal("clave con espacios")
	}
}

func TestAIURLBase(t *testing.T) {
	if _, err := aiCheckURL("http://servidor.example.com/v1", true); err == nil {
		t.Fatal("una clave no viaja por http a otro equipo")
	}
	for _, u := range []string{"http://localhost:11434", "http://127.0.0.1:8080/v1/", "https://api.example.com/v1"} {
		if _, err := aiCheckURL(u, true); err != nil {
			t.Fatalf("%s: %v", u, err)
		}
	}
	if got, _ := aiCheckURL("http://servidor.lan:11434/", false); got != "http://servidor.lan:11434" {
		t.Fatalf("sin clave vale http y se quita la barra: %q", got)
	}
	for _, u := range []string{"ftp://x", "nada", "https://user:pw@x.com"} {
		if _, err := aiCheckURL(u, false); err == nil {
			t.Fatalf("%s debía fallar", u)
		}
	}
}

func TestAIModelosAnthropic(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/models" || r.Header.Get("anthropic-version") != "2023-06-01" {
			http.Error(w, "ruta o versión", 400)
			return
		}
		if r.Header.Get("x-api-key") != aiTestKey {
			w.WriteHeader(401)
			_ = json.NewEncoder(w).Encode(map[string]any{"error": map[string]any{"message": "clave " + r.Header.Get("x-api-key") + " no válida"}})
			return
		}
		w.Header().Set("anthropic-ratelimit-requests-remaining", "49")
		w.Header().Set("anthropic-ratelimit-tokens-limit", "80000")
		w.Header().Set("X-Otra", "no")
		if r.URL.Query().Get("after_id") == "" {
			_ = json.NewEncoder(w).Encode(map[string]any{"data": []any{map[string]any{"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5", "max_input_tokens": 1000000, "max_tokens": 128000}}, "has_more": true, "last_id": "claude-opus-5-5"})
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"data": []any{map[string]any{"id": "claude-haiku-5-5", "display_name": "Claude Haiku 5.5"}}, "has_more": false})
	}))
	defer srv.Close()
	x := newAIAdmin(t.TempDir())
	p, err := x.saveProvider(aiProvider{Kind: aiKindAnthropic, BaseURL: srv.URL}, aiTestKey, false)
	if err != nil {
		t.Fatal(err)
	}
	ms, err := x.listModels(context.Background(), p.ID)
	if err != nil || len(ms) != 2 || ms[0].ID != "claude-opus-5-5" || ms[1].ID != "claude-haiku-5-5" {
		t.Fatalf("%v %+v", err, ms)
	}
	if ms[0].Detail != "contexto 1M · salida 128K" {
		t.Fatalf("detalle %q", ms[0].Detail)
	}
	u := x.usageJSON()["rate"].(map[string]any)[p.ID].(map[string]any)["headers"].([]string)
	if len(u) != 2 || u[0] != "anthropic-ratelimit-requests-remaining: 49" {
		t.Fatalf("cabeceras de límite: %v", u)
	}
	// Clave mala: el error no repite la clave.
	bad := "sk-ant-mala-1111111111-zzzz"
	q, _ := x.saveProvider(aiProvider{Kind: aiKindAnthropic, BaseURL: srv.URL}, bad, false)
	_, err = x.listModels(context.Background(), q.ID)
	if err == nil || strings.Contains(err.Error(), bad) || !strings.Contains(err.Error(), "401") {
		t.Fatalf("error con la clave a la vista: %v", err)
	}
}

func TestAIModelosOpenAIyOllama(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v1/models":
			if r.Header.Get("Authorization") != "Bearer "+aiTestKey {
				w.WriteHeader(401)
				return
			}
			w.Header().Set("x-ratelimit-remaining-requests", "99")
			_ = json.NewEncoder(w).Encode(map[string]any{"data": []any{map[string]any{"id": "modelo-b", "owned_by": "yo"}, map[string]any{"id": "modelo-a"}}})
		case "/api/tags":
			_ = json.NewEncoder(w).Encode(map[string]any{"models": []any{map[string]any{"name": "llama3:8b", "size": 4 << 30, "details": map[string]any{"parameter_size": "8B"}}}})
		default:
			w.WriteHeader(404)
		}
	}))
	defer srv.Close()
	x := newAIAdmin(t.TempDir())
	oa, _ := x.saveProvider(aiProvider{Kind: aiKindOpenAI, BaseURL: srv.URL + "/v1"}, aiTestKey, false)
	ms, err := x.listModels(context.Background(), oa.ID)
	if err != nil || len(ms) != 2 || ms[0].ID != "modelo-a" {
		t.Fatalf("openai %v %+v", err, ms)
	}
	ol, _ := x.saveProvider(aiProvider{Kind: aiKindOllama, BaseURL: srv.URL}, "", false)
	ms, err = x.listModels(context.Background(), ol.ID)
	if err != nil || len(ms) != 1 || ms[0].ID != "llama3:8b" || ms[0].Detail != "8B · 4096 MiB" {
		t.Fatalf("ollama %v %+v", err, ms)
	}
	if _, err := x.listModels(context.Background(), "nadie"); err == nil {
		t.Fatal("proveedor desconocido")
	}
	if !aiTempAllowed(aiKindOpenAI) || aiTempAllowed(aiKindAnthropic) {
		t.Fatal("temperatura sólo fuera de Anthropic")
	}
}

func TestAIUsoYTopes(t *testing.T) {
	x := newAIAdmin(t.TempDir())
	day := time.Date(2026, 12, 26, 10, 0, 0, 0, time.Local)
	x.now = func() time.Time { return day }
	x.days["2026-12-01"] = aiTokens{In: 100, Out: 50}
	x.days["2026-11-30"] = aiTokens{In: 9999, Out: 9999}
	x.convUser("claude-api", "", "hola")
	x.addUsage(300, 200)
	u := x.usageJSON()
	if u["today"].(aiTokens) != (aiTokens{300, 200}) || u["month"].(aiTokens) != (aiTokens{400, 250}) || u["conv"].(aiTokens) != (aiTokens{300, 200}) {
		t.Fatalf("totales %+v", u)
	}
	if w, err := x.limitCheck(); w != "" || err != nil {
		t.Fatal("sin topes no hay aviso")
	}
	c := x.config()
	c.LimitDay = 600
	if err := x.saveConfig(c); err != nil {
		t.Fatal(err)
	}
	if w, err := x.limitCheck(); err != nil || !strings.Contains(w, "83 %") {
		t.Fatalf("aviso al 80 %%: %q %v", w, err)
	}
	c.LimitDay = 500
	_ = x.saveConfig(c)
	if w, err := x.limitCheck(); err != nil || !strings.Contains(w, "alcanzado") {
		t.Fatalf("superado sin bloquear: %q %v", w, err)
	}
	c.LimitBlock = true
	_ = x.saveConfig(c)
	if _, err := x.limitCheck(); err == nil {
		t.Fatal("con bloqueo debe parar")
	}
	// Persisten.
	y := newAIAdmin(x.dir)
	if y.days["2026-12-26"] != (aiTokens{300, 200}) || !y.config().LimitBlock {
		t.Fatal("uso y topes deben guardarse")
	}
}

func TestAIConfigYDefectos(t *testing.T) {
	x := newAIAdmin(t.TempDir())
	if x.maxTokens() != aiDefaultOut || !x.config().Perms.Project || x.config().Perms.Terminal {
		t.Fatal("valores por defecto")
	}
	bad := []aiConfig{{Effort: "turbo"}, {MaxTokens: 200000}, {MaxTokens: -1}, {LimitDay: -5}, {ModelChat: "con espacio"}}
	tt := 3.5
	bad = append(bad, aiConfig{Temperature: &tt})
	for _, c := range bad {
		if err := x.saveConfig(c); err == nil {
			t.Fatalf("debía fallar: %+v", c)
		}
	}
	if err := x.saveConfig(aiConfig{ModelChat: "claude-sonnet-5-5", ModelOC: "anthropic/claude-opus-5-5", Effort: "high", MaxTokens: 8000}); err != nil {
		t.Fatal(err)
	}
	if x.maxTokens() != 8000 {
		t.Fatal("máximo de salida")
	}
	if m, e := x.chatDefaults("claude-api", "", ""); m != "claude-sonnet-5-5" || e != "high" {
		t.Fatalf("defecto API %s %s", m, e)
	}
	if m, e := x.chatDefaults("claude-api", "otro", "low"); m != "otro" || e != "low" {
		t.Fatal("lo que trae el mensaje manda")
	}
	if m, _ := x.chatDefaults("opencode", "", ""); m != "anthropic/claude-opus-5-5" {
		t.Fatal("modelo de opencode")
	}
}

func TestAIPermisosContextoYHerramientas(t *testing.T) {
	c := aiCtx{File: "src/a.go", FileText: "package a", Selection: "func x()", Terminal: "$ make\nok"}
	all := aiComposeText("pregunta", c, aiPerms{File: true, Selection: true, Project: true, Terminal: true})
	if !strings.Contains(all, "src/a.go") || strings.Contains(all, "package a") || !strings.Contains(all, "func x()") || !strings.Contains(all, "$ make") || !strings.HasSuffix(all, "pregunta") {
		t.Fatalf("con proyecto no se manda el contenido (lo lee con read_file): %s", all)
	}
	solo := aiComposeText("pregunta", c, aiPerms{File: true})
	if !strings.Contains(solo, "package a") || strings.Contains(solo, "func x()") || strings.Contains(solo, "make") {
		t.Fatalf("sólo el archivo: %s", solo)
	}
	if aiComposeText("pregunta", c, aiPerms{}) != "pregunta" {
		t.Fatal("sin permisos no se añade nada")
	}
	mk := func(name string) chatTool {
		return chatTool{def: anthropic.BetaToolParam{Name: name}, handler: func(context.Context, json.RawMessage) (string, error) { return "ok", nil }}
	}
	tools := []chatTool{mk("colabide_status"), mk("list_files"), mk("read_file"), mk("edit_file"), mk("search"), mk("write_file"), mk("mcp__x__y")}
	if len(aiFilterTools(tools, aiPerms{Project: true}, "")) != len(tools) {
		t.Fatal("con proyecto, todas")
	}
	got := aiFilterTools(tools, aiPerms{File: true}, "src/a.go")
	var names []string
	for _, t := range got {
		names = append(names, t.def.Name)
	}
	if strings.Join(names, ",") != "colabide_status,read_file,edit_file" {
		t.Fatalf("sin proyecto: %v", names)
	}
	if out, err := got[1].handler(context.Background(), json.RawMessage(`{"path":"./src/a.go"}`)); err != nil || out != "ok" {
		t.Fatalf("el archivo abierto sí: %v", err)
	}
	if _, err := got[1].handler(context.Background(), json.RawMessage(`{"path":"otro.go"}`)); err == nil {
		t.Fatal("otro archivo no")
	}
	if len(aiFilterTools(tools, aiPerms{}, "src/a.go")) != 1 {
		t.Fatal("sin archivo ni proyecto sólo queda el estado")
	}
	// composeText apunta el archivo abierto sólo si está permitido.
	x := newAIAdmin("")
	x.cfg.Perms = aiPerms{File: false, Project: false}
	_ = x.composeText("hola", c)
	if _, f := x.perms(); f != "" {
		t.Fatal("sin permiso de archivo no hay archivo abierto")
	}
}

func TestAIHistorial(t *testing.T) {
	x := newAIAdmin(t.TempDir())
	x.convUser("claude-api", "claude-opus-5-5", "¿Qué hace main.go?\nmás detalle")
	x.tap("chat_delta", map[string]any{"id": 1, "text": "Arranca "})
	x.tap("chat_tool", map[string]any{"id": 1, "name": "read_file"})
	x.tap("chat_delta", map[string]any{"id": 1, "text": "el servidor."})
	x.tap("chat_done", map[string]any{"id": 1})
	x.tap("doc_changed", map[string]any{"text": "no es del chat"})
	list := x.convList()
	if len(list) != 1 || list[0]["title"] != "¿Qué hace main.go?" || list[0]["n"] != 2 {
		t.Fatalf("lista %+v", list)
	}
	id := list[0]["id"].(string)
	c, err := x.readConv(id)
	if err != nil || c.Messages[1].Role != "assistant" || !strings.Contains(c.Messages[1].Text, "⚙ read_file") || !strings.HasSuffix(c.Messages[1].Text, "el servidor.") {
		t.Fatalf("%v %+v", err, c.Messages)
	}
	if err := x.convRename(id, "  Repaso de main  "); err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	p, err := x.convExport(id, dir)
	if err != nil {
		t.Fatal(err)
	}
	md, _ := os.ReadFile(p)
	if filepath.Base(p) != "conversacion-repaso-de-main.md" || !strings.HasPrefix(string(md), "# Repaso de main\n") || !strings.Contains(string(md), "## Asistente") {
		t.Fatalf("%s\n%s", p, md)
	}
	if p2, _ := x.convExport(id, dir); p2 == p {
		t.Fatal("no se pisa un archivo exportado")
	}
	// Nueva conversación tras «Nueva».
	x.convClose()
	x.convUser("opencode", "", "otra")
	x.tap("chat_done", map[string]any{"id": 2, "error": "detenido"})
	if len(x.convList()) != 2 {
		t.Fatal("dos conversaciones")
	}
	if err := x.convDelete(id); err != nil || len(x.convList()) != 1 {
		t.Fatalf("borrar: %v", err)
	}
	for _, bad := range []string{"../../etc/passwd", "", "20261226-101010-zz"} {
		if _, err := x.readConv(bad); err == nil {
			t.Fatalf("id %q no debía valer", bad)
		}
	}
	// Al continuar: sólo texto, turnos alternos y sin el último mensaje sin respuesta.
	h := aiHistory([]aiMsg{{"assistant", "suelto"}, {"user", "a"}, {"user", "b"}, {"assistant", "c"}, {"user", "sin respuesta"}})
	if len(h) != 2 || h[0].OfUser == nil || h[1].OfAssistant == nil {
		t.Fatalf("historial %+v", h)
	}
	if txt := h[0].OfUser.Content[0].OfText.Text; txt != "a\n\nb" {
		t.Fatalf("se juntan los turnos seguidos: %q", txt)
	}
}
