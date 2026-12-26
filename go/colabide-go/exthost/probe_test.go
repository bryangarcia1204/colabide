//go:build probe

package exthost

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// Sonda de desarrollo (no entra en el paquete): go test -tags probe -run Probe ./exthost
// con EXTHOST_RUNTIME (REH de VSCodium) y EXTHOST_EXT (carpeta de una extensión).
type fakeBridge struct {
	mu     sync.Mutex
	events []string
	diags  map[string][]Diag
	pick   []int
	input  string
	answer int
}

func (f *fakeBridge) add(s string) { f.mu.Lock(); f.events = append(f.events, s); f.mu.Unlock() }
func (f *fakeBridge) has(sub string) bool {
	f.mu.Lock()
	defer f.mu.Unlock()
	for _, e := range f.events {
		if strings.Contains(e, sub) {
			return true
		}
	}
	return false
}
func (f *fakeBridge) Message(ext string, sev int, text string, items []string, modal bool) int {
	f.add(fmt.Sprintf("mensaje %d %q %v", sev, text, items))
	return f.answer
}
func (f *fakeBridge) Input(prompt, value, ph string, pw bool) (string, bool) {
	f.add("input " + prompt)
	return f.input, true
}
func (f *fakeBridge) Pick(title string, items []PickItem, many bool) []int {
	f.add(fmt.Sprintf("pick %s %d", title, len(items)))
	return f.pick
}
func (f *fakeBridge) Status(e StatusEntry) {
	f.add(fmt.Sprintf("status %s %q %s", e.ID, e.Text, e.Command))
}
func (f *fakeBridge) StatusRemove(id string) { f.add("status-fuera " + id) }
func (f *fakeBridge) Output(ch, text string, reveal bool) {
	for _, l := range strings.Split(strings.TrimSpace(text), "\n") {
		f.add("salida[" + ch + "] " + l)
	}
}
func (f *fakeBridge) Diagnostics(p string, items []Diag) {
	f.mu.Lock()
	f.diags[p] = items
	f.mu.Unlock()
	f.add(fmt.Sprintf("diags %s %d", filepath.Base(p), len(items)))
}
func (f *fakeBridge) Open(p string, line, col int) { f.add(fmt.Sprintf("abrir %s %d", p, line)) }
func (f *fakeBridge) Terminal(id, name, cwd, shell string, args []string, env map[string]string) {
	f.add("terminal " + name)
}
func (f *fakeBridge) TerminalSend(id, text string, ex bool)         { f.add("terminal-texto " + text) }
func (f *fakeBridge) TerminalShow(id string)                        { f.add("terminal-mostrar " + id) }
func (f *fakeBridge) Progress(id int, title, msg string, done bool) { f.add("progreso " + title + msg) }
func (f *fakeBridge) Reload(p string)                               { f.add("recargar " + p) }
func (f *fakeBridge) ApplyText(p, t string)                         { f.add("texto " + p) }
func (f *fakeBridge) Clipboard() string                             { return "" }
func (f *fakeBridge) SetClipboard(string)                           {}
func (f *fakeBridge) Webview(ev WebviewEvent)                       { f.add("vista web " + ev.Kind + " " + ev.Handle) }
func (f *fakeBridge) SetSetting(k string, v any)                    { f.add(fmt.Sprintf("ajuste %s=%v", k, v)) }

func TestProbe(t *testing.T) {
	rt := os.Getenv("EXTHOST_RUNTIME")
	e, err := LoadExt(os.Getenv("EXTHOST_EXT"))
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	src := filepath.Join(dir, "main.rs")
	text := "fn main() {   \n    // TODO algo\n    let x = 1;\n}\n"
	os.WriteFile(src, []byte(text), 0o644)
	data := t.TempDir()
	run := func(round int) {
		fb := &fakeBridge{diags: map[string][]Diag{}, pick: []int{1}, input: "Ana", answer: 0}
		start := time.Now()
		h, err := Start(Options{Runtime: rt, Exts: []Ext{e}, Folders: []string{dir}, DataDir: data, Bridge: fb, Logf: func(f string, a ...any) { t.Logf(f, a...) }})
		if err != nil {
			t.Fatal(err)
		}
		defer h.Stop()
		m := h.Serve(fb)
		wait := func(what string, ok func() bool) {
			for i := 0; i < 100 && !ok(); i++ {
				time.Sleep(100 * time.Millisecond)
			}
			if !ok() {
				t.Errorf("ronda %d: no llegó %s; eventos: %v", round, what, fb.events)
			}
		}
		wait("activación", func() bool { return len(h.Active()) > 0 })
		t.Logf("ronda %d: activa en %v, pid %d", round, time.Since(start).Round(time.Millisecond), h.Pid())
		m.OpenDoc(src, text)
		wait("salida", func() bool { return fb.has(fmt.Sprintf("arranques=%d", round)) })
		wait("secreto", func() bool { return fb.has(fmt.Sprintf("secreto=secreto-%d", round)) })
		wait("findFiles+fs", func() bool { return fb.has("rs=1") && fb.has(fmt.Sprintf("bytes=%d", len(text))) })
		wait("status", func() bool { return fb.has("Prueba") && fb.has("prueba.hola") })
		wait("diagnóstico", func() bool { return fb.has("diags main.rs 1") })
		if d := fb.diags[src]; len(d) == 1 && (text[d[0].Start:d[0].End] != "TODO" || d[0].Severity != 2 || d[0].Line != 1) {
			t.Errorf("diagnóstico mal situado: %+v", d[0])
		}
		r, err := m.Exec("prueba.hola", "mundo")
		if err != nil || string(r) != `"respuesta:mundo:Sí"` {
			t.Errorf("comando: %s %v", r, err)
		}
		r, err = m.Exec("prueba.elegir")
		if err != nil || string(r) != `"dos/Ana"` {
			t.Errorf("quickpick/input: %s %v", r, err)
		}
		r, err = m.Exec("prueba.config")
		if err != nil || string(r) != `"adiós"` || !fb.has("ajuste prueba.saludo=adiós") {
			t.Errorf("configuración: %s %v", r, err)
		}
		off := strings.Index(text, "x =")
		if hv := m.Hover(src, off, nil); len(hv) == 0 || !strings.Contains(hv[0], "hover de prueba en 2") {
			t.Errorf("hover: %v", hv)
		}
		cs := m.Complete(src, off, "", nil)
		if len(cs) != 2 || cs[0].Label != "saludar_prueba" || !cs[0].Snippet || cs[0].Insert != "saludar_prueba(${1:nombre})" {
			t.Errorf("completado: %+v", cs)
		}
		if cs := m.Complete(src, off, "x", nil); len(cs) != 0 {
			t.Errorf("disparador ajeno: %+v", cs)
		}
		if ls := m.Definition(src, off, nil); len(ls) != 1 || ls[0].Line != 0 || ls[0].Col != 3 {
			t.Errorf("definición: %+v", ls)
		}
		if f, ok := m.Format(src, nil); !ok || f != strings.Replace(text, "{   \n", "{\n", 1) {
			t.Errorf("formato: %v %q", ok, f)
		}
		m.UpdateDoc(src, text+"// TODO otra\n")
		wait("diagnóstico tras editar", func() bool { return fb.has("diags main.rs 2") })
		t1 := time.Now()
		for i := 0; i < 50; i++ {
			m.Hover(src, off, nil)
		}
		t.Logf("ronda %d: 50 hovers en %v", round, time.Since(t1))
		if rss, err := os.ReadFile(fmt.Sprintf("/proc/%d/status", h.Pid())); err == nil {
			for _, l := range strings.Split(string(rss), "\n") {
				if strings.HasPrefix(l, "VmRSS") {
					t.Logf("ronda %d: host %s", round, strings.Join(strings.Fields(l)[1:], " "))
				}
			}
		}
	}
	run(1)
	run(2) // el estado (globalState, secretos) persiste entre arranques
}
