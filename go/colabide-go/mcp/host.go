package mcp

import (
	"context"
	"encoding/json"
	"fmt"
	"sync"
	"time"
)

// Tool tal como la anuncia un servidor.
type Tool struct {
	Name        string          `json:"name"`
	Title       string          `json:"title,omitempty"`
	Description string          `json:"description,omitempty"`
	InputSchema json.RawMessage `json:"inputSchema"`
}

// Status de un servidor para la UI y la CLI.
type Status struct {
	Server
	Running bool   `json:"running"`
	Tools   int    `json:"tools"`
	Error   string `json:"error,omitempty"`
}

// Host gestiona los servidores: arrancan al primer uso y se paran tras IdleAfter sin usarse
// (nada corre si no se usa: importa en un PC modesto).
type Host struct {
	IdleAfter time.Duration
	mu        sync.Mutex
	paths     Paths
	servers   map[string]Server
	clients   map[string]*Client
	tools     map[string][]Tool
	errs      map[string]string
	starting  map[string]*sync.Mutex
	stop      chan struct{}
}

func NewHost(p Paths) *Host {
	h := &Host{IdleAfter: 10 * time.Minute, clients: map[string]*Client{}, tools: map[string][]Tool{}, errs: map[string]string{},
		starting: map[string]*sync.Mutex{}, stop: make(chan struct{})}
	h.Reload(p)
	go h.reaper()
	return h
}

// Reload vuelve a leer las configuraciones (p. ej. al abrir otro proyecto). Los servidores
// arrancados cuya configuración cambió o desapareció se paran.
func (h *Host) Reload(p Paths) {
	list := Load(p)
	h.mu.Lock()
	defer h.mu.Unlock()
	h.paths = p
	old := h.servers
	h.servers = map[string]Server{}
	for _, s := range list {
		h.servers[s.Name] = s
	}
	for name, c := range h.clients {
		if ns, ok := h.servers[name]; !ok || fmt.Sprint(ns) != fmt.Sprint(old[name]) {
			go c.Close()
			delete(h.clients, name)
			delete(h.tools, name)
		}
	}
}

func (h *Host) List() []Status {
	h.mu.Lock()
	defer h.mu.Unlock()
	out := []Status{}
	for _, s := range Load(h.paths) {
		if cur, ok := h.servers[s.Name]; ok {
			s = cur
		}
		c := h.clients[s.Name]
		out = append(out, Status{Server: s, Running: c != nil && c.Alive(), Tools: len(h.tools[s.Name]), Error: h.errs[s.Name]})
	}
	return out
}

func (h *Host) client(ctx context.Context, name string) (*Client, error) {
	h.mu.Lock()
	s, ok := h.servers[name]
	lock := h.starting[name]
	if lock == nil {
		lock = &sync.Mutex{}
		h.starting[name] = lock
	}
	project := h.paths.Project
	h.mu.Unlock()
	if !ok {
		return nil, fmt.Errorf("no hay ningún servidor MCP llamado %q", name)
	}
	if s.Disabled {
		return nil, fmt.Errorf("%s está desactivado en %s", name, s.Source)
	}
	if s.Problem != "" {
		return nil, fmt.Errorf("%s: %s", name, s.Problem)
	}
	lock.Lock() // un solo arranque a la vez por servidor
	defer lock.Unlock()
	h.mu.Lock()
	c := h.clients[name]
	h.mu.Unlock()
	if c != nil && c.Alive() {
		return c, nil
	}
	dctx, cancel := context.WithTimeout(ctx, 60*time.Second)
	defer cancel()
	c, err := Dial(dctx, s, project)
	h.mu.Lock()
	defer h.mu.Unlock()
	if err != nil {
		h.errs[name] = err.Error()
		return nil, err
	}
	delete(h.errs, name)
	h.clients[name] = c
	delete(h.tools, name)
	return c, nil
}

// Tools lista las herramientas (arranca el servidor si hace falta; sigue la paginación).
func (h *Host) Tools(ctx context.Context, name string) ([]Tool, error) {
	h.mu.Lock()
	if t, ok := h.tools[name]; ok && h.clients[name] != nil && h.clients[name].Alive() {
		h.mu.Unlock()
		return t, nil
	}
	h.mu.Unlock()
	c, err := h.client(ctx, name)
	if err != nil {
		return nil, err
	}
	var all []Tool
	cursor := ""
	for page := 0; page < 20; page++ {
		params := map[string]any{}
		if cursor != "" {
			params["cursor"] = cursor
		}
		raw, err := c.Call(ctx, "tools/list", params)
		if err != nil {
			return nil, err
		}
		var r struct {
			Tools      []Tool `json:"tools"`
			NextCursor string `json:"nextCursor"`
		}
		if err := json.Unmarshal(raw, &r); err != nil {
			return nil, err
		}
		all = append(all, r.Tools...)
		if r.NextCursor == "" {
			break
		}
		cursor = r.NextCursor
	}
	h.mu.Lock()
	h.tools[name] = all
	h.mu.Unlock()
	return all, nil
}

// Call llama a una herramienta; devuelve el resultado tal cual (content, isError…).
func (h *Host) Call(ctx context.Context, name, tool string, args json.RawMessage) (json.RawMessage, error) {
	c, err := h.client(ctx, name)
	if err != nil {
		return nil, err
	}
	if len(args) == 0 || string(args) == "null" {
		args = json.RawMessage(`{}`)
	}
	return c.Call(ctx, "tools/call", map[string]any{"name": tool, "arguments": args})
}

// Stop para un servidor (vuelve a arrancar al siguiente uso).
func (h *Host) Stop(name string) {
	h.mu.Lock()
	c := h.clients[name]
	delete(h.clients, name)
	delete(h.tools, name)
	h.mu.Unlock()
	if c != nil {
		c.Close()
	}
}

func (h *Host) reaper() {
	t := time.NewTicker(time.Minute)
	defer t.Stop()
	for {
		select {
		case <-h.stop:
			return
		case <-t.C:
			h.mu.Lock()
			var idle []string
			for name, c := range h.clients {
				if c.idle() > h.IdleAfter || !c.Alive() {
					idle = append(idle, name)
				}
			}
			h.mu.Unlock()
			for _, n := range idle {
				h.Stop(n)
			}
		}
	}
}

func (h *Host) Close() {
	close(h.stop)
	h.mu.Lock()
	names := make([]string, 0, len(h.clients))
	for n := range h.clients {
		names = append(names, n)
	}
	h.mu.Unlock()
	for _, n := range names {
		h.Stop(n)
	}
}

// TextOf saca el texto de un resultado de tools/call (para la CLI y el chat).
func TextOf(raw json.RawMessage) (string, bool) {
	var r struct {
		Content []struct {
			Type string `json:"type"`
			Text string `json:"text"`
		} `json:"content"`
		IsError bool `json:"isError"`
	}
	_ = json.Unmarshal(raw, &r)
	var out string
	for _, c := range r.Content {
		if c.Type == "text" {
			if out != "" {
				out += "\n"
			}
			out += c.Text
		} else {
			out += "[" + c.Type + "]"
		}
	}
	return out, r.IsError
}
