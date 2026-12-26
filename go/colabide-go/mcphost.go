package main

// Fase 6: ColabIDE como host MCP. Las configuraciones se heredan (Claude Code,
// VS Code, Claude Desktop, opencode, el proyecto) y los servidores arrancan sólo
// cuando se usan (Ajustes → MCP, la CLI o el chat).

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"colabide/go/ipc"
	"colabide/go/mcp"
)

// projectFolder: carpeta del proyecto que sirve este nodo (vacía si es invitado o no hay sala).
func (a *App) projectFolder() string {
	if a.rooms == nil { // sin gestor de salas (pruebas unitarias)
		return ""
	}
	if r := a.rooms.Hosted(); r != nil {
		return r.Folder
	}
	return ""
}

// mcpReload: al cambiar de proyecto cambian los servidores del proyecto (.mcp.json…).
func (a *App) mcpReload() { a.mcpReloadIf(false) }

func (a *App) mcpReloadIf(force bool) {
	if a.mcp == nil {
		return
	}
	p := a.projectFolder()
	a.mcpMu.Lock()
	same := p == a.mcpProj
	a.mcpProj = p
	a.mcpMu.Unlock()
	if same && !force {
		return
	}
	a.mcp.Reload(mcp.DefaultPaths(a.dataDir, p))
}

func (a *App) registerMCP() {
	h := a.srv.Handle
	h("mcp.servers", func(context.Context, json.RawMessage) (any, error) {
		a.mcpReloadIf(true) // vuelve a leer las configuraciones (pudieron cambiar fuera)
		return map[string]any{"servers": a.mcp.List()}, nil
	})
	h("mcp.tools", func(ctx context.Context, p json.RawMessage) (any, error) {
		args, err := ipc.Decode[struct {
			Server string `json:"server"`
		}](p)
		if err != nil {
			return nil, err
		}
		ctx, cancel := context.WithTimeout(ctx, 90*time.Second)
		defer cancel()
		tools, err := a.mcp.Tools(ctx, args.Server)
		if err != nil {
			return nil, err
		}
		return map[string]any{"server": args.Server, "tools": tools}, nil
	})
	h("mcp.call", func(ctx context.Context, p json.RawMessage) (any, error) {
		args, err := ipc.Decode[struct {
			Server    string          `json:"server"`
			Tool      string          `json:"tool"`
			Arguments json.RawMessage `json:"arguments"`
		}](p)
		if err != nil {
			return nil, err
		}
		ctx, cancel := context.WithTimeout(ctx, 5*time.Minute)
		defer cancel()
		raw, err := a.mcp.Call(ctx, args.Server, args.Tool, args.Arguments)
		if err != nil {
			return nil, err
		}
		text, isErr := mcp.TextOf(raw)
		return map[string]any{"result": raw, "text": text, "is_error": isErr}, nil
	})
	// Registrar ColabIDE en Claude Code y opencode (botón de Ajustes → MCP): lo hace la CLI.
	h("mcp.install", func(ctx context.Context, _ json.RawMessage) (any, error) {
		exe, err := os.Executable()
		if err != nil {
			return nil, err
		}
		cli := filepath.Join(filepath.Dir(exe), "colabide")
		if _, err := os.Stat(cli); err != nil {
			return nil, fmt.Errorf("no encuentro la CLI colabide junto a colabide-go (%s)", cli)
		}
		ctx, cancel := context.WithTimeout(ctx, time.Minute)
		defer cancel()
		out, err := exec.CommandContext(ctx, cli, "-instance", filepath.Base(a.dataDir), "mcp", "install", "all").CombinedOutput()
		if err != nil {
			return nil, fmt.Errorf("%v: %s", err, strings.TrimSpace(string(out)))
		}
		return map[string]any{"output": strings.TrimSpace(string(out))}, nil
	})
	h("mcp.approve", func(_ context.Context, p json.RawMessage) (any, error) {
		args, err := ipc.Decode[struct {
			Server string `json:"server"`
		}](p)
		if err != nil {
			return nil, err
		}
		if err := mcp.Approve(mcp.DefaultPaths(a.dataDir, a.projectFolder()), args.Server); err != nil {
			return nil, fmt.Errorf("no hay un servidor del proyecto llamado %q", args.Server)
		}
		a.mcpReloadIf(true)
		return map[string]any{"servers": a.mcp.List()}, nil
	})
	h("mcp.stop", func(_ context.Context, p json.RawMessage) (any, error) {
		args, err := ipc.Decode[struct {
			Server string `json:"server"`
		}](p)
		if err != nil {
			return nil, err
		}
		a.mcp.Stop(args.Server)
		return map[string]any{}, nil
	})
}
