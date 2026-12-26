package mcp

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"sync"
)

// ServerTool: una herramienta que ofrece un servidor MCP hecho con Serve.
type ServerTool struct {
	Tool
	// Handler devuelve el texto del resultado; un error se manda como isError (no como fallo RPC),
	// para que el modelo lo lea y pueda corregirse.
	Handler func(ctx context.Context, args json.RawMessage) (string, error)
}

// Serve atiende un servidor MCP por stdio (JSON-RPC, un mensaje por línea) hasta EOF.
func Serve(ctx context.Context, r io.Reader, w io.Writer, name, version, instructions string, tools []ServerTool) error {
	var mu sync.Mutex
	write := func(m rpcMsg) {
		m.JSONRPC = "2.0"
		b, _ := json.Marshal(m)
		mu.Lock()
		defer mu.Unlock()
		_, _ = w.Write(append(b, '\n'))
	}
	byName := map[string]ServerTool{}
	list := make([]Tool, 0, len(tools))
	for _, t := range tools {
		byName[t.Name] = t
		list = append(list, t.Tool)
	}
	var wg sync.WaitGroup
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 64<<10), 32<<20)
	for sc.Scan() {
		var m rpcMsg
		if err := json.Unmarshal(sc.Bytes(), &m); err != nil {
			write(rpcMsg{ID: json.RawMessage("null"), Error: &RPCError{Code: -32700, Message: "JSON no válido"}})
			continue
		}
		if len(m.ID) == 0 {
			continue // notificaciones (initialized, cancelled…)
		}
		switch m.Method {
		case "initialize":
			var p struct {
				ProtocolVersion string `json:"protocolVersion"`
			}
			_ = json.Unmarshal(m.Params, &p)
			v := p.ProtocolVersion
			if v == "" {
				v = ProtocolVersion
			}
			res, _ := json.Marshal(map[string]any{
				"protocolVersion": v,
				"capabilities":    map[string]any{"tools": map[string]any{"listChanged": false}},
				"serverInfo":      map[string]any{"name": name, "version": version},
				"instructions":    instructions,
			})
			write(rpcMsg{ID: m.ID, Result: res})
		case "ping":
			write(rpcMsg{ID: m.ID, Result: json.RawMessage(`{}`)})
		case "tools/list":
			res, _ := json.Marshal(map[string]any{"tools": list})
			write(rpcMsg{ID: m.ID, Result: res})
		case "tools/call":
			var p struct {
				Name      string          `json:"name"`
				Arguments json.RawMessage `json:"arguments"`
			}
			_ = json.Unmarshal(m.Params, &p)
			t, ok := byName[p.Name]
			if !ok {
				write(rpcMsg{ID: m.ID, Error: &RPCError{Code: -32602, Message: "herramienta desconocida: " + p.Name}})
				continue
			}
			wg.Add(1)
			go func(id json.RawMessage) {
				defer wg.Done()
				text, err := t.Handler(ctx, p.Arguments)
				isErr := err != nil
				if isErr {
					text = err.Error()
				}
				res, _ := json.Marshal(map[string]any{"content": []map[string]string{{"type": "text", "text": text}}, "isError": isErr})
				write(rpcMsg{ID: id, Result: res})
			}(m.ID)
		default:
			write(rpcMsg{ID: m.ID, Error: &RPCError{Code: -32601, Message: "método no soportado: " + m.Method}})
		}
	}
	wg.Wait()
	return sc.Err()
}
