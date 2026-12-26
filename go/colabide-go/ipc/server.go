// Package ipc expone un servidor JSON-RPC 2.0 sobre socket Unix para la UI.
// Formato: un objeto JSON por línea (NDJSON). Las notificaciones del core se
// difunden a todos los clientes sin bloquear: si un cliente va lento, pierde
// notificaciones de progreso, nunca frena al core.
package ipc

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net"
	"os"
	"path/filepath"
	"sync"
	"syscall"
	"time"
)

type Request struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params,omitempty"`
}

type rpcError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
}

type response struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id"`
	Result  any             `json:"result,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}

type notification struct {
	JSONRPC string          `json:"jsonrpc"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params"`
}

type Handler func(ctx context.Context, params json.RawMessage) (any, error)

type client struct {
	conn net.Conn
	out  chan []byte
}

type Server struct {
	path     string
	mu       sync.RWMutex
	handlers map[string]Handler
	clients  map[*client]struct{}
}

func NewServer(path string) *Server {
	return &Server{path: path, handlers: map[string]Handler{}, clients: map[*client]struct{}{}}
}

// Clients cuenta las conexiones abiertas (ventanas y CLI).
func (s *Server) Clients() int {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return len(s.clients)
}

func (s *Server) Handle(method string, h Handler) {
	s.mu.Lock()
	s.handlers[method] = h
	s.mu.Unlock()
}

// Invoke llama a un manejador dentro del proceso (el chat integrado usa las mismas
// herramientas que un cliente por el socket).
func (s *Server) Invoke(ctx context.Context, method string, params any) (json.RawMessage, error) {
	s.mu.RLock()
	h := s.handlers[method]
	s.mu.RUnlock()
	if h == nil {
		return nil, fmt.Errorf("método desconocido: %s", method)
	}
	raw, err := json.Marshal(params)
	if err != nil {
		return nil, err
	}
	out, err := h(ctx, raw)
	if err != nil {
		return nil, err
	}
	return json.Marshal(out)
}

// Serve escucha hasta que ctx se cancela. El socket queda con permisos 0600.
func (s *Server) Serve(ctx context.Context) error {
	if err := os.MkdirAll(filepath.Dir(s.path), 0o700); err != nil {
		return err
	}
	_ = os.Chmod(filepath.Dir(s.path), 0o700)
	_ = os.Remove(s.path) // socket huérfano de una ejecución anterior
	// umask antes de crear: el socket nace ya 0600 (sin un instante en que otros puedan entrar).
	old := syscall.Umask(0o177)
	ln, err := net.Listen("unix", s.path)
	syscall.Umask(old)
	if err != nil {
		return err
	}
	_ = os.Chmod(s.path, 0o600)
	go func() { <-ctx.Done(); ln.Close() }()
	defer os.Remove(s.path)
	for {
		conn, err := ln.Accept()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			return err
		}
		// Sólo procesos de este mismo usuario (SO_PEERCRED), aunque alguien cambie permisos.
		if !samePeerUID(conn) {
			conn.Close()
			continue
		}
		go s.serveConn(ctx, conn)
	}
}

func (s *Server) serveConn(ctx context.Context, conn net.Conn) {
	c := &client{conn: conn, out: make(chan []byte, 256)}
	s.mu.Lock()
	s.clients[c] = struct{}{}
	s.mu.Unlock()
	defer func() {
		s.mu.Lock()
		delete(s.clients, c)
		s.mu.Unlock()
		conn.Close()
	}()

	go func() {
		w := bufio.NewWriter(conn)
		for msg := range c.out {
			_, _ = w.Write(append(msg, '\n'))
			if len(c.out) == 0 {
				_ = w.Flush()
			}
		}
	}()
	defer close(c.out)

	sc := bufio.NewScanner(conn)
	sc.Buffer(make([]byte, 64*1024), 4*1024*1024)
	for sc.Scan() {
		var req Request
		if err := json.Unmarshal(sc.Bytes(), &req); err != nil {
			s.reply(c, response{JSONRPC: "2.0", ID: json.RawMessage("null"), Error: &rpcError{-32700, "JSON inválido"}})
			continue
		}
		s.mu.RLock()
		h, ok := s.handlers[req.Method]
		s.mu.RUnlock()
		if !ok {
			s.reply(c, response{JSONRPC: "2.0", ID: req.ID, Error: &rpcError{-32601, "método desconocido: " + req.Method}})
			continue
		}
		go func(req Request) {
			res, err := h(ctx, req.Params)
			if len(req.ID) == 0 {
				return // notificación del cliente: sin respuesta
			}
			resp := response{JSONRPC: "2.0", ID: req.ID, Result: res}
			if err != nil {
				resp.Result = nil
				resp.Error = &rpcError{-32000, err.Error()}
			}
			s.reply(c, resp)
		}(req)
	}
}

func (s *Server) reply(c *client, r response) {
	b, err := json.Marshal(r)
	if err != nil {
		log.Printf("ipc: %v", err)
		return
	}
	defer func() { _ = recover() }() // cliente cerrado mientras respondíamos
	c.out <- b
}

// Notify difunde una notificación a todas las UIs conectadas.
func (s *Server) Notify(method string, params json.RawMessage) {
	b, err := json.Marshal(notification{JSONRPC: "2.0", Method: method, Params: params})
	if err != nil {
		return
	}
	s.mu.RLock()
	cs := make([]*client, 0, len(s.clients))
	for c := range s.clients {
		cs = append(cs, c)
	}
	s.mu.RUnlock()
	for _, c := range cs {
		s.send(c, b, method)
	}
}

// notifyWait: cuánto se espera a una UI saturada antes de descartar un aviso. Antes se descartaba
// al momento y se perdían trozos de terminal o mensajes de vistas web (p. ej. la base de datos
// que manda SQLite Viewer); esperando, quien avisa se frena hasta que la UI se pone al día.
var notifyWait = 10 * time.Second

func (s *Server) send(c *client, b []byte, method string) {
	defer func() { _ = recover() }() // cliente cerrado (canal cerrado): nada que esperar
	select {
	case c.out <- b:
		return
	default:
	}
	t := time.NewTimer(notifyWait)
	defer t.Stop()
	select {
	case c.out <- b:
	case <-t.C:
		log.Printf("ipc: la UI lleva %v sin leer; descarto %s", notifyWait, method)
	}
}

// Decode es un atajo para los handlers.
func Decode[T any](params json.RawMessage) (T, error) {
	var v T
	if len(params) == 0 {
		return v, errors.New("faltan parámetros")
	}
	err := json.Unmarshal(params, &v)
	return v, err
}

func samePeerUID(c net.Conn) bool {
	uc, ok := c.(*net.UnixConn)
	if !ok {
		return false
	}
	raw, err := uc.SyscallConn()
	if err != nil {
		return false
	}
	var cred *syscall.Ucred
	var cerr error
	if err := raw.Control(func(fd uintptr) {
		cred, cerr = syscall.GetsockoptUcred(int(fd), syscall.SOL_SOCKET, syscall.SO_PEERCRED)
	}); err != nil || cerr != nil || cred == nil {
		return false
	}
	return int(cred.Uid) == os.Getuid()
}
