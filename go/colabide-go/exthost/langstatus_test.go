package exthost

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// lsBridge: apunta la barra de estado tal como la vería la UI y contesta a la lista.
type lsBridge struct {
	recBridge
	smu    sync.Mutex
	st     map[string]StatusEntry
	ids    []string // todos los id que llegaron a la barra
	ans    []int
	titles []string
}

func (b *lsBridge) Status(e StatusEntry) {
	b.smu.Lock()
	b.st[e.ID] = e
	b.ids = append(b.ids, e.ID)
	b.smu.Unlock()
}

func (b *lsBridge) StatusRemove(id string) {
	b.smu.Lock()
	delete(b.st, id)
	b.smu.Unlock()
}

func (b *lsBridge) Pick(title string, items []PickItem, many bool) []int {
	b.smu.Lock()
	defer b.smu.Unlock()
	b.titles = append(b.titles, title)
	return b.ans
}

func (b *lsBridge) get(id string) (StatusEntry, bool) {
	b.smu.Lock()
	defer b.smu.Unlock()
	e, ok := b.st[id]
	return e, ok
}

// Los estados de lenguaje sólo se ven con un documento que encaja con su selector, van juntos
// detrás de «{ } Python» y su clic abre la lista, que ejecuta el comando elegido.
func TestEstadosDeLenguajeSoloDelActivo(t *testing.T) {
	h, peer, _ := testHost(t, true)
	lb := &lsBridge{st: map[string]StatusEntry{}, ans: []int{0}}
	h.M = h.serveMain(lb)
	m := h.M
	dir := h.opt.Folders[0]
	py, sql := filepath.Join(dir, "a.py"), filepath.Join(dir, "b.sql")
	_ = os.WriteFile(py, []byte("x = 1\n"), 0o644)
	_ = os.WriteFile(sql, []byte("select 1;\n"), 0o644)
	js := func(v any) json.RawMessage { b, _ := json.Marshal(v); return b }
	sel := []map[string]any{{"$serialized": true, "language": "python"}}
	_, _ = m.languages("$setLanguageStatus", []json.RawMessage{js(7), js(map[string]any{
		"id": "pylance.auto", "name": "Finalizaciones de importación automática", "selector": sel, "severity": 1,
		"label": "false", "detail": "", "source": "Pylance", "busy": false,
		"command": map[string]any{"id": "pylance.toggle", "title": "Cambiar", "arguments": []any{"x"}},
	})}, nil)
	_, _ = m.languages("$setLanguageStatus", []json.RawMessage{js(8), js(map[string]any{
		"id": "pylance.mode", "name": "Modo de servidor de idioma", "selector": sel, "severity": 2,
		"label": map[string]any{"value": "default", "shortValue": "def"}, "source": "Pylance",
	})}, nil)
	if _, ok := lb.get(langStatusID); ok {
		t.Fatal("sin documento activo no debe verse nada")
	}
	m.SetActive(sql)
	if _, ok := lb.get(langStatusID); ok {
		t.Fatal("con un .sql activo no deben verse los de Python")
	}
	m.SetActive(py)
	e, ok := lb.get(langStatusID)
	if !ok {
		t.Fatal("con un .py activo debe verse el elemento agrupado")
	}
	if !strings.Contains(e.Text, "{ } Python") || !strings.HasPrefix(e.Text, "⚠") {
		t.Fatalf("texto = %q", e.Text)
	}
	if e.Command != LangStatusCommand || !strings.Contains(e.Tooltip, "Finalizaciones de importación automática: false") || !strings.Contains(e.Tooltip, "Modo de servidor de idioma: default") {
		t.Fatalf("elemento = %+v", e)
	}
	for _, id := range lb.ids {
		if id != langStatusID {
			t.Fatalf("llegó un elemento suelto a la barra: %s", id)
		}
	}
	// Clic: la lista en la paleta; el elegido (el primero) ejecuta su comando con sus argumentos.
	if _, err := m.Exec(LangStatusCommand); err != nil {
		t.Fatal(err)
	}
	got := peer.waitFor(t, "el comando del estado", 1, func(p peerReq) bool {
		return p.method == "$executeContributedCommand" && len(p.args) > 1 && string(p.args[0]) == `"pylance.toggle"` && string(p.args[1]) == `"x"`
	})
	if len(got) != 1 {
		t.Fatalf("comando ejecutado %d veces", len(got))
	}
	lb.smu.Lock()
	title := strings.Join(lb.titles, "|")
	lb.smu.Unlock()
	if !strings.Contains(title, "Python") {
		t.Fatalf("título de la lista = %q", title)
	}
	// Al cambiar de pestaña desaparece; al quitar los estados, también.
	m.SetActive(sql)
	if _, ok := lb.get(langStatusID); ok {
		t.Fatal("sigue visto tras cambiar a un .sql")
	}
	m.SetActive(py)
	_, _ = m.languages("$removeLanguageStatus", []json.RawMessage{js(7)}, nil)
	_, _ = m.languages("$removeLanguageStatus", []json.RawMessage{js(8)}, nil)
	if _, ok := lb.get(langStatusID); ok {
		t.Fatal("sigue visto sin estados")
	}
}
