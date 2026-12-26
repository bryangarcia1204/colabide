package mcp

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// ProtocolVersion que pide ColabIDE; acepta la que conteste el servidor.
const ProtocolVersion = "2025-06-18"

type rpcMsg struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method,omitempty"`
	Params  json.RawMessage `json:"params,omitempty"`
	Result  json.RawMessage `json:"result,omitempty"`
	Error   *RPCError       `json:"error,omitempty"`
}

type RPCError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
}

func (e *RPCError) Error() string { return fmt.Sprintf("%s (%d)", e.Message, e.Code) }

type transport interface {
	send(ctx context.Context, msg []byte) error
	close() error
}

// Client habla con un servidor MCP.
type Client struct {
	srv      Server
	project  string
	t        transport
	next     atomic.Int64
	mu       sync.Mutex
	pending  map[string]chan rpcMsg
	dead     error
	Info     json.RawMessage // serverInfo + capabilities del initialize
	lastUsed atomic.Int64
}

// Dial arranca (stdio) o conecta (http/sse) y hace el initialize.
func Dial(ctx context.Context, s Server, project string) (*Client, error) {
	c := &Client{srv: s, project: project, pending: map[string]chan rpcMsg{}}
	c.touch()
	var err error
	switch s.Transport {
	case "stdio":
		c.t, err = newStdio(s, project, c.deliver, c.fail)
	case "http":
		c.t = &httpT{url: expand(s.URL, project), headers: expandMap(s.Headers, project), deliver: c.deliver}
	case "sse":
		c.t, err = newSSE(ctx, expand(s.URL, project), expandMap(s.Headers, project), c.deliver, c.fail)
	default:
		err = errors.New("transporte desconocido")
	}
	if err != nil {
		return nil, err
	}
	res, err := c.Call(ctx, "initialize", map[string]any{
		"protocolVersion": ProtocolVersion,
		"capabilities":    map[string]any{"roots": map[string]any{"listChanged": false}},
		"clientInfo":      map[string]any{"name": "colabide", "version": "0.1"},
	})
	if err != nil {
		c.Close()
		return nil, fmt.Errorf("initialize: %w", err)
	}
	c.Info = res
	if h, ok := c.t.(*httpT); ok {
		var r struct {
			ProtocolVersion string `json:"protocolVersion"`
		}
		_ = json.Unmarshal(res, &r)
		h.version = r.ProtocolVersion
	}
	_ = c.Notify(ctx, "notifications/initialized", nil)
	return c, nil
}

func (c *Client) touch()              { c.lastUsed.Store(time.Now().UnixNano()) }
func (c *Client) idle() time.Duration { return time.Since(time.Unix(0, c.lastUsed.Load())) }
func (c *Client) Close() error        { return c.t.close() }

func (c *Client) fail(err error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.dead == nil {
		c.dead = err
	}
	for id, ch := range c.pending {
		ch <- rpcMsg{Error: &RPCError{Code: -32000, Message: err.Error()}}
		delete(c.pending, id)
	}
}

func (c *Client) Alive() bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.dead == nil
}

// deliver recibe cada mensaje del servidor (uno o un lote).
func (c *Client) deliver(b []byte) {
	b = bytes.TrimSpace(b)
	if len(b) == 0 {
		return
	}
	if b[0] == '[' {
		var batch []json.RawMessage
		if json.Unmarshal(b, &batch) == nil {
			for _, m := range batch {
				c.deliver(m)
			}
		}
		return
	}
	var m rpcMsg
	if json.Unmarshal(b, &m) != nil {
		return
	}
	if m.Method != "" {
		if len(m.ID) > 0 {
			go c.answer(m) // petición del servidor
		}
		return // notificación: no se usa
	}
	c.mu.Lock()
	ch := c.pending[string(m.ID)]
	delete(c.pending, string(m.ID))
	c.mu.Unlock()
	if ch != nil {
		ch <- m
	}
}

// answer: lo poco que un servidor le pide al cliente.
func (c *Client) answer(m rpcMsg) {
	out := rpcMsg{JSONRPC: "2.0", ID: m.ID}
	switch m.Method {
	case "ping":
		out.Result = json.RawMessage(`{}`)
	case "roots/list":
		roots := []map[string]string{}
		if c.project != "" {
			roots = append(roots, map[string]string{"uri": "file://" + c.project, "name": "proyecto"})
		}
		out.Result, _ = json.Marshal(map[string]any{"roots": roots})
	default:
		out.Error = &RPCError{Code: -32601, Message: "no soportado por ColabIDE: " + m.Method}
	}
	b, _ := json.Marshal(out)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	_ = c.t.send(ctx, b)
}

// Call hace una petición y espera su respuesta.
func (c *Client) Call(ctx context.Context, method string, params any) (json.RawMessage, error) {
	c.touch()
	id := fmt.Sprint(c.next.Add(1))
	raw, _ := json.Marshal(params)
	if params == nil {
		raw = nil
	}
	msg, _ := json.Marshal(rpcMsg{JSONRPC: "2.0", ID: json.RawMessage(id), Method: method, Params: raw})
	ch := make(chan rpcMsg, 1)
	c.mu.Lock()
	if c.dead != nil {
		err := c.dead
		c.mu.Unlock()
		return nil, err
	}
	c.pending[id] = ch
	c.mu.Unlock()
	if err := c.t.send(ctx, msg); err != nil {
		c.mu.Lock()
		delete(c.pending, id)
		c.mu.Unlock()
		return nil, err
	}
	select {
	case m := <-ch:
		if m.Error != nil {
			return nil, m.Error
		}
		return m.Result, nil
	case <-ctx.Done():
		c.mu.Lock()
		delete(c.pending, id)
		c.mu.Unlock()
		cancelMsg, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "method": "notifications/cancelled",
			"params": map[string]any{"requestId": json.RawMessage(id), "reason": "tiempo agotado"}})
		_ = c.t.send(context.Background(), cancelMsg)
		return nil, ctx.Err()
	}
}

func (c *Client) Notify(ctx context.Context, method string, params any) error {
	m := map[string]any{"jsonrpc": "2.0", "method": method}
	if params != nil {
		m["params"] = params
	}
	b, _ := json.Marshal(m)
	return c.t.send(ctx, b)
}

func expandMap(m map[string]string, project string) map[string]string {
	out := map[string]string{}
	for k, v := range m {
		out[k] = expand(v, project)
	}
	return out
}

// ---------------- stdio ----------------

type stdioT struct {
	cmd    *exec.Cmd
	in     io.WriteCloser
	mu     sync.Mutex
	errBuf *tail
	done   chan struct{}
}

// tail guarda lo último del stderr del servidor (para explicar por qué murió).
type tail struct {
	mu sync.Mutex
	b  []byte
}

func (t *tail) Write(p []byte) (int, error) {
	t.mu.Lock()
	defer t.mu.Unlock()
	t.b = append(t.b, p...)
	if len(t.b) > 4096 {
		t.b = t.b[len(t.b)-4096:]
	}
	return len(p), nil
}

func (t *tail) String() string {
	t.mu.Lock()
	defer t.mu.Unlock()
	return strings.TrimSpace(string(t.b))
}

func newStdio(s Server, project string, deliver func([]byte), fail func(error)) (*stdioT, error) {
	args := make([]string, len(s.Args))
	for i, a := range s.Args {
		args[i] = expand(a, project)
	}
	cmd := exec.Command(expand(s.Command, project), args...)
	if project != "" {
		cmd.Dir = project
	}
	cmd.Env = os.Environ()
	for k, v := range s.Env {
		cmd.Env = append(cmd.Env, k+"="+expand(v, project))
	}
	in, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	t := &stdioT{cmd: cmd, in: in, errBuf: &tail{}, done: make(chan struct{})}
	cmd.Stderr = t.errBuf
	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("arrancar %s: %w", s.Command, err)
	}
	go func() {
		sc := bufio.NewScanner(out)
		sc.Buffer(make([]byte, 64<<10), 32<<20)
		for sc.Scan() {
			deliver(append([]byte(nil), sc.Bytes()...))
		}
		err := cmd.Wait()
		close(t.done)
		msg := "el servidor terminó"
		if err != nil {
			msg += ": " + err.Error()
		}
		if e := t.errBuf.String(); e != "" {
			msg += " — " + lastLines(e, 3)
		}
		fail(errors.New(msg))
	}()
	return t, nil
}

func lastLines(s string, n int) string {
	l := strings.Split(s, "\n")
	if len(l) > n {
		l = l[len(l)-n:]
	}
	return strings.Join(l, " / ")
}

func (t *stdioT) send(_ context.Context, msg []byte) error {
	t.mu.Lock()
	defer t.mu.Unlock()
	_, err := t.in.Write(append(msg, '\n'))
	return err
}

func (t *stdioT) close() error {
	_ = t.in.Close()
	select {
	case <-t.done:
	case <-time.After(2 * time.Second):
		if t.cmd.Process != nil {
			_ = t.cmd.Process.Kill()
		}
	}
	return nil
}

// ---------------- HTTP "streamable" ----------------

type httpT struct {
	url     string
	headers map[string]string
	deliver func([]byte)
	mu      sync.Mutex
	session string
	version string
}

var httpClient = &http.Client{Timeout: 5 * time.Minute}

func (t *httpT) send(ctx context.Context, msg []byte) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, t.url, bytes.NewReader(msg))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json, text/event-stream")
	for k, v := range t.headers {
		req.Header.Set(k, v)
	}
	t.mu.Lock()
	if t.session != "" {
		req.Header.Set("Mcp-Session-Id", t.session)
	}
	if t.version != "" {
		req.Header.Set("MCP-Protocol-Version", t.version)
	}
	t.mu.Unlock()
	resp, err := httpClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if s := resp.Header.Get("Mcp-Session-Id"); s != "" {
		t.mu.Lock()
		t.session = s
		t.mu.Unlock()
	}
	if resp.StatusCode == http.StatusAccepted {
		return nil
	}
	if resp.StatusCode/100 != 2 {
		b, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
		return fmt.Errorf("HTTP %d: %s", resp.StatusCode, strings.TrimSpace(string(b)))
	}
	if strings.HasPrefix(resp.Header.Get("Content-Type"), "text/event-stream") {
		readSSE(resp.Body, func(_, data string) { t.deliver([]byte(data)) })
		return nil
	}
	b, err := io.ReadAll(io.LimitReader(resp.Body, 32<<20))
	if err != nil {
		return err
	}
	t.deliver(b)
	return nil
}

func (t *httpT) close() error {
	t.mu.Lock()
	s := t.session
	t.mu.Unlock()
	if s == "" {
		return nil
	}
	req, err := http.NewRequest(http.MethodDelete, t.url, nil)
	if err == nil {
		req.Header.Set("Mcp-Session-Id", s)
		if resp, err := (&http.Client{Timeout: 3 * time.Second}).Do(req); err == nil {
			resp.Body.Close()
		}
	}
	return nil
}

// readSSE llama a fn por cada evento (tipo, datos).
func readSSE(r io.Reader, fn func(event, data string)) {
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 64<<10), 32<<20)
	ev, data := "", []string{}
	for sc.Scan() {
		line := sc.Text()
		switch {
		case line == "":
			if len(data) > 0 {
				fn(ev, strings.Join(data, "\n"))
			}
			ev, data = "", data[:0]
		case strings.HasPrefix(line, "event:"):
			ev = strings.TrimSpace(line[6:])
		case strings.HasPrefix(line, "data:"):
			data = append(data, strings.TrimPrefix(line[5:], " "))
		}
	}
	if len(data) > 0 {
		fn(ev, strings.Join(data, "\n"))
	}
}

// ---------------- SSE (transporte antiguo) ----------------

type sseT struct {
	endpoint string
	headers  map[string]string
	cancel   context.CancelFunc
}

func newSSE(ctx context.Context, u string, headers map[string]string, deliver func([]byte), fail func(error)) (*sseT, error) {
	sctx, cancel := context.WithCancel(context.Background())
	req, err := http.NewRequestWithContext(sctx, http.MethodGet, u, nil)
	if err != nil {
		cancel()
		return nil, err
	}
	req.Header.Set("Accept", "text/event-stream")
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	resp, err := (&http.Client{}).Do(req)
	if err != nil {
		cancel()
		return nil, err
	}
	if resp.StatusCode/100 != 2 {
		resp.Body.Close()
		cancel()
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	endpoint := make(chan string, 1)
	go func() {
		defer resp.Body.Close()
		readSSE(resp.Body, func(ev, data string) {
			if ev == "endpoint" {
				select {
				case endpoint <- data:
				default:
				}
				return
			}
			deliver([]byte(data))
		})
		fail(errors.New("se cerró el canal SSE"))
	}()
	select {
	case ep := <-endpoint:
		base, _ := url.Parse(u)
		ref, err := url.Parse(ep)
		if err != nil {
			cancel()
			return nil, err
		}
		return &sseT{endpoint: base.ResolveReference(ref).String(), headers: headers, cancel: cancel}, nil
	case <-time.After(15 * time.Second):
		cancel()
		return nil, errors.New("el servidor SSE no mandó su endpoint")
	case <-ctx.Done():
		cancel()
		return nil, ctx.Err()
	}
}

func (t *sseT) send(ctx context.Context, msg []byte) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, t.endpoint, bytes.NewReader(msg))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	for k, v := range t.headers {
		req.Header.Set(k, v)
	}
	resp, err := httpClient.Do(req)
	if err != nil {
		return err
	}
	resp.Body.Close()
	if resp.StatusCode/100 != 2 {
		return fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	return nil
}

func (t *sseT) close() error { t.cancel(); return nil }
