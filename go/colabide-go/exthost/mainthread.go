package exthost

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
)

// Bridge: lo que el IDE hace por las extensiones (pintar, preguntar, abrir…). Lo implementa el
// orquestador; aquí sólo se traduce el protocolo de VS Code.
type Bridge interface {
	// Message: aviso o pregunta. Devuelve el índice del botón elegido o -1.
	Message(ext string, severity int, text string, items []string, modal bool) int
	Input(prompt, value, placeholder string, password bool) (string, bool)
	Pick(title string, items []PickItem, many bool) []int
	Status(e StatusEntry)
	StatusRemove(id string)
	Output(channel, text string, reveal bool)
	// Diagnostics: todos los de un archivo (de todas las extensiones), ya en bytes.
	Diagnostics(path string, items []Diag)
	Open(path string, line, col int)
	Terminal(id, name, cwd, shell string, args []string, env map[string]string)
	TerminalSend(id, text string, execute bool)
	TerminalShow(id string) // terminal.show(): abrir el panel en esa terminal
	Progress(id int, title, message string, done bool)
	Reload(path string)          // un archivo cambió en disco por una edición de una extensión
	ApplyText(path, text string) // nuevo texto para un archivo abierto (queda sin guardar)
	Clipboard() string
	SetClipboard(text string)
	SetSetting(key string, value any) // persistir en la configuración del IDE
	Webview(ev WebviewEvent)          // abrir/pintar/cerrar una vista web
}

type PickItem struct {
	Label, Description, Detail string
}

type StatusEntry struct {
	ID, Ext, Name, Text, Tooltip, Command string
	Left                                  bool
	Priority                              float64
}

type Diag struct {
	Start    int    `json:"start"`
	End      int    `json:"end"`
	Line     int    `json:"line"`
	Severity int    `json:"severity"` // como LSP: 1 error, 2 aviso, 3 info, 4 pista
	Message  string `json:"message"`
	Source   string `json:"source"`
}

type provider struct {
	Handle   int
	Kind     string // Hover, Completions, Definition, DocumentFormatting…
	Selector []docFilter
	Triggers []string
}

type docFilter struct {
	Language, Scheme string
	Pattern          any
}

type outChan struct {
	mu          sync.Mutex
	label, file string
	off         int64
}

type quick struct {
	items chan []quickItem
}

type quickItem struct {
	Handle                     int
	Label, Description, Detail string
}

// Main: el «main thread» de VS Code para un host.
type Main struct {
	h      *Host
	b      Bridge
	mu     sync.Mutex
	cmds   map[string]bool
	provs  map[int]provider
	diags  map[string]map[string][]map[string]any // owner → ruta → marcadores
	outs   map[string]*outChan
	outN   int
	quicks map[int]*quick
	docs   map[string]*doc
	edN    int
	user   map[string]any // ajustes de usuario (planos)
	warned map[string]bool
	wv     *webviews
	tv     *trees          // vistas de árbol (treeview.go)
	status map[string]bool // entradas de la barra de estado puestas por las extensiones
	ls     langStatusState // estados de lenguaje (langstatus.go)
	progs  map[int]bool    // progresos abiertos
}

func (h *Host) serveMain(b Bridge) *Main {
	m := &Main{h: h, b: b, cmds: map[string]bool{}, provs: map[int]provider{}, diags: map[string]map[string][]map[string]any{},
		outs: map[string]*outChan{}, quicks: map[int]*quick{}, docs: map[string]*doc{}, user: map[string]any{}, warned: map[string]bool{},
		status: map[string]bool{}, progs: map[int]bool{}}
	for k, v := range h.opt.Settings {
		m.user[k] = v
	}
	r := h.R
	r.handlers["MainThreadWindow"] = m.window
	r.handlers["MainThreadCommands"] = m.commands
	r.handlers["MainThreadMessageService"] = m.message
	r.handlers["MainThreadStatusBar"] = m.statusBar
	r.handlers["MainThreadDiagnostics"] = m.diagnostics
	r.handlers["MainThreadExtensionService"] = m.extService
	r.handlers["MainThreadFileSystem"] = m.fileSystem
	r.handlers["MainThreadStorage"] = m.storage
	r.handlers["MainThreadSecretState"] = m.secrets
	r.handlers["MainThreadOutputService"] = m.output
	r.handlers["MainThreadProgress"] = m.progress
	r.handlers["MainThreadQuickOpen"] = m.quickOpen
	r.handlers["MainThreadConfiguration"] = m.configuration
	r.handlers["MainThreadLanguageFeatures"] = m.languageFeatures
	r.handlers["MainThreadLanguages"] = m.languages
	r.handlers["MainThreadDocuments"] = m.documents
	r.handlers["MainThreadTextEditors"] = m.textEditors
	r.handlers["MainThreadBulkEdits"] = m.bulkEdits
	r.handlers["MainThreadWorkspace"] = m.workspace
	r.handlers["MainThreadTerminalService"] = m.terminal
	r.handlers["MainThreadClipboard"] = m.clipboard
	r.handlers["MainThreadConsole"] = m.console
	project := ""
	if len(h.opt.Folders) > 0 {
		project = h.opt.Folders[0]
	}
	m.wv = newWebviews(project)
	m.webviewHandlers()
	m.treeHandlers()
	r.fallback = m.fallback
	// Los canales de salida van a archivos y VS Code sólo avisa del canal visible: se leen solos.
	go func() {
		t := time.NewTicker(500 * time.Millisecond)
		defer t.Stop()
		for {
			select {
			case <-h.done:
				return
			case <-t.C:
				m.mu.Lock()
				outs := make([]*outChan, 0, len(m.outs))
				for _, o := range m.outs {
					outs = append(outs, o)
				}
				m.mu.Unlock()
				for _, o := range outs {
					m.flushOut(o, false)
				}
			}
		}
	}()
	return m
}

func (m *Main) trackStatus(id string, on bool) {
	m.mu.Lock()
	if on {
		m.status[id] = true
	} else {
		delete(m.status, id)
	}
	m.mu.Unlock()
}

// teardown: el host ya no está (se cayó, se perdió la sesión o se paró para reiniciar). Se
// deshace en el IDE todo lo que registraron sus extensiones, como stop_extension_host de
// rscode: comandos, proveedores de lenguaje, diagnósticos, barra de estado, progresos, canales
// de salida, preguntas, vistas web (la UI recibe «close» de cada una) y documentos.
func (m *Main) teardown() {
	m.mu.Lock()
	seen := map[string]bool{}
	var paths []string
	for _, byPath := range m.diags {
		for p := range byPath {
			if !seen[p] {
				seen[p] = true
				paths = append(paths, p)
			}
		}
	}
	m.diags = map[string]map[string][]map[string]any{}
	m.cmds = map[string]bool{}
	m.provs = map[int]provider{}
	m.outs = map[string]*outChan{}
	m.quicks = map[int]*quick{}
	for _, d := range m.docs {
		d.stopRef()
	}
	m.docs = map[string]*doc{}
	statuses := make([]string, 0, len(m.status))
	for id := range m.status {
		statuses = append(statuses, id)
	}
	m.status = map[string]bool{}
	progs := make([]int, 0, len(m.progs))
	for id := range m.progs {
		progs = append(progs, id)
	}
	m.progs = map[int]bool{}
	m.mu.Unlock()
	m.resetLangStatus()
	sort.Strings(paths)
	sort.Strings(statuses)
	sort.Ints(progs)
	for _, p := range paths {
		m.b.Diagnostics(p, []Diag{})
	}
	for _, id := range statuses {
		m.b.StatusRemove(id)
	}
	for _, id := range progs {
		m.b.Progress(id, "", "", true)
	}
	m.treeTeardown()
	if m.wv == nil {
		return
	}
	m.wv.mu.Lock()
	handles := make([]string, 0, len(m.wv.open))
	for h := range m.wv.open {
		handles = append(handles, h)
	}
	m.wv.open = map[string]*webview{}
	m.wv.editors = map[string]editorProvider{}
	m.wv.views = map[string]editorProvider{}
	m.wv.opening = map[string]bool{}
	m.wv.mu.Unlock()
	sort.Strings(handles)
	for _, h := range handles {
		m.b.Webview(WebviewEvent{Kind: "close", Handle: h})
	}
}

// console: console.log de las extensiones, al canal «Extensiones».
func (m *Main) console(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	var msg struct{ Severity, Arguments string }
	argAny(args, 0, &msg)
	var parts []any
	if json.Unmarshal([]byte(msg.Arguments), &parts) != nil {
		return nil, nil
	}
	s := make([]string, 0, len(parts))
	for _, p := range parts {
		if str, ok := p.(string); ok {
			s = append(s, str)
		} else {
			b, _ := json.Marshal(p)
			s = append(s, string(b))
		}
	}
	m.b.Output("Extensiones", strings.Join(s, " ")+"\n", false)
	return nil, nil
}

// Interfaces que no pintan nada en el IDE: se aceptan en silencio.
var quietProxies = map[string]bool{
	"MainThreadLogger": true, "MainThreadTelemetry": true, "MainThreadTask": true, "MainThreadDebugService": true,
	"MainThreadSearch": true, "MainThreadEditorTabs": true, "MainThreadDocumentContentProviders": true,
	"MainThreadFileSystemEventService": true, "MainThreadDecorations": true, "MainThreadUrls": true,
	"MainThreadAuthentication": true, "MainThreadTimeline": true, "MainThreadSCM": true, "MainThreadTheming": true,
	"MainThreadEditorInsets": true, "MainThreadLanguageModels": true, "MainThreadChatAgents2": true,
	"MainThreadChatSkills": true, "MainThreadNotebook": true, "MainThreadNotebookDocuments": true,
	"MainThreadNotebookEditors": true, "MainThreadNotebookKernels": true, "MainThreadNotebookRenderers": true,
	"MainThreadInteractive": true, "MainThreadTesting": true, "MainThreadLocalization": true, "MainThreadShare": true,
	"MainThreadProfileContentHandlers": true, "MainThreadAiRelatedInformation": true, "MainThreadAiEmbeddingVector": true,
	"MainThreadLanguageModelTools": true, "MainThreadMcp": true, "MainThreadDataChannels": true, "MainThreadSpeech": true,
	"MainThreadEmbeddings": true, "MainThreadAiSettingsSearch": true, "MainThreadChatStatus": true, "MainThreadChatContext": true,
	"MainThreadTunnelService": true, "MainThreadRemoteConnectionData": true, "MainThreadErrors": true, "MainThreadDownloadService": true,
	"MainThreadComments": true, "MainThreadTreeViews": true,
}

// Métodos que deben devolver una lista aunque no hagan nada (el host itera la respuesta).
var listMethods = map[string]bool{"$getTools": true, "$getCommands": true, "$loadCertificates": true, "$getDiffInformation": true}

func (m *Main) fallback(proxy, method string, args []json.RawMessage) (any, error) {
	if listMethods[method] {
		return []any{}, nil
	}
	if !quietProxies[proxy] {
		m.h.logf("sin implementar: %s.%s", proxy, method)
	}
	return nil, nil
}

func (m *Main) warnOnce(key, text string) {
	m.mu.Lock()
	done := m.warned[key]
	m.warned[key] = true
	m.mu.Unlock()
	if !done {
		m.b.Output("Extensiones", text+"\n", false)
	}
}

// ---------- ayudas para decodificar argumentos ----------

func argStr(args []json.RawMessage, i int) string {
	var s string
	if i < len(args) {
		_ = json.Unmarshal(args[i], &s)
	}
	return s
}

func argInt(args []json.RawMessage, i int) int {
	var n float64
	if i < len(args) {
		_ = json.Unmarshal(args[i], &n)
	}
	return int(n)
}

func argBool(args []json.RawMessage, i int) bool {
	var v bool
	if i < len(args) {
		_ = json.Unmarshal(args[i], &v)
	}
	return v
}

func argAny(args []json.RawMessage, i int, v any) {
	if i < len(args) {
		_ = json.Unmarshal(args[i], v)
	}
}

type uriJSON struct {
	Scheme, Authority, Path, Query, Fragment string
}

func argURI(args []json.RawMessage, i int) uriJSON {
	var u uriJSON
	argAny(args, i, &u)
	return u
}

func (u uriJSON) file() (string, error) {
	if u.Scheme != "file" {
		return "", NamedError{"Unavailable (FileSystemError)", "esquema no admitido: " + u.Scheme}
	}
	return filepath.FromSlash(u.Path), nil
}

func uriOf(p string) map[string]any { return FileURI(p) }

func argBuf(args []json.RawMessage, i int) []byte {
	var b struct {
		Buf string `json:"$buf"`
	}
	argAny(args, i, &b)
	out, _ := base64.StdEncoding.DecodeString(b.Buf)
	return out
}

func fsErr(err error) error {
	switch {
	case err == nil:
		return nil
	case errors.Is(err, fs.ErrNotExist):
		return NamedError{"EntryNotFound (FileSystemError)", err.Error()}
	case errors.Is(err, fs.ErrExist):
		return NamedError{"EntryExists (FileSystemError)", err.Error()}
	case errors.Is(err, fs.ErrPermission):
		return NamedError{"NoPermissions (FileSystemError)", err.Error()}
	}
	return NamedError{"Unknown (FileSystemError)", err.Error()}
}

// ---------- ventana, comandos, mensajes ----------

func (m *Main) window(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$getInitialState":
		return map[string]any{"isFocused": true, "isActive": true}, nil
	case "$openUri":
		u := argURI(args, 0)
		if u.Scheme == "file" {
			m.b.Open(filepath.FromSlash(u.Path), 0, 0)
			return true, nil
		}
		m.b.Output("Extensiones", "Una extensión quiere abrir: "+argStr(args, 1)+"\n", true)
		return false, nil
	case "$asExternalUri":
		var u map[string]any
		argAny(args, 0, &u)
		return u, nil
	}
	return nil, nil
}

func (m *Main) commands(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$registerCommand":
		m.mu.Lock()
		m.cmds[argStr(args, 0)] = true
		m.mu.Unlock()
	case "$unregisterCommand":
		m.mu.Lock()
		delete(m.cmds, argStr(args, 0))
		m.mu.Unlock()
	case "$getCommands":
		return m.Commands(), nil
	case "$executeCommand":
		var a []json.RawMessage
		argAny(args, 1, &a)
		return m.builtinCommand(argStr(args, 0), a)
	}
	return nil, nil
}

// Commands: los comandos registrados por las extensiones.
func (m *Main) Commands() []string {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]string, 0, len(m.cmds))
	for c := range m.cmds {
		out = append(out, c)
	}
	sort.Strings(out)
	return out
}

// builtinCommand: comandos del propio VS Code que las extensiones usan a menudo.
func (m *Main) builtinCommand(id string, a []json.RawMessage) (any, error) {
	m.mu.Lock()
	own := m.cmds[id]
	m.mu.Unlock()
	if own {
		args := make([]any, len(a))
		for i := range a {
			args[i] = a[i]
		}
		raw, err := m.h.R.Call("ExtHostCommands", "$executeContributedCommand", 10*time.Minute, append([]any{id}, args...)...)
		if err != nil {
			return nil, err
		}
		return raw, nil
	}
	switch id {
	case "setContext", "workbench.action.focusActiveEditorGroup", "workbench.view.explorer":
		return nil, nil
	case "vscode.open", "vscode.openFolder":
		u := argURI(a, 0)
		if p, err := u.file(); err == nil {
			m.b.Open(p, 0, 0)
		}
		return nil, nil
	case "workbench.action.openSettings":
		m.b.Output("Extensiones", "Ajustes pedidos por una extensión: "+argStr(a, 0)+"\n", true)
		return nil, nil
	}
	m.h.logf("comando de VS Code no disponible: %s", id)
	return nil, nil
}

// Exec ejecuta un comando de una extensión desde el IDE.
func (m *Main) Exec(id string, args ...any) (json.RawMessage, error) {
	if id == LangStatusCommand {
		go m.ShowLanguageStatus() // espera a que la persona elija: no se bloquea a quien llama
		return json.RawMessage("null"), nil
	}
	m.h.activate("onCommand:" + id)
	return m.h.R.Call("ExtHostCommands", "$executeContributedCommand", 10*time.Minute, append([]any{id}, args...)...)
}

func (m *Main) message(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	if method != "$showMessage" {
		return nil, nil
	}
	sev := argInt(args, 0)
	var opts struct {
		Modal  bool
		Source struct{ Label, Identifier string }
	}
	argAny(args, 2, &opts)
	var cmds []struct {
		Title             string
		IsCloseAffordance bool
		Handle            int
	}
	argAny(args, 3, &cmds)
	items := make([]string, len(cmds))
	for i, c := range cmds {
		items[i] = c.Title
	}
	i := m.b.Message(opts.Source.Label, sev, argStr(args, 1), items, opts.Modal)
	if i < 0 || i >= len(cmds) {
		return Undefined, nil
	}
	return cmds[i].Handle, nil
}

// ---------- barra de estado, diagnósticos, salida, progreso ----------

func (m *Main) statusBar(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$setEntry":
		e := StatusEntry{ID: argStr(args, 0), Ext: argStr(args, 2), Name: argStr(args, 3), Text: argStr(args, 4), Left: argBool(args, 10)}
		var tip any
		argAny(args, 5, &tip)
		switch t := tip.(type) {
		case string:
			e.Tooltip = t
		case map[string]any:
			e.Tooltip, _ = t["value"].(string)
		}
		var cmd struct{ ID string }
		argAny(args, 7, &cmd)
		e.Command = cmd.ID
		argAny(args, 11, &e.Priority)
		m.trackStatus(e.ID, true)
		m.b.Status(e)
	case "$disposeEntry":
		m.trackStatus(argStr(args, 0), false)
		m.b.StatusRemove(argStr(args, 0))
	}
	return nil, nil
}

func (m *Main) diagnostics(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	owner := argStr(args, 0)
	touched := map[string]bool{}
	m.mu.Lock()
	switch method {
	case "$changeMany":
		var entries [][]json.RawMessage
		argAny(args, 1, &entries)
		if m.diags[owner] == nil {
			m.diags[owner] = map[string][]map[string]any{}
		}
		for _, e := range entries {
			if len(e) < 1 {
				continue
			}
			var u uriJSON
			_ = json.Unmarshal(e[0], &u)
			p, err := u.file()
			if err != nil {
				continue
			}
			var ms []map[string]any
			if len(e) > 1 {
				_ = json.Unmarshal(e[1], &ms)
			}
			if len(ms) == 0 {
				delete(m.diags[owner], p)
			} else {
				m.diags[owner][p] = ms
			}
			touched[p] = true
		}
	case "$clear":
		for p := range m.diags[owner] {
			touched[p] = true
		}
		delete(m.diags, owner)
	}
	m.mu.Unlock()
	for p := range touched {
		m.pushDiags(p)
	}
	return nil, nil
}

func (m *Main) pushDiags(p string) {
	m.mu.Lock()
	var all []map[string]any
	for _, byPath := range m.diags {
		all = append(all, byPath[p]...)
	}
	text := ""
	if d := m.docs[p]; d != nil {
		text = d.text
	}
	m.mu.Unlock()
	if text == "" {
		if b, err := os.ReadFile(p); err == nil && len(b) < 8<<20 {
			text = string(b)
		}
	}
	lines := lineStarts(text)
	out := make([]Diag, 0, len(all))
	for _, mk := range all {
		num := func(k string) int { f, _ := mk[k].(float64); return int(f) }
		sl, sc, el, ec := num("startLineNumber"), num("startColumn"), num("endLineNumber"), num("endColumn")
		a := posToByte(text, lines, sl-1, sc-1)
		b := posToByte(text, lines, el-1, ec-1)
		if b < a {
			b = a
		}
		sev := 1
		switch num("severity") {
		case 4:
			sev = 2
		case 2:
			sev = 3
		case 1:
			sev = 4
		}
		msg, _ := mk["message"].(string)
		src, _ := mk["source"].(string)
		if c, ok := mk["code"].(string); ok && c != "" {
			msg += " (" + c + ")"
		} else if c, ok := mk["code"].(map[string]any); ok {
			if v, ok := c["value"].(string); ok {
				msg += " (" + v + ")"
			}
		}
		out = append(out, Diag{Start: a, End: b, Line: sl - 1, Severity: sev, Message: msg, Source: src})
	}
	sort.SliceStable(out, func(i, j int) bool {
		if out[i].Severity != out[j].Severity {
			return out[i].Severity < out[j].Severity
		}
		return out[i].Start < out[j].Start
	})
	m.b.Diagnostics(p, out)
}

func (m *Main) output(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$register":
		u := argURI(args, 1)
		p, _ := u.file()
		m.mu.Lock()
		m.outN++
		id := fmt.Sprintf("colabide.salida.%d", m.outN)
		m.outs[id] = &outChan{label: argStr(args, 0), file: p}
		m.mu.Unlock()
		return id, nil
	case "$update", "$reveal":
		id := argStr(args, 0)
		m.mu.Lock()
		o := m.outs[id]
		m.mu.Unlock()
		if o == nil {
			return nil, nil
		}
		if method == "$update" && argInt(args, 1) != 1 { // Replace/Clear: se relee desde el principio
			o.mu.Lock()
			o.off = 0
			o.mu.Unlock()
		}
		m.flushOut(o, method == "$reveal")
	case "$dispose":
		m.mu.Lock()
		delete(m.outs, argStr(args, 0))
		m.mu.Unlock()
	}
	return nil, nil
}

func (m *Main) flushOut(o *outChan, reveal bool) {
	o.mu.Lock()
	defer o.mu.Unlock()
	f, err := os.Open(o.file)
	if err != nil {
		return
	}
	defer f.Close()
	st, _ := f.Stat()
	if st == nil || st.Size() <= o.off {
		if reveal {
			m.b.Output(o.label, "", true)
		}
		return
	}
	n := st.Size() - o.off
	if n > 1<<20 {
		o.off = st.Size() - 1<<20
		n = 1 << 20
	}
	buf := make([]byte, n)
	if _, err := f.ReadAt(buf, o.off); err == nil {
		o.off += n
		m.b.Output(o.label, string(buf), reveal)
	}
}

func (m *Main) progress(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	h := argInt(args, 0)
	switch method {
	case "$startProgress":
		var o struct{ Title string }
		argAny(args, 1, &o)
		m.mu.Lock()
		m.progs[h] = true
		m.mu.Unlock()
		m.b.Progress(h, o.Title, "", false)
	case "$progressReport":
		var s struct{ Message string }
		argAny(args, 1, &s)
		m.b.Progress(h, "", s.Message, false)
	case "$progressEnd":
		m.mu.Lock()
		delete(m.progs, h)
		m.mu.Unlock()
		m.b.Progress(h, "", "", true)
	}
	return nil, nil
}

// ---------- preguntas ----------

func (m *Main) quickOpen(method string, args []json.RawMessage, cancel <-chan struct{}) (any, error) {
	inst := argInt(args, 0)
	q := func() *quick {
		m.mu.Lock()
		defer m.mu.Unlock()
		if m.quicks[inst] == nil {
			m.quicks[inst] = &quick{items: make(chan []quickItem, 1)}
		}
		return m.quicks[inst]
	}
	switch method {
	case "$setItems":
		var items []quickItem
		argAny(args, 1, &items)
		select {
		case q().items <- items:
		default:
		}
	case "$show":
		var o struct {
			Title, PlaceHolder string
			CanPickMany        bool
		}
		argAny(args, 1, &o)
		var items []quickItem
		select {
		case items = <-q().items:
		case <-cancel:
			return Undefined, nil
		case <-time.After(2 * time.Minute):
		}
		m.mu.Lock()
		delete(m.quicks, inst)
		m.mu.Unlock()
		pi := make([]PickItem, len(items))
		for i, it := range items {
			pi[i] = PickItem{it.Label, it.Description, it.Detail}
		}
		title := o.Title
		if title == "" {
			title = o.PlaceHolder
		}
		sel := m.b.Pick(title, pi, o.CanPickMany)
		if len(sel) == 0 {
			return Undefined, nil
		}
		if o.CanPickMany {
			hs := []int{}
			for _, i := range sel {
				if i >= 0 && i < len(items) {
					hs = append(hs, items[i].Handle)
				}
			}
			return hs, nil
		}
		if sel[0] < 0 || sel[0] >= len(items) {
			return Undefined, nil
		}
		return items[sel[0]].Handle, nil
	case "$input":
		var o struct {
			Prompt, Value, PlaceHolder string
			Password                   bool
		}
		argAny(args, 0, &o)
		v, ok := m.b.Input(o.Prompt, o.Value, o.PlaceHolder, o.Password)
		if !ok {
			return Undefined, nil
		}
		return v, nil
	case "$createOrUpdate":
		m.warnOnce("quickinput", "Una extensión usa un selector avanzado (createQuickPick); ColabIDE sólo admite showQuickPick/showInputBox.")
	}
	return nil, nil
}

func (m *Main) clipboard(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	if method == "$readText" {
		return m.b.Clipboard(), nil
	}
	m.b.SetClipboard(argStr(args, 0))
	return nil, nil
}

// ---------- extensiones ----------

func (m *Main) extService(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	ext := func() string {
		var id struct{ Value string }
		argAny(args, 0, &id)
		return id.Value
	}
	switch method {
	case "$onDidActivateExtension":
		m.h.logf("extensión activada: %s", ext())
		m.h.activated(ext())
		m.h.R.stats.activated(args) // tiempos de activación (perf.go)
	case "$onExtensionActivationError", "$onExtensionRuntimeError":
		var e struct{ Name, Message, Stack string }
		argAny(args, 1, &e)
		m.b.Output("Extensiones", fmt.Sprintf("%s: %s %s\n", ext(), e.Message, firstLines(e.Stack, 4)), method == "$onExtensionActivationError")
	case "$asBrowserUri":
		var u map[string]any
		argAny(args, 0, &u)
		return u, nil
	}
	return nil, nil
}

func firstLines(s string, n int) string {
	l := strings.SplitN(s, "\n", n+1)
	if len(l) > n {
		l = l[:n]
	}
	return strings.Join(l, "\n")
}

// ---------- archivos ----------

func (m *Main) fileSystem(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$ensureActivation", "$registerFileSystemProvider", "$unregisterProvider", "$onFileSystemChange":
		return nil, nil
	}
	p, err := argURI(args, 0).file()
	if err != nil {
		return nil, err
	}
	switch method {
	case "$stat":
		st, err := os.Lstat(p)
		if err != nil {
			return nil, fsErr(err)
		}
		t := 1
		if st.Mode()&os.ModeSymlink != 0 {
			if s2, err := os.Stat(p); err == nil {
				st = s2
				t = 64
			}
		}
		if st.IsDir() {
			t |= 2
			t &^= 1
		}
		ms := st.ModTime().UnixMilli()
		return map[string]any{"type": t, "ctime": ms, "mtime": ms, "size": st.Size()}, nil
	case "$readdir":
		es, err := os.ReadDir(p)
		if err != nil {
			return nil, fsErr(err)
		}
		out := make([][]any, 0, len(es))
		for _, e := range es {
			t := 1
			if e.IsDir() {
				t = 2
			} else if e.Type()&os.ModeSymlink != 0 {
				t = 64
			}
			out = append(out, []any{e.Name(), t})
		}
		return out, nil
	case "$readFile":
		b, err := os.ReadFile(p)
		if err != nil {
			return nil, fsErr(err)
		}
		return Buffer(b), nil
	case "$writeFile":
		err := os.WriteFile(p, argBuf(args, 1), 0o644)
		if err == nil {
			m.b.Reload(p)
		}
		return nil, fsErr(err)
	case "$mkdir":
		return nil, fsErr(os.Mkdir(p, 0o755))
	case "$delete":
		var o struct{ Recursive bool }
		argAny(args, 1, &o)
		if o.Recursive {
			return nil, fsErr(os.RemoveAll(p))
		}
		return nil, fsErr(os.Remove(p))
	case "$rename", "$copy":
		q, err := argURI(args, 1).file()
		if err != nil {
			return nil, err
		}
		var o struct{ Overwrite bool }
		argAny(args, 2, &o)
		if _, err := os.Lstat(q); err == nil && !o.Overwrite {
			return nil, fsErr(fs.ErrExist)
		}
		if method == "$rename" {
			return nil, fsErr(os.Rename(p, q))
		}
		b, err := os.ReadFile(p)
		if err != nil {
			return nil, fsErr(err)
		}
		return nil, fsErr(os.WriteFile(q, b, 0o644))
	}
	return nil, nil
}

// ---------- almacenamiento y secretos ----------

func (m *Main) storageFile(shared bool, ext string) string {
	scope := "espacio"
	if shared {
		scope = "global"
	}
	ext = strings.NewReplacer("/", "_", "\\", "_", "..", "_").Replace(strings.ToLower(ext))
	return filepath.Join(m.h.opt.DataDir, "estado", scope, ext+".json")
}

func (m *Main) storage(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$initializeExtensionStorage":
		b, err := os.ReadFile(m.storageFile(argBool(args, 0), argStr(args, 1)))
		if err != nil {
			return Undefined, nil
		}
		return string(b), nil
	case "$setValue":
		f := m.storageFile(argBool(args, 0), argStr(args, 1))
		_ = os.MkdirAll(filepath.Dir(f), 0o700)
		v := []byte("{}")
		if len(args) > 2 {
			v = args[2]
		}
		return nil, os.WriteFile(f, v, 0o600)
	}
	return nil, nil
}

func (m *Main) secretsFile() string { return filepath.Join(m.h.opt.DataDir, "secretos.json") }

func (m *Main) loadSecrets() map[string]map[string]string {
	s := map[string]map[string]string{}
	if b, err := os.ReadFile(m.secretsFile()); err == nil {
		_ = json.Unmarshal(b, &s)
	}
	return s
}

func (m *Main) secrets(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	s := m.loadSecrets()
	ext, key := strings.ToLower(argStr(args, 0)), argStr(args, 1)
	switch method {
	case "$getPassword":
		if v, ok := s[ext][key]; ok {
			return v, nil
		}
		return Undefined, nil
	case "$getKeys":
		ks := []string{}
		for k := range s[ext] {
			ks = append(ks, k)
		}
		sort.Strings(ks)
		return ks, nil
	case "$setPassword", "$deletePassword":
		if s[ext] == nil {
			s[ext] = map[string]string{}
		}
		if method == "$setPassword" {
			s[ext][key] = argStr(args, 2)
		} else {
			delete(s[ext], key)
		}
		b, _ := json.Marshal(s)
		_ = os.MkdirAll(filepath.Dir(m.secretsFile()), 0o700)
		return nil, os.WriteFile(m.secretsFile(), b, 0o600)
	}
	return nil, nil
}

// ---------- configuración ----------

func (m *Main) configuration(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	key := argStr(args, 1)
	var val any
	m.mu.Lock()
	switch method {
	case "$updateConfigurationOption":
		argAny(args, 2, &val)
		m.user[key] = val
	case "$removeConfigurationOption":
		delete(m.user, key)
	}
	m.mu.Unlock()
	m.b.SetSetting(key, val)
	m.h.R.Notify("ExtHostConfiguration", "$acceptConfigurationChanged", m.configData(), map[string]any{"keys": []string{key}, "overrides": []any{}})
	return nil, nil
}

// configData: IConfigurationInitData con los valores por defecto de las extensiones y los del usuario.
func (m *Main) configData() map[string]any {
	defs, keys, scopes := Defaults(m.h.opt.Exts)
	model := func(c map[string]any, k []string) map[string]any {
		if k == nil {
			k = []string{}
		}
		return map[string]any{"contents": c, "keys": k, "overrides": []any{}}
	}
	m.mu.Lock()
	ukeys := make([]string, 0, len(m.user))
	flat := map[string]any{}
	for k, v := range m.user {
		ukeys = append(ukeys, k)
		flat[k] = v
	}
	m.mu.Unlock()
	sort.Strings(ukeys)
	empty := model(map[string]any{}, nil)
	nested, _ := Nested(flat)
	user := model(nested, ukeys)
	return map[string]any{"defaults": model(defs, keys), "policy": empty, "application": empty, "userLocal": user, "userRemote": empty,
		"workspace": empty, "folders": []any{}, "configurationScopes": scopes}
}

// ---------- lenguajes ----------

func (m *Main) languageFeatures(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch {
	case method == "$unregister":
		m.mu.Lock()
		delete(m.provs, argInt(args, 0))
		m.mu.Unlock()
	case strings.HasPrefix(method, "$register"):
		kind := strings.TrimPrefix(method, "$register")
		kind = strings.TrimSuffix(strings.TrimSuffix(kind, "Provider"), "Support")
		p := provider{Handle: argInt(args, 0), Kind: kind}
		argAny(args, 1, &p.Selector)
		if kind == "Completions" || kind == "SignatureHelp" {
			argAny(args, 2, &p.Triggers)
		}
		m.mu.Lock()
		m.provs[p.Handle] = p
		m.mu.Unlock()
	}
	return nil, nil
}

func (m *Main) languages(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$tokensAtPosition":
		return Undefined, nil
	case "$setLanguageStatus":
		// Sólo se ven los del documento activo, agrupados (langstatus.go).
		var raw json.RawMessage
		if len(args) > 1 {
			raw = args[1]
		}
		m.setLanguageStatus(argInt(args, 0), raw)
	case "$removeLanguageStatus":
		m.removeLanguageStatus(argInt(args, 0))
	}
	return nil, nil
}

// ---------- espacio de trabajo ----------

func (m *Main) workspace(method string, args []json.RawMessage, cancel <-chan struct{}) (any, error) {
	switch method {
	case "$startFileSearch":
		var o struct {
			IncludePattern any
			Excludes       []string
			MaxResults     int
		}
		argAny(args, 1, &o)
		inc, _ := o.IncludePattern.(string)
		if mp, ok := o.IncludePattern.(map[string]any); ok {
			inc, _ = mp["pattern"].(string)
		}
		max := o.MaxResults
		if max <= 0 || max > 20000 {
			max = 20000
		}
		folders := m.h.opt.Folders
		if u := argURI(args, 0); u.Scheme == "file" {
			folders = []string{filepath.FromSlash(u.Path)}
		}
		out := []map[string]any{}
		for _, root := range folders {
			_ = filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
				if err != nil || len(out) >= max {
					return filepath.SkipDir
				}
				select {
				case <-cancel:
					return filepath.SkipAll
				default:
				}
				name := d.Name()
				if d.IsDir() {
					if p != root && (name == ".git" || name == "node_modules" || name == "target" || name == ".venv" || name == "__pycache__") {
						return filepath.SkipDir
					}
					return nil
				}
				rel, _ := filepath.Rel(root, p)
				if inc == "" || Glob(inc, filepath.ToSlash(rel)) {
					out = append(out, uriOf(p))
				}
				return nil
			})
		}
		return out, nil
	case "$checkExists":
		return true, nil
	case "$saveAll", "$requestWorkspaceTrust", "$isResourceTrusted", "$requestResourceTrust":
		return true, nil
	case "$save":
		var u map[string]any
		argAny(args, 0, &u)
		return u, nil
	case "$resolveDecoding":
		return map[string]any{"preferredEncoding": "utf8", "guessEncoding": false, "candidateGuessEncodings": []string{}}, nil
	case "$resolveEncoding":
		return map[string]any{"encoding": "utf8", "addBOM": false}, nil
	case "$validateDetectedEncoding":
		return argStr(args, 1), nil
	case "$loadCertificates":
		return []string{}, nil
	}
	return Undefined, nil
}

// ---------- terminal ----------

func (m *Main) terminal(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	id := strings.Trim(string(firstArg(args)), "\"")
	switch method {
	case "$createTerminal":
		var c struct {
			Name, ShellPath string
			ShellArgs       any
			Cwd             any
			Env             map[string]string
		}
		argAny(args, 1, &c)
		cwd, _ := c.Cwd.(string)
		if mp, ok := c.Cwd.(map[string]any); ok {
			cwd, _ = mp["path"].(string)
		}
		var sa []string
		switch v := c.ShellArgs.(type) {
		case string:
			sa = []string{v}
		case []any:
			for _, x := range v {
				sa = append(sa, fmt.Sprint(x))
			}
		}
		m.b.Terminal(id, c.Name, cwd, c.ShellPath, sa, c.Env)
	case "$sendText":
		m.b.TerminalSend(id, argStr(args, 1), argBool(args, 2))
	case "$show":
		// Crear la terminal no abre el panel (como VS Code): sólo show().
		m.b.TerminalShow(id)
	}
	return nil, nil
}

func firstArg(args []json.RawMessage) json.RawMessage {
	if len(args) == 0 {
		return nil
	}
	return args[0]
}

// Glob: patrones de VS Code (**, *, ?, {a,b}) sobre rutas con «/».
func Glob(pat, p string) bool {
	if i := strings.IndexByte(pat, '{'); i >= 0 {
		if j := strings.IndexByte(pat[i:], '}'); j > 0 {
			for _, alt := range strings.Split(pat[i+1:i+j], ",") {
				if Glob(pat[:i]+alt+pat[i+j+1:], p) {
					return true
				}
			}
			return false
		}
	}
	return globParts(strings.Split(pat, "/"), strings.Split(p, "/"))
}

func globParts(ps, xs []string) bool {
	for len(ps) > 0 {
		if ps[0] == "**" {
			for k := 0; k <= len(xs); k++ {
				if globParts(ps[1:], xs[k:]) {
					return true
				}
			}
			return false
		}
		if len(xs) == 0 {
			return false
		}
		if ok, _ := filepath.Match(ps[0], xs[0]); !ok {
			return false
		}
		ps, xs = ps[1:], xs[1:]
	}
	return len(xs) == 0
}
