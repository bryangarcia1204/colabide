package exthost

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"
)

// Options para arrancar el host.
type Options struct {
	Runtime  string // carpeta del REH de VSCodium (out/, node_modules/, node)
	Node     string // binario de Node (si vacío: Runtime/node)
	Exts     []Ext
	Folders  []string // carpetas del espacio de trabajo
	DataDir  string   // almacenamiento global, logs y socket
	Settings map[string]any
	Logf     func(format string, a ...any)
	Wrap     func(argv []string) []string // sandbox / nice
	ExtraEnv []string
	// Bridge: si se da, las respuestas del IDE están listas antes del arranque (el host pregunta
	// cosas nada más iniciar y no debe recibir «undefined»).
	Bridge Bridge
}

// Host: el proceso del extension host conectado.
type Host struct {
	opt     Options
	cmd     *exec.Cmd
	ln      net.Listener
	p       *proto
	R       *rpc
	ready   chan struct{}
	inited  chan struct{}
	state   int
	mu      sync.Mutex
	done    chan struct{}
	exitErr error
	act     *actState
	M       *Main
	// stopping: lo está parando el IDE (Stop/Kill); si el proceso termina sin esto, se cayó.
	stopping bool
	exited   bool   // el proceso ya terminó (shutdown en marcha o hecho)
	lost     string // por qué se cerró la sesión, si fue el IDE quien lo cerró por un fallo
}

func (h *Host) logf(format string, a ...any) {
	if h.opt.Logf != nil {
		h.opt.Logf(format, a...)
	}
}

// Start lanza el host y espera a que diga «Initialized».
func Start(opt Options) (*Host, error) {
	if opt.Node == "" {
		opt.Node = filepath.Join(opt.Runtime, "node")
	}
	if err := os.MkdirAll(opt.DataDir, 0o700); err != nil {
		return nil, err
	}
	sock := filepath.Join(opt.DataDir, "exthost-"+strconv.Itoa(os.Getpid())+".sock")
	_ = os.Remove(sock)
	ln, err := net.Listen("unix", sock)
	if err != nil {
		return nil, err
	}
	_ = os.Chmod(sock, 0o600)
	h := &Host{opt: opt, ln: ln, ready: make(chan struct{}), inited: make(chan struct{}), done: make(chan struct{})}
	h.R = newRPC(proxyNames)
	h.R.logf = h.logf
	if opt.Bridge != nil {
		h.act = &actState{fired: map[string]bool{}, active: map[string]bool{}}
		h.M = h.serveMain(opt.Bridge)
	}

	argv := []string{opt.Node, "--max-old-space-size=768", filepath.Join(opt.Runtime, "out", "bootstrap-fork.js"), "--type=extensionHost", "--transformURIs", "--useHostProxy=false"}
	if opt.Wrap != nil {
		argv = opt.Wrap(argv)
	}
	cmd := exec.Command(argv[0], argv[1:]...)
	cmd.Dir = opt.Runtime
	nls, _ := json.Marshal(map[string]any{"userLocale": "es", "osLocale": "es", "resolvedLanguage": "en", "defaultMessagesFile": filepath.Join(opt.Runtime, "out", "nls.messages.json"), "locale": "es", "availableLanguages": map[string]any{}})
	var base []string
	for _, kv := range os.Environ() {
		if !strings.HasPrefix(kv, "VSCODE_") && !strings.HasPrefix(kv, "ELECTRON_") {
			base = append(base, kv)
		}
	}
	cmd.Env = append(base,
		"VSCODE_ESM_ENTRYPOINT=vs/workbench/api/node/extensionHostProcess",
		"VSCODE_HANDLES_UNCAUGHT_ERRORS=true",
		"VSCODE_EXTHOST_IPC_HOOK="+sock,
		"VSCODE_NLS_CONFIG="+string(nls),
		"VSCODE_PARENT_PID="+strconv.Itoa(os.Getpid()),
		"UV_THREADPOOL_SIZE=2",
	)
	cmd.Env = append(cmd.Env, opt.ExtraEnv...)
	out, _ := cmd.StdoutPipe()
	cmd.Stderr = cmd.Stdout
	setProcAttr(cmd)
	if err := cmd.Start(); err != nil {
		ln.Close()
		return nil, err
	}
	h.cmd = cmd
	go func() {
		sc := bufio.NewScanner(out)
		sc.Buffer(make([]byte, 64<<10), 1<<20)
		for sc.Scan() {
			h.logf("[host] %s", sc.Text())
		}
	}()
	go func() {
		err := cmd.Wait()
		h.mu.Lock()
		h.exitErr = err
		h.mu.Unlock()
		h.shutdown()
		close(h.done)
		ln.Close()
		_ = os.Remove(sock)
	}()

	connCh := make(chan net.Conn, 1)
	go func() {
		c, err := ln.Accept()
		if err == nil {
			connCh <- c
		}
	}()
	var c net.Conn
	select {
	case c = <-connCh:
	case <-h.done:
		return nil, fmt.Errorf("el host terminó al arrancar: %v", h.exitErr)
	case <-time.After(60 * time.Second):
		h.Kill()
		return nil, errors.New("el host no se conectó en 60 s")
	}
	ln.Close()
	p := newProtoClose(c, h.onMessage, h.connLost)
	h.mu.Lock()
	h.p = p
	h.mu.Unlock()
	h.R.p = p

	select {
	case <-h.ready:
	case <-h.done:
		return nil, fmt.Errorf("el host terminó: %v", h.exitErr)
	case <-time.After(60 * time.Second):
		h.Kill()
		return nil, errors.New("el host no dijo «listo»")
	}
	init, err := json.Marshal(h.initData())
	if err != nil {
		h.Kill()
		return nil, err
	}
	if err := h.p.send(init); err != nil {
		h.Kill()
		return nil, err
	}
	select {
	case <-h.inited:
	case <-h.done:
		return nil, fmt.Errorf("el host terminó al iniciar: %v", h.exitErr)
	case <-time.After(60 * time.Second):
		h.Kill()
		return nil, errors.New("el host no terminó de iniciar")
	}
	return h, nil
}

func (h *Host) onMessage(b []byte) {
	h.mu.Lock()
	st := h.state
	h.mu.Unlock()
	switch st {
	case 0:
		if bytes.Equal(b, []byte{2}) {
			h.mu.Lock()
			h.state = 1
			h.mu.Unlock()
			close(h.ready)
		}
	case 1:
		if bytes.Equal(b, []byte{1}) {
			h.mu.Lock()
			h.state = 2
			h.mu.Unlock()
			close(h.inited)
		}
	default:
		h.R.onMessage(b)
	}
}

func (h *Host) initData() map[string]any {
	var all []map[string]any
	acts := map[string][]string{}
	var mine []map[string]string
	for _, e := range h.opt.Exts {
		all = append(all, e.description())
		acts[e.ID] = e.ActivationEvents()
		mine = append(mine, extIdent(e.ID))
	}
	if all == nil {
		all = []map[string]any{}
		mine = []map[string]string{}
	}
	ws := any(nil)
	if len(h.opt.Folders) > 0 {
		ws = map[string]any{"id": "colabide-" + filepath.Base(h.opt.Folders[0]), "name": filepath.Base(h.opt.Folders[0])}
	}
	logs := filepath.Join(h.opt.DataDir, "logs")
	_ = os.MkdirAll(logs, 0o700)
	return map[string]any{
		"version":   HostVersion,
		"quality":   "stable",
		"parentPid": os.Getpid(),
		"environment": map[string]any{
			"isExtensionDevelopmentDebug":     false,
			"appName":                         "ColabIDE",
			"appHost":                         "desktop",
			"appRoot":                         FileURI(h.opt.Runtime),
			"appLanguage":                     "es",
			"isExtensionTelemetryLoggingOnly": false,
			"appUriScheme":                    "colabide",
			"globalStorageHome":               FileURI(filepath.Join(h.opt.DataDir, "globalStorage")),
			"workspaceStorageHome":            FileURI(filepath.Join(h.opt.DataDir, "workspaceStorage")),
			"extensionLogLevel":               []any{},
		},
		"workspace":      ws,
		"extensions":     map[string]any{"versionId": 1, "allExtensions": all, "activationEvents": acts, "myExtensions": mine},
		"telemetryInfo":  map[string]any{"sessionId": "colabide", "machineId": "colabide", "sqmId": "", "devDeviceId": "", "firstSessionDate": time.Now().UTC().Format(time.RFC3339)},
		"logLevel":       3,
		"loggers":        []any{},
		"logsLocation":   FileURI(logs),
		"autoStart":      true,
		"remote":         map[string]any{"isRemote": false, "authority": nil, "connectionData": nil},
		"consoleForward": map[string]any{"includeStack": false, "logNative": false},
		"uiKind":         1,
	}
}

// Done se cierra cuando el proceso termina (y ya se ha retirado lo que registró).
func (h *Host) Done() <-chan struct{} { return h.done }

// shutdown: el proceso terminó (parado o caído). Las llamadas pendientes fallan ya, sin agotar
// su plazo, y se retira del IDE lo que registraron las extensiones (Main.teardown), como hace
// VS Code al reiniciar o perder el host.
func (h *Host) shutdown() {
	h.mu.Lock()
	h.exited = true
	p, m := h.p, h.M
	h.mu.Unlock()
	h.R.closeAll(errHostGone)
	if p != nil {
		p.close()
	}
	if m != nil {
		m.teardown()
	}
}

// connLost: se cortó la conexión con el host. Si nadie lo estaba parando y el proceso sigue
// vivo, la sesión ya no sirve: se mata el proceso y shutdown hace el resto.
func (h *Host) connLost() {
	// Si el proceso se murió, el socket se cierra a la vez: se le da un momento a cmd.Wait
	// para que el motivo sea el de verdad (código de salida o señal).
	select {
	case <-h.done:
		return
	case <-time.After(time.Second):
	}
	h.mu.Lock()
	if h.stopping || h.exited {
		h.mu.Unlock()
		return
	}
	h.lost = "se cortó la conexión con el host"
	h.mu.Unlock()
	h.logf("se cortó la conexión con el host: se cierra")
	killGroup(h.cmd)
}

// Crashed: el proceso terminó sin que el IDE lo parara (se cayó o se perdió la conexión).
func (h *Host) Crashed() bool {
	select {
	case <-h.done:
	default:
		return false
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	return !h.stopping
}

// ExitReason: por qué terminó el proceso, para decírselo a la persona.
func (h *Host) ExitReason() string {
	h.mu.Lock()
	defer h.mu.Unlock()
	switch {
	case h.lost != "":
		return h.lost
	case h.exitErr != nil:
		return h.exitErr.Error()
	}
	return "terminó sin dar error"
}

func (h *Host) Pid() int {
	if h.cmd != nil && h.cmd.Process != nil {
		return h.cmd.Process.Pid
	}
	return 0
}

// Stop pide al host que termine y, si no, lo mata.
func (h *Host) Stop() {
	h.mu.Lock()
	h.stopping = true
	p := h.p
	h.mu.Unlock()
	if p != nil {
		_ = p.send([]byte{3})
	}
	select {
	case <-h.done:
	case <-time.After(3 * time.Second):
		h.Kill()
	}
}

func (h *Host) Kill() {
	h.mu.Lock()
	h.stopping = true
	h.mu.Unlock()
	killGroup(h.cmd)
	select {
	case <-h.done:
	case <-time.After(3 * time.Second):
	}
}

var _ = io.EOF
