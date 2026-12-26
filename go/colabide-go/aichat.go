package main

// Chat «API» con proveedores compatibles con OpenAI (POST {url}/chat/completions, SSE) y con
// Ollama (POST {url}/api/chat, JSON por líneas), elegidos en Gestionar IA → Modelos. Usa las mismas
// herramientas del IDE que el chat con Claude si el modelo admite function calling (y según los
// permisos del panel), el mismo contexto, el uso de tokens, los topes y el historial.

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"
)

// lmCall / lmMsg: la conversación en un formato neutro; se traduce al de cada proveedor.
type lmCall struct {
	ID   string
	Name string
	Args string
}

type lmMsg struct {
	Role     string // user | assistant | tool
	Content  string
	Calls    []lmCall
	CallID   string
	ToolName string
}

// lmErr: error ya explicado para el chat (para no confundirlo con los de Claude).
type lmErr struct {
	msg  string
	code int
	body string
}

func (e *lmErr) Error() string { return e.msg }

// lmHist: historial del chat con estos proveedores (el de Claude va en chat.history).
var lmHist struct {
	mu   sync.Mutex
	msgs []lmMsg
}

func lmReset() {
	lmHist.mu.Lock()
	lmHist.msgs = nil
	lmHist.mu.Unlock()
}

// lmFromConv: al continuar una conversación guardada, sólo el texto.
func lmFromConv(msgs []aiMsg) []lmMsg {
	var out []lmMsg
	for _, m := range msgs {
		if (m.Role == "user" || m.Role == "assistant") && strings.TrimSpace(m.Text) != "" {
			out = append(out, lmMsg{Role: m.Role, Content: m.Text})
		}
	}
	return out
}

// lmStreamClient: sin tope total (una respuesta larga puede tardar minutos); la corta el
// contexto (botón Detener). Un modelo local grande puede tardar en cargar: 5 min de cabeceras.
var lmStreamClient = &http.Client{Transport: &http.Transport{
	Proxy:                 http.ProxyFromEnvironment,
	DialContext:           (&net.Dialer{Timeout: 10 * time.Second}).DialContext,
	ResponseHeaderTimeout: 5 * time.Minute,
}}

type lmRun struct {
	prov   aiProvider
	key    string
	model  string
	system string
	tools  []chatTool
	maxTok int
	temp   *float64
	client *http.Client
	emit   func(method string, v map[string]any)
	usage  func(in, out int64)
	limit  func() (string, error)
	rate   func(h http.Header)
}

type lmResult struct {
	text     string
	calls    []lmCall
	in, out  int64
	gotUsage bool
}

// runLM: el chat «API» cuando el proveedor elegido es compatible con OpenAI u Ollama.
func (a *App) runLM(ctx context.Context, id int, p aiProvider, key, text string) error {
	cfg := aiAdm.config()
	if strings.TrimSpace(cfg.ModelChat) == "" {
		return &lmErr{msg: "elige un modelo para «" + p.Name + "» en Gestionar IA → Modelos («Para el chat»)"}
	}
	perms, openFile := aiAdm.perms()
	r := &lmRun{
		prov: p, key: key, model: strings.TrimSpace(cfg.ModelChat), system: a.chatSystem(),
		tools:  aiFilterTools(a.chatTools(ctx), perms, openFile),
		maxTok: cfg.MaxTokens, temp: cfg.Temperature, client: lmStreamClient,
		emit:  func(m string, v map[string]any) { a.notify(m, v) },
		usage: a.aiUsage,
		limit: aiAdm.limitCheck,
		rate:  func(h http.Header) { aiAdm.noteRate(p.ID, h) },
	}
	lmHist.mu.Lock()
	msgs := append(append([]lmMsg(nil), lmHist.msgs...), lmMsg{Role: "user", Content: text})
	lmHist.mu.Unlock()
	msgs, err := r.run(ctx, id, msgs)
	lmHist.mu.Lock()
	lmHist.msgs = msgs
	lmHist.mu.Unlock()
	return err
}

func (r *lmRun) base() string {
	if r.prov.BaseURL != "" {
		return r.prov.BaseURL
	}
	return aiDefaultURL(r.prov.Kind)
}

// run: vueltas de petición → herramientas → petición, hasta que el modelo termina.
func (r *lmRun) run(ctx context.Context, id int, msgs []lmMsg) ([]lmMsg, error) {
	byName := map[string]chatTool{}
	for _, t := range r.tools {
		byName[t.def.Name] = t
	}
	// El mensaje lleva código y contexto del IDE: por http (sin cifrar) sólo a este equipo.
	if u, err := url.Parse(r.base()); err != nil || (u.Scheme == "http" && !aiIsLoopback(u.Hostname())) {
		return msgs, &lmErr{msg: "«" + r.prov.Name + "»: por http sólo se habla con este equipo (localhost); para otra máquina usa https://"}
	}
	useTools := len(r.tools) > 0
	usageOpt := r.prov.Kind == aiKindOpenAI
	for turn := 0; turn < 40; turn++ {
		if r.limit != nil {
			if warn, err := r.limit(); err != nil {
				return msgs, &lmErr{msg: err.Error()}
			} else if warn != "" && turn == 0 {
				r.emit("log", map[string]any{"message": "⚠ IA: " + warn})
			}
		}
		var res lmResult
		var err error
		for attempt := 0; attempt < 3; attempt++ {
			res, err = r.turn(ctx, id, msgs, useTools, usageOpt)
			var le *lmErr
			if err == nil || !errors.As(err, &le) || le.code < 400 || le.code == 401 || le.code == 403 || le.code == 404 || le.code == 429 {
				break
			}
			body := strings.ToLower(le.body)
			switch {
			case useTools && strings.Contains(body, "tool"):
				// El modelo no admite function calling: chat sólo de texto, y se dice.
				useTools = false
				r.emit("chat_tool", map[string]any{"id": id, "name": "aviso",
					"input": "este modelo no admite herramientas: chat sólo de texto (no puede leer ni editar archivos por su cuenta)"})
				continue
			case usageOpt && strings.Contains(body, "stream_options"):
				usageOpt = false
				continue
			}
			break
		}
		if err != nil {
			return msgs, err
		}
		if res.gotUsage && r.usage != nil {
			r.usage(res.in, res.out)
		}
		msgs = append(msgs, lmMsg{Role: "assistant", Content: res.text, Calls: res.calls})
		if len(res.calls) == 0 {
			return msgs, nil
		}
		for _, c := range res.calls {
			r.emit("chat_tool", map[string]any{"id": id, "name": c.Name, "input": clip(c.Args, 300)})
			out, err := r.callTool(ctx, byName, c)
			if ctx.Err() != nil {
				return msgs, ctx.Err()
			}
			if err != nil {
				out = "ERROR: " + err.Error()
			}
			msgs = append(msgs, lmMsg{Role: "tool", Content: out, CallID: c.ID, ToolName: c.Name})
		}
	}
	return msgs, &lmErr{msg: "demasiadas vueltas de herramientas"}
}

func (r *lmRun) callTool(ctx context.Context, byName map[string]chatTool, c lmCall) (string, error) {
	t, ok := byName[c.Name]
	if !ok {
		return "", fmt.Errorf("herramienta desconocida o sin permiso: %s", c.Name)
	}
	in, err := validInput(c.Args, t.def.InputSchema)
	if err != nil {
		return "", err
	}
	tctx, cancel := context.WithTimeout(ctx, 2*time.Minute)
	defer cancel()
	return t.handler(tctx, in)
}

func (r *lmRun) toolsJSON() []map[string]any {
	var out []map[string]any
	for _, t := range r.tools {
		params := map[string]any{"type": "object", "properties": t.def.InputSchema.Properties}
		if t.def.InputSchema.Properties == nil {
			params["properties"] = map[string]any{}
		}
		if len(t.def.InputSchema.Required) > 0 {
			params["required"] = t.def.InputSchema.Required
		}
		out = append(out, map[string]any{"type": "function", "function": map[string]any{
			"name": t.def.Name, "description": t.def.Description.Value, "parameters": params}})
	}
	return out
}

// lmArgsObject: argumentos como objeto JSON (Ollama los quiere así; vacío o roto = {}).
func lmArgsObject(s string) json.RawMessage {
	var m map[string]any
	if json.Unmarshal([]byte(s), &m) != nil {
		return json.RawMessage("{}")
	}
	return json.RawMessage(s)
}

// lmArgsString: lo que llega de Ollama (objeto, o a veces texto con el JSON dentro).
func lmArgsString(raw json.RawMessage) string {
	s := strings.TrimSpace(string(raw))
	if strings.HasPrefix(s, "\"") {
		var inner string
		if json.Unmarshal(raw, &inner) == nil {
			return inner
		}
	}
	if s == "" || s == "null" {
		return "{}"
	}
	return s
}

func (r *lmRun) messagesJSON(msgs []lmMsg) []map[string]any {
	var out []map[string]any
	if r.system != "" {
		out = append(out, map[string]any{"role": "system", "content": r.system})
	}
	ollama := r.prov.Kind == aiKindOllama
	for _, m := range msgs {
		switch m.Role {
		case "assistant":
			o := map[string]any{"role": "assistant", "content": m.Content}
			if len(m.Calls) > 0 {
				var calls []map[string]any
				for _, c := range m.Calls {
					if ollama {
						calls = append(calls, map[string]any{"function": map[string]any{"name": c.Name, "arguments": lmArgsObject(c.Args)}})
					} else {
						calls = append(calls, map[string]any{"id": c.ID, "type": "function", "function": map[string]any{"name": c.Name, "arguments": c.Args}})
					}
				}
				o["tool_calls"] = calls
				if m.Content == "" && !ollama {
					o["content"] = nil
				}
			}
			out = append(out, o)
		case "tool":
			if ollama {
				out = append(out, map[string]any{"role": "tool", "content": m.Content, "tool_name": m.ToolName})
			} else {
				out = append(out, map[string]any{"role": "tool", "tool_call_id": m.CallID, "content": m.Content})
			}
		default:
			out = append(out, map[string]any{"role": "user", "content": m.Content})
		}
	}
	return out
}

// httpError: errores claros (servidor caído, modelo que no existe, clave rechazada…).
func (r *lmRun) httpError(code int, raw []byte) *lmErr {
	base := aiHTTPError(code, raw, r.key).Error()
	msg := base
	switch code {
	case 401, 403:
		msg = "el proveedor rechazó la clave · " + base
	case 404:
		msg = fmt.Sprintf("no existe el modelo «%s» o la URL no es correcta · %s", r.model, base)
	}
	return &lmErr{msg: "«" + r.prov.Name + "»: " + msg, code: code, body: string(raw)}
}

// turn: una petición en streaming; va mandando el texto a la UI (chat_delta).
func (r *lmRun) turn(ctx context.Context, id int, msgs []lmMsg, useTools, usageOpt bool) (lmResult, error) {
	var res lmResult
	body := map[string]any{"model": r.model, "stream": true, "messages": r.messagesJSON(msgs)}
	if useTools {
		body["tools"] = r.toolsJSON()
	}
	var endpoint string
	if r.prov.Kind == aiKindOllama {
		endpoint = r.base() + "/api/chat"
		opts := map[string]any{}
		if r.maxTok > 0 {
			opts["num_predict"] = r.maxTok
		}
		if r.temp != nil {
			opts["temperature"] = *r.temp
		}
		if len(opts) > 0 {
			body["options"] = opts
		}
	} else {
		endpoint = r.base() + "/chat/completions"
		if usageOpt {
			body["stream_options"] = map[string]any{"include_usage": true}
		}
		if r.maxTok > 0 {
			body["max_tokens"] = r.maxTok
		}
		if r.temp != nil {
			body["temperature"] = *r.temp
		}
	}
	b, err := json.Marshal(body)
	if err != nil {
		return res, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(b))
	if err != nil {
		return res, &lmErr{msg: "URL no válida: " + err.Error()}
	}
	req.Header.Set("Content-Type", "application/json")
	if r.key != "" {
		req.Header.Set("Authorization", "Bearer "+r.key)
	}
	client := r.client
	if client == nil {
		client = lmStreamClient
	}
	resp, err := client.Do(req)
	if err != nil {
		if ctx.Err() != nil {
			return res, ctx.Err()
		}
		return res, &lmErr{msg: fmt.Sprintf("«%s»: no se pudo conectar con %s: ¿está en marcha el servidor? (%s)", r.prov.Name, r.base(), aiScrub(err.Error(), r.key))}
	}
	defer resp.Body.Close()
	if r.rate != nil {
		r.rate(resp.Header)
	}
	if resp.StatusCode != http.StatusOK {
		raw, _ := io.ReadAll(io.LimitReader(resp.Body, 64<<10))
		return res, r.httpError(resp.StatusCode, raw)
	}
	sc := bufio.NewScanner(resp.Body)
	sc.Buffer(make([]byte, 64<<10), 8<<20)
	var text strings.Builder
	if r.prov.Kind == aiKindOllama {
		err = r.readNDJSON(sc, id, &text, &res)
	} else {
		err = r.readSSE(sc, id, &text, &res)
	}
	res.text = text.String()
	if ctx.Err() != nil {
		return res, ctx.Err()
	}
	return res, err
}

func (r *lmRun) delta(id int, text *strings.Builder, s string) {
	if s == "" {
		return
	}
	text.WriteString(s)
	r.emit("chat_delta", map[string]any{"id": id, "text": s})
}

func (r *lmRun) cut(err error) error {
	return &lmErr{msg: "«" + r.prov.Name + "»: se cortó la respuesta: " + aiScrub(err.Error(), r.key)}
}

// readSSE: «data: {...}» con choices[0].delta (texto y tool_calls por trozos) hasta «data: [DONE]».
func (r *lmRun) readSSE(sc *bufio.Scanner, id int, text *strings.Builder, res *lmResult) error {
	type part struct {
		id, name string
		args     strings.Builder
	}
	parts := map[int]*part{}
	var order []int
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if !strings.HasPrefix(line, "data:") {
			continue
		}
		data := strings.TrimSpace(strings.TrimPrefix(line, "data:"))
		if data == "[DONE]" {
			break
		}
		var ch struct {
			Choices []struct {
				Delta struct {
					Content   string `json:"content"`
					ToolCalls []struct {
						Index    int    `json:"index"`
						ID       string `json:"id"`
						Function struct {
							Name      string `json:"name"`
							Arguments string `json:"arguments"`
						} `json:"function"`
					} `json:"tool_calls"`
				} `json:"delta"`
			} `json:"choices"`
			Usage *struct {
				PromptTokens     int64 `json:"prompt_tokens"`
				CompletionTokens int64 `json:"completion_tokens"`
			} `json:"usage"`
			Error *struct {
				Message string `json:"message"`
			} `json:"error"`
		}
		if json.Unmarshal([]byte(data), &ch) != nil {
			continue
		}
		if ch.Error != nil {
			return &lmErr{msg: "«" + r.prov.Name + "»: " + aiScrub(ch.Error.Message, r.key)}
		}
		if ch.Usage != nil {
			res.in, res.out, res.gotUsage = ch.Usage.PromptTokens, ch.Usage.CompletionTokens, true
		}
		for _, c := range ch.Choices {
			r.delta(id, text, c.Delta.Content)
			for _, tc := range c.Delta.ToolCalls {
				p, ok := parts[tc.Index]
				if !ok {
					p = &part{}
					parts[tc.Index] = p
					order = append(order, tc.Index)
				}
				if tc.ID != "" {
					p.id = tc.ID
				}
				if tc.Function.Name != "" && p.name == "" {
					p.name = tc.Function.Name
				}
				p.args.WriteString(tc.Function.Arguments)
			}
		}
	}
	if err := sc.Err(); err != nil {
		return r.cut(err)
	}
	for _, i := range order {
		p := parts[i]
		c := lmCall{ID: p.id, Name: p.name, Args: strings.TrimSpace(p.args.String())}
		if c.ID == "" {
			c.ID = fmt.Sprintf("call_%d", i)
		}
		if c.Args == "" {
			c.Args = "{}"
		}
		res.calls = append(res.calls, c)
	}
	return nil
}

// readNDJSON: una línea JSON por trozo (message.content, message.tool_calls) hasta done:true,
// con prompt_eval_count / eval_count como tokens.
func (r *lmRun) readNDJSON(sc *bufio.Scanner, id int, text *strings.Builder, res *lmResult) error {
	for sc.Scan() {
		line := bytes.TrimSpace(sc.Bytes())
		if len(line) == 0 {
			continue
		}
		var ch struct {
			Message struct {
				Content   string `json:"content"`
				ToolCalls []struct {
					Function struct {
						Name      string          `json:"name"`
						Arguments json.RawMessage `json:"arguments"`
					} `json:"function"`
				} `json:"tool_calls"`
			} `json:"message"`
			Done            bool   `json:"done"`
			PromptEvalCount int64  `json:"prompt_eval_count"`
			EvalCount       int64  `json:"eval_count"`
			Error           string `json:"error"`
		}
		if json.Unmarshal(line, &ch) != nil {
			continue
		}
		if ch.Error != "" {
			return &lmErr{msg: "«" + r.prov.Name + "»: " + aiScrub(ch.Error, r.key)}
		}
		r.delta(id, text, ch.Message.Content)
		for _, tc := range ch.Message.ToolCalls {
			res.calls = append(res.calls, lmCall{ID: fmt.Sprintf("call_%d", len(res.calls)), Name: tc.Function.Name, Args: lmArgsString(tc.Function.Arguments)})
		}
		if ch.Done {
			res.in, res.out, res.gotUsage = ch.PromptEvalCount, ch.EvalCount, true
			break
		}
	}
	if err := sc.Err(); err != nil {
		return r.cut(err)
	}
	return nil
}
