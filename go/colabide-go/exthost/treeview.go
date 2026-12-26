package exthost

// Vistas de árbol de las extensiones (TreeDataProvider). Las vistas se declaran en
// contributes.views (las que no son type webview); la extensión registra su proveedor
// (MainThreadTreeViews.$registerTreeViewDataProvider) al activarse con onView:<id>, y la UI pide
// los hijos de cada fila sólo al desplegarla (ExtHostTreeViews.$getChildren). Los comandos de las
// filas se quedan aquí (la UI sólo manda vista + fila), así una fila no puede pedir otro comando.

import (
	"encoding/json"
	"errors"
	"fmt"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

// TreeItem: una fila tal como la pinta la UI.
type TreeItem struct {
	Handle      string `json:"handle"`
	Parent      string `json:"parent,omitempty"`
	Label       string `json:"label"`
	Description string `json:"description,omitempty"`
	Tooltip     string `json:"tooltip,omitempty"`
	Collapsible int    `json:"collapsible"` // 0 hoja, 1 plegada, 2 desplegada
	ThemeIcon   string `json:"theme_icon,omitempty"`
	Icon        string `json:"icon,omitempty"` // ruta absoluta (dentro de la extensión)
	Resource    string `json:"resource,omitempty"`
	Context     string `json:"context,omitempty"`
	HasCommand  bool   `json:"has_command,omitempty"`
	command     *treeCommand
}

type treeCommand struct {
	ID   string
	Args []json.RawMessage
}

// TreeEvent: lo que la UI tiene que hacer con una vista de árbol.
type TreeEvent struct {
	Kind        string     `json:"kind"` // registered | refresh | update | message | title | badge | reveal | disposed | clear
	View        string     `json:"view,omitempty"`
	Items       []TreeItem `json:"items,omitempty"`
	Text        string     `json:"text,omitempty"`
	Description string     `json:"description,omitempty"`
	Badge       string     `json:"badge,omitempty"`
	Chain       []string   `json:"chain,omitempty"` // reveal: filas desde la raíz hasta la buscada
	Expand      bool       `json:"expand,omitempty"`
	Select      bool       `json:"select,omitempty"`
}

// TreeBridge: el puente que sabe pintar vistas de árbol (opcional: un Bridge sin este método
// sigue valiendo, sólo que sin árboles).
type TreeBridge interface {
	TreeView(ev TreeEvent)
}

// Límites: una extensión rota no llena la memoria de filas ni de comandos guardados.
const (
	treeMaxChildren = 5000
	treeMaxCommands = 20000
)

type treeView struct {
	registered bool
	visible    bool
	waiters    []chan struct{}
	cmds       map[string]*treeCommand // fila → comando (lo que se ve o se vio desde el último refresco)
}

type trees struct {
	mu    sync.Mutex
	views map[string]*treeView
}

func (m *Main) treeState() *trees {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.tv == nil {
		m.tv = &trees{views: map[string]*treeView{}}
	}
	return m.tv
}

func (t *trees) view(id string) *treeView {
	v := t.views[id]
	if v == nil {
		v = &treeView{cmds: map[string]*treeCommand{}}
		t.views[id] = v
	}
	return v
}

func (m *Main) treeHandlers() {
	m.h.R.handlers["MainThreadTreeViews"] = m.treeViews
}

func (m *Main) treeEmit(ev TreeEvent) {
	if tb, ok := m.b.(TreeBridge); ok {
		tb.TreeView(ev)
	}
}

// treeOwner: extensión (id y carpeta) que declara la vista en su package.json.
func (m *Main) treeOwner(view string) (string, string) {
	if m.h == nil {
		return "", ""
	}
	for _, e := range m.h.opt.Exts {
		c, _ := e.Manifest["contributes"].(map[string]any)
		views, _ := c["views"].(map[string]any)
		for _, arr := range views {
			list, _ := arr.([]any)
			for _, x := range list {
				if o, ok := x.(map[string]any); ok && o["id"] == view {
					return e.ID, e.Dir
				}
			}
		}
	}
	return "", ""
}

func (m *Main) treeViews(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	view := argStr(args, 0)
	t := m.treeState()
	if ext, _ := m.treeOwner(view); ext != "" && m.h != nil && m.h.R != nil {
		m.h.R.stats.addExt(ext)
	}
	switch method {
	case "$registerTreeViewDataProvider":
		t.mu.Lock()
		v := t.view(view)
		v.registered = true
		ws := v.waiters
		v.waiters = nil
		visible := v.visible
		t.mu.Unlock()
		for _, w := range ws {
			close(w)
		}
		if visible && m.h != nil {
			m.h.R.Notify("ExtHostTreeViews", "$setVisible", view, true) // ya se estaba mostrando
		}
		m.treeEmit(TreeEvent{Kind: "registered", View: view})
	case "$refresh":
		var items map[string]json.RawMessage
		argAny(args, 1, &items)
		if len(items) == 0 {
			t.mu.Lock()
			t.view(view).cmds = map[string]*treeCommand{}
			t.mu.Unlock()
			m.treeEmit(TreeEvent{Kind: "refresh", View: view})
			return nil, nil
		}
		_, dir := m.treeOwner(view)
		out := make([]TreeItem, 0, len(items))
		for _, raw := range items {
			if it, ok := parseTreeItem(raw, dir); ok {
				out = append(out, it)
			}
		}
		m.treeRemember(view, out)
		m.treeEmit(TreeEvent{Kind: "update", View: view, Items: out})
	case "$reveal":
		var info struct {
			Item        json.RawMessage   `json:"item"`
			ParentChain []json.RawMessage `json:"parentChain"`
		}
		argAny(args, 1, &info)
		var opts struct {
			Select bool `json:"select"`
			Focus  bool `json:"focus"`
			Expand any  `json:"expand"`
		}
		argAny(args, 2, &opts)
		_, dir := m.treeOwner(view)
		ev := TreeEvent{Kind: "reveal", View: view, Select: opts.Select || opts.Focus}
		switch e := opts.Expand.(type) {
		case bool:
			ev.Expand = e
		case float64:
			ev.Expand = e > 0
		}
		for _, raw := range append(info.ParentChain, info.Item) {
			if it, ok := parseTreeItem(raw, dir); ok {
				ev.Items = append(ev.Items, it)
				ev.Chain = append(ev.Chain, it.Handle)
			}
		}
		m.treeRemember(view, ev.Items)
		m.treeEmit(ev)
	case "$setMessage":
		m.treeEmit(TreeEvent{Kind: "message", View: view, Text: textOrMarkdown(args, 1)})
	case "$setTitle":
		m.treeEmit(TreeEvent{Kind: "title", View: view, Text: argStr(args, 1), Description: argStr(args, 2)})
	case "$setBadge":
		var b *struct {
			Value   float64 `json:"value"`
			Tooltip string  `json:"tooltip"`
		}
		argAny(args, 1, &b)
		ev := TreeEvent{Kind: "badge", View: view}
		if b != nil && b.Value != 0 {
			ev.Badge = fmt.Sprint(int64(b.Value))
			ev.Text = b.Tooltip
		}
		m.treeEmit(ev)
	case "$disposeTree":
		t.mu.Lock()
		delete(t.views, view)
		t.mu.Unlock()
		m.treeEmit(TreeEvent{Kind: "disposed", View: view})
	case "$resolveDropFileData":
		return nil, nil
	}
	return nil, nil
}

// textOrMarkdown: un argumento que puede ser texto o IMarkdownString ({value}).
func textOrMarkdown(args []json.RawMessage, i int) string {
	var v any
	argAny(args, i, &v)
	switch t := v.(type) {
	case string:
		return t
	case map[string]any:
		s, _ := t["value"].(string)
		return s
	}
	return ""
}

// treeRemember guarda los comandos de las filas que ve la UI (con tope).
func (m *Main) treeRemember(view string, items []TreeItem) {
	t := m.treeState()
	t.mu.Lock()
	defer t.mu.Unlock()
	v := t.view(view)
	for _, it := range items {
		if it.command == nil {
			delete(v.cmds, it.Handle)
			continue
		}
		if len(v.cmds) >= treeMaxCommands {
			v.cmds = map[string]*treeCommand{} // se olvidan los viejos; la UI vuelve a pedir lo que vea
		}
		v.cmds[it.Handle] = it.command
	}
}

// parseTreeItem: ITreeItem del host → fila. dir: carpeta de la extensión (los iconos deben estar dentro).
func parseTreeItem(raw json.RawMessage, dir string) (TreeItem, bool) {
	var r struct {
		Handle           string          `json:"handle"`
		ParentHandle     string          `json:"parentHandle"`
		CollapsibleState int             `json:"collapsibleState"`
		Label            json.RawMessage `json:"label"`
		Description      json.RawMessage `json:"description"`
		Tooltip          json.RawMessage `json:"tooltip"`
		Icon             *uriJSON        `json:"icon"`
		IconDark         *uriJSON        `json:"iconDark"`
		ThemeIcon        *struct {
			ID string `json:"id"`
		} `json:"themeIcon"`
		ResourceURI  *uriJSON `json:"resourceUri"`
		ContextValue string   `json:"contextValue"`
		Command      *struct {
			ID        string            `json:"id"`
			Arguments []json.RawMessage `json:"arguments"`
		} `json:"command"`
	}
	if json.Unmarshal(raw, &r) != nil || r.Handle == "" {
		return TreeItem{}, false
	}
	it := TreeItem{Handle: r.Handle, Parent: r.ParentHandle, Collapsible: r.CollapsibleState, Context: r.ContextValue}
	if it.Collapsible < 0 || it.Collapsible > 2 {
		it.Collapsible = 0
	}
	// label: texto (hosts viejos) o ITreeItemLabel {label, highlights}.
	var ls string
	if json.Unmarshal(r.Label, &ls) == nil {
		it.Label = ls
	} else {
		var lo struct {
			Label string `json:"label"`
		}
		_ = json.Unmarshal(r.Label, &lo)
		it.Label = lo.Label
	}
	if r.ResourceURI != nil && r.ResourceURI.Scheme == "file" {
		it.Resource = filepath.FromSlash(r.ResourceURI.Path)
		if it.Label == "" {
			it.Label = filepath.Base(it.Resource)
		}
	}
	var ds string
	if json.Unmarshal(r.Description, &ds) == nil {
		it.Description = ds
	} else if string(r.Description) == "true" && it.Resource != "" {
		it.Description = filepath.Dir(it.Resource) // como VS Code: la carpeta del recurso
	}
	var ts string
	if json.Unmarshal(r.Tooltip, &ts) == nil {
		it.Tooltip = ts
	} else {
		var to struct {
			Value string `json:"value"`
		}
		_ = json.Unmarshal(r.Tooltip, &to)
		it.Tooltip = to.Value
	}
	if r.ThemeIcon != nil {
		it.ThemeIcon = r.ThemeIcon.ID
	}
	for _, ic := range []*uriJSON{r.IconDark, r.Icon} { // tema oscuro primero
		if ic != nil && ic.Scheme == "file" && it.Icon == "" {
			it.Icon = insideDir(dir, filepath.FromSlash(ic.Path))
		}
	}
	if r.Command != nil && r.Command.ID != "" {
		it.command = &treeCommand{ID: r.Command.ID, Args: r.Command.Arguments}
		it.HasCommand = true
	}
	const maxText = 2000
	it.Label = clip(it.Label, maxText)
	it.Description = clip(it.Description, maxText)
	it.Tooltip = clip(it.Tooltip, 8*maxText)
	return it, true
}

func clip(s string, n int) string {
	if len(s) <= n {
		return s
	}
	for n > 0 && !utf8StartByte(s[n]) {
		n--
	}
	return s[:n] + "…"
}

func utf8StartByte(b byte) bool { return b&0xC0 != 0x80 }

// insideDir: p si (ya resueltos los enlaces) cae dentro de dir; si no, "".
func insideDir(dir, p string) string {
	if dir == "" || p == "" {
		return ""
	}
	root, err1 := filepath.EvalSymlinks(dir)
	q, err2 := filepath.EvalSymlinks(p)
	if err1 != nil || err2 != nil || !strings.HasPrefix(q, root+string(filepath.Separator)) {
		return ""
	}
	return q
}

// parseChildren: respuesta de $getChildren. Desde 1.88 es [[índice, ...hijos], ...] (una lista
// por cada fila pedida); antes, la lista de hijos directamente.
func parseChildren(raw json.RawMessage, dir string) []TreeItem {
	var outer []json.RawMessage
	if json.Unmarshal(raw, &outer) != nil {
		return nil
	}
	var elems []json.RawMessage
	for _, o := range outer {
		if t := strings.TrimSpace(string(o)); strings.HasPrefix(t, "[") {
			var inner []json.RawMessage
			if json.Unmarshal(o, &inner) == nil && len(inner) > 0 {
				elems = append(elems, inner[1:]...) // el primero es el índice de la fila pedida
			}
			continue
		}
		elems = append(elems, o)
	}
	out := make([]TreeItem, 0, len(elems))
	for _, e := range elems {
		if len(out) >= treeMaxChildren {
			break
		}
		if it, ok := parseTreeItem(e, dir); ok {
			out = append(out, it)
		}
	}
	return out
}

// treeProviderWait: cuánto se espera a que la extensión registre el proveedor de una vista.
var treeProviderWait = 15 * time.Second

// errNoTreeProvider: la extensión no registró el proveedor de la vista a tiempo.
var errNoTreeProvider = errors.New("la extensión no ha registrado esta vista (puede que no esté activa o que necesite un archivo concreto)")

// treeWait espera a que la vista tenga proveedor, activando la extensión (onView:<id>) si hace falta.
func (m *Main) treeWait(view string, timeout time.Duration, cancel <-chan struct{}) error {
	t := m.treeState()
	t.mu.Lock()
	v := t.view(view)
	if v.registered {
		t.mu.Unlock()
		return nil
	}
	w := make(chan struct{})
	v.waiters = append(v.waiters, w)
	t.mu.Unlock()
	if m.h != nil {
		go m.h.activate("onView:" + view)
	}
	select {
	case <-w:
		return nil
	case <-cancel:
		return errors.New("cancelada")
	case <-time.After(timeout):
		return errNoTreeProvider
	}
}

// TreeChildren: hijos de una fila (handle "" = la raíz de la vista).
func (m *Main) TreeChildren(view, handle string, cancel <-chan struct{}) ([]TreeItem, error) {
	if view == "" {
		return nil, errors.New("falta la vista")
	}
	if err := m.treeWait(view, treeProviderWait, cancel); err != nil {
		return nil, err
	}
	// Sin CancellationToken (Call, no CallCancel): con una petición cancelable el host añade el
	// token como último argumento y, pidiendo la raíz (sin lista de filas), el token ocupaba el
	// sitio de treeItemHandles: $getChildren recorría un «token» sin filas y devolvía [] siempre.
	var raw json.RawMessage
	var err error
	if handle == "" {
		raw, err = m.h.R.Call("ExtHostTreeViews", "$getChildren", 30*time.Second, view)
	} else {
		raw, err = m.h.R.Call("ExtHostTreeViews", "$getChildren", 30*time.Second, view, []string{handle})
	}
	if err != nil {
		treeDebugNote(view, handle, nil, 0, err)
		return nil, err
	}
	_, dir := m.treeOwner(view)
	items := parseChildren(raw, dir)
	treeDebugNote(view, handle, raw, len(items), nil)
	m.treeRemember(view, items)
	return items, nil
}

// TreeVisible: la UI muestra u oculta la vista (onDidChangeVisibility de la extensión).
func (m *Main) TreeVisible(view string, visible bool) {
	t := m.treeState()
	t.mu.Lock()
	v := t.view(view)
	changed := v.visible != visible
	v.visible = visible
	reg := v.registered
	t.mu.Unlock()
	if changed && reg && m.h != nil {
		m.h.R.Notify("ExtHostTreeViews", "$setVisible", view, visible)
	}
}

// TreeExpanded: la persona desplegó o plegó una fila (onDidExpandElement / onDidCollapseElement).
func (m *Main) TreeExpanded(view, handle string, expanded bool) {
	if m.h != nil && handle != "" {
		m.h.R.Notify("ExtHostTreeViews", "$setExpanded", view, handle, expanded)
	}
}

// TreeClick: clic en una fila: se selecciona y, si tiene comando, se ejecuta con sus argumentos.
func (m *Main) TreeClick(view, handle string) (any, error) {
	if m.h != nil {
		m.h.R.Notify("ExtHostTreeViews", "$setSelectionAndFocus", view, []string{handle}, handle)
	}
	t := m.treeState()
	t.mu.Lock()
	var c *treeCommand
	if v := t.views[view]; v != nil {
		c = v.cmds[handle]
	}
	t.mu.Unlock()
	if c == nil {
		return nil, nil
	}
	if m.h != nil {
		m.h.activate("onCommand:" + c.ID)
	}
	return m.builtinCommand(c.ID, c.Args)
}

// TreeVisibleCount: vistas de árbol que la UI está mostrando (para el apagado por inactividad).
func (m *Main) TreeVisibleCount() int {
	t := m.treeState()
	t.mu.Lock()
	defer t.mu.Unlock()
	n := 0
	for _, v := range t.views {
		if v.visible {
			n++
		}
	}
	return n
}

// treeTeardown: el host se fue; la UI vacía los árboles (volverán a pedirse al arrancar otro).
func (m *Main) treeTeardown() {
	t := m.treeState()
	t.mu.Lock()
	t.views = map[string]*treeView{} // quien esperaba un proveedor agota su plazo y recibe el error
	t.mu.Unlock()
	m.treeEmit(TreeEvent{Kind: "clear"})
}
