package main

// colabide mcp …: ColabIDE como servidor MCP para Claude Code y opencode, y la
// CLI del host MCP (servidores heredados de las otras herramientas).

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"time"

	"colabide/go/ipc"
	"colabide/go/mcp"
)

const mcpUsage = `uso: colabide mcp <subcomando>

  serve                          servidor MCP por stdio (lo arrancan Claude Code u opencode)
  install [claude|opencode|all]  registra ColabIDE en Claude Code y/o opencode (por defecto all)
  list                           servidores MCP que ve ColabIDE (heredados de Claude, VS Code, opencode…)
  tools <servidor>               herramientas de un servidor (lo arranca si hace falta)
  call <servidor> <herramienta> [json]   llama a una herramienta
`

func runMCP(sock, instance string, args []string) error {
	if len(args) == 0 {
		fmt.Print(mcpUsage)
		return nil
	}
	switch args[0] {
	case "serve":
		return mcpServe(sock, instance)
	case "install":
		target := "all"
		if len(args) > 1 {
			target = args[1]
		}
		return mcpInstall(instance, target)
	}
	c, err := ipc.Dial(sock)
	if err != nil {
		return fmt.Errorf("%w\n¿está arrancado colabide-go -instance %s?", err, instance)
	}
	defer c.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	call := func(method string, params any) error {
		var out json.RawMessage
		if err := c.Call(ctx, method, params, &out); err != nil {
			return err
		}
		return printJSON(out)
	}
	switch args[0] {
	case "list":
		var r struct {
			Servers []mcp.Status `json:"servers"`
		}
		if err := c.Call(ctx, "mcp.servers", map[string]any{}, &r); err != nil {
			return err
		}
		if len(r.Servers) == 0 {
			fmt.Println("ningún servidor MCP configurado (ni en ColabIDE, el proyecto, Claude Code, VS Code, Claude Desktop u opencode)")
		}
		for _, s := range r.Servers {
			state := "parado"
			switch {
			case s.Disabled:
				state = "desactivado"
			case s.Problem != "":
				state = "⚠ " + s.Problem
			case s.Running:
				state = fmt.Sprintf("en marcha, %d herramientas", s.Tools)
			case s.Error != "":
				state = "⚠ " + s.Error
			}
			fmt.Printf("%-24s %-15s %-6s %s\n", s.Name, s.Source, s.Transport, state)
		}
		return nil
	case "tools":
		if len(args) < 2 {
			return errors.New("falta el servidor")
		}
		return call("mcp.tools", map[string]string{"server": args[1]})
	case "call":
		if len(args) < 3 {
			return errors.New("uso: colabide mcp call <servidor> <herramienta> [json]")
		}
		argJSON := json.RawMessage("{}")
		if len(args) > 3 {
			if !json.Valid([]byte(args[3])) {
				return errors.New("los argumentos tienen que ser JSON")
			}
			argJSON = json.RawMessage(args[3])
		}
		var r struct {
			Text    string `json:"text"`
			IsError bool   `json:"is_error"`
		}
		if err := c.Call(ctx, "mcp.call", map[string]any{"server": args[1], "tool": args[2], "arguments": argJSON}, &r); err != nil {
			return err
		}
		fmt.Println(r.Text)
		if r.IsError {
			return errors.New("la herramienta devolvió un error")
		}
		return nil
	}
	return fmt.Errorf("subcomando desconocido: mcp %s", args[0])
}

// mcpServe: cada llamada va por el socket de colabide-go (se reconecta si se reinicia).
func mcpServe(sock, instance string) error {
	var mu sync.Mutex
	var cl *ipc.Client
	caller := func(ctx context.Context, method string, params any) (json.RawMessage, error) {
		mu.Lock()
		if cl == nil {
			c, err := ipc.Dial(sock)
			if err != nil {
				mu.Unlock()
				return nil, fmt.Errorf("ColabIDE no está abierto (colabide-go -instance %s): %w", instance, err)
			}
			cl = c
		}
		c := cl
		mu.Unlock()
		ctx, cancel := context.WithTimeout(ctx, 2*time.Minute)
		defer cancel()
		var out json.RawMessage
		err := c.Call(ctx, method, params, &out)
		if err != nil && (errors.Is(err, os.ErrClosed) || strings.Contains(err.Error(), "closed") || strings.Contains(err.Error(), "EOF")) {
			mu.Lock()
			cl = nil
			mu.Unlock()
		}
		return out, err
	}
	return mcp.Serve(context.Background(), os.Stdin, os.Stdout, "colabide", "0.1", mcp.IDEInstructions, mcp.IDETools(caller))
}

// selfCommand: cómo deben arrancarnos los agentes.
func selfCommand(instance string) []string {
	exe, err := os.Executable()
	if err != nil {
		exe = "colabide"
	}
	if r, err := filepath.EvalSymlinks(exe); err == nil {
		exe = r
	}
	return []string{exe, "-instance", instance, "mcp", "serve"}
}

func mcpInstall(instance, target string) error {
	cmd := selfCommand(instance)
	did := 0
	if target == "claude" || target == "all" {
		if _, err := exec.LookPath("claude"); err != nil {
			if target == "claude" {
				return errors.New("no encuentro el comando claude (Claude Code)")
			}
			fmt.Println("· Claude Code: no está instalado, se salta")
		} else {
			_ = exec.Command("claude", "mcp", "remove", "--scope", "user", "colabide").Run() // por si ya estaba
			args := append([]string{"mcp", "add", "--scope", "user", "colabide", "--"}, cmd...)
			out, err := exec.Command("claude", args...).CombinedOutput()
			if err != nil {
				return fmt.Errorf("claude mcp add: %v\n%s", err, out)
			}
			fmt.Println("· Claude Code: añadido (claude mcp list para verlo)")
			did++
		}
	}
	if target == "opencode" || target == "all" {
		path, err := opencodeConfig()
		if err != nil {
			return err
		}
		changed, err := addToOpencode(path, cmd)
		if err != nil {
			return fmt.Errorf("opencode: %w", err)
		}
		if changed {
			fmt.Println("· opencode: añadido en", path)
		} else {
			fmt.Println("· opencode: ya estaba en", path)
		}
		did++
	}
	if did == 0 && target != "all" {
		return fmt.Errorf("destino desconocido: %s (claude, opencode o all)", target)
	}
	return nil
}

func opencodeConfig() (string, error) {
	cfg := os.Getenv("XDG_CONFIG_HOME")
	if cfg == "" {
		home, _ := os.UserHomeDir()
		cfg = filepath.Join(home, ".config")
	}
	dir := filepath.Join(cfg, "opencode")
	for _, f := range []string{"opencode.jsonc", "opencode.json"} {
		if _, err := os.Stat(filepath.Join(dir, f)); err == nil {
			return filepath.Join(dir, f), nil
		}
	}
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return "", err
	}
	return filepath.Join(dir, "opencode.json"), nil
}

var mcpKey = regexp.MustCompile(`"mcp"\s*:\s*\{`)

// addToOpencode inserta la entrada a mano, sin reescribir el archivo: se conservan sus
// comentarios y su formato. Si ya hay una entrada "colabide", no se toca.
func addToOpencode(path string, cmd []string) (bool, error) {
	b, err := os.ReadFile(path)
	if err != nil && !os.IsNotExist(err) {
		return false, err
	}
	text := string(b)
	cmdJSON, _ := json.Marshal(cmd)
	entry := fmt.Sprintf(`"colabide": {"type": "local", "command": %s, "enabled": true}`, cmdJSON)
	switch {
	case strings.TrimSpace(text) == "":
		text = "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": {\n    " + entry + "\n  }\n}\n"
	case strings.Contains(text, `"colabide"`):
		return false, nil
	case mcpKey.MatchString(text):
		loc := mcpKey.FindStringIndex(text)
		rest := strings.TrimLeft(text[loc[1]:], " \t\r\n")
		sep := ","
		if strings.HasPrefix(rest, "}") {
			sep = ""
		}
		text = text[:loc[1]] + "\n    " + entry + sep + text[loc[1]:]
	default:
		i := strings.Index(text, "{")
		if i < 0 {
			return false, errors.New("no parece JSON")
		}
		rest := strings.TrimLeft(text[i+1:], " \t\r\n")
		sep := ","
		if strings.HasPrefix(rest, "}") {
			sep = ""
		}
		text = text[:i+1] + "\n  \"mcp\": {\n    " + entry + "\n  }" + sep + text[i+1:]
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, []byte(text), 0o644); err != nil {
		return false, err
	}
	return true, os.Rename(tmp, path)
}
