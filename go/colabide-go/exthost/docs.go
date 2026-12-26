package exthost

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
	"unicode/utf16"
	"unicode/utf8"
)

// Documentos abiertos en el IDE, tal como los ven las extensiones (vscode.workspace.textDocuments).
type doc struct {
	path, lang, text string
	version          int
	editor           string // "" si no tiene editor (abierto sólo por una extensión)
	// ui: está abierto en una pestaña del IDE (se suelta con CloseDoc).
	ui bool
	// ref: una extensión lo pidió ($tryOpenDocument, $tryShowTextDocument) y se le guarda
	// una referencia, como BoundModelReferenceCollection de VS Code: caduca a los docRefMaxAge
	// sin volver a pedirlo, y como mucho hay docRefMaxCount (o docRefMaxBytes de texto).
	ref      bool
	refAt    time.Time
	refGen   int
	refTimer *time.Timer
}

func (d *doc) stopRef() {
	if d.refTimer != nil {
		d.refTimer.Stop()
		d.refTimer = nil
	}
}

// Límites de BoundModelReferenceCollection (mainThreadDocuments.ts): 3 minutos, 50
// documentos y 80 MB de texto.
var (
	docRefMaxAge   = 3 * time.Minute
	docRefMaxCount = 50
	docRefMaxBytes = 80 << 20
)

var langByExt = map[string]string{
	".rs": "rust", ".py": "python", ".pyi": "python", ".js": "javascript", ".mjs": "javascript", ".cjs": "javascript",
	".jsx": "javascriptreact", ".ts": "typescript", ".tsx": "typescriptreact", ".go": "go", ".php": "php", ".json": "json",
	".jsonc": "jsonc", ".md": "markdown", ".sql": "sql", ".html": "html", ".htm": "html", ".css": "css", ".scss": "scss",
	".yaml": "yaml", ".yml": "yaml", ".toml": "toml", ".sh": "shellscript", ".bash": "shellscript", ".c": "c", ".h": "c",
	".cpp": "cpp", ".hpp": "cpp", ".cc": "cpp", ".java": "java", ".kt": "kotlin", ".rb": "ruby", ".cs": "csharp",
	".lua": "lua", ".xml": "xml", ".svg": "xml", ".vue": "vue", ".svelte": "svelte", ".dart": "dart", ".swift": "swift",
	".ini": "ini", ".dockerfile": "dockerfile", ".txt": "plaintext", ".slint": "slint", ".zig": "zig",
}

// LangOf: id de lenguaje de VS Code para una ruta (los de las extensiones primero).
func (m *Main) LangOf(p string) string {
	base := strings.ToLower(filepath.Base(p))
	ext := strings.ToLower(filepath.Ext(p))
	for _, e := range m.h.opt.Exts {
		cont, _ := e.Manifest["contributes"].(map[string]any)
		langs, _ := cont["languages"].([]any)
		for _, l := range langs {
			lm, _ := l.(map[string]any)
			id, _ := lm["id"].(string)
			for _, k := range []string{"extensions", "filenames"} {
				xs, _ := lm[k].([]any)
				for _, x := range xs {
					s, _ := x.(string)
					s = strings.ToLower(s)
					if id != "" && s != "" && (s == ext || s == base) {
						return id
					}
				}
			}
		}
	}
	if base == "dockerfile" {
		return "dockerfile"
	}
	if base == "makefile" {
		return "makefile"
	}
	if l := langByExt[ext]; l != "" {
		return l
	}
	return "plaintext"
}

func splitLines(t string) []string {
	return strings.Split(strings.ReplaceAll(t, "\r\n", "\n"), "\n")
}

func editorOpts() map[string]any {
	return map[string]any{"tabSize": 4, "indentSize": 4, "originalIndentSize": 4, "insertSpaces": true, "cursorStyle": 1, "lineNumbers": 1}
}

func sel0() []map[string]any {
	return []map[string]any{{"selectionStartLineNumber": 1, "selectionStartColumn": 1, "positionLineNumber": 1, "positionColumn": 1}}
}

// OpenDoc: el IDE abrió (o enfocó) un archivo.
func (m *Main) OpenDoc(p, text string) { m.openDoc(p, text, true, true) }

// SyncDoc: el texto de un archivo abierto en el IDE (lo manda el orquestador antes de cada
// petición de lenguaje). Marca el documento como abierto en el IDE aunque lo hubiera abierto
// antes una extensión, para que no se suelte mientras esté en una pestaña.
func (m *Main) SyncDoc(p, text string) {
	m.mu.Lock()
	d := m.docs[p]
	held := d != nil && d.ui && d.editor != ""
	m.mu.Unlock()
	if held {
		m.UpdateDoc(p, text)
		return
	}
	m.OpenDoc(p, text)
}

// openDoc: ui = lo abre el IDE (si no, una extensión); editor = con editor (si no, sólo el
// documento, como workspace.openTextDocument, que no abre ninguna pestaña).
func (m *Main) openDoc(p, text string, ui, editor bool) {
	m.mu.Lock()
	if d := m.docs[p]; d != nil {
		if ui {
			d.ui = true
		}
		ev := map[string]any{}
		if editor && d.editor == "" {
			m.edN++
			d.editor = fmt.Sprintf("colabide-ed-%d", m.edN)
			ev["addedEditors"] = []any{map[string]any{"id": d.editor, "documentUri": uriOf(p), "options": editorOpts(), "selections": sel0(), "visibleRanges": []any{}, "editorPosition": 0}}
		}
		if editor {
			ev["newActiveEditor"] = d.editor
		}
		same := d.text == text
		m.mu.Unlock()
		if len(ev) > 0 {
			m.h.R.Notify("ExtHostDocumentsAndEditors", "$acceptDocumentsAndEditorsDelta", ev)
		}
		if !same {
			m.UpdateDoc(p, text)
		}
		return
	}
	d := &doc{path: p, lang: m.LangOf(p), text: text, version: 1, ui: ui}
	ev := map[string]any{
		"addedDocuments": []any{map[string]any{"uri": uriOf(p), "versionId": 1, "lines": splitLines(text), "EOL": "\n", "languageId": d.lang, "isDirty": false, "encoding": "utf8"}},
	}
	if editor {
		m.edN++
		d.editor = fmt.Sprintf("colabide-ed-%d", m.edN)
		ev["addedEditors"] = []any{map[string]any{"id": d.editor, "documentUri": uriOf(p), "options": editorOpts(), "selections": sel0(), "visibleRanges": []any{}, "editorPosition": 0}}
		ev["newActiveEditor"] = d.editor
	}
	m.docs[p] = d
	m.mu.Unlock()
	m.h.R.Notify("ExtHostDocumentsAndEditors", "$acceptDocumentsAndEditorsDelta", ev)
	go m.h.activate("onLanguage:" + d.lang)
}

// holdRef: una extensión pidió el documento p; se le guarda (o renueva) la referencia y se
// sueltan las que sobran por número o por tamaño, las más viejas primero.
func (m *Main) holdRef(p string) {
	m.mu.Lock()
	d := m.docs[p]
	if d == nil {
		m.mu.Unlock()
		return
	}
	d.ref = true
	d.refAt = time.Now()
	d.refGen++
	gen := d.refGen
	d.stopRef()
	d.refTimer = time.AfterFunc(docRefMaxAge, func() { m.expireRef(p, d, gen) })
	var refs []*doc
	total := 0
	for _, x := range m.docs {
		if x.ref {
			refs = append(refs, x)
			total += len(x.text)
		}
	}
	sort.Slice(refs, func(i, j int) bool { return refs[i].refAt.Before(refs[j].refAt) })
	var gone []*doc
	for len(refs) > docRefMaxCount || (total > docRefMaxBytes && len(refs) > 1) {
		old := refs[0]
		refs = refs[1:]
		total -= len(old.text)
		if m.releaseLocked(old) {
			gone = append(gone, old)
		}
	}
	m.mu.Unlock()
	m.notifyRemoved(gone)
}

// expireRef: pasó docRefMaxAge sin que la extensión volviera a pedir el documento.
func (m *Main) expireRef(p string, d *doc, gen int) {
	m.mu.Lock()
	if m.docs[p] != d || !d.ref || d.refGen != gen {
		m.mu.Unlock()
		return
	}
	var gone []*doc
	if m.releaseLocked(d) {
		gone = append(gone, d)
	}
	m.mu.Unlock()
	m.notifyRemoved(gone)
}

// releaseLocked suelta la referencia de d; true si el documento se cierra (no está en el IDE).
func (m *Main) releaseLocked(d *doc) bool {
	d.ref = false
	d.stopRef()
	if d.ui {
		return false
	}
	delete(m.docs, d.path)
	return true
}

// notifyRemoved: el host deja de ver estos documentos (y sus editores).
func (m *Main) notifyRemoved(gone []*doc) {
	if len(gone) == 0 {
		return
	}
	uris := make([]any, 0, len(gone))
	eds := []string{}
	for _, d := range gone {
		uris = append(uris, uriOf(d.path))
		if d.editor != "" {
			eds = append(eds, d.editor)
		}
	}
	ev := map[string]any{"removedDocuments": uris}
	if len(eds) > 0 {
		ev["removedEditors"] = eds
	}
	m.h.R.Notify("ExtHostDocumentsAndEditors", "$acceptDocumentsAndEditorsDelta", ev)
}

// UpdateDoc: el texto cambió en el editor (se manda entero: el IDE ya agrupa las pulsaciones).
func (m *Main) UpdateDoc(p, text string) {
	m.mu.Lock()
	d := m.docs[p]
	if d == nil {
		m.mu.Unlock()
		m.OpenDoc(p, text)
		return
	}
	if d.text == text {
		m.mu.Unlock()
		return
	}
	old := d.text
	d.text = text
	d.version++
	v := d.version
	m.mu.Unlock()
	ls := splitLines(old)
	last := ls[len(ls)-1]
	rng := map[string]any{"startLineNumber": 1, "startColumn": 1, "endLineNumber": len(ls), "endColumn": len(utf16.Encode([]rune(last))) + 1}
	ev := map[string]any{"changes": []any{map[string]any{"range": rng, "rangeOffset": 0, "rangeLength": len(utf16.Encode([]rune(old))), "text": text}},
		"eol": "\n", "versionId": v, "isUndoing": false, "isRedoing": false}
	m.h.R.Notify("ExtHostDocuments", "$acceptModelChanged", uriOf(p), ev, true)
}

func (m *Main) SavedDoc(p string) {
	m.mu.Lock()
	ok := m.docs[p] != nil
	m.mu.Unlock()
	if ok {
		m.h.R.Notify("ExtHostDocuments", "$acceptDirtyStateChanged", uriOf(p), false)
		m.h.R.Notify("ExtHostDocuments", "$acceptModelSaved", uriOf(p))
	}
}

// CloseDoc: el IDE cerró la pestaña. Si una extensión aún tiene una referencia viva, sólo se
// quita el editor y el documento se suelta cuando caduque la referencia.
func (m *Main) CloseDoc(p string) {
	m.mu.Lock()
	d := m.docs[p]
	if d == nil {
		m.mu.Unlock()
		return
	}
	d.ui = false
	ed := d.editor
	if d.ref {
		d.editor = ""
		m.mu.Unlock()
		if ed != "" {
			m.h.R.Notify("ExtHostDocumentsAndEditors", "$acceptDocumentsAndEditorsDelta", map[string]any{"removedEditors": []string{ed}})
		}
		return
	}
	delete(m.docs, p)
	m.mu.Unlock()
	m.notifyRemoved([]*doc{d})
}
func (m *Main) docText(p string) (string, bool) {
	m.mu.Lock()
	d := m.docs[p]
	m.mu.Unlock()
	if d != nil {
		return d.text, true
	}
	b, err := os.ReadFile(p)
	if err != nil {
		return "", false
	}
	return string(b), false
}

// ---------- posiciones (VS Code: línea y columna desde 1, columnas en UTF-16) ----------

func lineStarts(t string) []int {
	st := []int{0}
	for i := 0; i < len(t); i++ {
		if t[i] == '\n' {
			st = append(st, i+1)
		}
	}
	return st
}

// posToByte: línea y columna UTF-16 (desde 0) → byte.
func posToByte(t string, st []int, line, col int) int {
	if line < 0 {
		return 0
	}
	if line >= len(st) {
		return len(t)
	}
	i := st[line]
	for col > 0 && i < len(t) && t[i] != '\n' {
		r, n := utf8.DecodeRuneInString(t[i:])
		i += n
		col -= len(utf16.Encode([]rune{r}))
	}
	return i
}

// bytePos: byte → línea y columna UTF-16 (desde 0).
func bytePos(t string, off int) (int, int) {
	if off > len(t) {
		off = len(t)
	}
	line, start := 0, 0
	for i := 0; i < off; i++ {
		if t[i] == '\n' {
			line++
			start = i + 1
		}
	}
	return line, len(utf16.Encode([]rune(t[start:off])))
}

type vsRange struct {
	StartLineNumber, StartColumn, EndLineNumber, EndColumn int
}

type textEdit struct {
	Range vsRange
	Text  string
}

// applyEdits aplica ediciones (rangos sobre el texto original).
func applyEdits(t string, edits []textEdit) string {
	st := lineStarts(t)
	type sp struct {
		a, b int
		s    string
	}
	var sps []sp
	for _, e := range edits {
		a := posToByte(t, st, e.Range.StartLineNumber-1, e.Range.StartColumn-1)
		b := posToByte(t, st, e.Range.EndLineNumber-1, e.Range.EndColumn-1)
		if b < a {
			a, b = b, a
		}
		sps = append(sps, sp{a, b, e.Text})
	}
	sort.SliceStable(sps, func(i, j int) bool { return sps[i].a > sps[j].a })
	for _, s := range sps {
		t = t[:s.a] + s.s + t[s.b:]
	}
	return t
}

// ---------- documentos y editores pedidos por las extensiones ----------

func (m *Main) documents(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$tryOpenDocument":
		u := argURI(args, 0)
		p, err := u.file()
		if err != nil {
			return nil, err
		}
		t, open := m.docText(p)
		if !open {
			if _, err := os.Stat(p); err != nil {
				return nil, fmt.Errorf("no existe %s", p)
			}
			m.openDoc(p, t, false, false)
		}
		m.holdRef(p)
		return uriOf(p), nil
	case "$trySaveDocument":
		return true, nil
	case "$tryCreateDocument":
		return nil, errors.New("ColabIDE no tiene documentos sin título")
	}
	return nil, nil
}

func (m *Main) textEditors(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	switch method {
	case "$tryShowTextDocument":
		p, err := argURI(args, 0).file()
		if err != nil {
			return nil, err
		}
		var o struct{ Selection *vsRange }
		argAny(args, 1, &o)
		line, col := 0, 0
		if o.Selection != nil {
			line, col = o.Selection.StartLineNumber-1, o.Selection.StartColumn-1
		}
		t, _ := m.docText(p)
		// Con editor pero como referencia de la extensión: si el IDE no llega a abrirlo (p. ej.
		// un archivo fuera del proyecto), se suelta solo; si lo abre, SyncDoc lo marca suyo.
		m.openDoc(p, t, false, true)
		m.holdRef(p)
		m.b.Open(p, line, col)
		m.mu.Lock()
		defer m.mu.Unlock()
		if d := m.docs[p]; d != nil {
			return d.editor, nil
		}
		return Undefined, nil
	case "$tryApplyEdits":
		id := argStr(args, 0)
		var edits []textEdit
		argAny(args, 2, &edits)
		m.mu.Lock()
		var d *doc
		for _, x := range m.docs {
			if x.editor == id {
				d = x
			}
		}
		m.mu.Unlock()
		if d == nil {
			return false, nil
		}
		m.setText(d.path, applyEdits(d.text, edits))
		return true, nil
	case "$getDiffInformation":
		return []any{}, nil
	}
	return nil, nil
}

// setText: cambia el texto de un archivo como si lo hubiera editado el usuario.
func (m *Main) setText(p, text string) {
	m.mu.Lock()
	open := m.docs[p] != nil
	m.mu.Unlock()
	if open {
		m.UpdateDoc(p, text)
		m.b.ApplyText(p, text)
		return
	}
	if os.WriteFile(p, []byte(text), 0o644) == nil {
		m.b.Reload(p)
	}
}

func (m *Main) bulkEdits(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
	if method != "$tryApplyWorkspaceEdit" {
		return nil, nil
	}
	var w struct {
		Edits []struct {
			Resource    *uriJSON
			TextEdit    *textEdit
			OldResource *uriJSON
			NewResource *uriJSON
			Options     struct{ Overwrite, IgnoreIfExists, Recursive bool }
		}
	}
	argAny(args, 0, &w)
	byPath := map[string][]textEdit{}
	var order []string
	for _, e := range w.Edits {
		switch {
		case e.Resource != nil && e.TextEdit != nil:
			p, err := e.Resource.file()
			if err != nil {
				return false, nil
			}
			if byPath[p] == nil {
				order = append(order, p)
			}
			byPath[p] = append(byPath[p], *e.TextEdit)
		case e.OldResource != nil && e.NewResource != nil:
			a, _ := e.OldResource.file()
			b, _ := e.NewResource.file()
			if err := os.Rename(a, b); err != nil {
				return false, nil
			}
		case e.NewResource != nil:
			b, _ := e.NewResource.file()
			if _, err := os.Stat(b); err == nil && (e.Options.IgnoreIfExists || !e.Options.Overwrite) {
				continue
			}
			_ = os.MkdirAll(filepath.Dir(b), 0o755)
			if err := os.WriteFile(b, nil, 0o644); err != nil {
				return false, nil
			}
		case e.OldResource != nil:
			a, _ := e.OldResource.file()
			_ = os.RemoveAll(a)
		}
	}
	for _, p := range order {
		t, _ := m.docText(p)
		m.setText(p, applyEdits(t, byPath[p]))
	}
	return true, nil
}

// ---------- llamadas de lenguaje (del IDE a las extensiones) ----------

func (f docFilter) match(p, lang string) bool {
	if f.Language != "" && f.Language != "*" && f.Language != lang {
		return false
	}
	if f.Scheme != "" && f.Scheme != "*" && f.Scheme != "file" {
		return false
	}
	switch pt := f.Pattern.(type) {
	case string:
		if pt != "" && !Glob(pt, filepath.ToSlash(p)) && !Glob("**/"+pt, filepath.ToSlash(p)) {
			return false
		}
	case map[string]any:
		base, _ := pt["base"].(string)
		if bu, ok := pt["baseUri"].(map[string]any); ok {
			base, _ = bu["path"].(string)
		}
		pat, _ := pt["pattern"].(string)
		rel, err := filepath.Rel(base, p)
		if err != nil || strings.HasPrefix(rel, "..") || !Glob(pat, filepath.ToSlash(rel)) {
			return false
		}
	}
	return f.Language != "" || f.Scheme != "" || f.Pattern != nil
}

func (m *Main) providers(kind, p string) []provider {
	lang := m.LangOf(p)
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []provider
	for _, pr := range m.provs {
		if pr.Kind != kind {
			continue
		}
		for _, f := range pr.Selector {
			if f.match(p, lang) {
				out = append(out, pr)
				break
			}
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Handle > out[j].Handle }) // los más recientes primero
	return out
}

// Has: ¿alguna extensión da este servicio para el archivo? (Hover, Completions, Definition, DocumentFormatting…)
func (m *Main) Has(kind, p string) bool { return len(m.providers(kind, p)) > 0 }

func (m *Main) pos(p string, off int) map[string]any {
	t, _ := m.docText(p)
	l, c := bytePos(t, off)
	return map[string]any{"lineNumber": l + 1, "column": c + 1}
}

const langTimeout = 8 * time.Second

// Hover: textos de todas las extensiones para el byte off.
func (m *Main) Hover(p string, off int, cancel <-chan struct{}) []string {
	var out []string
	for _, pr := range m.providers("Hover", p) {
		raw, err := m.h.R.CallCancel("ExtHostLanguageFeatures", "$provideHover", langTimeout, cancel, pr.Handle, uriOf(p), m.pos(p, off), nil)
		if err != nil {
			continue
		}
		var h struct {
			Contents []struct{ Value string }
		}
		if json.Unmarshal(raw, &h) == nil {
			for _, c := range h.Contents {
				if strings.TrimSpace(c.Value) != "" {
					out = append(out, c.Value)
				}
			}
		}
	}
	return out
}

type Completion struct {
	Label, Detail, Doc, Insert string
	Kind                       int
	Snippet                    bool
	Start, End                 int // bytes a reemplazar
}

// Complete: sugerencias de las extensiones; trigger es el carácter tecleado ("" si se pidió a mano).
func (m *Main) Complete(p string, off int, trigger string, cancel <-chan struct{}) []Completion {
	t, _ := m.docText(p)
	st := lineStarts(t)
	var out []Completion
	for _, pr := range m.providers("Completions", p) {
		ctx := map[string]any{"triggerKind": 0}
		if trigger != "" {
			ok := false
			for _, c := range pr.Triggers {
				ok = ok || c == trigger
			}
			if !ok {
				continue
			}
			ctx = map[string]any{"triggerKind": 1, "triggerCharacter": trigger}
		}
		raw, err := m.h.R.CallCancel("ExtHostLanguageFeatures", "$provideCompletionItems", langTimeout, cancel, pr.Handle, uriOf(p), m.pos(p, off), ctx)
		if err != nil {
			continue
		}
		var res struct {
			A struct{ Insert, Replace vsRange }
			B []map[string]json.RawMessage
			X *int
		}
		if json.Unmarshal(raw, &res) != nil {
			continue
		}
		if res.X != nil {
			m.h.R.Notify("ExtHostLanguageFeatures", "$releaseCompletionItems", pr.Handle, *res.X)
		}
		for _, it := range res.B {
			c := Completion{}
			var lbl any
			_ = json.Unmarshal(it["a"], &lbl)
			switch l := lbl.(type) {
			case string:
				c.Label = l
			case map[string]any:
				c.Label, _ = l["label"].(string)
			}
			_ = json.Unmarshal(it["b"], &c.Kind)
			_ = json.Unmarshal(it["c"], &c.Detail)
			var d any
			_ = json.Unmarshal(it["d"], &d)
			switch dv := d.(type) {
			case string:
				c.Doc = dv
			case map[string]any:
				c.Doc, _ = dv["value"].(string)
			}
			c.Insert = c.Label
			_ = json.Unmarshal(it["h"], &c.Insert)
			var rules int
			_ = json.Unmarshal(it["i"], &rules)
			c.Snippet = rules&4 != 0
			r := res.A.Replace
			if raw, ok := it["j"]; ok {
				var one vsRange
				var two struct{ Insert, Replace vsRange }
				if json.Unmarshal(raw, &two) == nil && two.Replace.StartLineNumber > 0 {
					r = two.Replace
				} else if json.Unmarshal(raw, &one) == nil && one.StartLineNumber > 0 {
					r = one
				}
			}
			if r.StartLineNumber > 0 {
				c.Start = posToByte(t, st, r.StartLineNumber-1, r.StartColumn-1)
				c.End = posToByte(t, st, r.EndLineNumber-1, r.EndColumn-1)
			} else {
				c.Start, c.End = off, off
			}
			out = append(out, c)
			if len(out) >= 2000 {
				return out
			}
		}
	}
	return out
}

type Location struct {
	Path      string
	Line, Col int // desde 0, columna UTF-16
}

// Definition: a dónde lleva «ir a la definición».
func (m *Main) Definition(p string, off int, cancel <-chan struct{}) []Location {
	var out []Location
	for _, pr := range m.providers("Definition", p) {
		raw, err := m.h.R.CallCancel("ExtHostLanguageFeatures", "$provideDefinition", langTimeout, cancel, pr.Handle, uriOf(p), m.pos(p, off))
		if err != nil {
			continue
		}
		var ls []struct {
			URI                  uriJSON
			Range                vsRange
			TargetSelectionRange *vsRange
		}
		if json.Unmarshal(raw, &ls) != nil {
			continue
		}
		for _, l := range ls {
			q, err := l.URI.file()
			if err != nil {
				continue
			}
			r := l.Range
			if l.TargetSelectionRange != nil {
				r = *l.TargetSelectionRange
			}
			out = append(out, Location{q, r.StartLineNumber - 1, r.StartColumn - 1})
		}
	}
	return out
}

// Format: el texto formateado por la primera extensión que sepa (ok=false si ninguna).
func (m *Main) Format(p string, cancel <-chan struct{}) (string, bool) {
	t, _ := m.docText(p)
	for _, pr := range m.providers("DocumentFormatting", p) {
		raw, err := m.h.R.CallCancel("ExtHostLanguageFeatures", "$provideDocumentFormattingEdits", 20*time.Second, cancel, pr.Handle, uriOf(p), map[string]any{"tabSize": 4, "insertSpaces": true})
		if err != nil {
			continue
		}
		var edits []textEdit
		if json.Unmarshal(raw, &edits) == nil {
			return applyEdits(t, edits), true
		}
	}
	return t, false
}

// PosToByte: línea y columna UTF-16 (desde 0) → byte.
func PosToByte(t string, line, col int) int { return posToByte(t, lineStarts(t), line, col) }

// DocText: el texto que ven las extensiones de un archivo.
func (m *Main) DocText(p string) (string, bool) { return m.docText(p) }
