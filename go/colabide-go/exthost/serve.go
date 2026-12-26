package exthost

import (
	"path/filepath"
	"sync"
	"time"
)

type actState struct {
	mu     sync.Mutex
	fired  map[string]bool
	active map[string]bool
}

// Serve conecta el «main thread» al host ya iniciado: configuración, carpetas y respuestas.
//
// Orden: el host arranca las extensiones (autoStart) en cuanto recibe $initializeWorkspace,
// así que antes tiene que tener todo el estado inicial, como lo mandan los constructores de los
// MainThread* de VS Code: configuración, nivel de telemetría, modelo de pestañas (sin él,
// window.tabGroups.activeTabGroup lanza un error y la extensión de TypeScript no arranca) y
// documentos/editores.
func (h *Host) Serve(b Bridge) *Main {
	h.mu.Lock()
	if h.M == nil {
		h.act = &actState{fired: map[string]bool{}, active: map[string]bool{}}
		h.M = h.serveMain(b)
	}
	m := h.M
	h.mu.Unlock()
	for _, n := range initialState(m.configData()) {
		h.R.Notify(n.proxy, n.method, n.args...)
	}
	var folders []any
	for i, f := range h.opt.Folders {
		folders = append(folders, map[string]any{"uri": FileURI(f), "name": filepath.Base(f), "index": i})
	}
	var ws any
	if len(folders) > 0 {
		ws = map[string]any{"id": "colabide-" + filepath.Base(h.opt.Folders[0]), "name": filepath.Base(h.opt.Folders[0]), "folders": folders}
	}
	h.R.Notify("ExtHostWorkspace", "$initializeWorkspace", ws, true)
	go func() {
		h.activate("*")
		h.activate("onStartupFinished")
	}()
	return m
}

type initCall struct {
	proxy, method string
	args          []any
}

// initialState: lo que se manda antes de $initializeWorkspace (ver Serve).
func initialState(config map[string]any) []initCall {
	return []initCall{
		{"ExtHostConfiguration", "$initializeConfiguration", []any{config}},
		// TelemetryLevel.NONE, sin telemetría (ColabIDE no la recoge).
		{"ExtHostTelemetry", "$initializeTelemetryLevel", []any{0, false, map[string]any{"usage": false, "error": false}}},
		// Un grupo de pestañas activo (columna 0) aunque esté vacío: el host exige que haya uno activo.
		{"ExtHostEditorTabs", "$acceptEditorTabModel", []any{[]any{map[string]any{"groupId": 1, "isActive": true, "viewColumn": 0, "tabs": []any{}}}}},
		{"ExtHostDocumentsAndEditors", "$acceptDocumentsAndEditorsDelta", []any{map[string]any{"newActiveEditor": nil}}},
	}
}

// activate lanza un evento de activación (onLanguage:python, onCommand:x…) una sola vez.
func (h *Host) activate(ev string) {
	if h.act == nil {
		return
	}
	h.act.mu.Lock()
	done := h.act.fired[ev]
	h.act.fired[ev] = true
	h.act.mu.Unlock()
	if !done {
		_, _ = h.R.Call("ExtHostExtensionService", "$activateByEvent", 2*time.Minute, ev, 0)
	}
}

// Activate: lanza un evento de activación y espera a que terminen las extensiones que despierta.
func (h *Host) Activate(ev string) { h.activate(ev) }

func (h *Host) activated(id string) {
	if h.act == nil {
		return
	}
	h.act.mu.Lock()
	h.act.active[id] = true
	h.act.mu.Unlock()
}

// Active: extensiones ya activadas.
func (h *Host) Active() []string {
	if h.act == nil {
		return nil
	}
	h.act.mu.Lock()
	defer h.act.mu.Unlock()
	var out []string
	for id := range h.act.active {
		out = append(out, id)
	}
	return out
}
