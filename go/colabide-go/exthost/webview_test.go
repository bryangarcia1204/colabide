package exthost

import (
	"encoding/json"
	"strings"
	"testing"
)

// wvBridge: sólo apunta los eventos de vistas web (lo demás del Bridge no se usa aquí).
type wvBridge struct {
	Bridge
	evs []WebviewEvent
}

func (b *wvBridge) Webview(ev WebviewEvent) { b.evs = append(b.evs, ev) }

func raws(t *testing.T, vals ...any) []json.RawMessage {
	t.Helper()
	out := make([]json.RawMessage, len(vals))
	for i, v := range vals {
		b, err := json.Marshal(v)
		if err != nil {
			t.Fatal(err)
		}
		out[i] = b
	}
	return out
}

func TestWebviewOpcionesComandosYRetain(t *testing.T) {
	// enableCommandUris: boolean o lista de comandos.
	if p := parseCmdPolicy(json.RawMessage(`{"enableCommandUris":true}`)); !p.allows("a.b") || p.allows("") {
		t.Errorf("true debería permitir cualquier comando: %+v", p)
	}
	if p := parseCmdPolicy(json.RawMessage(`{"enableCommandUris":["x.uno"]}`)); !p.allows("x.uno") || p.allows("x.dos") {
		t.Errorf("la lista sólo permite sus comandos: %+v", p)
	}
	for _, s := range []string{`{}`, `{"enableCommandUris":false}`, ``, `{"enableCommandUris":"x"}`} {
		if parseCmdPolicy(json.RawMessage(s)).allows("x") {
			t.Errorf("%q no debería permitir comandos", s)
		}
	}
	if !parseRetain(json.RawMessage(`{"retainContextWhenHidden":true}`)) || parseRetain(nil) || parseRetain(json.RawMessage(`{}`)) {
		t.Error("retainContextWhenHidden mal leído")
	}
}

func TestWebviewEnlaceDeComando(t *testing.T) {
	id, args, err := parseCommandURI("command:ext.hola?%5B1%2C%22dos%22%5D")
	if err != nil || id != "ext.hola" || len(args) != 2 || string(args[1]) != `"dos"` {
		t.Errorf("lista de argumentos: %s %v %v", id, args, err)
	}
	id, args, err = parseCommandURI("command:ext.abrir?" + "%7B%22a%22%3A1%7D")
	if err != nil || id != "ext.abrir" || len(args) != 1 || string(args[0]) != `{"a":1}` {
		t.Errorf("un solo argumento: %s %v %v", id, args, err)
	}
	if id, args, err = parseCommandURI("command:ext.solo"); err != nil || id != "ext.solo" || args != nil {
		t.Errorf("sin argumentos: %s %v %v", id, args, err)
	}
	for _, bad := range []string{"https://x/", "command:", "command:a b", "command:x?%7Bno-json", "command:" + strings.Repeat("a", 70000)} {
		if _, _, err := parseCommandURI(bad); err == nil {
			t.Errorf("%q debería rechazarse", bad)
		}
	}
}

func TestWebviewRetainYPermisosPorVista(t *testing.T) {
	b := &wvBridge{}
	m := &Main{b: b, wv: newWebviews("")}
	ext := map[string]any{"id": "pub.ext", "location": map[string]any{"scheme": "file", "path": "/ext"}}
	// Panel con retainContextWhenHidden y una lista de comandos permitidos.
	init := map[string]any{"title": "Panel", "webviewOptions": map[string]any{"enableScripts": true, "enableCommandUris": []string{"pub.ok"}}, "panelOptions": map[string]any{"retainContextWhenHidden": true}}
	if _, err := m.webviewPanels("$createWebviewPanel", raws(t, ext, "h1", "tipo", init), nil); err != nil {
		t.Fatal(err)
	}
	if len(b.evs) != 1 || b.evs[0].Kind != "open" || !b.evs[0].Retain || b.evs[0].Where != "panel" {
		t.Fatalf("evento open: %+v", b.evs)
	}
	if _, err := m.WebviewCommand("h1", "command:pub.otro"); err == nil || !strings.Contains(err.Error(), "no permite") {
		t.Errorf("un comando fuera de la lista no se ejecuta: %v", err)
	}
	// Panel sin retain ni enlaces de comando.
	init2 := map[string]any{"title": "Otro", "webviewOptions": map[string]any{}}
	_, _ = m.webviewPanels("$createWebviewPanel", raws(t, ext, "h2", "tipo", init2), nil)
	if b.evs[1].Retain {
		t.Error("sin retainContextWhenHidden no debería retener")
	}
	if _, err := m.WebviewCommand("h2", "command:pub.ok"); err == nil {
		t.Error("sin enableCommandUris no se ejecuta ningún comando")
	}
	// $setOptions puede cambiar el permiso después (las vistas laterales lo hacen así).
	_, _ = m.webviewsMain("$setOptions", raws(t, "h2", map[string]any{"enableCommandUris": false}), nil)
	if m.wv.open["h2"].cmds.allows("pub.ok") {
		t.Error("$setOptions con false no da permiso")
	}
	_, _ = m.webviewsMain("$setOptions", raws(t, "h1", map[string]any{"enableCommandUris": []string{"pub.x"}}), nil)
	if p := m.wv.open["h1"].cmds; p.allows("pub.ok") || !p.allows("pub.x") {
		t.Errorf("$setOptions debería sustituir la lista: %+v", p)
	}
	if _, err := m.WebviewCommand("nada", "command:pub.ok"); err == nil {
		t.Error("vista que no existe")
	}
	// Vista lateral: retain viene de las opciones del proveedor.
	_, _ = m.webviewViews("$registerWebviewViewProvider", raws(t, ext, "lat", map[string]any{"retainContextWhenHidden": true}), nil)
	if p := m.wv.views["lat"]; !p.retain || p.ext != "pub.ext" {
		t.Errorf("proveedor de vista lateral: %+v", p)
	}
	// Editor propio: retain de las opciones de registro.
	_, _ = m.customEditors("$registerCustomEditorProvider", raws(t, ext, "ed", map[string]any{"retainContextWhenHidden": false}), nil)
	if m.wv.editors["ed"].retain {
		t.Error("editor propio sin retain")
	}
}
