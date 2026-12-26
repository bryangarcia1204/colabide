package main

// Confirmación en el chat de cada herramienta de un servidor MCP de terceros (los que no son el
// propio IDE): antes de ejecutarla se pregunta al usuario —«Aprobar una vez», «Aprobar siempre
// para esta herramienta» o «Rechazar»— enseñando el servidor, la herramienta y los argumentos.
// «Siempre» se guarda por proyecto en la carpeta de datos (mcp-herramientas.json), nunca dentro
// del proyecto: un repositorio no puede aprobarse herramientas a sí mismo.
// Vale para el proveedor «API» (runClaude) y para Claude Code (sus servidores MCP propios).
// opencode ejecuta sus herramientas él mismo: ahí no hay forma de intervenir.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
)

// Prefijo de las peticiones de aprobación de herramientas MCP (las distingue de las de Claude Code).
const mcpAskPrefix = "mcp:"

// Tiempo máximo esperando una respuesta (como en Claude Code).
const mcpAskWait = 30 * time.Minute

type mcpAnswer struct {
	allow  bool
	always bool
}

type mcpAsks struct {
	mu   sync.Mutex
	seq  int
	pend map[string]chan mcpAnswer
	file sync.Mutex // escritura de mcp-herramientas.json
}

var mcpAsk = mcpAsks{pend: map[string]chan mcpAnswer{}}

// mcpThirdParty: "mcp__servidor__herramienta" de un servidor que no es el del IDE ("colabide").
func mcpThirdParty(name string) (server, tool string, ok bool) {
	rest, found := strings.CutPrefix(name, "mcp__")
	if !found {
		return "", "", false
	}
	server, tool, found = strings.Cut(rest, "__")
	if !found || server == "" || tool == "" || server == "colabide" {
		return "", "", false
	}
	return server, tool, true
}

// mcpToolKey: clave de «siempre» (servidor y herramienta, tal cual los da el servidor).
func mcpToolKey(server, tool string) string { return server + "\x00" + tool }

func (a *App) mcpToolsFile() string { return filepath.Join(a.dataDir, "mcp-herramientas.json") }

// mcpAlwaysLoad: herramientas aprobadas «siempre» en el proyecto (archivo → proyecto → claves).
func mcpAlwaysLoad(path, project string) map[string]bool {
	out := map[string]bool{}
	b, err := os.ReadFile(path)
	if err != nil {
		return out
	}
	var all map[string][]string
	if json.Unmarshal(b, &all) != nil {
		return out
	}
	for _, k := range all[project] {
		out[k] = true
	}
	return out
}

// mcpAlwaysSave añade una herramienta a las aprobadas «siempre» del proyecto (0600, sin duplicar).
func mcpAlwaysSave(path, project, server, tool string) error {
	all := map[string][]string{}
	if b, err := os.ReadFile(path); err == nil {
		_ = json.Unmarshal(b, &all)
	}
	k := mcpToolKey(server, tool)
	for _, x := range all[project] {
		if x == k {
			return nil
		}
	}
	all[project] = append(all[project], k)
	sort.Strings(all[project])
	b, err := json.MarshalIndent(all, "", "  ")
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

// mcpArgsDetail: los argumentos, legibles (JSON sangrado, recortado si es muy largo).
func mcpArgsDetail(input json.RawMessage) string {
	var v any
	if len(strings.TrimSpace(string(input))) == 0 || json.Unmarshal(input, &v) != nil {
		return clip(string(input), 1500)
	}
	if m, ok := v.(map[string]any); ok && len(m) == 0 {
		return "(sin argumentos)"
	}
	b, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return clip(string(input), 1500)
	}
	lines := strings.Split(string(b), "\n")
	if len(lines) > 40 {
		lines = append(lines[:40], "…")
	}
	return clip(strings.Join(lines, "\n"), 3000)
}

// mcpAskTool pide permiso en el chat para ejecutar la herramienta tool del servidor server.
// Devuelve si se puede ejecutar; error sólo si se canceló (Detener, Nueva, Claude Code cerrado).
func (a *App) mcpAskTool(ctx context.Context, turn int, server, tool string, input json.RawMessage) (bool, error) {
	project := a.projectFolder()
	if mcpAlwaysLoad(a.mcpToolsFile(), project)[mcpToolKey(server, tool)] {
		return true, nil
	}
	ch := make(chan mcpAnswer, 1)
	mcpAsk.mu.Lock()
	mcpAsk.seq++
	req := fmt.Sprintf("%s%d", mcpAskPrefix, mcpAsk.seq)
	mcpAsk.pend[req] = ch
	mcpAsk.mu.Unlock()
	defer func() {
		mcpAsk.mu.Lock()
		delete(mcpAsk.pend, req)
		mcpAsk.mu.Unlock()
	}()
	a.notify("chat_permission", map[string]any{
		"id": turn, "request": req, "tool": tool, "server": server, "mcp": true,
		"detail": mcpArgsDetail(input),
	})
	var ans mcpAnswer
	select {
	case ans = <-ch:
	case <-ctx.Done():
		return false, ctx.Err()
	case <-time.After(mcpAskWait):
		return false, nil
	}
	if ans.allow && ans.always {
		mcpAsk.file.Lock()
		err := mcpAlwaysSave(a.mcpToolsFile(), project, server, tool)
		mcpAsk.file.Unlock()
		if err != nil {
			a.notify("log", map[string]any{"message": "⚠ no pude guardar la aprobación de " + server + " · " + tool + ": " + err.Error()})
		}
	}
	return ans.allow, nil
}

// mcpDenyAll rechaza lo que quede pendiente (Detener o Nueva conversación).
func mcpDenyAll() {
	mcpAsk.mu.Lock()
	defer mcpAsk.mu.Unlock()
	for _, ch := range mcpAsk.pend {
		select {
		case ch <- mcpAnswer{}:
		default:
		}
	}
}

// mcpAnswerTool: respuesta de la UI (chat.permission con request "mcp:N").
func mcpAnswerTool(req string, allow, always bool) error {
	mcpAsk.mu.Lock()
	ch := mcpAsk.pend[req]
	mcpAsk.mu.Unlock()
	if ch == nil {
		return errors.New("esa petición ya no está pendiente")
	}
	select {
	case ch <- mcpAnswer{allow: allow, always: always}:
	default: // ya contestada
	}
	return nil
}
