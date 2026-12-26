package exthost

import (
	"encoding/binary"
	"encoding/json"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// treeBridge: apunta los eventos de vistas de árbol (lo demás del Bridge no se usa aquí).
type treeBridge struct {
	Bridge
	mu  sync.Mutex
	evs []TreeEvent
}

func (b *treeBridge) TreeView(ev TreeEvent) {
	b.mu.Lock()
	b.evs = append(b.evs, ev)
	b.mu.Unlock()
}

func (b *treeBridge) kinds() []string {
	b.mu.Lock()
	defer b.mu.Unlock()
	var out []string
	for _, e := range b.evs {
		out = append(out, e.Kind)
	}
	return out
}

// fakeExtHost: el otro lado del socket. Lee las peticiones del «main thread» y contesta con
// answer(método, argumentos); apunta cada método recibido.
type fakeExtHost struct {
	mu          sync.Mutex
	calls       []string
	args        map[string][]json.RawMessage
	cancellable map[string]bool // la última petición de ese método llevaba CancellationToken
}

func (f *fakeExtHost) got(method string) ([]json.RawMessage, bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	a, ok := f.args[method]
	return a, ok
}

func (f *fakeExtHost) serve(c net.Conn, answer func(method string, args []json.RawMessage) string) {
	var out uint32
	h := make([]byte, headerLen)
	for {
		if _, err := io.ReadFull(c, h); err != nil {
			return
		}
		data := make([]byte, binary.BigEndian.Uint32(h[9:]))
		if _, err := io.ReadFull(c, data); err != nil {
			return
		}
		if h[0] != frameRegular || len(data) < 5 {
			continue
		}
		t := data[0]
		req := binary.BigEndian.Uint32(data[1:])
		if t != msgRequestJSON && t != msgRequestJSONCancel {
			continue
		}
		rd := &reader{b: data, off: 5}
		rd.u8()
		method := string(rd.bytes(rd.u8()))
		var args []json.RawMessage
		_ = json.Unmarshal(rd.bytes(rd.u32()), &args)
		f.mu.Lock()
		f.calls = append(f.calls, method)
		if f.args == nil {
			f.args = map[string][]json.RawMessage{}
		}
		// Como el RPCProtocol de VS Code: a una petición cancelable se le añade el token al final.
		if t == msgRequestJSONCancel {
			args = append(args, json.RawMessage(`{"isCancellationRequested":false}`))
		}
		if f.cancellable == nil {
			f.cancellable = map[string]bool{}
		}
		f.cancellable[method] = t == msgRequestJSONCancel
		f.args[method] = args
		f.mu.Unlock()
		js := answer(method, args)
		msg := msgHeader(msgReplyOKJSON, req, 4+len(js))
		msg = binary.BigEndian.AppendUint32(msg, uint32(len(js)))
		msg = append(msg, js...)
		out++
		fr := make([]byte, headerLen+len(msg))
		fr[0] = frameRegular
		binary.BigEndian.PutUint32(fr[1:], out)
		binary.BigEndian.PutUint32(fr[9:], uint32(len(msg)))
		copy(fr[headerLen:], msg)
		if _, err := c.Write(fr); err != nil {
			return
		}
	}
}

// treeHost: un Main con su host falso conectado por net.Pipe.
func treeHost(t *testing.T, dir string, answer func(string, []json.RawMessage) string) (*Main, *treeBridge, *fakeExtHost) {
	t.Helper()
	a, b := net.Pipe()
	t.Cleanup(func() { a.Close(); b.Close() })
	man := map[string]any{"contributes": map[string]any{"views": map[string]any{"pub-cont": []any{map[string]any{"id": "pub.vista", "name": "Vista"}}}}}
	h := &Host{opt: Options{Exts: []Ext{{ID: "pub.ext", Dir: dir, Manifest: man}}}, done: make(chan struct{})}
	h.R = newRPC(proxyNames)
	h.act = &actState{fired: map[string]bool{}, active: map[string]bool{}}
	h.R.p = newProto(a, h.R.onMessage)
	br := &treeBridge{}
	m := &Main{h: h, b: br, cmds: map[string]bool{}, provs: map[int]provider{}}
	h.M = m
	m.treeHandlers()
	fh := &fakeExtHost{}
	go fh.serve(b, answer)
	return m, br, fh
}

func TestArbolHijosPerezososYComandos(t *testing.T) {
	dir := t.TempDir()
	icon := filepath.Join(dir, "media", "i.svg")
	_ = os.MkdirAll(filepath.Dir(icon), 0o755)
	_ = os.WriteFile(icon, []byte("<svg/>"), 0o644)
	root := `[[0,{"handle":"0/a","collapsibleState":1,"label":{"label":"Carpeta"},"themeIcon":{"id":"folder"},"tooltip":{"value":"**md**"}},{"handle":"0/b","collapsibleState":0,"label":"Hoja","description":"desc","icon":{"scheme":"file","path":"` + filepath.ToSlash(icon) + `"},"command":{"id":"pub.abrir","title":"Abrir","arguments":[1,"x"]}}]]`
	m, br, fh := treeHost(t, dir, func(method string, args []json.RawMessage) string {
		if method == "$getChildren" {
			if len(args) == 1 {
				return root
			}
			return `[[0,{"handle":"0/a/c","parentHandle":"0/a","collapsibleState":0,"label":"Hija"}]]`
		}
		return "null"
	})
	// La extensión registra su proveedor (al activarse con onView:pub.vista).
	if _, err := m.treeViews("$registerTreeViewDataProvider", raws(t, "pub.vista", map[string]any{"showCollapseAll": true}), nil); err != nil {
		t.Fatal(err)
	}
	items, err := m.TreeChildren("pub.vista", "", nil)
	if err != nil || len(items) != 2 {
		t.Fatalf("raíz: %v %+v", err, items)
	}
	if items[0].Label != "Carpeta" || items[0].ThemeIcon != "folder" || items[0].Collapsible != 1 || items[0].Tooltip != "**md**" {
		t.Errorf("fila carpeta: %+v", items[0])
	}
	if items[1].Label != "Hoja" || items[1].Description != "desc" || !items[1].HasCommand || !strings.HasSuffix(items[1].Icon, "i.svg") {
		t.Errorf("fila hoja: %+v", items[1])
	}
	// Al desplegar se piden sólo los hijos de esa fila.
	kids, err := m.TreeChildren("pub.vista", "0/a", nil)
	if err != nil || len(kids) != 1 || kids[0].Label != "Hija" || kids[0].Parent != "0/a" {
		t.Fatalf("hijos: %v %+v", err, kids)
	}
	if a, _ := fh.got("$getChildren"); len(a) != 2 || string(a[1]) != `["0/a"]` {
		t.Errorf("$getChildren debería llevar la fila pedida: %s", a)
	}
	// Clic: se ejecuta el comando de la fila con sus argumentos (guardados aquí, no en la UI).
	m.cmds["pub.abrir"] = true
	if _, err := m.TreeClick("pub.vista", "0/b"); err != nil {
		t.Fatal(err)
	}
	a, ok := fh.got("$executeContributedCommand")
	if !ok || len(a) != 3 || string(a[0]) != `"pub.abrir"` || string(a[2]) != `"x"` {
		t.Errorf("comando de la fila: %s", a)
	}
	// Una fila sin comando no ejecuta nada.
	if res, err := m.TreeClick("pub.vista", "0/a"); res != nil || err != nil {
		t.Errorf("fila sin comando: %v %v", res, err)
	}
	// Visibilidad (para la extensión y para el apagado por inactividad).
	m.TreeVisible("pub.vista", true)
	if m.TreeVisibleCount() != 1 {
		t.Error("la vista debería contar como visible")
	}
	deadline := time.Now().Add(2 * time.Second)
	for {
		if a, ok := fh.got("$setVisible"); ok && string(a[1]) == "true" {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("no llegó $setVisible al host")
		}
		time.Sleep(10 * time.Millisecond)
	}
	m.TreeVisible("pub.vista", false)
	if m.TreeVisibleCount() != 0 {
		t.Error("oculta ya no cuenta")
	}
	// Refrescos: todo el árbol o sólo unas filas.
	_, _ = m.treeViews("$refresh", raws(t, "pub.vista", nil), nil)
	_, _ = m.treeViews("$refresh", raws(t, "pub.vista", map[string]any{"0/a": map[string]any{"handle": "0/a", "label": map[string]any{"label": "Nueva"}, "collapsibleState": 2}}), nil)
	_, _ = m.treeViews("$setMessage", raws(t, "pub.vista", map[string]any{"value": "Sin datos"}), nil)
	_, _ = m.treeViews("$setTitle", raws(t, "pub.vista", "Título", "sub"), nil)
	_, _ = m.treeViews("$setBadge", raws(t, "pub.vista", map[string]any{"value": 3, "tooltip": "tres"}), nil)
	br.mu.Lock()
	evs := append([]TreeEvent(nil), br.evs...)
	br.mu.Unlock()
	want := []string{"registered", "refresh", "update", "message", "title", "badge"}
	if len(evs) != len(want) {
		t.Fatalf("eventos %v, quería %v", br.kinds(), want)
	}
	for i, k := range want {
		if evs[i].Kind != k {
			t.Fatalf("eventos %v, quería %v", br.kinds(), want)
		}
	}
	if evs[2].Items[0].Label != "Nueva" || evs[2].Items[0].Collapsible != 2 || evs[3].Text != "Sin datos" || evs[4].Description != "sub" || evs[5].Badge != "3" {
		t.Errorf("contenido de los eventos: %+v", evs)
	}
	// Las llamadas de la vista cuentan para su extensión (panel de rendimiento).
	if p := m.h.Perf(); len(p.Exts) == 0 || p.Exts[0].ID != "pub.ext" || p.Exts[0].Calls < 5 {
		t.Errorf("llamadas por extensión: %+v", p.Exts)
	}
	// Al caer el host la UI vacía los árboles.
	m.treeTeardown()
	if k := br.kinds(); k[len(k)-1] != "clear" {
		t.Errorf("teardown: %v", k)
	}
}

// El proveedor se registra después de pedir la raíz: la petición espera al registro y entonces se
// pide de verdad. La raíz va sin CancellationToken (si no, el host lo toma por la lista de filas y
// devuelve []: era el «No hay nada que mostrar» con ms-python.vscode-python-envs).
func TestArbolProveedorTardioYRaizSinToken(t *testing.T) {
	m, _, fh := treeHost(t, t.TempDir(), func(method string, args []json.RawMessage) string {
		if method != "$getChildren" {
			return "null"
		}
		if len(args) != 1 {
			return "[]" // el host 1.140 con algo en treeItemHandles que no son filas
		}
		return `[[0,{"handle":"0/venv","collapsibleState":1,"label":"venv"},{"handle":"0/global","collapsibleState":1,"label":"Global"}]]`
	})
	type res struct {
		items []TreeItem
		err   error
	}
	done := make(chan res, 1)
	go func() {
		items, err := m.TreeChildren("pub.vista", "", nil)
		done <- res{items, err}
	}()
	time.Sleep(50 * time.Millisecond)
	if _, ok := fh.got("$getChildren"); ok {
		t.Fatal("no se piden hijos antes de que haya proveedor")
	}
	if _, err := m.treeViews("$registerTreeViewDataProvider", raws(t, "pub.vista", map[string]any{}), nil); err != nil {
		t.Fatal(err)
	}
	var r res
	select {
	case r = <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("la petición no siguió al registrarse el proveedor")
	}
	if r.err != nil || len(r.items) != 2 || r.items[1].Label != "Global" {
		t.Fatalf("raíz tras registrarse: %v %+v", r.err, r.items)
	}
	fh.mu.Lock()
	cancellable := fh.cancellable["$getChildren"]
	fh.mu.Unlock()
	if cancellable {
		t.Error("$getChildren no debe llevar CancellationToken")
	}
	if d := TreeDebugLast(); pruebasOn != strings.Contains(d, "filas=2") {
		t.Errorf("registro de depuración (sólo con -tags pruebas): %q", d)
	}
}

func TestArbolSinProveedorYRevelar(t *testing.T) {
	old := treeProviderWait
	treeProviderWait = 50 * time.Millisecond
	defer func() { treeProviderWait = old }()
	m, br, fh := treeHost(t, t.TempDir(), func(string, []json.RawMessage) string { return "null" })
	if _, err := m.TreeChildren("pub.vista", "", nil); err != errNoTreeProvider {
		t.Errorf("sin proveedor: %v", err)
	}
	// Se intentó activar la extensión por su vista.
	deadline := time.Now().Add(2 * time.Second)
	for {
		if a, ok := fh.got("$activateByEvent"); ok && string(a[0]) == `"onView:pub.vista"` {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("no se pidió onView:pub.vista")
		}
		time.Sleep(10 * time.Millisecond)
	}
	if _, err := m.TreeChildren("", "", nil); err == nil {
		t.Error("vista vacía")
	}
	item := map[string]any{"handle": "0/a/c", "label": "c", "collapsibleState": 0}
	chain := []any{map[string]any{"handle": "0/a", "label": "a", "collapsibleState": 1}}
	_, _ = m.treeViews("$reveal", raws(t, "pub.vista", map[string]any{"item": item, "parentChain": chain}, map[string]any{"select": true, "expand": 1}), nil)
	br.mu.Lock()
	defer br.mu.Unlock()
	ev := br.evs[len(br.evs)-1]
	if ev.Kind != "reveal" || len(ev.Chain) != 2 || ev.Chain[0] != "0/a" || ev.Chain[1] != "0/a/c" || !ev.Select || !ev.Expand {
		t.Errorf("reveal: %+v", ev)
	}
}

func TestArbolFilasRaras(t *testing.T) {
	dir := t.TempDir()
	out := filepath.Join(t.TempDir(), "fuera.png")
	_ = os.WriteFile(out, []byte("x"), 0o644)
	cases := []struct {
		raw  string
		ok   bool
		want TreeItem
	}{
		{`{"label":"sin handle"}`, false, TreeItem{}},
		{`{"handle":"1","label":"viejo","collapsibleState":7}`, true, TreeItem{Handle: "1", Label: "viejo"}},
		{`{"handle":"2","resourceUri":{"scheme":"file","path":"/p/src/a.go"},"description":true}`, true, TreeItem{Handle: "2", Label: "a.go", Resource: "/p/src/a.go", Description: "/p/src"}},
		{`{"handle":"3","label":"x","icon":{"scheme":"file","path":"` + filepath.ToSlash(out) + `"}}`, true, TreeItem{Handle: "3", Label: "x"}},
		{`{"handle":"4","label":"x","icon":{"scheme":"https","path":"/a.png"},"contextValue":"nodo"}`, true, TreeItem{Handle: "4", Label: "x", Context: "nodo"}},
	}
	for _, c := range cases {
		it, ok := parseTreeItem(json.RawMessage(c.raw), dir)
		it.command = nil
		if ok != c.ok || (ok && it != c.want) {
			t.Errorf("%s → %+v %v, quería %+v", c.raw, it, ok, c.want)
		}
	}
	// Formato viejo de $getChildren (lista directa) y respuesta vacía.
	if l := parseChildren(json.RawMessage(`[{"handle":"a","label":"A"},{"handle":"b","label":"B"}]`), dir); len(l) != 2 || l[1].Label != "B" {
		t.Errorf("formato viejo: %+v", l)
	}
	if l := parseChildren(json.RawMessage(`null`), dir); len(l) != 0 {
		t.Errorf("null: %+v", l)
	}
	if s := clip(strings.Repeat("ñ", 10), 5); s != "ññ…" {
		t.Errorf("clip no debe partir un carácter: %q", s)
	}
}
