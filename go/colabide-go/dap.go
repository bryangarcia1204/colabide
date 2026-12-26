package main

// Depurador como el de VS Code: cliente del Debug Adapter Protocol (DAP) por stdio (o por TCP,
// para «dlv dap»), con mensajes JSON precedidos de la cabecera Content-Length.
//
// Ciclo: initialize → launch/attach (sin esperar) → evento initialized → setBreakpoints de cada
// archivo → setExceptionBreakpoints → configurationDone → respuesta de launch. Al pararse
// (evento stopped) se piden hilos, pila, ámbitos y variables del primer ámbito, y la UI recibe
// todo junto en «debug_stopped»; lo demás (variables hijas, otros marcos) se pide al expandir.
//
// Adaptadores: los que declaran las extensiones instaladas (contributes.debuggers con program)
// y los del sistema si están en el PATH (debugpy, dlv dap, lldb-dap/lldb-vscode, gdb). No se
// instala nada: si falta, se dice qué instalar. La configuración sale de .vscode/launch.json
// (daplaunch.go) o, sin él, de una por defecto según el lenguaje del archivo activo.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

// ---------------- mensajes con cabecera Content-Length ----------------

const dapMaxMsg = 64 << 20

// readDAP lee un mensaje: cabeceras hasta una línea vacía y luego Content-Length bytes.
func readDAP(br *bufio.Reader) ([]byte, error) {
	n := -1
	for {
		line, err := br.ReadString('\n')
		if err != nil {
			return nil, err
		}
		line = strings.TrimRight(line, "\r\n")
		if line == "" {
			if n >= 0 {
				break
			}
			continue // líneas vacías sueltas entre mensajes
		}
		k, v, ok := strings.Cut(line, ":")
		if ok && strings.EqualFold(strings.TrimSpace(k), "Content-Length") {
			n, err = strconv.Atoi(strings.TrimSpace(v))
			if err != nil || n < 0 || n > dapMaxMsg {
				return nil, fmt.Errorf("DAP: Content-Length no válido: %q", v)
			}
		}
	}
	b := make([]byte, n)
	_, err := io.ReadFull(br, b)
	return b, err
}

// writeDAP escribe un mensaje de una sola vez (cabecera y cuerpo juntos).
func writeDAP(w io.Writer, body []byte) error {
	buf := make([]byte, 0, len(body)+32)
	buf = append(buf, "Content-Length: "...)
	buf = strconv.AppendInt(buf, int64(len(body)), 10)
	buf = append(buf, "\r\n\r\n"...)
	buf = append(buf, body...)
	_, err := w.Write(buf)
	return err
}

type dapMsg struct {
	Seq        int             `json:"seq"`
	Type       string          `json:"type"`
	Command    string          `json:"command,omitempty"`
	Arguments  json.RawMessage `json:"arguments,omitempty"`
	RequestSeq int             `json:"request_seq,omitempty"`
	Success    bool            `json:"success,omitempty"`
	Message    string          `json:"message,omitempty"`
	Event      string          `json:"event,omitempty"`
	Body       json.RawMessage `json:"body,omitempty"`
}

// dapErr: el mensaje de error de una respuesta (message o body.error.format con sus variables).
func dapErr(cmd string, m dapMsg) error {
	msg := m.Message
	var b struct {
		Error *struct {
			Format    string            `json:"format"`
			Variables map[string]string `json:"variables"`
		} `json:"error"`
	}
	if json.Unmarshal(m.Body, &b) == nil && b.Error != nil && b.Error.Format != "" {
		msg = b.Error.Format
		for k, v := range b.Error.Variables {
			msg = strings.ReplaceAll(msg, "{"+k+"}", v)
		}
	}
	if msg == "" {
		msg = "el adaptador respondió con un error"
	}
	return fmt.Errorf("%s: %s", cmd, msg)
}

// ---------------- cliente: peticiones, respuestas, eventos y peticiones inversas ----------------

type dapClient struct {
	w         io.WriteCloser
	wmu       sync.Mutex
	mu        sync.Mutex
	seq       int
	pending   map[int]chan dapMsg
	done      chan struct{}
	doneOnce  sync.Once
	err       error
	onEvent   func(dapMsg)              // en orden de llegada, desde el lector
	onRequest func(dapMsg) (any, error) // runInTerminal…
}

func newDAPClient(r io.Reader, w io.WriteCloser, onEvent func(dapMsg), onRequest func(dapMsg) (any, error)) *dapClient {
	c := &dapClient{w: w, pending: map[int]chan dapMsg{}, done: make(chan struct{}), onEvent: onEvent, onRequest: onRequest}
	go c.loop(r)
	return c
}

func (c *dapClient) loop(r io.Reader) {
	br := bufio.NewReaderSize(r, 64*1024)
	for {
		b, err := readDAP(br)
		if err != nil {
			c.fail(err)
			return
		}
		var m dapMsg
		if json.Unmarshal(b, &m) != nil {
			continue
		}
		switch m.Type {
		case "response":
			c.mu.Lock()
			ch := c.pending[m.RequestSeq]
			delete(c.pending, m.RequestSeq)
			c.mu.Unlock()
			if ch != nil {
				ch <- m
			}
		case "event":
			if c.onEvent != nil {
				c.onEvent(m)
			}
		case "request":
			go c.answer(m)
		}
	}
}

func (c *dapClient) fail(err error) {
	c.doneOnce.Do(func() {
		c.mu.Lock()
		if err == nil || errors.Is(err, io.EOF) {
			err = errors.New("el adaptador de depuración se cerró")
		}
		c.err = err
		c.mu.Unlock()
		close(c.done)
	})
}

func (c *dapClient) close() {
	c.wmu.Lock()
	_ = c.w.Close()
	c.wmu.Unlock()
}

func (c *dapClient) nextSeq() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.seq++
	return c.seq
}

func (c *dapClient) send(v any) error {
	b, err := json.Marshal(v)
	if err != nil {
		return err
	}
	c.wmu.Lock()
	defer c.wmu.Unlock()
	return writeDAP(c.w, b)
}

// request manda una petición y espera su respuesta (o el cierre del adaptador, o ctx).
func (c *dapClient) request(ctx context.Context, cmd string, args any) (json.RawMessage, error) {
	wait, err := c.start(cmd, args)
	if err != nil {
		return nil, err
	}
	return wait(ctx)
}

// start escribe la petición ya (el orden de envío queda fijado) y devuelve con qué esperar la respuesta.
func (c *dapClient) start(cmd string, args any) (func(context.Context) (json.RawMessage, error), error) {
	ch := make(chan dapMsg, 1)
	c.mu.Lock()
	if c.err != nil {
		err := c.err
		c.mu.Unlock()
		return nil, err
	}
	c.seq++
	seq := c.seq
	c.pending[seq] = ch
	c.mu.Unlock()
	msg := map[string]any{"seq": seq, "type": "request", "command": cmd}
	if args != nil {
		msg["arguments"] = args
	}
	if err := c.send(msg); err != nil {
		c.mu.Lock()
		delete(c.pending, seq)
		c.mu.Unlock()
		return nil, fmt.Errorf("%s: %w", cmd, err)
	}
	return func(ctx context.Context) (json.RawMessage, error) { return c.wait(ctx, cmd, seq, ch) }, nil
}

func (c *dapClient) wait(ctx context.Context, cmd string, seq int, ch chan dapMsg) (json.RawMessage, error) {
	select {
	case m := <-ch:
		if !m.Success {
			return m.Body, dapErr(cmd, m)
		}
		return m.Body, nil
	case <-c.done:
		c.mu.Lock()
		err := c.err
		c.mu.Unlock()
		return nil, fmt.Errorf("%s: %w", cmd, err)
	case <-ctx.Done():
		c.mu.Lock()
		delete(c.pending, seq)
		c.mu.Unlock()
		return nil, fmt.Errorf("%s: el adaptador no responde (%w)", cmd, ctx.Err())
	}
}

// answer responde a una petición del adaptador (runInTerminal, startDebugging…).
func (c *dapClient) answer(m dapMsg) {
	var res any
	err := fmt.Errorf("ColabIDE no admite «%s»", m.Command)
	if c.onRequest != nil {
		res, err = c.onRequest(m)
	}
	resp := map[string]any{"seq": c.nextSeq(), "type": "response", "request_seq": m.Seq, "command": m.Command, "success": err == nil}
	if err != nil {
		resp["message"] = err.Error()
	} else if res != nil {
		resp["body"] = res
	}
	_ = c.send(resp)
}

// ---------------- salida del programa, agrupada para no saturar la UI ----------------

type dapSeg struct {
	Cat  string `json:"cat"`
	Text string `json:"text"`
}

// dapOut junta la salida y la manda cada 80 ms; si un programa escribe sin parar, lo que pase
// de 64 KB por envío se omite (y se dice cuánto).
type dapOut struct {
	mu      sync.Mutex
	segs    []*strings.Builder
	cats    []string
	size    int
	dropped int
	timer   *time.Timer
	notify  func(string, any)
}

const dapOutMax = 64 << 10

func (o *dapOut) add(cat, text string) {
	if text == "" || o.notify == nil {
		return
	}
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.size+len(text) > dapOutMax {
		o.dropped += len(text)
	} else {
		if n := len(o.cats); n > 0 && o.cats[n-1] == cat {
			o.segs[n-1].WriteString(text)
		} else {
			b := &strings.Builder{}
			b.WriteString(text)
			o.segs = append(o.segs, b)
			o.cats = append(o.cats, cat)
		}
		o.size += len(text)
	}
	if o.timer == nil {
		o.timer = time.AfterFunc(80*time.Millisecond, o.flush)
	}
}

func (o *dapOut) flush() {
	o.mu.Lock()
	segs := make([]dapSeg, 0, len(o.segs)+1)
	for i, b := range o.segs {
		segs = append(segs, dapSeg{Cat: o.cats[i], Text: b.String()})
	}
	if o.dropped > 0 {
		segs = append(segs, dapSeg{Cat: "console", Text: fmt.Sprintf("… (%d bytes de salida omitidos: el programa escribe más deprisa de lo que se puede mostrar)\n", o.dropped)})
	}
	o.segs, o.cats, o.size, o.dropped = nil, nil, 0, 0
	if o.timer != nil {
		o.timer.Stop()
		o.timer = nil
	}
	notify := o.notify
	o.mu.Unlock()
	if len(segs) > 0 && notify != nil {
		notify("debug_output", map[string]any{"segs": segs})
	}
}

// ---------------- sesión de depuración ----------------

type dapCaps struct {
	SupportsConfigurationDoneRequest bool `json:"supportsConfigurationDoneRequest"`
	SupportsTerminateRequest         bool `json:"supportsTerminateRequest"`
	SupportsRestartRequest           bool `json:"supportsRestartRequest"`
	ExceptionBreakpointFilters       []struct {
		Filter  string `json:"filter"`
		Default bool   `json:"default"`
	} `json:"exceptionBreakpointFilters"`
}

type dapThread struct {
	ID   int    `json:"id"`
	Name string `json:"name"`
}

// dapFrame: un marco de la pila para la UI. Path es relativo al proyecto si está dentro (así lo
// abre el editor); Offset es el byte donde empieza la línea en el archivo.
type dapFrame struct {
	ID     int    `json:"id"`
	Name   string `json:"name"`
	Path   string `json:"path"`
	Abs    string `json:"abs"`
	Line   int    `json:"line"`
	Column int    `json:"column"`
	Offset int    `json:"offset"`
}

type dapScope struct {
	Name      string `json:"name"`
	Ref       int    `json:"ref"`
	Expensive bool   `json:"expensive"`
}

type dapVar struct {
	Name  string `json:"name"`
	Value string `json:"value"`
	Type  string `json:"type,omitempty"`
	Ref   int    `json:"ref"`
}

type dapBP struct {
	ID       int    `json:"id,omitempty"`
	Line     int    `json:"line"`
	Verified bool   `json:"verified"`
	Message  string `json:"message,omitempty"`
}

type dapSession struct {
	root    string
	name    string
	request string // launch | attach
	notify  func(string, any)
	c       *dapClient
	kill    func() // cierra el adaptador (proceso o conexión)
	onEnd   func() // el gestor la olvida
	out     *dapOut

	mu     sync.Mutex
	state  string // starting | running | stopped | ended
	thread int
	frame  int
	caps   dapCaps
	last   map[string]any   // última parada (para una UI que se abre después)
	disc   bool             // ya se mandó disconnect
	procs  []*exec.Cmd      // lanzados con runInTerminal
	bpAt   map[int]dapBPLoc // id del punto (según el adaptador) → dónde está

	initialized chan struct{}
	initOnce    sync.Once
	ended       chan struct{}
	endOnce     sync.Once
	events      chan dapMsg
}

// newDAPSession conecta con un adaptador ya arrancado (r/w son su salida y su entrada).
func newDAPSession(root, name, request string, notify func(string, any), out *dapOut, r io.Reader, w io.WriteCloser, kill func()) *dapSession {
	if out == nil {
		out = &dapOut{notify: notify}
	}
	s := &dapSession{root: root, name: name, request: request, notify: notify, out: out, kill: kill, state: "starting",
		initialized: make(chan struct{}), ended: make(chan struct{}), events: make(chan dapMsg, 512)}
	s.c = newDAPClient(r, w, func(m dapMsg) {
		select {
		case s.events <- m:
		case <-s.ended:
		}
	}, s.reverse)
	go s.eventLoop()
	go func() {
		<-s.c.done
		// Detrás de los eventos que ya estaban en cola (la última salida, terminated…).
		select {
		case s.events <- dapMsg{Type: "event", Event: "_closed"}:
		case <-s.ended:
		}
	}()
	return s
}

func (s *dapSession) eventLoop() {
	for {
		select {
		case m := <-s.events:
			s.handle(m)
		case <-s.ended:
			for {
				select {
				case m := <-s.events:
					if m.Event == "output" {
						s.onOutput(m.Body)
					}
				default:
					s.out.flush()
					return
				}
			}
		}
	}
}

func (s *dapSession) handle(m dapMsg) {
	switch m.Event {
	case "initialized":
		s.initOnce.Do(func() { close(s.initialized) })
	case "stopped":
		s.onStopped(m.Body)
	case "continued":
		s.setRunning()
	case "output":
		s.onOutput(m.Body)
	case "exited":
		var b struct {
			ExitCode int `json:"exitCode"`
		}
		_ = json.Unmarshal(m.Body, &b)
		s.out.add("console", fmt.Sprintf("El programa terminó (código %d).\n", b.ExitCode))
	case "terminated":
		s.end("la sesión de depuración terminó")
	case "breakpoint":
		var b struct {
			Reason     string `json:"reason"`
			Breakpoint struct {
				ID       int    `json:"id"`
				Verified bool   `json:"verified"`
				Line     int    `json:"line"`
				Message  string `json:"message"`
				Source   struct {
					Path string `json:"path"`
				} `json:"source"`
			} `json:"breakpoint"`
		}
		if json.Unmarshal(m.Body, &b) != nil {
			break
		}
		// Sin ruta (gdb al resolver un punto pendiente), se reconoce por su id.
		path, line := "", b.Breakpoint.Line
		if b.Breakpoint.Source.Path != "" {
			path = s.rel(b.Breakpoint.Source.Path)
		}
		s.mu.Lock()
		if at, ok := s.bpAt[b.Breakpoint.ID]; ok && b.Breakpoint.ID != 0 {
			if path == "" {
				path = at.Path
			}
			if line <= 0 {
				line = at.Line
			}
		}
		s.mu.Unlock()
		if path != "" && line > 0 {
			s.notify("debug_breakpoint", map[string]any{"path": path, "line": line, "verified": b.Breakpoint.Verified, "reason": b.Reason})
		}
	case "capabilities":
		var b struct {
			Capabilities json.RawMessage `json:"capabilities"`
		}
		if json.Unmarshal(m.Body, &b) == nil && len(b.Capabilities) > 0 {
			s.mu.Lock()
			_ = json.Unmarshal(b.Capabilities, &s.caps)
			s.mu.Unlock()
		}
	case "_closed":
		s.end("el adaptador de depuración se cerró")
	}
}

// reverse: peticiones del adaptador. runInTerminal se hace aquí mismo, con la salida en la
// consola de depuración (así funcionan las configuraciones con "console": "integratedTerminal").
func (s *dapSession) reverse(m dapMsg) (any, error) {
	if m.Command != "runInTerminal" {
		return nil, fmt.Errorf("ColabIDE no admite «%s» todavía", m.Command)
	}
	var a struct {
		Cwd  string             `json:"cwd"`
		Args []string           `json:"args"`
		Env  map[string]*string `json:"env"`
	}
	if err := json.Unmarshal(m.Arguments, &a); err != nil || len(a.Args) == 0 {
		return nil, errors.New("runInTerminal sin programa")
	}
	cmd := exec.Command(a.Args[0], a.Args[1:]...)
	cmd.Dir = a.Cwd
	env := os.Environ()
	for k, v := range a.Env {
		if v == nil {
			continue
		}
		env = append(env, k+"="+*v)
	}
	cmd.Env = env
	cmd.Stdout = dapWriter{s.out, "stdout"}
	cmd.Stderr = dapWriter{s.out, "stderr"}
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	s.mu.Lock()
	s.procs = append(s.procs, cmd)
	s.mu.Unlock()
	go func() { _ = cmd.Wait() }()
	return map[string]any{"processId": cmd.Process.Pid}, nil
}

// dapWriter manda lo escrito a la consola de depuración.
type dapWriter struct {
	o   *dapOut
	cat string
}

func (w dapWriter) Write(p []byte) (int, error) {
	w.o.add(w.cat, string(p))
	return len(p), nil
}

func (s *dapSession) onOutput(body json.RawMessage) {
	var b struct {
		Category string `json:"category"`
		Output   string `json:"output"`
	}
	if json.Unmarshal(body, &b) != nil || b.Category == "telemetry" {
		return
	}
	cat := b.Category
	if cat == "" || cat == "important" {
		cat = "console"
	}
	s.out.add(cat, dapQuiet(b.Output))
}

// dapBPLoc: dónde está un punto de interrupción (ruta como la usa el editor, línea desde 1).
type dapBPLoc struct {
	Path string
	Line int
}

// reDapPending: avisos de gdb al poner un punto antes de cargar el programa («No source file
// named …» y «Breakpoint N (…) pending.»). No son errores: el punto se resuelve solo al cargar,
// y la UI ya muestra una línea atenuada con los pendientes.
var reDapPending = regexp.MustCompile(`^\W*(No source file named .*\.|Breakpoint \d+ \(.*\) pending\.)\s*$`)

// dapQuiet quita esas líneas de la salida.
func dapQuiet(text string) string {
	if !strings.Contains(text, "No source file named") && !strings.Contains(text, "pending.") {
		return text
	}
	lines := strings.SplitAfter(text, "\n")
	out := lines[:0]
	for _, l := range lines {
		if !reDapPending.MatchString(strings.TrimRight(l, "\r\n")) {
			out = append(out, l)
		}
	}
	return strings.Join(out, "")
}

func (s *dapSession) getState() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.state
}

func (s *dapSession) getCaps() dapCaps {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.caps
}

func (s *dapSession) isReady() bool {
	select {
	case <-s.initialized:
	default:
		return false
	}
	return s.getState() != "ended"
}

func (s *dapSession) setRunning() {
	s.mu.Lock()
	if s.state == "ended" {
		s.mu.Unlock()
		return
	}
	s.state = "running"
	s.last = nil
	s.mu.Unlock()
	s.notify("debug_state", map[string]any{"state": "running", "name": s.name})
}

// rel: ruta relativa al proyecto si el archivo está dentro (la que usa el editor).
func (s *dapSession) rel(p string) string {
	if p == "" || s.root == "" {
		return p
	}
	for _, root := range []string{s.root, dapRealPath(s.root)} {
		r, err := filepath.Rel(root, p)
		if err == nil && r != ".." && !strings.HasPrefix(r, ".."+string(filepath.Separator)) {
			return filepath.ToSlash(r)
		}
	}
	return p
}

func (s *dapSession) onStopped(body json.RawMessage) {
	var b struct {
		Reason      string `json:"reason"`
		Description string `json:"description"`
		Text        string `json:"text"`
		ThreadID    int    `json:"threadId"`
	}
	_ = json.Unmarshal(body, &b)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	threads, _ := s.threads(ctx)
	tid := b.ThreadID
	if tid == 0 && len(threads) > 0 {
		tid = threads[0].ID
	}
	frames, err := s.stack(ctx, tid)
	payload := map[string]any{"reason": b.Reason, "description": b.Description, "text": b.Text, "thread_id": tid, "threads": threads, "frames": frames}
	if err != nil {
		payload["error"] = err.Error()
	}
	frame := 0
	if len(frames) > 0 {
		frame = frames[0].ID
		scopes, vars, err := s.scopesAndVars(ctx, frame)
		payload["frame_id"], payload["scopes"], payload["vars"] = frame, scopes, vars
		if err != nil {
			payload["vars_error"] = err.Error()
		}
	}
	s.mu.Lock()
	if s.state == "ended" {
		s.mu.Unlock()
		return
	}
	s.state, s.thread, s.frame, s.last = "stopped", tid, frame, payload
	s.mu.Unlock()
	s.out.flush() // la salida de antes de pararse va antes que la parada
	s.notify("debug_stopped", payload)
}

func (s *dapSession) threads(ctx context.Context) ([]dapThread, error) {
	body, err := s.c.request(ctx, "threads", nil)
	if err != nil {
		return nil, err
	}
	var r struct {
		Threads []dapThread `json:"threads"`
	}
	_ = json.Unmarshal(body, &r)
	return r.Threads, nil
}

func (s *dapSession) stack(ctx context.Context, thread int) ([]dapFrame, error) {
	body, err := s.c.request(ctx, "stackTrace", map[string]any{"threadId": thread, "startFrame": 0, "levels": 64})
	if err != nil {
		return nil, err
	}
	var r struct {
		StackFrames []struct {
			ID     int    `json:"id"`
			Name   string `json:"name"`
			Line   int    `json:"line"`
			Column int    `json:"column"`
			Source *struct {
				Path string `json:"path"`
				Name string `json:"name"`
			} `json:"source"`
		} `json:"stackFrames"`
	}
	if err := json.Unmarshal(body, &r); err != nil {
		return nil, err
	}
	offsets := map[string][]int{} // archivo → inicio de cada línea (se lee una vez)
	out := make([]dapFrame, 0, len(r.StackFrames))
	for _, f := range r.StackFrames {
		fr := dapFrame{ID: f.ID, Name: f.Name, Line: f.Line, Column: f.Column, Offset: -1}
		if f.Source != nil && f.Source.Path != "" {
			fr.Abs = f.Source.Path
			fr.Path = s.rel(f.Source.Path)
			starts, ok := offsets[fr.Abs]
			if !ok {
				starts = dapLineStarts(fr.Abs)
				offsets[fr.Abs] = starts
			}
			if f.Line >= 1 && f.Line <= len(starts) {
				fr.Offset = starts[f.Line-1]
			}
		}
		out = append(out, fr)
	}
	return out, nil
}

// dapRealPath: la ruta sin enlaces simbólicos (hay adaptadores que dan la ruta real del archivo).
func dapRealPath(p string) string {
	if r, err := filepath.EvalSymlinks(p); err == nil {
		return r
	}
	return p
}

// dapLineStarts: byte donde empieza cada línea del archivo (nil si no se puede leer o es enorme).
func dapLineStarts(path string) []int {
	st, err := os.Stat(path)
	if err != nil || st.Size() > 32<<20 {
		return nil
	}
	b, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	starts := []int{0}
	for i, c := range b {
		if c == '\n' {
			starts = append(starts, i+1)
		}
	}
	return starts
}

func (s *dapSession) scopesAndVars(ctx context.Context, frame int) ([]dapScope, []dapVar, error) {
	body, err := s.c.request(ctx, "scopes", map[string]any{"frameId": frame})
	if err != nil {
		return nil, nil, err
	}
	var r struct {
		Scopes []struct {
			Name      string `json:"name"`
			Ref       int    `json:"variablesReference"`
			Expensive bool   `json:"expensive"`
		} `json:"scopes"`
	}
	_ = json.Unmarshal(body, &r)
	scopes := make([]dapScope, 0, len(r.Scopes))
	for _, sc := range r.Scopes {
		scopes = append(scopes, dapScope{Name: sc.Name, Ref: sc.Ref, Expensive: sc.Expensive})
	}
	for _, sc := range scopes {
		if !sc.Expensive && sc.Ref > 0 {
			vars, err := s.variables(ctx, sc.Ref)
			return scopes, vars, err
		}
	}
	return scopes, nil, nil
}

func (s *dapSession) variables(ctx context.Context, ref int) ([]dapVar, error) {
	body, err := s.c.request(ctx, "variables", map[string]any{"variablesReference": ref})
	if err != nil {
		return nil, err
	}
	var r struct {
		Variables []struct {
			Name  string `json:"name"`
			Value string `json:"value"`
			Type  string `json:"type"`
			Ref   int    `json:"variablesReference"`
		} `json:"variables"`
	}
	_ = json.Unmarshal(body, &r)
	out := make([]dapVar, 0, len(r.Variables))
	for i, v := range r.Variables {
		if i >= 1000 {
			break // nadie lee más de mil: la UI no se atasca con listas enormes
		}
		val := v.Value
		if len(val) > 2000 {
			val = val[:2000] + "…"
		}
		out = append(out, dapVar{Name: v.Name, Value: val, Type: v.Type, Ref: v.Ref})
	}
	return out, nil
}

// setBreakpoints manda todos los puntos de un archivo (DAP siempre los sustituye por archivo).
func (s *dapSession) setBreakpoints(ctx context.Context, abs string, lines []int) ([]dapBP, error) {
	bps := make([]map[string]any, 0, len(lines))
	for _, l := range lines {
		bps = append(bps, map[string]any{"line": l})
	}
	body, err := s.c.request(ctx, "setBreakpoints", map[string]any{
		"source":      map[string]any{"path": abs, "name": filepath.Base(abs)},
		"breakpoints": bps,
		"lines":       lines,
	})
	if err != nil {
		return nil, err
	}
	var r struct {
		Breakpoints []dapBP `json:"breakpoints"`
	}
	_ = json.Unmarshal(body, &r)
	for i := range r.Breakpoints {
		if r.Breakpoints[i].Line == 0 && i < len(lines) {
			r.Breakpoints[i].Line = lines[i]
		}
	}
	return r.Breakpoints, nil
}

// sendBreakpoints: setBreakpoints y aviso a la UI con las líneas que de verdad quedaron.
func (s *dapSession) sendBreakpoints(ctx context.Context, abs string, lines []int) ([]dapBP, error) {
	res, err := s.setBreakpoints(ctx, abs, lines)
	if err != nil {
		s.out.add("stderr", fmt.Sprintf("No se pudieron poner los puntos de interrupción en %s: %v\n", s.rel(abs), err))
		return nil, err
	}
	// Los no confirmados (gdb: «pending» hasta cargar el programa) los agrupa la UI en una sola
	// línea atenuada; aquí sólo se apunta cada id para reconocer el evento breakpoint posterior.
	s.mu.Lock()
	if s.bpAt == nil {
		s.bpAt = map[int]dapBPLoc{}
	}
	for _, b := range res {
		if b.ID != 0 {
			s.bpAt[b.ID] = dapBPLoc{Path: s.rel(abs), Line: b.Line}
		}
	}
	s.mu.Unlock()
	s.notify("debug_breakpoints", map[string]any{"path": s.rel(abs), "requested": lines, "result": res})
	return res, nil
}

// begin hace el arranque completo: initialize, launch/attach, puntos y configurationDone.
func (s *dapSession) begin(ctx context.Context, adapterID string, cfg map[string]any, bps map[string][]int) error {
	body, err := s.c.request(ctx, "initialize", map[string]any{
		"clientID": "colabide", "clientName": "ColabIDE", "adapterID": adapterID, "locale": "es",
		"pathFormat": "path", "linesStartAt1": true, "columnsStartAt1": true,
		"supportsVariableType": true, "supportsVariablePaging": false, "supportsRunInTerminalRequest": true,
		"supportsProgressReporting": false, "supportsInvalidatedEvent": false, "supportsStartDebuggingRequest": false,
	})
	if err != nil {
		return err
	}
	s.mu.Lock()
	_ = json.Unmarshal(body, &s.caps)
	caps := s.caps
	s.mu.Unlock()
	// La respuesta de launch puede llegar después de configurationDone (debugpy): no se espera.
	// launch se escribe antes de mirar «initialized»: así va siempre antes que los puntos de
	// interrupción (como VS Code), aunque el adaptador mande «initialized» enseguida.
	launch := make(chan error, 2)
	waitLaunch, err := s.c.start(s.request, cfg)
	if err != nil {
		return err
	}
	go func() {
		_, err := waitLaunch(ctx)
		launch <- err
	}()
	select {
	case <-s.initialized:
	case err := <-launch:
		if err != nil {
			return err
		}
		launch <- nil // se vuelve a leer abajo
		select {
		case <-s.initialized:
		case <-time.After(5 * time.Second): // hay adaptadores que no lo mandan nunca
		case <-s.ended:
			return errors.New("el adaptador se cerró al arrancar")
		}
	case <-s.ended:
		return errors.New("el adaptador se cerró al arrancar")
	case <-ctx.Done():
		return fmt.Errorf("el adaptador no terminó de arrancar (%w)", ctx.Err())
	}
	files := make([]string, 0, len(bps))
	for f := range bps {
		files = append(files, f)
	}
	sort.Strings(files)
	for _, f := range files {
		if len(bps[f]) > 0 {
			_, _ = s.sendBreakpoints(ctx, f, bps[f])
		}
	}
	filters := []string{}
	for _, f := range caps.ExceptionBreakpointFilters {
		if f.Default {
			filters = append(filters, f.Filter)
		}
	}
	_, _ = s.c.request(ctx, "setExceptionBreakpoints", map[string]any{"filters": filters})
	if caps.SupportsConfigurationDoneRequest {
		if _, err := s.c.request(ctx, "configurationDone", map[string]any{}); err != nil {
			return err
		}
	}
	select {
	case err := <-launch:
		if err != nil {
			return err
		}
	case <-s.ended:
		return nil // terminó enseguida (programa muy corto): no es un fallo
	case <-ctx.Done():
		return fmt.Errorf("el adaptador no respondió a %s (%w)", s.request, ctx.Err())
	}
	s.mu.Lock()
	starting := s.state == "starting"
	s.mu.Unlock()
	if starting {
		s.setRunning()
	}
	return nil
}

// step: continue | next | stepIn | stepOut | pause sobre el hilo parado (o el indicado).
func (s *dapSession) step(cmd string, thread int) error {
	s.mu.Lock()
	if thread == 0 {
		thread = s.thread
	}
	prev := s.state
	last := s.last
	s.mu.Unlock()
	if prev == "ended" {
		return errors.New("la sesión de depuración ya terminó")
	}
	if cmd != "pause" {
		if prev != "stopped" {
			return errors.New("el programa no está parado")
		}
		// Antes de mandarla: así el «stopped» siguiente nunca llega antes que este «running».
		s.setRunning()
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	args := map[string]any{"threadId": thread}
	if cmd == "continue" {
		args["singleThread"] = false
	}
	if _, err := s.c.request(ctx, cmd, args); err != nil {
		if cmd != "pause" && last != nil {
			s.mu.Lock()
			if s.state == "running" {
				s.state, s.last = "stopped", last
			}
			s.mu.Unlock()
			s.notify("debug_stopped", last)
		}
		return err
	}
	return nil
}

func (s *dapSession) evaluate(expr string, frame int) (map[string]any, error) {
	s.mu.Lock()
	if frame == 0 && s.state == "stopped" {
		frame = s.frame
	}
	s.mu.Unlock()
	args := map[string]any{"expression": expr, "context": "repl"}
	if frame != 0 {
		args["frameId"] = frame
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	body, err := s.c.request(ctx, "evaluate", args)
	if err != nil {
		return nil, err
	}
	var r struct {
		Result string `json:"result"`
		Type   string `json:"type"`
		Ref    int    `json:"variablesReference"`
	}
	_ = json.Unmarshal(body, &r)
	return map[string]any{"result": r.Result, "type": r.Type, "ref": r.Ref}, nil
}

// stop: terminate (si lo admite y lo lanzamos nosotros) y disconnect; si no se va, se cierra.
func (s *dapSession) stop() {
	if s.getState() == "ended" {
		return
	}
	if s.request == "launch" && s.getCaps().SupportsTerminateRequest {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		_, err := s.c.request(ctx, "terminate", map[string]any{})
		cancel()
		if err == nil {
			select {
			case <-s.ended:
				return
			case <-time.After(3 * time.Second):
			}
		}
	}
	s.disconnect()
	s.end("depuración parada")
}

func (s *dapSession) disconnect() {
	s.mu.Lock()
	done := s.disc
	s.disc = true
	s.mu.Unlock()
	if done {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	_, _ = s.c.request(ctx, "disconnect", map[string]any{"restart": false, "terminateDebuggee": s.request == "launch"})
}

// end cierra la sesión una sola vez y avisa a la UI.
func (s *dapSession) end(reason string) {
	s.endOnce.Do(func() {
		s.mu.Lock()
		s.state = "ended"
		procs := s.procs
		s.mu.Unlock()
		close(s.ended)
		if s.onEnd != nil {
			s.onEnd()
		}
		go func() {
			s.disconnect() // DAP pide disconnect también tras «terminated»
			s.c.close()
			for _, p := range procs {
				if p.Process != nil {
					_ = syscall.Kill(-p.Process.Pid, syscall.SIGKILL)
				}
			}
			if s.kill != nil {
				s.kill()
			}
		}()
		s.out.flush()
		s.notify("debug_state", map[string]any{"state": "ended", "message": reason, "name": s.name})
	})
}

// snapshot: el estado actual (para una UI que se conecta o abre la vista tarde).
func (s *dapSession) snapshot() map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	return map[string]any{"state": s.state, "name": s.name, "stopped": s.last}
}

// ---------------- arranque del adaptador ----------------

// dapAdapter: cómo lanzar un adaptador. TCP: anuncia «host:puerto» en su salida (dlv dap).
type dapAdapter struct {
	Name string
	Argv []string
	Env  []string
	Dir  string
	TCP  bool
}

var reDapListen = regexp.MustCompile(`((?:\d{1,3}\.){3}\d{1,3}|\[[0-9a-fA-F:]+\]|localhost):(\d{2,5})`)

// startDAPAdapter lanza el adaptador en su propio grupo de procesos (para cerrarlo con todo lo
// que lance) y devuelve con qué leerle y escribirle.
func startDAPAdapter(ad *dapAdapter, root string, out *dapOut) (io.Reader, io.WriteCloser, func(), error) {
	cmd := exec.Command(ad.Argv[0], ad.Argv[1:]...)
	cmd.Dir = root
	if ad.Dir != "" && root == "" {
		cmd.Dir = ad.Dir
	}
	cmd.Env = append(os.Environ(), ad.Env...)
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Stderr = dapWriter{out, "adapter"}
	var stdin io.WriteCloser
	var stdout io.ReadCloser
	var err error
	if !ad.TCP {
		if stdin, err = cmd.StdinPipe(); err != nil {
			return nil, nil, nil, err
		}
	}
	if stdout, err = cmd.StdoutPipe(); err != nil {
		return nil, nil, nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, nil, nil, fmt.Errorf("no pude lanzar %s: %w", ad.Name, err)
	}
	procDone := make(chan struct{})
	go func() {
		_ = cmd.Wait()
		close(procDone)
	}()
	pid := cmd.Process.Pid
	var conn net.Conn
	kill := func() {
		if conn != nil {
			_ = conn.Close()
		}
		select {
		case <-procDone:
		case <-time.After(1500 * time.Millisecond):
		}
		_ = syscall.Kill(-pid, syscall.SIGKILL) // lo que quede del grupo (el programa depurado)
	}
	if !ad.TCP {
		return stdout, stdin, kill, nil
	}
	// TCP: se espera la línea con la dirección y el resto de su salida va a la consola.
	addr := make(chan string, 1)
	go func() {
		sc := bufio.NewScanner(stdout)
		sent := false
		for sc.Scan() {
			line := sc.Text()
			if !sent {
				if m := reDapListen.FindStringSubmatch(line); m != nil {
					addr <- strings.Trim(m[1], "[]") + "|" + m[2]
					sent = true
					continue
				}
			}
			out.add("adapter", line+"\n")
		}
	}()
	select {
	case a := <-addr:
		host, port, _ := strings.Cut(a, "|")
		c, err := net.DialTimeout("tcp", net.JoinHostPort(host, port), 10*time.Second)
		if err != nil {
			kill()
			return nil, nil, nil, fmt.Errorf("no pude conectar con %s: %w", ad.Name, err)
		}
		conn = c
		return c, c, kill, nil
	case <-procDone:
		return nil, nil, nil, fmt.Errorf("%s se cerró sin decir dónde escucha", ad.Name)
	case <-time.After(30 * time.Second):
		kill()
		return nil, nil, nil, fmt.Errorf("%s no dijo dónde escucha", ad.Name)
	}
}
