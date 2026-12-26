package exthost

import (
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"
)

// ---------- un host de mentira al otro lado de net.Pipe ----------

// peerReq: una petición que el IDE mandó al host.
type peerReq struct {
	req    uint32
	proxy  string
	method string
	args   []json.RawMessage
}

// fakePeer lee las tramas que manda el IDE y, si autoReply, contesta «undefined» a cada
// petición (como hace el host con los métodos void).
type fakePeer struct {
	c         net.Conn
	names     []string
	autoReply bool
	wmu       sync.Mutex
	outID     uint32
	mu        sync.Mutex
	reqs      []peerReq
}

func newFakePeer(c net.Conn, names []string, autoReply bool) *fakePeer {
	f := &fakePeer{c: c, names: names, autoReply: autoReply}
	go f.loop()
	return f
}

func (f *fakePeer) loop() {
	h := make([]byte, headerLen)
	for {
		if _, err := io.ReadFull(f.c, h); err != nil {
			return
		}
		data := make([]byte, binary.BigEndian.Uint32(h[9:]))
		if _, err := io.ReadFull(f.c, data); err != nil {
			return
		}
		if h[0] != frameRegular || len(data) < 5 {
			continue
		}
		rd := &reader{b: data}
		t := rd.u8()
		req := uint32(rd.u32())
		if t != msgRequestJSON && t != msgRequestJSONCancel && t != msgRequestMixed && t != msgRequestMixedCancel {
			continue
		}
		pr := peerReq{req: req}
		id := rd.u8()
		if id < len(f.names) {
			pr.proxy = f.names[id]
		}
		pr.method = string(rd.bytes(rd.u8()))
		if t == msgRequestJSON || t == msgRequestJSONCancel {
			_ = json.Unmarshal(rd.bytes(rd.u32()), &pr.args)
		}
		f.mu.Lock()
		f.reqs = append(f.reqs, pr)
		f.mu.Unlock()
		if f.autoReply {
			f.reply(req)
		}
	}
}

// reply contesta «undefined» a la petición req.
func (f *fakePeer) reply(req uint32) {
	f.wmu.Lock()
	defer f.wmu.Unlock()
	f.outID++
	data := msgHeader(msgReplyOKEmpty, req, 0)
	b := make([]byte, headerLen+len(data))
	b[0] = frameRegular
	binary.BigEndian.PutUint32(b[1:], f.outID)
	binary.BigEndian.PutUint32(b[9:], uint32(len(data)))
	copy(b[headerLen:], data)
	_, _ = f.c.Write(b)
}

func (f *fakePeer) all() []peerReq {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]peerReq(nil), f.reqs...)
}

func (f *fakePeer) count(method string) int {
	n := 0
	for _, r := range f.all() {
		if r.method == method {
			n++
		}
	}
	return n
}

// waitFor espera a que el host de mentira haya recibido n peticiones que cumplan ok.
func (f *fakePeer) waitFor(t *testing.T, what string, n int, ok func(peerReq) bool) []peerReq {
	t.Helper()
	for i := 0; i < 300; i++ {
		var got []peerReq
		for _, r := range f.all() {
			if ok(r) {
				got = append(got, r)
			}
		}
		if len(got) >= n {
			return got
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("no llegó %s", what)
	return nil
}

// recBridge apunta lo que el IDE pintaría (nombre distinto del fakeBridge de la sonda).
type recBridge struct {
	Bridge // lo que no se usa aquí (si el Bridge crece, el test sigue compilando)
	mu     sync.Mutex
	events []string
}

func (b *recBridge) add(s string) { b.mu.Lock(); b.events = append(b.events, s); b.mu.Unlock() }
func (b *recBridge) list() []string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return append([]string(nil), b.events...)
}
func (b *recBridge) has(s string) bool {
	for _, e := range b.list() {
		if e == s {
			return true
		}
	}
	return false
}
func (b *recBridge) Message(ext string, sev int, text string, items []string, modal bool) int {
	b.add("mensaje " + text)
	return -1
}
func (b *recBridge) Input(prompt, value, ph string, pw bool) (string, bool) { return "", false }
func (b *recBridge) Pick(title string, items []PickItem, many bool) []int   { return nil }
func (b *recBridge) Status(e StatusEntry)                                   { b.add("estado " + e.ID) }
func (b *recBridge) StatusRemove(id string)                                 { b.add("estado-fuera " + id) }
func (b *recBridge) Output(ch, text string, reveal bool)                    {}
func (b *recBridge) Diagnostics(p string, items []Diag) {
	b.add(fmt.Sprintf("diags %s %d", filepath.Base(p), len(items)))
}
func (b *recBridge) Open(p string, line, col int)                                               {}
func (b *recBridge) Terminal(id, name, cwd, shell string, args []string, env map[string]string) {}
func (b *recBridge) TerminalSend(id, text string, ex bool)                                      {}
func (b *recBridge) TerminalShow(id string)                                                     {}
func (b *recBridge) Progress(id int, title, msg string, done bool) {
	if done {
		b.add(fmt.Sprintf("progreso-fin %d", id))
	}
}
func (b *recBridge) Reload(p string)            {}
func (b *recBridge) ApplyText(p, t string)      {}
func (b *recBridge) Clipboard() string          { return "" }
func (b *recBridge) SetClipboard(string)        {}
func (b *recBridge) SetSetting(k string, v any) {}
func (b *recBridge) Webview(ev WebviewEvent)    { b.add("vista web " + ev.Kind + " " + ev.Handle) }

// testHost: un Host con su Main, conectado por net.Pipe a un host de mentira (sin proceso).
func testHost(t *testing.T, autoReply bool) (*Host, *fakePeer, *recBridge) {
	t.Helper()
	a, b := net.Pipe()
	dir := t.TempDir()
	h := &Host{opt: Options{Folders: []string{dir}, DataDir: t.TempDir()}, ready: make(chan struct{}), inited: make(chan struct{}), done: make(chan struct{})}
	h.R = newRPC(proxyNames)
	h.p = newProto(a, h.R.onMessage)
	h.R.p = h.p
	peer := newFakePeer(b, proxyNames, autoReply)
	rb := &recBridge{}
	h.M = h.serveMain(rb)
	t.Cleanup(func() {
		select {
		case <-h.done:
		default:
			close(h.done)
		}
		h.R.closeAll(errHostGone)
		h.p.close()
		b.Close()
	})
	return h, peer, rb
}

// docCount: documentos que ve el host.
func (m *Main) docCount() int {
	m.mu.Lock()
	defer m.mu.Unlock()
	return len(m.docs)
}

func uriArg(p string) []json.RawMessage {
	js, _ := json.Marshal(FileURI(p))
	return []json.RawMessage{js}
}

// ---------- 2) respuestas que nadie espera ----------

// Las notificaciones no dejan goroutines esperando su respuesta ni entradas para siempre.
func TestNotifySinGoroutinesNiPendientes(t *testing.T) {
	h, peer, _ := testHost(t, false)
	r := h.R
	time.Sleep(50 * time.Millisecond)
	base := runtime.NumGoroutine()
	const n = 500
	for i := 0; i < n; i++ {
		r.Notify("ExtHostDocuments", "$acceptDirtyStateChanged", FileURI("/x"), false)
		r.NotifyMixed("ExtHostWebviews", "$onMessage", "h", "{}", WithBuffers{JSON: []any{}})
	}
	got := peer.waitFor(t, "las notificaciones", 2*n, func(p peerReq) bool {
		return p.method == "$acceptDirtyStateChanged" || p.method == "$onMessage"
	})
	if g := runtime.NumGoroutine(); g > base+10 {
		t.Fatalf("goroutines: %d antes, %d después de %d notificaciones", base, g, 2*n)
	}
	r.mu.Lock()
	pend := len(r.pending)
	r.mu.Unlock()
	if pend != 2*n {
		t.Fatalf("pendientes = %d, quería %d (sin respuesta todavía)", pend, 2*n)
	}
	// Llegan las respuestas: no queda nada.
	for _, p := range got {
		peer.reply(p.req)
	}
	for i := 0; i < 300; i++ {
		r.mu.Lock()
		pend = len(r.pending)
		r.mu.Unlock()
		if pend == 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if pend != 0 {
		t.Fatalf("quedan %d pendientes tras las respuestas", pend)
	}
	// Las que nunca se contestan caducan (la limpieza pasa al hacer otra petición).
	r.Notify("ExtHostDocuments", "$acceptModelSaved", FileURI("/x"))
	r.mu.Lock()
	for k, p := range r.pending {
		p.at = time.Now().Add(-2 * notifyTTL)
		r.pending[k] = p
	}
	r.sweptAt = time.Time{}
	r.mu.Unlock()
	r.Notify("ExtHostDocuments", "$acceptModelSaved", FileURI("/y"))
	r.mu.Lock()
	pend = len(r.pending)
	r.mu.Unlock()
	if pend != 1 {
		t.Fatalf("pendientes tras caducar = %d, quería 1 (sólo la última)", pend)
	}
}

// Si el host se va, quien espera una respuesta la recibe ya (sin agotar su plazo) y las
// llamadas nuevas fallan al momento.
func TestCallFallaAlCerrar(t *testing.T) {
	h, peer, _ := testHost(t, false)
	errc := make(chan error, 1)
	go func() {
		_, err := h.R.Call("ExtHostCommands", "$executeContributedCommand", time.Minute, "x")
		errc <- err
	}()
	peer.waitFor(t, "la llamada", 1, func(p peerReq) bool { return p.method == "$executeContributedCommand" })
	h.R.closeAll(errHostGone)
	select {
	case err := <-errc:
		if err == nil {
			t.Fatal("la llamada no falló")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("la llamada sigue esperando con el host cerrado")
	}
	if _, err := h.R.Call("ExtHostCommands", "$executeContributedCommand", time.Minute, "y"); err == nil {
		t.Fatal("una llamada nueva con el host cerrado no falló")
	}
}

// ---------- 3) caída del host ----------

// Al caer el host se retira todo lo que registró: comandos, proveedores, marcas, barra de
// estado, progreso y vistas web (la UI recibe «close»).
func TestCaidaDeshaceRegistros(t *testing.T) {
	h, _, rb := testHost(t, true)
	m := h.M
	src := filepath.Join(h.opt.Folders[0], "a.py")
	_ = os.WriteFile(src, []byte("x = 1\n"), 0o644)
	js := func(v any) json.RawMessage { b, _ := json.Marshal(v); return b }
	_, _ = m.commands("$registerCommand", []json.RawMessage{js("ext.hola")}, nil)
	_, _ = m.languageFeatures("$registerHoverProvider", []json.RawMessage{js(7), js([]map[string]any{{"language": "python"}})}, nil)
	marker := map[string]any{"startLineNumber": 1, "startColumn": 1, "endLineNumber": 1, "endColumn": 2, "severity": 8, "message": "mal"}
	_, _ = m.diagnostics("$changeMany", []json.RawMessage{js("pylint"), js([]any{[]any{FileURI(src), []any{marker}}})}, nil)
	_, _ = m.statusBar("$setEntry", []json.RawMessage{js("est.1"), js(0), js("ext"), js("Ext"), js("hola")}, nil)
	_, _ = m.progress("$startProgress", []json.RawMessage{js(3), js(map[string]any{"title": "cargando"})}, nil)
	m.openWebviewRel("wv-1", "panel", "vista", "ext", "", "Vista", nil, "", "", true)
	if len(m.Commands()) != 1 || !m.Has("Hover", src) || !rb.has("diags a.py 1") {
		t.Fatalf("no se registró lo de partida: %v", rb.list())
	}
	h.shutdown()
	if len(m.Commands()) != 0 {
		t.Fatalf("quedan comandos: %v", m.Commands())
	}
	if m.Has("Hover", src) {
		t.Fatal("queda el proveedor de hover")
	}
	for _, want := range []string{"diags a.py 0", "estado-fuera est.1", "progreso-fin 3", "vista web close wv-1"} {
		if !rb.has(want) {
			t.Fatalf("falta %q en %v", want, rb.list())
		}
	}
	if len(m.wv.open) != 0 {
		t.Fatal("quedan vistas web abiertas")
	}
}

// Sin que nadie lo pare, el host terminado cuenta como caído; parado por el IDE, no.
func TestCrashedYMotivo(t *testing.T) {
	h := &Host{done: make(chan struct{})}
	if h.Crashed() {
		t.Fatal("en marcha no está caído")
	}
	h.lost = "se cortó la conexión con el host"
	close(h.done)
	if !h.Crashed() || !strings.Contains(h.ExitReason(), "conexión") {
		t.Fatalf("caído=%v motivo=%q", h.Crashed(), h.ExitReason())
	}
	h2 := &Host{done: make(chan struct{}), stopping: true}
	close(h2.done)
	if h2.Crashed() {
		t.Fatal("parado por el IDE no es una caída")
	}
	if h2.ExitReason() == "" {
		t.Fatal("sin motivo")
	}
}

// Si la conexión se corta, proto avisa (para cerrar la sesión).
func TestProtoAvisaAlCortarse(t *testing.T) {
	a, b := net.Pipe()
	got := make(chan struct{})
	newProtoClose(a, func([]byte) {}, func() { close(got) })
	b.Close()
	select {
	case <-got:
	case <-time.After(2 * time.Second):
		t.Fatal("no avisó del corte")
	}
}

// ---------- 4) estado inicial antes de arrancar las extensiones ----------

func TestEstadoInicialAntesDelEspacio(t *testing.T) {
	h, peer, _ := testHost(t, true)
	h.M = nil // Serve crea el Main como en el arranque normal
	h.Serve(&recBridge{})
	peer.waitFor(t, "$initializeWorkspace", 1, func(p peerReq) bool { return p.method == "$initializeWorkspace" })
	pos := map[string]int{}
	var tabs []json.RawMessage
	for i, r := range peer.all() {
		if _, ok := pos[r.method]; !ok {
			pos[r.method] = i
		}
		if r.method == "$acceptEditorTabModel" {
			tabs = r.args
		}
	}
	for _, m := range []string{"$initializeConfiguration", "$initializeTelemetryLevel", "$acceptEditorTabModel", "$acceptDocumentsAndEditorsDelta"} {
		p, ok := pos[m]
		if !ok {
			t.Fatalf("no se mandó %s", m)
		}
		if p > pos["$initializeWorkspace"] {
			t.Fatalf("%s llegó después de $initializeWorkspace", m)
		}
	}
	var groups []struct {
		GroupID  int  `json:"groupId"`
		IsActive bool `json:"isActive"`
	}
	if len(tabs) == 0 || json.Unmarshal(tabs[0], &groups) != nil || len(groups) != 1 || !groups[0].IsActive {
		t.Fatalf("modelo de pestañas sin grupo activo: %s", tabs)
	}
	res, _ := h.M.window("$getInitialState", nil, nil)
	st, _ := res.(map[string]any)
	if st["isFocused"] != true || st["isActive"] != true {
		t.Fatalf("$getInitialState = %v", res)
	}
}

// ---------- 1) documentos que el IDE ya no tiene abiertos ----------

func removedDocs(peer *fakePeer, p string) int {
	n := 0
	want := filepath.ToSlash(p)
	for _, r := range peer.all() {
		if r.method != "$acceptDocumentsAndEditorsDelta" || len(r.args) == 0 {
			continue
		}
		var ev struct {
			RemovedDocuments []struct{ Path string } `json:"removedDocuments"`
		}
		_ = json.Unmarshal(r.args[0], &ev)
		for _, u := range ev.RemovedDocuments {
			if strings.HasSuffix(u.Path, want) {
				n++
			}
		}
	}
	return n
}

func setRefLimits(t *testing.T, age time.Duration, count, bytes int) {
	oa, oc, ob := docRefMaxAge, docRefMaxCount, docRefMaxBytes
	docRefMaxAge, docRefMaxCount, docRefMaxBytes = age, count, bytes
	t.Cleanup(func() { docRefMaxAge, docRefMaxCount, docRefMaxBytes = oa, oc, ob })
}

func writeDocs(t *testing.T, dir string, n int, text string) []string {
	var out []string
	for i := 0; i < n; i++ {
		p := filepath.Join(dir, fmt.Sprintf("d%d.txt", i))
		if err := os.WriteFile(p, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
		out = append(out, p)
	}
	return out
}

// Lo que abre una extensión ($tryOpenDocument) se suelta a los docRefMaxAge sin usarlo; lo
// que está en una pestaña del IDE, no.
func TestDocsReferenciaCaduca(t *testing.T) {
	setRefLimits(t, 80*time.Millisecond, 50, 80<<20)
	h, peer, _ := testHost(t, true)
	m := h.M
	ps := writeDocs(t, h.opt.Folders[0], 2, "hola\n")
	if _, err := m.documents("$tryOpenDocument", uriArg(ps[0]), nil); err != nil {
		t.Fatal(err)
	}
	m.OpenDoc(ps[1], "hola\n")
	if _, err := m.documents("$tryOpenDocument", uriArg(ps[1]), nil); err != nil {
		t.Fatal(err)
	}
	if m.docCount() != 2 {
		t.Fatalf("documentos = %d", m.docCount())
	}
	m.mu.Lock()
	ed := m.docs[ps[0]].editor
	m.mu.Unlock()
	if ed != "" {
		t.Fatal("openTextDocument no debe abrir un editor")
	}
	peer.waitFor(t, "el cierre del documento", 1, func(peerReq) bool { return removedDocs(peer, ps[0]) > 0 })
	if m.docCount() != 1 {
		t.Fatalf("documentos tras caducar = %d, quería 1 (el de la pestaña)", m.docCount())
	}
	if removedDocs(peer, ps[1]) != 0 {
		t.Fatal("se soltó el documento que está en una pestaña")
	}
	// Al cerrar la pestaña (sin referencia viva) se suelta ya.
	time.Sleep(120 * time.Millisecond)
	m.CloseDoc(ps[1])
	peer.waitFor(t, "el cierre de la pestaña", 1, func(peerReq) bool { return removedDocs(peer, ps[1]) > 0 })
	if m.docCount() != 0 {
		t.Fatalf("documentos = %d, quería 0", m.docCount())
	}
}

// Cerrar la pestaña con una referencia viva quita el editor; el documento sigue hasta que
// caduca la referencia.
func TestDocsCerrarConReferencia(t *testing.T) {
	setRefLimits(t, 150*time.Millisecond, 50, 80<<20)
	h, peer, _ := testHost(t, true)
	m := h.M
	ps := writeDocs(t, h.opt.Folders[0], 1, "x\n")
	m.OpenDoc(ps[0], "x\n")
	_, _ = m.documents("$tryOpenDocument", uriArg(ps[0]), nil)
	m.CloseDoc(ps[0])
	if m.docCount() != 1 || removedDocs(peer, ps[0]) != 0 {
		t.Fatal("con la referencia viva el documento debe seguir")
	}
	peer.waitFor(t, "el cierre al caducar", 1, func(peerReq) bool { return removedDocs(peer, ps[0]) > 0 })
	if m.docCount() != 0 {
		t.Fatal("el documento no se soltó al caducar")
	}
}

// Como mucho docRefMaxCount referencias (las más recientes) y docRefMaxBytes de texto.
func TestDocsTopes(t *testing.T) {
	setRefLimits(t, time.Hour, 3, 80<<20)
	h, peer, _ := testHost(t, true)
	m := h.M
	ps := writeDocs(t, h.opt.Folders[0], 5, "abc\n")
	for _, p := range ps {
		_, _ = m.documents("$tryOpenDocument", uriArg(p), nil)
		time.Sleep(2 * time.Millisecond)
	}
	if m.docCount() != 3 {
		t.Fatalf("documentos = %d, quería 3", m.docCount())
	}
	peer.waitFor(t, "los cierres por número", 1, func(peerReq) bool { return removedDocs(peer, ps[0]) > 0 && removedDocs(peer, ps[1]) > 0 })
	if removedDocs(peer, ps[4]) != 0 {
		t.Fatal("se soltó el más reciente")
	}

	setRefLimits(t, time.Hour, 50, 100)
	h2, peer2, _ := testHost(t, true)
	big := writeDocs(t, h2.opt.Folders[0], 3, strings.Repeat("x", 60))
	for _, p := range big {
		_, _ = h2.M.documents("$tryOpenDocument", uriArg(p), nil)
		time.Sleep(2 * time.Millisecond)
	}
	if h2.M.docCount() != 1 {
		t.Fatalf("documentos con 100 bytes de tope = %d, quería 1", h2.M.docCount())
	}
	peer2.waitFor(t, "los cierres por tamaño", 1, func(peerReq) bool { return removedDocs(peer2, big[0]) > 0 && removedDocs(peer2, big[1]) > 0 })
}
