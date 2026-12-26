package exthost

import (
	"encoding/json"
	"io"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestRendimientoLeerProc(t *testing.T) {
	comm, pp, ticks, ok := parseProcStat("1234 (node (ext) x) S 77 1 1 0 -1 4194560 100 0 0 0 250 50 0 0 30 10 12 0 100 0 0")
	if !ok || comm != "node (ext) x" || pp != 77 || ticks != 300 {
		t.Errorf("stat: %q %d %d %v", comm, pp, ticks, ok)
	}
	if _, _, _, ok := parseProcStat("basura"); ok {
		t.Error("stat mal formado")
	}
	if kb := parseVmRSS("Name:\tnode\nVmPeak:\t 9 kB\nVmRSS:\t  123456 kB\n"); kb != 123456 {
		t.Errorf("VmRSS: %d", kb)
	}
	if kb := parseVmRSS("Name:\tkthread\n"); kb != 0 {
		t.Errorf("sin VmRSS: %d", kb)
	}
	if c := CPUPercent(100, 150, time.Second); c != 50 {
		t.Errorf("cpu: %v", c)
	}
	if c := CPUPercent(150, 100, time.Second); c != 0 {
		t.Errorf("contador hacia atrás: %v", c)
	}
	exts := map[string]string{"a.b": "/x/ext/a.b", "a.bc": "/x/ext/a.bc"}
	if o := ProcOwner("/usr/bin/node /x/ext/a.bc/server.js --stdio", exts); o != "a.bc" {
		t.Errorf("dueño: %q", o)
	}
	if o := ProcOwner("/usr/bin/python -m pylsp", exts); o != "" {
		t.Errorf("sin dueño: %q", o)
	}
}

func TestRendimientoArbolDeProcesos(t *testing.T) {
	dir := t.TempDir()
	old := procDir
	procDir = dir
	defer func() { procDir = old }()
	mk := func(pid, ppid string, ticks, rss string, cmd string) {
		d := filepath.Join(dir, pid)
		_ = os.MkdirAll(d, 0o755)
		_ = os.WriteFile(filepath.Join(d, "stat"), []byte(pid+" (p"+pid+") S "+ppid+" 0 0 0 0 0 0 0 0 0 "+ticks+" 0 0 0"), 0o644)
		_ = os.WriteFile(filepath.Join(d, "status"), []byte("VmRSS:\t"+rss+" kB\n"), 0o644)
		_ = os.WriteFile(filepath.Join(d, "cmdline"), []byte(cmd), 0o644)
	}
	mk("10", "1", "100", "1000", "nice\x00-n\x0010")
	mk("11", "10", "200", "50000", "node\x00bootstrap-fork.js")
	mk("12", "11", "30", "20000", "node\x00/e/x.y/server.js")
	mk("13", "1", "999", "1", "otro")
	_ = os.MkdirAll(filepath.Join(dir, "self"), 0o755)
	l := ProcTree(10)
	if len(l) != 3 || l[0].Pid != 10 || l[1].Pid != 11 || l[2].Pid != 12 {
		t.Fatalf("árbol: %+v", l)
	}
	if l[1].RSSKB != 50000 || l[1].Ticks != 200 || l[2].Cmd != "node /e/x.y/server.js" {
		t.Errorf("datos: %+v", l)
	}
	if ProcTree(99) != nil || ProcTree(0) != nil {
		t.Error("proceso que no existe")
	}
}

func TestRendimientoLlamadasPorExtension(t *testing.T) {
	if e := extOfCall("MainThreadStatusBar", "$setEntry", raws(t, "id", "st", "pub.uno", "n", "t")); e != "pub.uno" {
		t.Errorf("por posición: %q", e)
	}
	ident := map[string]any{"value": "Pub.Dos", "_lower": "pub.dos"}
	if e := extOfCall("MainThreadWebviewPanels", "$createWebviewPanel", raws(t, map[string]any{"id": ident, "location": map[string]any{}}, "h")); e != "Pub.Dos" {
		t.Errorf("ExtensionIdentifier anidado: %q", e)
	}
	if e := extOfCall("MainThreadCommands", "$registerCommand", raws(t, "x.y")); e != "" {
		t.Errorf("sin extensión: %q", e)
	}
	a, b := net.Pipe()
	defer a.Close()
	defer b.Close()
	go io.Copy(io.Discard, b)
	r := newRPC(proxyNames)
	r.p = newProto(a, nil)
	r.handlers["MainThreadStatusBar"] = func(string, []json.RawMessage, <-chan struct{}) (any, error) { return nil, nil }
	id := r.ids["MainThreadStatusBar"]
	for i := 0; i < 3; i++ {
		r.handle(uint32(i+1), id, "$setEntry", raws(t, "id", "st", "pub.uno"), nil)
	}
	r.handle(9, id, "$disposeEntry", raws(t, "id"), nil)
	h := &Host{R: r, act: &actState{fired: map[string]bool{}, active: map[string]bool{"pub.uno": true}}}
	r.stats.activated(raws(t, ident, 10, 20.5, 4, map[string]any{"activationEvent": "onLanguage:go", "startup": false}))
	p := h.Perf()
	if p.Total != 4 || p.Since.IsZero() || len(p.Exts) != 2 {
		t.Fatalf("contadores: %+v", p)
	}
	if p.Exts[0].ID != "pub.uno" || p.Exts[0].Calls != 3 || !p.Exts[0].Active {
		t.Errorf("la que más llama primero: %+v", p.Exts[0])
	}
	if p.Exts[1].ID != "pub.dos" || p.Exts[1].ActivationMs != 34.5 || p.Exts[1].Event != "onLanguage:go" || p.Exts[1].Active {
		t.Errorf("activación: %+v", p.Exts[1])
	}
}

func TestInactividadArchivosQueInteresan(t *testing.T) {
	man := map[string]any{"contributes": map[string]any{"languages": []any{map[string]any{"id": "golang"}}}, "activationEvents": []any{"onLanguage:go"}}
	h := &Host{opt: Options{Exts: []Ext{{ID: "pub.go", Dir: "/e", Manifest: man}}}, act: &actState{fired: map[string]bool{}, active: map[string]bool{}}}
	m := &Main{h: h, provs: map[int]provider{1: {Handle: 1, Kind: "Hover", Selector: []docFilter{{Language: "python"}}}}}
	if !m.Interested("/p/a.py") {
		t.Error("un proveedor de python cubre a.py")
	}
	if m.Interested("/p/a.go") || m.Interested("/p/notas.txt") {
		t.Error("nadie atiende a.go ni notas.txt todavía")
	}
	h.activated("pub.go")
	if !m.Interested("/p/a.go") {
		t.Error("la extensión activa se activó por onLanguage:go")
	}
	if m.OpenWebviews() != 0 {
		t.Error("sin vistas web")
	}
	m.wv = newWebviews("")
	m.wv.open["h"] = &webview{where: "panel"}
	if m.OpenWebviews() != 1 {
		t.Error("una vista web abierta")
	}
}
