package exthost

import (
	"encoding/json"
	"fmt"
	"sort"
	"strings"
	"sync"
)

// Elementos de estado de lenguaje (languages.createLanguageStatusItem): como en VS Code, sólo
// se ven los que encajan con el documento activo (selector: lenguaje, esquema y patrón) y van
// todos juntos detrás de un único elemento «{ } Python» de la barra de estado; su clic abre la
// lista (en la paleta) y cada uno puede llevar su comando.

// LangStatusCommand: comando del elemento agrupado (lo atiende Exec, no las extensiones).
const LangStatusCommand = "colabide.languageStatus"

// langStatusID: id del elemento agrupado en la barra de estado.
const langStatusID = "lang-status"

type langStatusItem struct {
	ID, Name, Label, Detail, Source string
	Severity                        int // 0 ignorar, 1 info, 2 aviso, 3 error
	Busy                            bool
	Command                         string
	Args                            []json.RawMessage
	Selector                        []docFilter
}

type langStatusState struct {
	mu     sync.Mutex // también ordena los avisos a la UI (los manejadores corren en paralelo)
	items  map[int]langStatusItem
	active string // ruta del documento activo en el IDE ("" si no hay editor de texto)
	shown  bool
}

// setLanguageStatus / removeLanguageStatus: MainThreadLanguages.
func (m *Main) setLanguageStatus(handle int, raw json.RawMessage) {
	var s struct {
		ID, Name, Detail, Source string
		Severity                 int
		Busy                     bool
		Label                    json.RawMessage
		Selector                 json.RawMessage
		Command                  *struct {
			ID        string            `json:"id"`
			Arguments []json.RawMessage `json:"arguments"`
		}
	}
	_ = json.Unmarshal(raw, &s)
	it := langStatusItem{ID: s.ID, Name: s.Name, Detail: s.Detail, Source: s.Source, Severity: s.Severity, Busy: s.Busy}
	// label: texto o {value, shortValue}.
	if json.Unmarshal(s.Label, &it.Label) != nil {
		var l struct{ Value, ShortValue string }
		_ = json.Unmarshal(s.Label, &l)
		it.Label = l.Value
		if it.Label == "" {
			it.Label = l.ShortValue
		}
	}
	// selector: lista de filtros, o un filtro suelto, o un id de lenguaje.
	var lang string
	if json.Unmarshal(s.Selector, &it.Selector) != nil {
		var one docFilter
		if json.Unmarshal(s.Selector, &lang) == nil {
			it.Selector = []docFilter{{Language: lang}}
		} else if json.Unmarshal(s.Selector, &one) == nil {
			it.Selector = []docFilter{one}
		}
	}
	if s.Command != nil {
		it.Command, it.Args = s.Command.ID, s.Command.Arguments
	}
	m.ls.mu.Lock()
	defer m.ls.mu.Unlock()
	if m.ls.items == nil {
		m.ls.items = map[int]langStatusItem{}
	}
	m.ls.items[handle] = it
	m.refreshLangStatusLocked()
}

func (m *Main) removeLanguageStatus(handle int) {
	m.ls.mu.Lock()
	defer m.ls.mu.Unlock()
	delete(m.ls.items, handle)
	m.refreshLangStatusLocked()
}

// SetActive: el IDE enseña este archivo (cambio de pestaña); "" si no hay editor de texto.
// Se recalcula qué estados de lenguaje se ven y el host sabe cuál es el editor activo.
func (m *Main) SetActive(p string) {
	m.ls.mu.Lock()
	changed := m.ls.active != p
	m.ls.active = p
	m.refreshLangStatusLocked()
	m.ls.mu.Unlock()
	if !changed || p == "" || m.h == nil || m.h.R == nil {
		return
	}
	m.mu.Lock()
	ed := ""
	if d := m.docs[p]; d != nil {
		ed = d.editor
	}
	m.mu.Unlock()
	if ed != "" {
		m.h.R.Notify("ExtHostDocumentsAndEditors", "$acceptDocumentsAndEditorsDelta", map[string]any{"newActiveEditor": ed})
	}
}

// matchingLangStatus: los que encajan con el documento activo, en orden de registro.
func (m *Main) matchingLangStatusLocked() (string, []langStatusItem) {
	p := m.ls.active
	if p == "" || len(m.ls.items) == 0 {
		return "", nil
	}
	lang := m.LangOf(p)
	hs := make([]int, 0, len(m.ls.items))
	for h := range m.ls.items {
		hs = append(hs, h)
	}
	sort.Ints(hs)
	var out []langStatusItem
	for _, h := range hs {
		it := m.ls.items[h]
		for _, f := range it.Selector {
			if f.match(p, lang) {
				out = append(out, it)
				break
			}
		}
	}
	return lang, out
}

// refreshLangStatusLocked manda (o quita) el elemento agrupado. Con m.ls.mu tomado.
func (m *Main) refreshLangStatusLocked() {
	lang, items := m.matchingLangStatusLocked()
	if len(items) == 0 {
		if m.ls.shown {
			m.ls.shown = false
			m.trackStatus(langStatusID, false)
			m.b.StatusRemove(langStatusID)
		}
		return
	}
	icon, busy := "", false
	tips := make([]string, 0, len(items))
	worst := 0
	for _, it := range items {
		worst = max(worst, it.Severity)
		busy = busy || it.Busy
		t := it.Label
		if it.Name != "" {
			t = it.Name + ": " + it.Label
		}
		if it.Detail != "" {
			t += " — " + it.Detail
		}
		tips = append(tips, t)
	}
	switch {
	case busy:
		icon = "⟳ "
	case worst >= 3:
		icon = "⛔ "
	case worst == 2:
		icon = "⚠ "
	}
	m.ls.shown = true
	m.trackStatus(langStatusID, true)
	m.b.Status(StatusEntry{ID: langStatusID, Name: "Estado del lenguaje", Text: icon + "{ } " + m.langName(lang),
		Tooltip: strings.Join(tips, "\n"), Command: LangStatusCommand, Priority: -100})
}

// langName: nombre del lenguaje para la persona (el primer alias de la extensión que lo aporta).
func (m *Main) langName(id string) string {
	if m.h != nil {
		for _, e := range m.h.opt.Exts {
			cont, _ := e.Manifest["contributes"].(map[string]any)
			langs, _ := cont["languages"].([]any)
			for _, l := range langs {
				lm, _ := l.(map[string]any)
				if lid, _ := lm["id"].(string); lid != id {
					continue
				}
				if al, _ := lm["aliases"].([]any); len(al) > 0 {
					if s, _ := al[0].(string); s != "" {
						return s
					}
				}
			}
		}
	}
	if id == "" {
		return ""
	}
	return strings.ToUpper(id[:1]) + id[1:]
}

// ShowLanguageStatus: la lista de estados del documento activo (en la paleta); el elegido
// ejecuta su comando si lo tiene.
func (m *Main) ShowLanguageStatus() {
	m.ls.mu.Lock()
	lang, items := m.matchingLangStatusLocked()
	m.ls.mu.Unlock()
	if len(items) == 0 {
		return
	}
	pick := make([]PickItem, len(items))
	for i, it := range items {
		label := it.Label
		if it.Name != "" {
			label = it.Name + ": " + it.Label
		}
		pick[i] = PickItem{Label: label, Description: it.Detail, Detail: it.Source}
	}
	sel := m.b.Pick(fmt.Sprintf("Estado del lenguaje: %s", m.langName(lang)), pick, false)
	if len(sel) == 0 || sel[0] < 0 || sel[0] >= len(items) || items[sel[0]].Command == "" {
		return
	}
	it := items[sel[0]]
	args := make([]any, len(it.Args))
	for i := range it.Args {
		args[i] = it.Args[i]
	}
	if _, err := m.Exec(it.Command, args...); err != nil {
		m.b.Output("Extensiones", fmt.Sprintf("%s: %v\n", it.Command, err), false)
	}
}

// resetLangStatus: el host se fue (teardown ya quita el elemento de la barra).
func (m *Main) resetLangStatus() {
	m.ls.mu.Lock()
	m.ls.items = nil
	m.ls.shown = false
	m.ls.mu.Unlock()
}
