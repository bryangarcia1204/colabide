package main

// Terminales: las locales (del propio usuario, sin aislar) y las de los invitados, que corren
// en el equipo del anfitrión con el permiso "terminal" y siempre aisladas (Landlock+seccomp,
// escritura sólo en el proyecto). Un invitado pide term.* a su Go; su Go lo reenvía al
// anfitrión por /room/app y el anfitrión le devuelve la salida con term.output.

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"os"
	"os/exec"
	"strings"
	"sync"
	"time"

	"colabide/go/bridge"
	"colabide/go/ipc"
	"colabide/go/session"
	"colabide/go/term"
)

type termSess struct {
	id    string
	pty   *term.PTY
	owner string // "" = local; si no, huella del invitado
	addr  string // dónde está el invitado
	shell bool   // shell interactiva (permiso terminal) u orden suelta (permiso execute)
	clean func() // al terminar (carpeta de la cárcel)
	mu    sync.Mutex

	// Control de flujo (como VS Code): la UI confirma lo que ya pintó; con más de termHigh bytes
	// sin confirmar se deja de leer hasta bajar de termLow. Lo que se escribe (Ctrl+C) va aparte.
	flow    bool
	fl      sync.Mutex
	unacked int
	lastAck time.Time
}

const (
	termHigh  = 100_000
	termLow   = 5_000
	termStall = 3 * time.Second // sin confirmaciones en ese tiempo: la UI no está; se sigue leyendo
)

func (s *termSess) addUnacked(n int) {
	s.fl.Lock()
	s.unacked += n
	s.fl.Unlock()
}

func (s *termSess) ack(n int) {
	s.fl.Lock()
	s.unacked = max(0, s.unacked-n)
	s.lastAck = time.Now()
	s.fl.Unlock()
}

// waitWindow: antes de leer, espera si la UI va atrasada.
func (s *termSess) waitWindow() {
	s.fl.Lock()
	over := s.unacked > termHigh
	s.fl.Unlock()
	if !over {
		return
	}
	start := time.Now()
	for {
		time.Sleep(5 * time.Millisecond)
		s.fl.Lock()
		last := s.lastAck
		if start.After(last) {
			last = start
		}
		stalled := time.Since(last) > termStall
		if stalled {
			s.unacked = 0
		}
		low := s.unacked < termLow
		s.fl.Unlock()
		if low || stalled {
			return
		}
	}
}

type terms struct {
	mu   sync.Mutex
	seq  int
	byID map[string]*termSess
}

var termMgr = terms{byID: map[string]*termSess{}}

type termOpen struct {
	Cols    int    `json:"cols"`
	Rows    int    `json:"rows"`
	Command string `json:"command"` // vacío: el shell; si no, una orden (permiso execute)
	Flow    bool   `json:"flow"`    // la UI confirma lo que pinta (term.ack): control de flujo
	// Sólo desde colabide-go (terminales de extensiones de VS Code), nunca desde la UI ni un invitado:
	Argv    []string     `json:"-"`
	Cwd     string       `json:"-"`
	Env     []string     `json:"-"`
	OnStart func(string) `json:"-"` // antes de mandar la primera salida (la UI ya tiene la pestaña)
}

type termIO struct {
	ID   string `json:"id"`
	Data string `json:"data"` // base64
	Cols int    `json:"cols"`
	Rows int    `json:"rows"`
	// term.ack: bytes de salida que la UI ya procesó
	Bytes int `json:"bytes"`
}

func shell() string {
	if s := os.Getenv("SHELL"); s != "" {
		return s
	}
	return "/bin/bash"
}

// startTerm lanza el proceso. owner != "" → aislado en el proyecto.
func (a *App) startTerm(p termOpen, owner, addr string, perms session.Permission) (string, error) {
	dir := a.projectFolder()
	var cmd *exec.Cmd
	cleanup := func() {}
	if owner != "" {
		// Invitado: en la cárcel (term/jail.go) con la política del anfitrión (guestterm.go).
		if dir == "" {
			return "", errors.New("no hay proyecto compartido")
		}
		argv := []string{"bash", "--noprofile", "--norc", "-i"}
		if p.Command != "" {
			argv = []string{"bash", "--noprofile", "--norc", "-c", p.Command}
		}
		c, clean, err := a.guestTermCmd(dir, perms, argv)
		if err != nil {
			return "", err
		}
		cmd, cleanup = c, clean
	} else {
		argv := []string{shell(), "-i"}
		if p.Command != "" {
			argv = []string{"/bin/sh", "-c", p.Command}
		}
		if len(p.Argv) > 0 {
			argv = p.Argv
		}
		cmd = exec.Command(argv[0], argv[1:]...)
		if dir != "" {
			cmd.Dir = dir
		}
		if p.Cwd != "" {
			cmd.Dir = p.Cwd
		}
		cmd.Env = append(os.Environ(), "TERM=xterm-256color", "COLORTERM=truecolor", "COLABIDE=1")
		cmd.Env = append(cmd.Env, p.Env...)
	}
	pt, err := term.Start(cmd, p.Cols, p.Rows)
	if err != nil {
		cleanup()
		return "", err
	}
	termMgr.mu.Lock()
	termMgr.seq++
	id := fmt.Sprintf("t%d", termMgr.seq)
	s := &termSess{id: id, pty: pt, owner: owner, addr: addr, shell: p.Command == "", clean: cleanup, flow: p.Flow && owner == ""}
	termMgr.byID[id] = s
	termMgr.mu.Unlock()
	if owner != "" {
		a.audit.Record("terminal_opened", map[string]any{"guest": owner, "id": id, "command": p.Command})
	}
	if p.OnStart != nil {
		p.OnStart(id)
	}
	go a.pumpTerm(s)
	return id, nil
}

// pumpTerm manda la salida en trozos: lo que llegue en 8 ms viaja junto (una ráfaga de
// "ls -R" no son mil mensajes).
func (a *App) pumpTerm(s *termSess) {
	out := make(chan []byte, 64)
	go func() {
		buf := make([]byte, 32<<10)
		for {
			if s.flow {
				s.waitWindow()
			}
			n, err := s.pty.Master.Read(buf)
			if n > 0 {
				if s.flow {
					s.addUnacked(n)
				}
				out <- append([]byte(nil), buf[:n]...)
			}
			if err != nil {
				close(out)
				return
			}
		}
	}()
	for chunk := range out {
		timer := time.NewTimer(8 * time.Millisecond)
	more:
		for len(chunk) < 256<<10 {
			select {
			case c, ok := <-out:
				if !ok {
					break more
				}
				chunk = append(chunk, c...)
			case <-timer.C:
				break more
			}
		}
		timer.Stop()
		a.termEmit(s, "term_output", map[string]any{"id": s.id, "data": base64.StdEncoding.EncodeToString(chunk)})
	}
	code := 0
	err := s.pty.Cmd.Wait()
	if s.clean != nil {
		s.clean()
	}
	if err != nil {
		var ee *exec.ExitError
		if errors.As(err, &ee) {
			code = ee.ExitCode()
		}
	}
	s.pty.Master.Close()
	termMgr.mu.Lock()
	delete(termMgr.byID, s.id)
	termMgr.mu.Unlock()
	a.termEmit(s, "term_exit", map[string]any{"id": s.id, "code": code})
}

func (a *App) termEmit(s *termSess, method string, v map[string]any) {
	if s.owner == "" {
		a.notify(method, v)
		return
	}
	s.mu.Lock() // en orden: un trozo detrás de otro
	defer s.mu.Unlock()
	if _, err := a.core.Request(s.addr, s.owner, "/room/app", map[string]any{"method": method, "params": v}); err != nil {
		log.Printf("terminal %s → %s: %v", s.id, s.owner, err)
	}
}

func termGet(id, owner string) (*termSess, error) {
	termMgr.mu.Lock()
	defer termMgr.mu.Unlock()
	s := termMgr.byID[id]
	if s == nil || !strings.EqualFold(s.owner, owner) {
		return nil, errors.New("terminal desconocida")
	}
	return s, nil
}

func termDo(method string, raw json.RawMessage, owner string) (any, error) {
	var p termIO
	if err := json.Unmarshal(raw, &p); err != nil {
		return nil, err
	}
	s, err := termGet(p.ID, owner)
	if method == "term.ack" {
		if err == nil {
			s.ack(p.Bytes)
		}
		return map[string]any{}, nil // una terminal ya cerrada no es un error que mostrar
	}
	if err != nil {
		return nil, err
	}
	switch method {
	case "term.write":
		b, err := base64.StdEncoding.DecodeString(p.Data)
		if err != nil {
			return nil, err
		}
		_, err = s.pty.Master.Write(b)
		return map[string]any{}, err
	case "term.resize":
		return map[string]any{}, s.pty.Resize(p.Cols, p.Rows)
	case "term.close":
		if s.pty.Cmd.Process != nil {
			_ = s.pty.Cmd.Process.Signal(os.Interrupt)
			_ = s.pty.Cmd.Process.Kill()
		}
		return map[string]any{}, nil
	}
	return nil, errors.New("método desconocido")
}

// closeGuestTerms: al expulsar a un invitado o quitarle el permiso.
func closeGuestTerms(fp string) { closeGuestTermsKind(fp, true, true) }

// closeGuestTermsKind: cierra las shells (si shells) y/o las órdenes sueltas (si cmds) de fp.
func closeGuestTermsKind(fp string, shells, cmds bool) {
	termMgr.mu.Lock()
	var list []*termSess
	for _, s := range termMgr.byID {
		if s.owner != "" && (fp == "" || strings.EqualFold(s.owner, fp)) && ((s.shell && shells) || (!s.shell && cmds)) {
			list = append(list, s)
		}
	}
	termMgr.mu.Unlock()
	for _, s := range list {
		if s.pty.Cmd.Process != nil {
			_ = s.pty.Cmd.Process.Kill()
		}
	}
}

// remote: ¿estoy de invitado? Entonces la terminal es la del anfitrión.
func (a *App) remoteRoom() (session.RemoteRoom, bool) {
	if a.rooms.Hosted() != nil {
		return session.RemoteRoom{}, false
	}
	j, err := a.rooms.Joined()
	return j, err == nil
}

// joinedRoom: la sala a la que me uní, aunque además aloje la mía. Para lo que ya está en
// marcha allí (terminales "h:…", salida que me manda ese anfitrión, clave de su llamada).
func (a *App) joinedRoom() (session.RemoteRoom, bool) {
	j, err := a.rooms.Joined()
	return j, err == nil
}

func (a *App) askHost(j session.RemoteRoom, method string, params any) (json.RawMessage, error) {
	res, err := a.core.Request(j.HostAddr, j.HostFingerprint, "/room/app", map[string]any{"method": method, "params": params})
	if err != nil {
		return nil, err
	}
	var r struct {
		OK     bool            `json:"ok"`
		Error  string          `json:"error"`
		Result json.RawMessage `json:"result"`
	}
	if err := json.Unmarshal(res.Body, &r); err != nil {
		return nil, err
	}
	if !r.OK {
		return nil, errors.New(r.Error)
	}
	return r.Result, nil
}

func (a *App) registerTerminal() {
	h := a.srv.Handle
	h("term.open", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[termOpen](raw)
		if err != nil {
			return nil, err
		}
		if j, ok := a.remoteRoom(); ok {
			res, err := a.askHost(j, "term.open", p)
			if err != nil {
				return nil, err
			}
			var out map[string]any
			_ = json.Unmarshal(res, &out)
			out["id"] = "h:" + fmt.Sprint(out["id"]) // las del anfitrión no se confunden con las locales
			out["remote"] = true
			return out, nil
		}
		id, err := a.startTerm(p, "", "", 0)
		if err != nil {
			return nil, err
		}
		return map[string]any{"id": id}, nil
	})
	for _, m := range []string{"term.write", "term.resize", "term.close", "term.ack"} {
		m := m
		h(m, func(_ context.Context, raw json.RawMessage) (any, error) {
			var p termIO
			_ = json.Unmarshal(raw, &p)
			if hostID, ok := strings.CutPrefix(p.ID, "h:"); ok {
				if m == "term.ack" {
					return map[string]any{}, nil // las del anfitrión van por la sala, sin control de flujo
				}
				j, in := a.joinedRoom()
				if !in {
					return nil, errors.New("ya no estás en la sala")
				}
				p.ID = hostID
				// En orden y sin bloquear la UI: una cola por terminal.
				remoteQueue(p.ID, func() {
					if _, err := a.askHost(j, m, p); err != nil && m != "term.close" {
						a.notify("term_exit", map[string]any{"id": "h:" + hostID, "code": -1, "error": err.Error()})
					}
				})
				return map[string]any{}, nil
			}
			return termDo(m, raw, "")
		})
	}
}

// onAppRequest: peticiones de otros pares (por /room/app).
func (a *App) onAppRequest(raw json.RawMessage) {
	var r struct {
		RequestID   string          `json:"request_id"`
		Fingerprint string          `json:"fingerprint"`
		Method      string          `json:"method"`
		Params      json.RawMessage `json:"params"`
	}
	if json.Unmarshal(raw, &r) != nil {
		return
	}
	res, err := a.appRequest(r.Fingerprint, r.Method, r.Params)
	if err != nil {
		_ = a.core.Respond(r.RequestID, false, err.Error(), nil)
		return
	}
	_ = a.core.Respond(r.RequestID, true, "", res)
}

func (a *App) appRequest(fp, method string, params json.RawMessage) (any, error) {
	// Del anfitrión de mi sala hacia mí (invitado): salida de mis terminales remotas.
	if j, ok := a.joinedRoom(); ok && strings.EqualFold(fp, j.HostFingerprint) {
		switch method {
		case "call_key": // clave de la llamada, del anfitrión directamente
			a.applyCallKey(params)
			return map[string]any{"sign_key": a.signKey}, nil // y la mía de firma, para que me reconozcan
		case "call_signers": // tabla de firmas de la llamada, del anfitrión directamente
			var p struct {
				Signers map[string]string `json:"signers"`
			}
			if err := json.Unmarshal(params, &p); err != nil {
				return nil, err
			}
			a.applySigners(p.Signers)
			return map[string]any{}, nil
		case "term_output", "term_exit":
			var p map[string]any
			if json.Unmarshal(params, &p) != nil {
				return nil, errors.New("datos inválidos")
			}
			p["id"] = "h:" + fmt.Sprint(p["id"])
			a.notify(method, p)
			return map[string]any{}, nil
		}
		return nil, errors.New("método desconocido")
	}
	// De un invitado hacia mí (anfitrión).
	room := a.rooms.Hosted()
	if room == nil {
		return nil, errors.New("no hay sala")
	}
	g, ok := room.Guest(fp)
	if !ok {
		return nil, errors.New("no eres invitado de esta sala")
	}
	if strings.HasPrefix(method, "api.") {
		return a.apiGuest(g, method, params)
	}
	if strings.HasPrefix(method, "ctr.") || strings.HasPrefix(method, "k8s.") {
		return a.ctrGuest(g, method, params)
	}
	if method == "call.key" {
		return a.callKeyFor(g, params)
	}
	switch method {
	case "term.open":
		var p termOpen
		if err := json.Unmarshal(params, &p); err != nil {
			return nil, err
		}
		if p.Command != "" && g.Perms&session.PermExecute == 0 {
			return nil, errors.New("el anfitrión no te ha dado el permiso execute")
		}
		if p.Command == "" && g.Perms&session.PermTerminal == 0 {
			return nil, errors.New("el anfitrión no te ha dado el permiso terminal")
		}
		id, err := a.startTerm(p, g.Fingerprint, g.Addr, g.Perms)
		if err != nil {
			return nil, err
		}
		return map[string]any{"id": id}, nil
	case "term.write", "term.resize", "term.close":
		// Cada sesión con su permiso: una orden suelta (execute) no da una shell (terminal).
		var io termIO
		_ = json.Unmarshal(params, &io)
		termMgr.mu.Lock()
		s := termMgr.byID[io.ID]
		termMgr.mu.Unlock()
		if s != nil && strings.EqualFold(s.owner, g.Fingerprint) {
			need := session.PermExecute
			if s.shell {
				need = session.PermTerminal
			}
			if g.Perms&need == 0 && method != "term.close" {
				closeGuestTermsKind(fp, s.shell, !s.shell)
				return nil, errors.New("ya no tienes permiso para esa terminal")
			}
		}
		return termDo(method, params, g.Fingerprint)
	}
	return nil, errors.New("método desconocido: " + method)
}

var _ = bridge.EvLog

// remoteQueue: lo que se teclea en una terminal remota llega en orden al anfitrión.
var remoteQueues = struct {
	mu sync.Mutex
	m  map[string]chan func()
}{m: map[string]chan func(){}}

func remoteQueue(id string, f func()) {
	remoteQueues.mu.Lock()
	q := remoteQueues.m[id]
	if q == nil {
		q = make(chan func(), 256)
		remoteQueues.m[id] = q
		go func() {
			for {
				select {
				case f := <-q:
					f()
				case <-time.After(5 * time.Minute):
					remoteQueues.mu.Lock()
					if len(q) == 0 {
						delete(remoteQueues.m, id)
						remoteQueues.mu.Unlock()
						return
					}
					remoteQueues.mu.Unlock()
				}
			}
		}()
	}
	remoteQueues.mu.Unlock()
	q <- f
}
