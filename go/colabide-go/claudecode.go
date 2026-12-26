package main

// Proveedor "Claude Code" del chat, como la extensión de VS Code: se lanza el propio `claude`
// (con la sesión del usuario, sin clave de API) en modo stream-json, con las herramientas de
// ColabIDE por MCP (--mcp-config, sin tocar su configuración). Cada vez que quiere editar o
// ejecutar algo pregunta (control_request can_use_tool) y la UI enseña el cambio para
// permitirlo o no.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

type ccSession struct {
	mu      sync.Mutex
	cmd     *exec.Cmd
	stdin   io.WriteCloser
	turn    int  // id del turno en curso (para las notificaciones)
	busy    bool // esperando "result"
	partial bool // ya llegaron trozos de texto de este mensaje
	perms   map[string]chan ccAnswer
	done    chan struct{}
}

type ccAnswer struct {
	allow bool
}

var cc = ccSession{perms: map[string]chan ccAnswer{}}

// Herramientas que no piden permiso: sólo leen.
var ccReadOnly = []string{
	"Read", "Grep", "Glob", "LS",
	"mcp__colabide__colabide_status", "mcp__colabide__list_files", "mcp__colabide__read_file", "mcp__colabide__search",
	"mcp__colabide__diagnostics", "mcp__colabide__git_status", "mcp__colabide__file_history",
}

// Las ediciones van por ColabIDE (documento compartido, en vivo para la sala y en la línea de
// tiempo), no directas al disco.
var ccNoDirectEdits = []string{"Edit", "MultiEdit", "Write", "NotebookEdit"}

func claudeBin() (string, error) {
	if b := testEnv("COLABIDE_CLAUDE_BIN"); b != "" {
		return b, nil
	}
	if b, err := exec.LookPath("claude"); err == nil {
		return b, nil
	}
	home, _ := os.UserHomeDir()
	for _, p := range []string{".local/bin/claude", ".claude/local/claude"} {
		if _, err := os.Stat(filepath.Join(home, p)); err == nil {
			return filepath.Join(home, p), nil
		}
	}
	return "", errors.New("Claude Code no está instalado (no encuentro el comando claude)")
}

func (a *App) ccStart() error {
	bin, err := claudeBin()
	if err != nil {
		return err
	}
	exe, _ := os.Executable()
	cli := filepath.Join(filepath.Dir(exe), "colabide")
	mcpCfg, _ := json.Marshal(map[string]any{"mcpServers": map[string]any{
		"colabide": map[string]any{"command": cli, "args": []string{"-instance", filepath.Base(a.dataDir), "mcp", "serve"}},
	}})
	args := []string{
		"-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
		"--include-partial-messages",
		"--mcp-config", string(mcpCfg),
		"--allowedTools", strings.Join(ccReadOnly, ","),
		"--disallowedTools", strings.Join(ccNoDirectEdits, ","),
		"--append-system-prompt", "Estás dentro de ColabIDE, un editor colaborativo. Para cambiar archivos usa " +
			"mcp__colabide__edit_file o mcp__colabide__write_file (el cambio llega en vivo a la sala y queda en la línea de tiempo). " +
			"Responde en el idioma del usuario.",
	}
	cmd := exec.Command(bin, args...)
	if dir := a.projectFolder(); dir != "" {
		cmd.Dir = dir
	}
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return err
	}
	var stderr strings.Builder
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		return err
	}
	done := make(chan struct{})
	cc.cmd, cc.stdin, cc.done = cmd, stdin, done
	go func() {
		a.ccRead(stdout)
		_ = cmd.Wait()
		cc.mu.Lock()
		was := cc.busy
		turn := cc.turn
		if cc.cmd == cmd {
			cc.cmd, cc.stdin, cc.busy = nil, nil, false
		}
		for id, ch := range cc.perms {
			close(ch)
			delete(cc.perms, id)
		}
		cc.mu.Unlock()
		close(done)
		if was {
			msg := strings.TrimSpace(stderr.String())
			if msg == "" {
				msg = "Claude Code terminó sin responder"
			}
			a.notify("chat_done", map[string]any{"id": turn, "error": clip(msg, 600)})
		}
	}()
	return nil
}

func (a *App) ccWrite(v any) error {
	b, err := json.Marshal(v)
	if err != nil {
		return err
	}
	cc.mu.Lock()
	w := cc.stdin
	cc.mu.Unlock()
	if w == nil {
		return errors.New("Claude Code no está en marcha")
	}
	_, err = w.Write(append(b, '\n'))
	return err
}

func (a *App) ccSend(id int, text string) error {
	cc.mu.Lock()
	if cc.busy {
		cc.mu.Unlock()
		return errors.New("ya hay una respuesta en curso")
	}
	need := cc.cmd == nil
	cc.turn, cc.busy, cc.partial = id, true, false
	cc.mu.Unlock()
	if need {
		if err := a.ccStart(); err != nil {
			cc.mu.Lock()
			cc.busy = false
			cc.mu.Unlock()
			return err
		}
	}
	return a.ccWrite(map[string]any{
		"type":               "user",
		"message":            map[string]any{"role": "user", "content": text},
		"parent_tool_use_id": nil,
	})
}

func (a *App) ccRead(r io.Reader) {
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 64<<10), 32<<20)
	for sc.Scan() {
		var m map[string]json.RawMessage
		if json.Unmarshal(sc.Bytes(), &m) != nil {
			continue
		}
		var typ string
		_ = json.Unmarshal(m["type"], &typ)
		cc.mu.Lock()
		turn := cc.turn
		cc.mu.Unlock()
		switch typ {
		case "stream_event":
			var ev struct {
				Type  string `json:"type"`
				Delta struct {
					Type string `json:"type"`
					Text string `json:"text"`
				} `json:"delta"`
			}
			_ = json.Unmarshal(m["event"], &ev)
			if ev.Type == "content_block_delta" && ev.Delta.Type == "text_delta" {
				cc.mu.Lock()
				cc.partial = true
				cc.mu.Unlock()
				a.notify("chat_delta", map[string]any{"id": turn, "text": ev.Delta.Text})
			}
			if ev.Type == "message_start" {
				cc.mu.Lock()
				cc.partial = false
				cc.mu.Unlock()
			}
		case "assistant":
			var msg struct {
				Content []struct {
					Type  string          `json:"type"`
					Text  string          `json:"text"`
					Name  string          `json:"name"`
					Input json.RawMessage `json:"input"`
				} `json:"content"`
			}
			_ = json.Unmarshal(m["message"], &msg)
			cc.mu.Lock()
			partial := cc.partial
			cc.mu.Unlock()
			for _, b := range msg.Content {
				switch b.Type {
				case "text":
					if !partial {
						a.notify("chat_delta", map[string]any{"id": turn, "text": b.Text})
					}
				case "tool_use":
					a.notify("chat_tool", map[string]any{"id": turn, "name": b.Name, "input": clip(string(b.Input), 300)})
				}
			}
		case "result":
			var res struct {
				IsError bool   `json:"is_error"`
				Result  string `json:"result"`
				Subtype string `json:"subtype"`
			}
			raw, _ := json.Marshal(m)
			_ = json.Unmarshal(raw, &res)
			cc.mu.Lock()
			cc.busy = false
			cc.mu.Unlock()
			done := map[string]any{"id": turn}
			if res.IsError {
				e := res.Result
				if e == "" {
					e = res.Subtype
				}
				done["error"] = e
			}
			a.notify("chat_done", done)
		case "control_request":
			var reqID string
			_ = json.Unmarshal(m["request_id"], &reqID)
			var req struct {
				Subtype  string          `json:"subtype"`
				ToolName string          `json:"tool_name"`
				Input    json.RawMessage `json:"input"`
			}
			_ = json.Unmarshal(m["request"], &req)
			if req.Subtype != "can_use_tool" {
				_ = a.ccWrite(map[string]any{"type": "control_response", "response": map[string]any{
					"subtype": "error", "request_id": reqID, "error": "no soportado: " + req.Subtype}})
				continue
			}
			// Herramienta de un servidor MCP de terceros (no el de ColabIDE): aprobación con
			// «Aprobar siempre» por proyecto (chatmcp.go).
			if server, tool, ok := mcpThirdParty(req.ToolName); ok {
				go a.ccAskMCP(turn, reqID, server, tool, req.Input)
				continue
			}
			go a.ccAsk(turn, reqID, req.ToolName, req.Input)
		}
	}
}

// ccAsk enseña la petición en la UI y espera la respuesta (como el diff de VS Code).
func (a *App) ccAsk(turn int, reqID, tool string, input json.RawMessage) {
	ch := make(chan ccAnswer, 1)
	cc.mu.Lock()
	cc.perms[reqID] = ch
	cc.mu.Unlock()
	a.notify("chat_permission", map[string]any{"id": turn, "request": reqID, "tool": tool, "detail": permDetail(tool, input)})
	var ans ccAnswer
	select {
	case got, ok := <-ch:
		if !ok {
			return
		}
		ans = got
	case <-time.After(30 * time.Minute):
	}
	cc.mu.Lock()
	delete(cc.perms, reqID)
	cc.mu.Unlock()
	resp := map[string]any{"behavior": "deny", "message": "El usuario no lo ha permitido."}
	if ans.allow {
		resp = map[string]any{"behavior": "allow", "updatedInput": input}
	}
	_ = a.ccWrite(map[string]any{"type": "control_response", "response": map[string]any{
		"subtype": "success", "request_id": reqID, "response": resp}})
}

// ccAskMCP: como ccAsk, para herramientas MCP de terceros (pueden aprobarse «siempre»).
func (a *App) ccAskMCP(turn int, reqID, server, tool string, input json.RawMessage) {
	cc.mu.Lock()
	done := cc.done
	cc.mu.Unlock()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() {
		select {
		case <-done: // Claude Code se cerró: ya nadie espera la respuesta
			cancel()
		case <-ctx.Done():
		}
	}()
	allow, err := a.mcpAskTool(ctx, turn, server, tool, input)
	if err != nil {
		return
	}
	resp := map[string]any{"behavior": "deny", "message": "El usuario no lo ha permitido."}
	if allow {
		resp = map[string]any{"behavior": "allow", "updatedInput": input}
	}
	_ = a.ccWrite(map[string]any{"type": "control_response", "response": map[string]any{
		"subtype": "success", "request_id": reqID, "response": resp}})
}

// permDetail: qué se va a hacer, legible (para ediciones, lo que se quita y lo que se pone).
func permDetail(tool string, input json.RawMessage) string {
	var in map[string]any
	_ = json.Unmarshal(input, &in)
	s := func(k string) string { v, _ := in[k].(string); return v }
	lines := func(prefix, t string, max int) string {
		var b strings.Builder
		for i, l := range strings.Split(t, "\n") {
			if i == max {
				b.WriteString(prefix + "…\n")
				break
			}
			b.WriteString(prefix + l + "\n")
		}
		return b.String()
	}
	switch {
	case strings.HasSuffix(tool, "edit_file"):
		return s("path") + "\n" + lines("- ", s("old_string"), 12) + lines("+ ", s("new_string"), 12)
	case strings.HasSuffix(tool, "write_file"):
		return s("path") + " (archivo completo)\n" + lines("+ ", s("content"), 12)
	case tool == "Bash":
		return "$ " + s("command")
	}
	return clip(string(input), 500)
}

func (a *App) ccStop() {
	_ = a.ccWrite(map[string]any{"type": "control_request", "request_id": fmt.Sprintf("stop-%d", time.Now().UnixNano()),
		"request": map[string]any{"subtype": "interrupt"}})
}

func (a *App) ccReset() {
	cc.mu.Lock()
	cmd, stdin, done := cc.cmd, cc.stdin, cc.done
	cc.cmd, cc.stdin, cc.busy = nil, nil, false
	cc.mu.Unlock()
	if cmd == nil {
		return
	}
	_ = stdin.Close()
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		_ = cmd.Process.Kill()
	}
}

func (a *App) ccPermission(req string, allow bool) error {
	cc.mu.Lock()
	ch := cc.perms[req]
	cc.mu.Unlock()
	if ch == nil {
		return errors.New("esa petición ya no está pendiente")
	}
	ch <- ccAnswer{allow: allow}
	return nil
}

var _ = context.Background
