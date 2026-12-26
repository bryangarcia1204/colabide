package exthost

// Vistas web de las extensiones (paneles, editores propios y vistas laterales).
// El host manda el HTML y los mensajes; la UI los pinta con WebKit (wry) y devuelve lo que
// la página manda (acquireVsCodeApi().postMessage). Los recursos locales sólo se sirven dentro
// de las raíces que la extensión declara (localResourceRoots, o su carpeta y el proyecto).

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

// WebviewEvent: lo que la UI tiene que hacer con una vista web.
type WebviewEvent struct {
	Kind     string   `json:"kind"` // open | html | title | post | close | reveal
	Handle   string   `json:"handle"`
	Where    string   `json:"where,omitempty"` // panel | editor | view
	Title    string   `json:"title,omitempty"`
	ViewType string   `json:"view_type,omitempty"`
	Ext      string   `json:"ext,omitempty"`
	ExtDir   string   `json:"ext_dir,omitempty"`
	Roots    []string `json:"roots,omitempty"`
	Scripts  bool     `json:"scripts,omitempty"`
	Path     string   `json:"path,omitempty"` // editor propio: el archivo
	Rel      string   `json:"rel,omitempty"`  // el mismo, relativo al proyecto (para «Abrir como texto»)
	HTML     string   `json:"html,omitempty"`
	Buffers  []string `json:"buffers,omitempty"` // ArrayBuffers del mensaje, en base64
	Message  string   `json:"message,omitempty"` // JSON ya serializado
	// Retain: la extensión pidió retainContextWhenHidden; si no, la UI puede destruir la página
	// oculta para liberar memoria y recrearla (con su HTML y su estado) al volver a mostrarla.
	Retain bool `json:"retain,omitempty"`
}

// cmdPolicy: enableCommandUris de la vista (true = todos; lista = sólo esos comandos).
type cmdPolicy struct {
	all bool
	ids []string
}

func (c cmdPolicy) allows(id string) bool {
	if id == "" {
		return false
	}
	if c.all {
		return true
	}
	for _, x := range c.ids {
		if x == id {
			return true
		}
	}
	return false
}

// parseCmdPolicy lee enableCommandUris (boolean o lista de ids) de las opciones de la vista.
func parseCmdPolicy(opts json.RawMessage) cmdPolicy {
	var o struct {
		EnableCommandUris json.RawMessage `json:"enableCommandUris"`
	}
	_ = json.Unmarshal(opts, &o)
	var b bool
	if json.Unmarshal(o.EnableCommandUris, &b) == nil {
		return cmdPolicy{all: b}
	}
	var ids []string
	if json.Unmarshal(o.EnableCommandUris, &ids) == nil {
		return cmdPolicy{ids: ids}
	}
	return cmdPolicy{}
}

// parseRetain: retainContextWhenHidden de unas opciones de panel (o de vista lateral).
func parseRetain(opts json.RawMessage) bool {
	var o struct {
		RetainContextWhenHidden bool `json:"retainContextWhenHidden"`
	}
	_ = json.Unmarshal(opts, &o)
	return o.RetainContextWhenHidden
}

// parseCommandURI: «command:id?args» → id y argumentos (JSON codificado en la URI; si no es
// una lista, es el único argumento, como en VS Code).
func parseCommandURI(href string) (string, []json.RawMessage, error) {
	rest, ok := strings.CutPrefix(href, "command:")
	if !ok || len(href) > 64<<10 {
		return "", nil, errors.New("enlace de comando no válido")
	}
	id, query, _ := strings.Cut(rest, "?")
	if i := strings.IndexByte(query, '#'); i >= 0 {
		query = query[:i]
	}
	if i := strings.IndexByte(id, '#'); i >= 0 {
		id = id[:i]
	}
	if dec, err := url.PathUnescape(id); err == nil {
		id = dec
	}
	if id == "" || strings.ContainsAny(id, " /\\\n") {
		return "", nil, errors.New("enlace de comando no válido")
	}
	if query == "" {
		return id, nil, nil
	}
	// Como decodeURIComponent de VS Code: «+» se queda como está (no es un espacio).
	dec, err := url.PathUnescape(query)
	if err != nil {
		return "", nil, errors.New("argumentos del enlace no válidos")
	}
	var list []json.RawMessage
	if json.Unmarshal([]byte(dec), &list) == nil {
		return id, list, nil
	}
	if !json.Valid([]byte(dec)) {
		return "", nil, errors.New("argumentos del enlace no válidos")
	}
	return id, []json.RawMessage{json.RawMessage(dec)}, nil
}

type webview struct {
	where    string
	viewType string
	ext      string
	extDir   string
	roots    []string
	path     string // editor propio
	cmds     cmdPolicy
	lastCmd  time.Time // enlaces command: como mucho uno cada 300 ms por vista
}

type editorProvider struct {
	ext     string
	extDir  string
	custom  bool // CustomEditorProvider (documento propio) o CustomTextEditorProvider
	options json.RawMessage
	retain  bool // retainContextWhenHidden
}

type webviews struct {
	mu      sync.Mutex
	open    map[string]*webview
	editors map[string]editorProvider // viewType →
	views   map[string]editorProvider // viewType → proveedor de vista lateral
	n       int
	project string
	opening map[string]bool // viewType|ruta de los editores propios que se están abriendo
}

func newWebviews(project string) *webviews {
	return &webviews{open: map[string]*webview{}, editors: map[string]editorProvider{}, views: map[string]editorProvider{}, project: project, opening: map[string]bool{}}
}

type extRef struct {
	ID       json.RawMessage `json:"id"`
	Location uriJSON         `json:"location"`
}

func (e extRef) id() string {
	var s string
	if json.Unmarshal(e.ID, &s) == nil {
		return s
	}
	var o struct {
		Value string `json:"value"`
	}
	_ = json.Unmarshal(e.ID, &o)
	return o.Value
}

// roots: localResourceRoots si las hay; si no, la carpeta de la extensión y el proyecto (como VS Code).
func (w *webviews) roots(opts json.RawMessage, extDir string) ([]string, bool) {
	var o struct {
		EnableScripts      bool      `json:"enableScripts"`
		LocalResourceRoots []uriJSON `json:"localResourceRoots"`
	}
	_ = json.Unmarshal(opts, &o)
	var out []string
	if o.LocalResourceRoots != nil {
		for _, u := range o.LocalResourceRoots {
			if p, err := u.file(); err == nil {
				out = append(out, filepath.Clean(p))
			}
		}
	} else {
		if extDir != "" {
			out = append(out, extDir)
		}
		if w.project != "" {
			out = append(out, w.project)
		}
	}
	return out, o.EnableScripts
}

func (m *Main) webviewHandlers() {
	r := m.h.R
	r.handlers["MainThreadWebviews"] = m.webviewsMain
	r.handlers["MainThreadWebviewPanels"] = m.webviewPanels
	r.handlers["MainThreadWebviewViews"] = m.webviewViews
	r.handlers["MainThreadCustomEditors"] = m.customEditors
}

func (m *Main) webviewsMain(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	h := argStr(args, 0)
	switch method {
	case "$setHtml":
		m.b.Webview(WebviewEvent{Kind: "html", Handle: h, HTML: argStr(args, 1)})
	case "$setOptions":
		w := m.wv
		w.mu.Lock()
		if v := w.open[h]; v != nil && len(args) > 1 {
			v.roots, _ = w.roots(args[1], v.extDir)
			v.cmds = parseCmdPolicy(args[1])
		}
		w.mu.Unlock()
	case "$postMessage":
		// Tras el mensaje vienen sus ArrayBuffers (VSBuffer), que llegan como {"$buf": base64}.
		var bufs []string
		for _, a := range args[min(2, len(args)):] {
			var b struct {
				Buf string `json:"$buf"`
			}
			_ = json.Unmarshal(a, &b)
			bufs = append(bufs, b.Buf)
		}
		m.b.Webview(WebviewEvent{Kind: "post", Handle: h, Message: argStr(args, 1), Buffers: bufs})
		return true, nil
	}
	return nil, nil
}

func (m *Main) webviewPanels(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$createWebviewPanel":
		var ext extRef
		argAny(args, 0, &ext)
		h, viewType := argStr(args, 1), argStr(args, 2)
		var init struct {
			Title          string          `json:"title"`
			WebviewOptions json.RawMessage `json:"webviewOptions"`
			PanelOptions   json.RawMessage `json:"panelOptions"`
		}
		argAny(args, 3, &init)
		dir, _ := ext.Location.file()
		m.openWebviewRel(h, "panel", viewType, ext.id(), dir, init.Title, init.WebviewOptions, "", "", parseRetain(init.PanelOptions))
	case "$disposeWebview":
		m.closeWebview(argStr(args, 0), false)
	case "$setTitle":
		m.b.Webview(WebviewEvent{Kind: "title", Handle: argStr(args, 0), Title: argStr(args, 1)})
	}
	// $reveal, $setIconPath, $registerSerializer…: nada que pintar.
	return nil, nil
}

func (m *Main) webviewViews(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$registerWebviewViewProvider":
		var ext extRef
		argAny(args, 0, &ext)
		dir, _ := ext.Location.file()
		var opts json.RawMessage
		if len(args) > 2 {
			opts = args[2]
		}
		m.wv.mu.Lock()
		m.wv.views[argStr(args, 1)] = editorProvider{ext: ext.id(), extDir: dir, retain: parseRetain(opts)}
		m.wv.mu.Unlock()
	case "$unregisterWebviewViewProvider":
		m.wv.mu.Lock()
		delete(m.wv.views, argStr(args, 0))
		m.wv.mu.Unlock()
	case "$setWebviewViewTitle":
		m.b.Webview(WebviewEvent{Kind: "title", Handle: argStr(args, 0), Title: argStr(args, 1)})
	}
	return nil, nil
}

func (m *Main) customEditors(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$registerTextEditorProvider", "$registerCustomEditorProvider":
		var ext extRef
		argAny(args, 0, &ext)
		dir, _ := ext.Location.file()
		var opts json.RawMessage
		if len(args) > 2 {
			opts = args[2]
		}
		m.wv.mu.Lock()
		m.wv.editors[argStr(args, 1)] = editorProvider{ext: ext.id(), extDir: dir, custom: method == "$registerCustomEditorProvider", options: opts, retain: parseRetain(opts)}
		m.wv.mu.Unlock()
	case "$unregisterEditorProvider":
		m.wv.mu.Lock()
		delete(m.wv.editors, argStr(args, 0))
		m.wv.mu.Unlock()
	}
	// $onDidEdit / $onContentChange: el documento propio cambió (guardar queda para la extensión).
	return nil, nil
}

func (m *Main) openWebviewRel(h, where, viewType, ext, extDir, title string, opts json.RawMessage, path, rel string, retain bool) {
	roots, scripts := m.wv.roots(opts, extDir)
	m.wv.mu.Lock()
	m.wv.open[h] = &webview{where: where, viewType: viewType, ext: ext, extDir: extDir, roots: roots, path: path, cmds: parseCmdPolicy(opts)}
	m.wv.mu.Unlock()
	m.b.Webview(WebviewEvent{Kind: "open", Handle: h, Where: where, Title: title, ViewType: viewType, Ext: ext, ExtDir: extDir, Roots: roots, Scripts: scripts, Path: path, Rel: rel, Retain: retain})
}

// closeWebview: byUser = lo cerró la persona (se avisa al host); si no, lo cerró la extensión.
func (m *Main) closeWebview(h string, byUser bool) {
	m.wv.mu.Lock()
	v := m.wv.open[h]
	delete(m.wv.open, h)
	m.wv.mu.Unlock()
	if v == nil {
		return
	}
	m.b.Webview(WebviewEvent{Kind: "close", Handle: h})
	if !byUser {
		return
	}
	switch v.where {
	case "view":
		m.h.R.Notify("ExtHostWebviewViews", "$disposeWebviewView", h)
	default:
		m.h.R.Notify("ExtHostWebviewPanels", "$onDidDisposeWebviewPanel", h)
		if v.where == "editor" && v.path != "" {
			m.h.R.Notify("ExtHostCustomEditors", "$disposeCustomDocument", FileURI(v.path), v.viewType)
		}
	}
}

// ---------- lo que pide la UI ----------

// WebviewMessage: la página mandó un mensaje (acquireVsCodeApi().postMessage).
func (m *Main) WebviewMessage(h, msg string, bufs [][]byte) {
	// El host hace «buffers.value»: el JSON es directamente la lista de referencias.
	refs := make([]any, len(bufs))
	for i := range bufs {
		refs[i] = map[string]int{"$$ref$$": i}
	}
	m.h.R.NotifyMixed("ExtHostWebviews", "$onMessage", h, msg, WithBuffers{JSON: refs, Bufs: bufs})
}

// WebviewClosed: la persona cerró la vista.
func (m *Main) WebviewClosed(h string) { m.closeWebview(h, true) }

// WebviewCommand: la persona pulsó un enlace «command:» en la página. Sólo se ejecuta si la vista
// lo permite (enableCommandUris: true, o el comando está en su lista), como en VS Code.
func (m *Main) WebviewCommand(h, href string) (any, error) {
	id, args, err := parseCommandURI(href)
	if err != nil {
		return nil, err
	}
	m.wv.mu.Lock()
	v := m.wv.open[h]
	if v == nil {
		m.wv.mu.Unlock()
		return nil, errors.New("la vista web ya no está abierta")
	}
	if !v.cmds.allows(id) {
		m.wv.mu.Unlock()
		return nil, errors.New("esta vista no permite ejecutar el comando " + id)
	}
	if time.Since(v.lastCmd) < 300*time.Millisecond {
		m.wv.mu.Unlock()
		return nil, errors.New("demasiados enlaces de comando seguidos")
	}
	v.lastCmd = time.Now()
	m.wv.mu.Unlock()
	m.h.activate("onCommand:" + id)
	return m.builtinCommand(id, args)
}

// WebviewVisible: la UI destruyó (oculta, sin retainContextWhenHidden) o recreó la página; se
// avisa a la extensión para que vuelva a mandar lo que necesite, como hace VS Code.
func (m *Main) WebviewVisible(h string, visible bool) {
	m.wv.mu.Lock()
	v := m.wv.open[h]
	m.wv.mu.Unlock()
	if v == nil {
		return
	}
	if v.where == "view" {
		m.h.R.Notify("ExtHostWebviewViews", "$onDidChangeWebviewViewVisibility", h, visible)
		return
	}
	state := map[string]any{h: map[string]any{"active": visible, "visible": visible, "position": 0}}
	m.h.R.Notify("ExtHostWebviewPanels", "$onDidChangeWebviewPanelViewStates", state)
}

// WebviewRoots: raíces permitidas de una vista abierta (para servir recursos).
func (m *Main) WebviewRoots(h string) []string {
	m.wv.mu.Lock()
	defer m.wv.mu.Unlock()
	if v := m.wv.open[h]; v != nil {
		return append([]string(nil), v.roots...)
	}
	return nil
}

func (m *Main) newHandle() string {
	m.wv.mu.Lock()
	defer m.wv.mu.Unlock()
	m.wv.n++
	return fmt.Sprintf("colabide-wv-%d", m.wv.n)
}

func (m *Main) waitProvider(list func() bool) bool {
	for i := 0; i < 50; i++ {
		if list() {
			return true
		}
		time.Sleep(100 * time.Millisecond)
	}
	return false
}

// OpenCustomEditor: abre un archivo con el editor propio de una extensión (p. ej. SQLite Viewer).
func (m *Main) OpenCustomEditor(path, rel, viewType string) error {
	// Ya abierto (o abriéndose): sólo se trae delante; el host no admite el mismo documento dos veces.
	key := viewType + "|" + path
	m.wv.mu.Lock()
	for h, w := range m.wv.open {
		if w.where == "editor" && w.path == path && w.viewType == viewType {
			m.wv.mu.Unlock()
			m.b.Webview(WebviewEvent{Kind: "reveal", Handle: h})
			return nil
		}
	}
	if m.wv.opening[key] {
		m.wv.mu.Unlock()
		return nil
	}
	m.wv.opening[key] = true
	m.wv.mu.Unlock()
	defer func() {
		m.wv.mu.Lock()
		delete(m.wv.opening, key)
		m.wv.mu.Unlock()
	}()
	m.h.activate("onCustomEditor:" + viewType)
	var p editorProvider
	ok := m.waitProvider(func() bool {
		m.wv.mu.Lock()
		defer m.wv.mu.Unlock()
		var found bool
		p, found = m.wv.editors[viewType]
		return found
	})
	if !ok {
		return errors.New("la extensión no registró su editor " + viewType)
	}
	uri := FileURI(path)
	if p.custom {
		if _, err := m.h.R.CallCancel("ExtHostCustomEditors", "$createCustomDocument", time.Minute, nil, uri, viewType, nil, nil); err != nil {
			return err
		}
	} else {
		// Editor de texto propio: el documento tiene que existir en el host.
		m.mu.Lock()
		_, have := m.docs[path]
		m.mu.Unlock()
		if !have {
			b, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			if len(b) > 32<<20 {
				return errors.New("el archivo es demasiado grande para un editor de texto propio")
			}
			m.OpenDoc(path, string(b))
		}
	}
	h := m.newHandle()
	m.openWebviewRel(h, "editor", viewType, p.ext, p.extDir, filepath.Base(path), p.options, path, rel, p.retain)
	init := map[string]any{"title": filepath.Base(path), "contentOptions": json.RawMessage(orEmpty(p.options)), "options": json.RawMessage(orEmpty(p.options)), "active": true}
	if _, err := m.h.R.CallCancel("ExtHostCustomEditors", "$resolveCustomEditor", time.Minute, nil, uri, h, viewType, init, 0); err != nil {
		m.closeWebview(h, false)
		return err
	}
	return nil
}

// ResolveView: muestra la vista lateral (webview) de una extensión.
func (m *Main) ResolveView(viewType, title string) (string, error) {
	m.h.activate("onView:" + viewType)
	var p editorProvider
	if !m.waitProvider(func() bool {
		m.wv.mu.Lock()
		defer m.wv.mu.Unlock()
		var found bool
		p, found = m.wv.views[viewType]
		return found
	}) {
		return "", errors.New("la extensión no registró la vista " + viewType)
	}
	h := m.newHandle()
	m.openWebviewRel(h, "view", viewType, p.ext, p.extDir, title, nil, "", "", p.retain)
	if _, err := m.h.R.CallCancel("ExtHostWebviewViews", "$resolveWebviewView", time.Minute, nil, h, viewType, title, nil); err != nil {
		m.closeWebview(h, false)
		return "", err
	}
	return h, nil
}

func orEmpty(b json.RawMessage) []byte {
	if len(b) == 0 {
		return []byte("{}")
	}
	return b
}
