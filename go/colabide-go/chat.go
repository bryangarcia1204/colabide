package main

// Chat integrado (Fase 9): Claude por la API (SDK oficial) con las herramientas del IDE y las
// de los servidores MCP ya en marcha, u opencode como proceso. La respuesta llega a la UI en
// trozos (notificaciones chat_delta / chat_tool / chat_done).

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"regexp"
	"strings"
	"sync"
	"time"

	"github.com/anthropics/anthropic-sdk-go/v2"
	"github.com/anthropics/anthropic-sdk-go/v2/option"

	"colabide/go/ipc"
	"colabide/go/mcp"
)

const chatModel = "claude-opus-5-5"

type chatState struct {
	mu       sync.Mutex
	history  []anthropic.BetaMessageParam
	cancel   context.CancelFunc
	seq      int
	ocActive bool // ya hay sesión de opencode (se sigue con --continue)
}

var chat chatState

type chatTool struct {
	def     anthropic.BetaToolParam
	handler func(ctx context.Context, args json.RawMessage) (string, error)
	// Herramienta de un servidor MCP de terceros: se pide aprobación en el chat (chatmcp.go).
	server, tool string
}

var toolName = regexp.MustCompile(`[^a-zA-Z0-9_-]`)

// chatTools: las del IDE (dentro del proceso) y las de los servidores MCP que ya están en
// marcha (no se arranca ninguno por abrir el chat).
func (a *App) chatTools(ctx context.Context) []chatTool {
	var out []chatTool
	add := func(name, desc string, schema json.RawMessage, h func(context.Context, json.RawMessage) (string, error)) {
		var s struct {
			Properties any      `json:"properties"`
			Required   []string `json:"required"`
		}
		_ = json.Unmarshal(schema, &s)
		if s.Properties == nil {
			s.Properties = map[string]any{}
		}
		def := anthropic.BetaToolParam{
			Name:                name,
			Description:         anthropic.String(desc),
			InputSchema:         anthropic.BetaToolInputSchemaParam{Properties: s.Properties, Required: s.Required},
			EagerInputStreaming: anthropic.Bool(true),
		}
		out = append(out, chatTool{def: def, handler: h})
	}
	invoke := func(ctx context.Context, method string, params any) (json.RawMessage, error) {
		return a.srv.Invoke(ctx, method, params)
	}
	for _, t := range mcp.IDETools(invoke) {
		add(t.Name, t.Description, t.InputSchema, t.Handler)
	}
	if a.mcp != nil {
		for _, st := range a.mcp.List() {
			if !st.Running {
				continue
			}
			tools, err := a.mcp.Tools(ctx, st.Name)
			if err != nil {
				continue
			}
			for _, t := range tools {
				srv, tool := st.Name, t.Name
				name := "mcp__" + toolName.ReplaceAllString(srv, "_") + "__" + toolName.ReplaceAllString(tool, "_")
				if len(name) > 64 {
					name = name[:64]
				}
				add(name, "["+srv+"] "+t.Description, t.InputSchema, func(ctx context.Context, args json.RawMessage) (string, error) {
					raw, err := a.mcp.Call(ctx, srv, tool, args)
					if err != nil {
						return "", err
					}
					text, isErr := mcp.TextOf(raw)
					if isErr {
						return "", errors.New(text)
					}
					return text, nil
				})
				out[len(out)-1].server, out[len(out)-1].tool = srv, tool
			}
		}
	}
	return out
}

func chatClient() anthropic.Client {
	// Clave, URL y cabeceras de límite del proveedor elegido en Gestionar IA (aiadmin.go).
	opts := aiClientOptions()
	if u := testEnv("COLABIDE_CLAUDE_BASE_URL"); u != "" { // pruebas con un servidor falso
		opts = append(opts, option.WithBaseURL(u))
	}
	return anthropic.NewClient(opts...)
}

// validInput: con eager_input_streaming la entrada puede llegar cortada o sin validar.
func validInput(raw string, schema anthropic.BetaToolInputSchemaParam) (json.RawMessage, error) {
	if strings.TrimSpace(raw) == "" {
		raw = "{}"
	}
	var m map[string]any
	if err := json.Unmarshal([]byte(raw), &m); err != nil {
		return nil, fmt.Errorf("INVALID_JSON: %v", err)
	}
	for _, k := range schema.Required {
		if _, ok := m[k]; !ok {
			return nil, fmt.Errorf("INVALID_JSON: falta %q", k)
		}
	}
	return json.RawMessage(raw), nil
}

func (a *App) chatSystem() string {
	proj := a.projectFolder()
	s := mcp.IDEInstructions + "\n\nEstás en el chat integrado de ColabIDE. Responde en el idioma del usuario, " +
		"breve y al grano. Lo que edites lo ven en vivo los demás de la sala."
	if proj != "" {
		s += "\nProyecto abierto: " + proj
	}
	return s
}

func (a *App) runClaude(ctx context.Context, id int, text, model, effort string) error {
	// Permisos de Gestionar IA: sin acceso al proyecto, sólo el archivo abierto (aiadmin.go).
	perms, openFile := aiAdm.perms()
	tools := aiFilterTools(a.chatTools(ctx), perms, openFile)
	byName := map[string]chatTool{}
	var defs []anthropic.BetaToolUnionParam
	for i := range tools {
		t := tools[i]
		byName[t.def.Name] = t
		defs = append(defs, anthropic.BetaToolUnionParam{OfTool: &t.def})
	}
	chat.mu.Lock()
	chat.history = append(chat.history, anthropic.NewBetaUserMessage(anthropic.NewBetaTextBlock(text)))
	chat.mu.Unlock()
	if model == "" {
		model = chatModel
	}
	client := chatClient()
	for turn := 0; turn < 40; turn++ {
		// Tope local de tokens (Gestionar IA → Uso): avisa o bloquea.
		if warn, err := aiAdm.limitCheck(); err != nil {
			return err
		} else if warn != "" && turn == 0 {
			a.notify("log", map[string]any{"message": "⚠ IA: " + warn})
		}
		chat.mu.Lock()
		msgs := append([]anthropic.BetaMessageParam(nil), chat.history...)
		chat.mu.Unlock()
		params := anthropic.BetaMessageNewParams{
			Model:     anthropic.Model(model),
			MaxTokens: aiAdm.maxTokens(), // sin temperature: claude-opus-5-5 la rechaza (400)
			System:    []anthropic.BetaTextBlockParam{{Text: a.chatSystem(), CacheControl: anthropic.NewBetaCacheControlEphemeralParam()}},
			Messages:  msgs,
			Tools:     defs,
			Betas:     []anthropic.AnthropicBeta{anthropic.AnthropicBetaServerSideFallback2026_07_01},
			Fallbacks: anthropic.BetaFallbacksParamOfDefault(),
		}
		if effort != "" {
			params.OutputConfig = anthropic.BetaOutputConfigParam{Effort: anthropic.BetaOutputConfigEffort(effort)}
		}
		stream := client.Beta.Messages.NewStreaming(ctx, params)
		msg := anthropic.BetaMessage{}
		for stream.Next() {
			ev := stream.Current()
			if err := msg.Accumulate(ev); err != nil {
				return err
			}
			if d, ok := ev.AsAny().(anthropic.BetaRawContentBlockDeltaEvent); ok {
				if t, ok := d.Delta.AsAny().(anthropic.BetaTextDelta); ok {
					a.notify("chat_delta", map[string]any{"id": id, "text": t.Text})
				}
			}
		}
		if err := stream.Err(); err != nil {
			return err
		}
		// Uso que devuelve la API (entrada con caché incluida y salida) para Gestionar IA → Uso.
		a.aiUsage(msg.Usage.InputTokens+msg.Usage.CacheCreationInputTokens+msg.Usage.CacheReadInputTokens, msg.Usage.OutputTokens)
		// Si hubo fallback, lo anterior al bloque "fallback" es del modelo que se negó.
		for i, b := range msg.Content {
			if b.Type == "fallback" {
				msg.Content = msg.Content[i:]
				break
			}
		}
		switch msg.StopReason {
		case anthropic.BetaStopReasonRefusal:
			return errors.New("el modelo no quiso responder a esto")
		case anthropic.BetaStopReasonMaxTokens:
			chat.mu.Lock()
			chat.history = append(chat.history, msg.ToParam())
			chat.mu.Unlock()
			return errors.New("respuesta cortada por longitud")
		}
		chat.mu.Lock()
		chat.history = append(chat.history, msg.ToParam())
		chat.mu.Unlock()
		if msg.StopReason != anthropic.BetaStopReasonToolUse {
			return nil
		}
		var results []anthropic.BetaContentBlockParamUnion
		for _, b := range msg.Content {
			tu, ok := b.AsAny().(anthropic.BetaToolUseBlock)
			if !ok {
				continue
			}
			t, known := byName[tu.Name]
			a.notify("chat_tool", map[string]any{"id": id, "name": tu.Name, "input": clip(tu.JSON.Input.Raw(), 300)})
			var out string
			var err error
			if !known {
				err = fmt.Errorf("herramienta desconocida: %s", tu.Name)
			} else {
				var in json.RawMessage
				in, err = validInput(tu.JSON.Input.Raw(), t.def.InputSchema)
				// De un servidor MCP de terceros: antes de ejecutarla, el usuario la aprueba en el chat.
				if err == nil && t.server != "" {
					var ok bool
					if ok, err = a.mcpAskTool(ctx, id, t.server, t.tool, in); err == nil && !ok {
						err = errors.New("el usuario no ha permitido esta herramienta")
					}
				}
				if err == nil {
					tctx, cancel := context.WithTimeout(ctx, 2*time.Minute)
					out, err = t.handler(tctx, in)
					cancel()
				}
			}
			if err != nil {
				results = append(results, anthropic.NewBetaToolResultBlock(tu.ID, err.Error(), true))
			} else {
				results = append(results, anthropic.NewBetaToolResultBlock(tu.ID, out, false))
			}
		}
		chat.mu.Lock()
		chat.history = append(chat.history, anthropic.NewBetaUserMessage(results...))
		chat.mu.Unlock()
	}
	return errors.New("demasiadas vueltas de herramientas")
}

func clip(s string, n int) string {
	if len(s) > n {
		return s[:n] + "…"
	}
	return s
}

// runOpencode: opencode como proceso, en la carpeta del proyecto, con salida JSON por líneas.
func (a *App) runOpencode(ctx context.Context, id int, text, model string) error {
	bin, err := exec.LookPath("opencode")
	if err != nil {
		home, _ := os.UserHomeDir()
		bin = home + "/.opencode/bin/opencode"
		if _, err := os.Stat(bin); err != nil {
			return errors.New("opencode no está instalado")
		}
	}
	args := []string{"run", "--format", "json"}
	if dir := a.projectFolder(); dir != "" {
		args = append(args, "--dir", dir)
	}
	chat.mu.Lock()
	if chat.ocActive {
		args = append(args, "--continue")
	}
	chat.mu.Unlock()
	if model != "" && strings.Contains(model, "/") {
		args = append(args, "--model", model)
	}
	args = append(args, text)
	cmd := exec.CommandContext(ctx, bin, args...)
	out, err := cmd.StdoutPipe()
	if err != nil {
		return err
	}
	var stderr strings.Builder
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		return err
	}
	sc := bufio.NewScanner(out)
	sc.Buffer(make([]byte, 64<<10), 8<<20)
	for sc.Scan() {
		var ev struct {
			Type string `json:"type"`
			Part struct {
				Text string `json:"text"`
				Tool string `json:"tool"`
			} `json:"part"`
			Error any `json:"error"`
		}
		if json.Unmarshal(sc.Bytes(), &ev) != nil {
			continue
		}
		switch ev.Type {
		case "text":
			a.notify("chat_delta", map[string]any{"id": id, "text": ev.Part.Text})
		case "tool_use":
			a.notify("chat_tool", map[string]any{"id": id, "name": ev.Part.Tool})
		case "error":
			b, _ := json.Marshal(ev.Error)
			a.notify("chat_delta", map[string]any{"id": id, "text": "\n⚠ " + string(b)})
		}
	}
	if err := cmd.Wait(); err != nil {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return fmt.Errorf("opencode: %v %s", err, clip(strings.TrimSpace(stderr.String()), 400))
	}
	chat.mu.Lock()
	chat.ocActive = true
	chat.mu.Unlock()
	return nil
}

func (a *App) registerChat() {
	h := a.srv.Handle
	h("chat.send", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Provider string `json:"provider"`
			Text     string `json:"text"`
			Model    string `json:"model"`
			Effort   string `json:"effort"`
			Context  aiCtx  `json:"context"`
		}](raw)
		if err != nil {
			return nil, err
		}
		if strings.TrimSpace(p.Text) == "" {
			return nil, errors.New("mensaje vacío")
		}
		// Gestionar IA: modelo/esfuerzo por defecto, historial y contexto según los permisos.
		p.Model, p.Effort = aiAdm.chatDefaults(p.Provider, p.Model, p.Effort)
		aiAdm.convUser(p.Provider, p.Model, p.Text)
		p.Text = aiAdm.composeText(p.Text, p.Context)
		if p.Provider == "" || p.Provider == "claude-code" {
			chat.mu.Lock()
			chat.seq++
			id := chat.seq
			chat.mu.Unlock()
			if err := a.ccSend(id, p.Text); err != nil {
				return nil, err
			}
			return map[string]any{"id": id}, nil
		}
		chat.mu.Lock()
		if chat.cancel != nil {
			chat.mu.Unlock()
			return nil, errors.New("ya hay una respuesta en curso")
		}
		chat.seq++
		id := chat.seq
		ctx, cancel := context.WithCancel(context.Background())
		chat.cancel = cancel
		chat.mu.Unlock()
		go func() {
			var err error
			if p.Provider == "opencode" {
				err = a.runOpencode(ctx, id, p.Text, p.Model)
			} else if lp, key, ok := aiAdm.chatTarget(); ok { // "claude-api" con un proveedor compatible con OpenAI u Ollama (aichat.go)
				err = a.runLM(ctx, id, lp, key, p.Text)
			} else { // "claude-api"
				err = a.runClaude(ctx, id, p.Text, p.Model, p.Effort)
			}
			chat.mu.Lock()
			chat.cancel = nil
			chat.mu.Unlock()
			cancel()
			done := map[string]any{"id": id}
			if err != nil {
				msg := err.Error()
				var apiErr *anthropic.Error
				var lmE *lmErr
				if errors.As(err, &lmE) {
					msg = lmE.msg // ya explicado (aichat.go)
				} else if errors.As(err, &apiErr) && apiErr.StatusCode == 401 {
					msg = "Claude no tiene credenciales: ejecuta 'ant auth login' o define ANTHROPIC_API_KEY y reinicia ColabIDE, o añade la clave en Gestionar IA"
				} else if strings.Contains(msg, "API key") || strings.Contains(msg, "authentication") {
					msg = "Claude no tiene credenciales: ejecuta 'ant auth login' o define ANTHROPIC_API_KEY y reinicia ColabIDE, o añade la clave en Gestionar IA"
				} else if errors.Is(err, context.Canceled) {
					msg = "detenido"
				}
				done["error"] = msg
			}
			a.notify("chat_done", done)
		}()
		return map[string]any{"id": id}, nil
	})
	h("chat.permission", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Request string `json:"request"`
			Allow   bool   `json:"allow"`
			Always  bool   `json:"always"` // «Aprobar siempre» (sólo herramientas MCP de terceros)
		}](raw)
		if err != nil {
			return nil, err
		}
		if strings.HasPrefix(p.Request, mcpAskPrefix) {
			return map[string]any{}, mcpAnswerTool(p.Request, p.Allow, p.Always)
		}
		return map[string]any{}, a.ccPermission(p.Request, p.Allow)
	})
	h("chat.stop", func(context.Context, json.RawMessage) (any, error) {
		mcpDenyAll()
		a.ccStop()
		chat.mu.Lock()
		if chat.cancel != nil {
			chat.cancel()
		}
		chat.mu.Unlock()
		return map[string]any{}, nil
	})
	h("chat.reset", func(context.Context, json.RawMessage) (any, error) {
		mcpDenyAll()
		a.ccReset()
		chat.mu.Lock()
		if chat.cancel != nil {
			chat.cancel()
		}
		chat.history = nil
		chat.ocActive = false
		chat.mu.Unlock()
		aiAdm.convClose() // el siguiente mensaje empieza otra conversación en el historial
		lmReset()
		return map[string]any{}, nil
	})
}
