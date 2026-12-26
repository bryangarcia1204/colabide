package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/anthropics/anthropic-sdk-go/v2"
)

// lmTestRun: un lmRun contra un servidor falso, apuntando lo que llegaría a la UI.
type lmSink struct {
	mu     sync.Mutex
	events []string
	in     int64
	out    int64
}

func (s *lmSink) emit(m string, v map[string]any) {
	s.mu.Lock()
	defer s.mu.Unlock()
	switch m {
	case "chat_delta":
		s.events = append(s.events, "delta:"+v["text"].(string))
	case "chat_tool":
		s.events = append(s.events, "tool:"+v["name"].(string))
	default:
		s.events = append(s.events, m)
	}
}

func (s *lmSink) text() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	var b strings.Builder
	for _, e := range s.events {
		if strings.HasPrefix(e, "delta:") {
			b.WriteString(strings.TrimPrefix(e, "delta:"))
		}
	}
	return b.String()
}

func lmTestRun(kind, url, key string, s *lmSink, tools []chatTool) *lmRun {
	return &lmRun{prov: aiProvider{ID: "p1", Name: "Falso", Kind: kind, BaseURL: url}, key: key, model: "modelo-x",
		system: "sistema", tools: tools, client: &http.Client{Timeout: 10 * time.Second}, emit: s.emit,
		usage: func(in, out int64) { s.in += in; s.out += out }}
}

func lmFakeTool(got *string) chatTool {
	return chatTool{
		def: anthropic.BetaToolParam{Name: "read_file", Description: anthropic.String("Lee un archivo"),
			InputSchema: anthropic.BetaToolInputSchemaParam{Properties: map[string]any{"path": map[string]any{"type": "string"}}, Required: []string{"path"}}},
		handler: func(_ context.Context, args json.RawMessage) (string, error) {
			*got = string(args)
			return "contenido de a.go", nil
		},
	}
}

func sse(w http.ResponseWriter, chunks ...string) {
	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("x-ratelimit-remaining-requests", "41")
	for _, c := range chunks {
		fmt.Fprintf(w, "data: %s\n\n", c)
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
	}
}

func TestLMOpenAITextoUsoYCabeceras(t *testing.T) {
	var body map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/chat/completions" || r.Header.Get("Authorization") != "Bearer "+aiTestKey {
			w.WriteHeader(401)
			return
		}
		_ = json.NewDecoder(r.Body).Decode(&body)
		sse(w, `{"choices":[{"delta":{"content":"Hola"}}]}`, `{"choices":[{"delta":{"content":" mundo"}}]}`,
			`{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3}}`, "[DONE]")
	}))
	defer srv.Close()
	s := &lmSink{}
	r := lmTestRun(aiKindOpenAI, srv.URL+"/v1", aiTestKey, s, nil)
	r.maxTok = 500
	tt := 0.3
	r.temp = &tt
	var hdr http.Header
	r.rate = func(h http.Header) { hdr = h }
	msgs, err := r.run(context.Background(), 1, []lmMsg{{Role: "user", Content: "<contexto_ide>\nArchivo abierto: a.go\n</contexto_ide>\n\nhola"}})
	if err != nil {
		t.Fatal(err)
	}
	if s.text() != "Hola mundo" || s.in != 12 || s.out != 3 {
		t.Fatalf("texto %q uso %d/%d", s.text(), s.in, s.out)
	}
	if len(msgs) != 2 || msgs[1].Role != "assistant" || msgs[1].Content != "Hola mundo" {
		t.Fatalf("historial %+v", msgs)
	}
	if body["stream"] != true || body["model"] != "modelo-x" || body["max_tokens"] != 500.0 || body["temperature"] != 0.3 || body["tools"] != nil {
		t.Fatalf("cuerpo %v", body)
	}
	if so, _ := body["stream_options"].(map[string]any); so["include_usage"] != true {
		t.Fatal("pide el uso en el stream")
	}
	m := body["messages"].([]any)
	if m[0].(map[string]any)["role"] != "system" || !strings.Contains(m[1].(map[string]any)["content"].(string), "Archivo abierto: a.go") {
		t.Fatalf("mensajes %v", m)
	}
	if hdr.Get("x-ratelimit-remaining-requests") != "41" {
		t.Fatal("cabeceras de límite")
	}
}

func TestLMOpenAIHerramientas(t *testing.T) {
	calls := 0
	var second map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls++
		if calls == 1 {
			var b map[string]any
			_ = json.NewDecoder(r.Body).Decode(&b)
			if tl, _ := b["tools"].([]any); len(tl) != 1 {
				t.Errorf("faltan las herramientas: %v", b["tools"])
			}
			sse(w, `{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}`,
				`{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.go\"}"}}]},"finish_reason":"tool_calls"}]}`, "[DONE]")
			return
		}
		_ = json.NewDecoder(r.Body).Decode(&second)
		sse(w, `{"choices":[{"delta":{"content":"Es un archivo Go."}}]}`, "[DONE]")
	}))
	defer srv.Close()
	s := &lmSink{}
	var got string
	r := lmTestRun(aiKindOpenAI, srv.URL, "", s, []chatTool{lmFakeTool(&got)})
	msgs, err := r.run(context.Background(), 2, []lmMsg{{Role: "user", Content: "¿qué es a.go?"}})
	if err != nil {
		t.Fatal(err)
	}
	if got != `{"path":"a.go"}` || s.text() != "Es un archivo Go." || len(msgs) != 4 {
		t.Fatalf("args %q texto %q msgs %+v", got, s.text(), msgs)
	}
	m := second["messages"].([]any)
	tool := m[len(m)-1].(map[string]any)
	asst := m[len(m)-2].(map[string]any)
	if tool["role"] != "tool" || tool["tool_call_id"] != "call_a" || tool["content"] != "contenido de a.go" || asst["tool_calls"] == nil {
		t.Fatalf("segunda petición %v", m)
	}
}

func TestLMSinHerramientasPasaATexto(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		if strings.Contains(string(raw), `"tools"`) {
			w.WriteHeader(400)
			fmt.Fprint(w, `{"error":"registry.ollama.ai/library/tiny does not support tools"}`)
			return
		}
		fmt.Fprintln(w, `{"message":{"role":"assistant","content":"Sólo "}}`)
		fmt.Fprintln(w, `{"message":{"role":"assistant","content":"texto"},"done":true,"prompt_eval_count":5,"eval_count":7}`)
	}))
	defer srv.Close()
	s := &lmSink{}
	var got string
	r := lmTestRun(aiKindOllama, srv.URL, "", s, []chatTool{lmFakeTool(&got)})
	if _, err := r.run(context.Background(), 3, []lmMsg{{Role: "user", Content: "hola"}}); err != nil {
		t.Fatal(err)
	}
	if s.text() != "Sólo texto" || s.in != 5 || s.out != 7 || s.events[0] != "tool:aviso" {
		t.Fatalf("%v %d/%d", s.events, s.in, s.out)
	}
}

func TestLMOllamaHerramientas(t *testing.T) {
	calls := 0
	var second map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/chat" || r.Header.Get("Authorization") != "" {
			w.WriteHeader(500)
			return
		}
		calls++
		if calls == 1 {
			fmt.Fprintln(w, `{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"read_file","arguments":{"path":"a.go"}}}]},"done":true,"prompt_eval_count":10,"eval_count":2}`)
			return
		}
		_ = json.NewDecoder(r.Body).Decode(&second)
		fmt.Fprintln(w, `{"message":{"content":"Listo"},"done":true,"prompt_eval_count":20,"eval_count":1}`)
	}))
	defer srv.Close()
	s := &lmSink{}
	var got string
	r := lmTestRun(aiKindOllama, srv.URL, "", s, []chatTool{lmFakeTool(&got)})
	r.maxTok = 256
	if _, err := r.run(context.Background(), 4, []lmMsg{{Role: "user", Content: "lee a.go"}}); err != nil {
		t.Fatal(err)
	}
	if got != `{"path":"a.go"}` || s.text() != "Listo" || s.in != 30 || s.out != 3 {
		t.Fatalf("args %q texto %q uso %d/%d", got, s.text(), s.in, s.out)
	}
	if opts, _ := second["options"].(map[string]any); opts["num_predict"] != 256.0 {
		t.Fatalf("opciones %v", second["options"])
	}
	m := second["messages"].([]any)
	if tool := m[len(m)-1].(map[string]any); tool["role"] != "tool" || tool["tool_name"] != "read_file" {
		t.Fatalf("resultado de la herramienta %v", tool)
	}
}

func TestLMErroresClaros(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/api/chat":
			w.WriteHeader(404)
			fmt.Fprint(w, `{"error":"model \"nada\" not found, try pulling it first"}`)
		default:
			w.WriteHeader(401)
			fmt.Fprint(w, `{"error":{"message":"Incorrect API key provided: sk-mala-123456"}}`)
		}
	}))
	s := &lmSink{}
	_, err := lmTestRun(aiKindOllama, srv.URL, "", s, nil).run(context.Background(), 5, []lmMsg{{Role: "user", Content: "x"}})
	if err == nil || !strings.Contains(err.Error(), "no existe el modelo «modelo-x»") || !strings.Contains(err.Error(), "404") {
		t.Fatalf("modelo inexistente: %v", err)
	}
	_, err = lmTestRun(aiKindOpenAI, srv.URL, "sk-mala-123456", s, nil).run(context.Background(), 6, []lmMsg{{Role: "user", Content: "x"}})
	if err == nil || !strings.Contains(err.Error(), "rechazó la clave") || strings.Contains(err.Error(), "sk-mala-123456") {
		t.Fatalf("clave mala (y sin la clave a la vista): %v", err)
	}
	url := srv.URL
	srv.Close()
	_, err = lmTestRun(aiKindOllama, url, "", s, nil).run(context.Background(), 7, []lmMsg{{Role: "user", Content: "x"}})
	var le *lmErr
	if err == nil || !strings.Contains(err.Error(), "no se pudo conectar") || !errorsAs(err, &le) {
		t.Fatalf("servidor caído: %v", err)
	}
	// Por http sólo a este equipo: el contexto no sale sin cifrar.
	if _, err = lmTestRun(aiKindOllama, "http://192.0.2.7:11434", "", s, nil).run(context.Background(), 8, nil); err == nil || !strings.Contains(err.Error(), "localhost") {
		t.Fatalf("http remoto: %v", err)
	}
	// El tope local bloquea antes de llamar.
	r := lmTestRun(aiKindOllama, url, "", s, nil)
	r.limit = func() (string, error) { return "", fmt.Errorf("tope diario alcanzado") }
	if _, err = r.run(context.Background(), 8, nil); err == nil || !strings.Contains(err.Error(), "tope") {
		t.Fatalf("tope: %v", err)
	}
}

func errorsAs(err error, le **lmErr) bool {
	e, ok := err.(*lmErr)
	*le = e
	return ok
}

func TestLMDetenerCorta(t *testing.T) {
	release := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		sse(w, `{"choices":[{"delta":{"content":"empiezo"}}]}`)
		select {
		case <-release:
		case <-r.Context().Done():
		}
	}))
	defer func() { close(release); srv.Close() }()
	s := &lmSink{}
	ctx, cancel := context.WithCancel(context.Background())
	go func() {
		for i := 0; i < 200 && s.text() == ""; i++ {
			time.Sleep(10 * time.Millisecond)
		}
		cancel()
	}()
	start := time.Now()
	_, err := lmTestRun(aiKindOpenAI, srv.URL, "", s, nil).run(ctx, 9, []lmMsg{{Role: "user", Content: "x"}})
	if err != context.Canceled || time.Since(start) > 5*time.Second {
		t.Fatalf("Detener debe cortar ya: %v (%v)", err, time.Since(start))
	}
}

func TestLMHistorialYDestino(t *testing.T) {
	x := newAIAdmin(t.TempDir())
	if _, _, ok := x.chatTarget(); ok {
		t.Fatal("sin elegir nada el chat sigue con Claude")
	}
	p, _ := x.saveProvider(aiProvider{Kind: aiKindOllama, Name: "Local", BaseURL: "http://localhost:11434"}, "", false)
	c := x.config()
	c.Provider, c.ModelChat = p.ID, "llama3:8b"
	if err := x.saveConfig(c); err != nil {
		t.Fatal(err)
	}
	if tp, _, ok := x.chatTarget(); !ok || tp.ID != p.ID {
		t.Fatal("el chat «API» va al proveedor elegido")
	}
	if x.provName(p.ID) != "Local" || x.provName(aiEnvID) != "API de Claude (entorno)" || x.provName("nada") != "nada" {
		t.Fatal("nombre del proveedor en los avisos de «Probar»")
	}
	x.convUser("claude-api", "llama3:8b", "hola")
	x.tap("chat_delta", map[string]any{"id": 1, "text": "buenas"})
	x.tap("chat_done", map[string]any{"id": 1})
	list := x.convList()
	if len(list) != 1 || list[0]["provider"] != "ollama · Local" || list[0]["model"] != "llama3:8b" {
		t.Fatalf("historial %+v", list)
	}
	cv, _ := x.readConv(list[0]["id"].(string))
	if md := aiConvMarkdown(cv); !strings.Contains(md, "ollama · Local · llama3:8b") || !strings.Contains(md, "buenas") {
		t.Fatalf("markdown %s", md)
	}
	h := lmFromConv(cv.Messages)
	if len(h) != 2 || h[1].Role != "assistant" || h[1].Content != "buenas" {
		t.Fatalf("continuar %+v", h)
	}
	if st := x.stateJSON(); st["chat_provider"] != p.ID {
		t.Fatalf("el panel marca el proveedor del chat: %v", st["chat_provider"])
	}
}
