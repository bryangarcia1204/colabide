package ipc

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"sync"
)

// Notification es un mensaje del orquestador sin id (evento del core, etc.).
type Notification struct {
	Method string          `json:"method"`
	Params json.RawMessage `json:"params"`
}

// Client habla JSON-RPC con colabide-go. Lo usan la CLI y la prueba e2e.
type Client struct {
	conn    net.Conn
	mu      sync.Mutex
	nextID  int64
	pending map[int64]chan json.RawMessage
	// Notes recibe las notificaciones; si nadie lee, se descartan.
	Notes chan Notification
}

func Dial(path string) (*Client, error) {
	conn, err := net.Dial("unix", path)
	if err != nil {
		return nil, fmt.Errorf("no se pudo conectar con colabide-go en %s: %w", path, err)
	}
	c := &Client{conn: conn, pending: map[int64]chan json.RawMessage{}, Notes: make(chan Notification, 1024)}
	go c.read()
	return c, nil
}

func (c *Client) Close() error { return c.conn.Close() }

func (c *Client) read() {
	sc := bufio.NewScanner(c.conn)
	sc.Buffer(make([]byte, 64*1024), 4*1024*1024)
	for sc.Scan() {
		var head struct {
			ID     *int64 `json:"id"`
			Method string `json:"method"`
		}
		line := append([]byte(nil), sc.Bytes()...)
		if json.Unmarshal(line, &head) != nil {
			continue
		}
		if head.ID != nil {
			c.mu.Lock()
			ch := c.pending[*head.ID]
			delete(c.pending, *head.ID)
			c.mu.Unlock()
			if ch != nil {
				ch <- line
			}
			continue
		}
		var n Notification
		if json.Unmarshal(line, &n) == nil {
			select {
			case c.Notes <- n:
			default:
			}
		}
	}
	close(c.Notes)
}

// Call hace una llamada y decodifica el resultado en `out` (puede ser nil).
func (c *Client) Call(ctx context.Context, method string, params, out any) error {
	c.mu.Lock()
	c.nextID++
	id := c.nextID
	ch := make(chan json.RawMessage, 1)
	c.pending[id] = ch
	c.mu.Unlock()

	b, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": id, "method": method, "params": params})
	if err != nil {
		return err
	}
	if _, err := c.conn.Write(append(b, '\n')); err != nil {
		return err
	}
	select {
	case raw := <-ch:
		var resp struct {
			Result json.RawMessage `json:"result"`
			Error  *rpcError       `json:"error"`
		}
		if err := json.Unmarshal(raw, &resp); err != nil {
			return err
		}
		if resp.Error != nil {
			return errors.New(resp.Error.Message)
		}
		if out != nil && len(resp.Result) > 0 {
			return json.Unmarshal(resp.Result, out)
		}
		return nil
	case <-ctx.Done():
		c.mu.Lock()
		delete(c.pending, id)
		c.mu.Unlock()
		return ctx.Err()
	}
}
