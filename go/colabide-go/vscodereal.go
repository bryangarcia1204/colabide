package main

// Extensiones de VS Code con el host de verdad (REH de VSCodium en <home>/.colabide/runtime):
// las extensiones corren igual que en VS Code y lo que piden (mensajes, barra de estado,
// diagnósticos, hover, completado, definición, formato…) se pinta en el IDE. El host vive en
// el sandbox (lee el runtime, las extensiones y el proyecto; escribe en el proyecto y en su
// carpeta de datos) y se arranca sólo cuando hace falta (al abrir un archivo del proyecto).
// Sin runtime, sigue el host ligero de vscodehost (subconjunto de la API).

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"

	"colabide/go/exthost"
	"colabide/go/term"
)

type vsxState struct {
	mu       sync.Mutex
	h        *exthost.Host
	project  string
	starting bool
	err      string
	lspDiags map[string]json.RawMessage // rel → diagnósticos del LSP (último tokens)
	extDiags map[string][]exthost.Diag  // rel → de las extensiones
	crashes  []time.Time                // caídas recientes del host (para no arrancarlo en bucle)
	crashMsg string                     // aviso de la última caída (lo enseña el gestor)
	active   string                     // archivo (relativo) que enseña el editor, "" si ninguno
}

// Si el host se cae vsxMaxCrashes veces en vsxCrashWindow, ya no se arranca solo: hace falta
// pulsar «Reiniciar extensiones».
const (
	vsxMaxCrashes  = 3
	vsxCrashWindow = 5 * time.Minute
)

// vsxNoteCrash apunta una caída; true si ya van demasiadas seguidas.
func vsxNoteCrash(now time.Time) bool {
	vsx.mu.Lock()
	defer vsx.mu.Unlock()
	vsx.crashes = append(vsxRecentCrashes(now), now)
	return len(vsx.crashes) >= vsxMaxCrashes
}

// vsxRecentCrashes: las caídas dentro de la ventana (con vsx.mu tomado).
func vsxRecentCrashes(now time.Time) []time.Time {
	var out []time.Time
	for _, t := range vsx.crashes {
		if now.Sub(t) < vsxCrashWindow {
			out = append(out, t)
		}
	}
	return out
}

// vsxCrashText: el aviso para la persona cuando el host se cae.
func vsxCrashText(reason string, tooMany bool) string {
	t := "El host de extensiones se cerró inesperadamente (" + reason + "). Se han retirado sus comandos, marcas, proveedores y vistas web."
	if tooMany {
		return t + " Se ha caído " + fmt.Sprint(vsxMaxCrashes) + " veces en pocos minutos y no se volverá a arrancar solo: pulsa «Reiniciar extensiones» en el gestor de extensiones."
	}
	return t + " Vuelve a arrancar al abrir un archivo, o pulsa «Reiniciar extensiones» en el gestor de extensiones."
}

// vsxCrashed: el host terminó sin que nadie lo parara. Lo que registró ya lo retiró
// exthost (Host.shutdown → Main.teardown); aquí se avisa a la UI.
func (a *App) vsxCrashed(reason string) {
	many := vsxNoteCrash(time.Now())
	text := vsxCrashText(reason, many)
	vsx.mu.Lock()
	vsx.crashMsg = text
	vsx.mu.Unlock()
	log.Printf("exthost: %s", text)
	a.notify("vscode_message", map[string]any{"level": "error", "text": text})
	a.notify("vscode_output", map[string]any{"channel": "Extensiones", "text": text + "\n"})
	a.notify("vscode_changed", map[string]any{})
}

var vsx = vsxState{lspDiags: map[string]json.RawMessage{}, extDiags: map[string][]exthost.Diag{}}

// vsxRuntime: carpeta del REH instalado (la más nueva) o "".
func vsxRuntime() string {
	home, _ := os.UserHomeDir()
	ms, _ := filepath.Glob(filepath.Join(home, ".colabide", "runtime", "reh-*"))
	sort.Strings(ms)
	for i := len(ms) - 1; i >= 0; i-- {
		if _, err := os.Stat(filepath.Join(ms[i], "out", "bootstrap-fork.js")); err == nil {
			if _, err := os.Stat(filepath.Join(ms[i], "node")); err == nil {
				return ms[i]
			}
		}
	}
	return ""
}

func (a *App) vsxHost() *exthost.Host {
	vsx.mu.Lock()
	defer vsx.mu.Unlock()
	if vsx.h != nil && vsx.project == a.projectFolder() {
		return vsx.h
	}
	return nil
}

// vsxEnsure arranca el host (en segundo plano) si hay runtime, proyecto y extensiones con código.
func (a *App) vsxEnsure() {
	vsxIdleTouch() // abrir un archivo, un comando o una vista: el host hace falta (vsidle.go)
	project := a.projectFolder()
	rt := vsxRuntime()
	if project == "" || rt == "" {
		return
	}
	vsx.mu.Lock()
	if vsx.starting || (vsx.h != nil && vsx.project == project) {
		vsx.mu.Unlock()
		return
	}
	if len(vsxRecentCrashes(time.Now())) >= vsxMaxCrashes {
		vsx.err = "el host de extensiones se ha caído varias veces: pulsa «Reiniciar extensiones» en el gestor de extensiones"
		vsx.mu.Unlock()
		return
	}
	old := vsx.h
	vsx.h, vsx.starting = nil, true
	vsx.mu.Unlock()
	if old != nil {
		old.Stop()
	}
	go func() {
		h, err := a.vsxStart(rt, project)
		vsx.mu.Lock()
		vsx.starting = false
		if err != nil {
			vsx.err = err.Error()
			vsx.mu.Unlock()
			if !errors.Is(err, errNoCodeExts) {
				a.notify("vscode_output", map[string]any{"channel": "Extensiones", "text": "No arrancó el host de extensiones: " + err.Error() + "\n"})
			}
			return
		}
		vsx.h, vsx.project, vsx.err = h, project, ""
		vsx.mu.Unlock()
		go a.vsxIdleWatch(h) // apagado por inactividad (vsidle.go)
		go func() {
			<-h.Done()
			vsx.mu.Lock()
			if vsx.h == h {
				vsx.h = nil
			}
			vsx.mu.Unlock()
			if h.Crashed() {
				a.vsxCrashed(h.ExitReason())
			}
		}()
		// Los archivos ya abiertos.
		for _, rel := range a.vsxOpenDocs() {
			a.vsxSync(rel)
		}
		a.vsxSetActive("")
	}()
}

var errNoCodeExts = errors.New("no hay extensiones con código")

func (a *App) vsxStart(rt, project string) (*exthost.Host, error) {
	// Las actualizaciones de extensiones que estaban activas esperaban a este arranque.
	if ids := a.vsxApplyPending(); len(ids) > 0 {
		log.Printf("exthost: actualizadas al arrancar: %s", strings.Join(ids, ", "))
	}
	inst, _ := a.vsInstalled()
	var exts []exthost.Ext
	for _, e := range inst {
		if !e.Main || e.Disabled {
			continue
		}
		x, err := exthost.LoadExt(e.Dir)
		if err != nil {
			log.Printf("extensión %s: %v", e.ID, err)
			continue
		}
		exts = append(exts, x)
	}
	if len(exts) == 0 {
		return nil, errNoCodeExts
	}
	data := filepath.Join(a.dataDir, "vscode-real")
	_ = os.MkdirAll(data, 0o700)
	settings := a.vsSettingsRead() // con límite de tamaño
	self, err := os.Executable()
	if err != nil {
		return nil, err
	}
	home, _ := os.UserHomeDir()
	wrap := func(argv []string) []string {
		// Prioridad baja: las extensiones no le quitan CPU al editor.
		if nice, err := exec.LookPath("nice"); err == nil {
			argv = append([]string{nice, "-n", "10"}, argv...)
		}
		return term.SandboxArgsExtra(self, project, []string{rt, a.vsDir(), filepath.Join(home, ".colabide", "runtime")}, []string{data}, argv)
	}
	br := &vsxBridge{a: a, project: project}
	h, err := exthost.Start(exthost.Options{
		Runtime: rt, Exts: exts, Folders: []string{project}, DataDir: data, Settings: settings,
		Bridge: br, Wrap: wrap,
		Logf:     func(f string, args ...any) { log.Printf("exthost: "+f, args...) },
		ExtraEnv: []string{"NODE_OPTIONS="},
	})
	if err != nil {
		return nil, err
	}
	h.Serve(br) // configuración, carpetas y activación
	return h, nil
}

func (a *App) vsxStop() {
	vsx.mu.Lock()
	h := vsx.h
	vsx.h = nil
	vsx.mu.Unlock()
	if h != nil {
		h.Stop()
	}
}

func (a *App) vsxAbs(rel string) string {
	if filepath.IsAbs(rel) {
		return rel
	}
	return filepath.Join(a.projectFolder(), filepath.FromSlash(rel))
}

func (a *App) vsxRel(abs string) string {
	r, err := filepath.Rel(a.projectFolder(), abs)
	if err != nil || strings.HasPrefix(r, "..") {
		return ""
	}
	return filepath.ToSlash(r)
}

// vsxText: el texto actual del documento según el core (con lo no guardado).
func (a *App) vsxText(rel string) (string, bool) {
	raw, err := a.core.Doc(map[string]any{"op": "text", "path": rel})
	if err != nil {
		return "", false
	}
	var r struct{ Text string }
	if json.Unmarshal(raw, &r) != nil {
		return "", false
	}
	return r.Text, true
}

var vsxOpen = struct {
	sync.Mutex
	m map[string]bool
}{m: map[string]bool{}}

func (a *App) vsxOpenDocs() []string {
	vsxOpen.Lock()
	defer vsxOpen.Unlock()
	out := make([]string, 0, len(vsxOpen.m))
	for k := range vsxOpen.m {
		out = append(out, k)
	}
	return out
}

func (a *App) vsxSync(rel string) {
	h := a.vsxHost()
	if h == nil || h.M == nil {
		return
	}
	if t, ok := a.vsxText(rel); ok {
		h.M.SyncDoc(a.vsxAbs(rel), t)
	}
}

// ---------- reiniciar y actualizaciones pendientes ----------

// vsxPendingSuffix: carpeta (oculta) con la versión nueva de una extensión que estaba activa;
// VS Code tampoco reemplaza una extensión activa hasta reiniciar el host.
const vsxPendingSuffix = ".pendiente"

func (a *App) vsxPendingDir(id string) string {
	return filepath.Join(a.vsDir(), "."+id+vsxPendingSuffix)
}

// vsxPendingIDs: extensiones con una versión nueva esperando a «Reiniciar extensiones».
func (a *App) vsxPendingIDs() []string {
	entries, _ := os.ReadDir(a.vsDir())
	out := []string{}
	for _, e := range entries {
		n := e.Name()
		if e.IsDir() && strings.HasPrefix(n, ".") && strings.HasSuffix(n, vsxPendingSuffix) {
			if id := strings.TrimSuffix(strings.TrimPrefix(n, "."), vsxPendingSuffix); reVSID.MatchString(id) {
				out = append(out, id)
			}
		}
	}
	sort.Strings(out)
	return out
}

// vsxApplyPending cambia cada extensión por su versión pendiente (con el host parado).
func (a *App) vsxApplyPending() []string {
	var done []string
	for _, id := range a.vsxPendingIDs() {
		dest := filepath.Join(a.vsDir(), id)
		old := filepath.Join(a.vsDir(), "."+id+".vieja")
		_ = os.RemoveAll(old)
		had := false
		if _, err := os.Stat(dest); err == nil {
			if err := os.Rename(dest, old); err != nil {
				log.Printf("exthost: no pude apartar %s: %v", id, err)
				continue
			}
			had = true
		}
		if err := os.Rename(a.vsxPendingDir(id), dest); err != nil {
			log.Printf("exthost: no pude actualizar %s: %v", id, err)
			if had {
				_ = os.Rename(old, dest)
			}
			continue
		}
		_ = os.RemoveAll(old)
		done = append(done, id)
	}
	return done
}

// vsxExtActive: ¿la extensión ya se activó en el host que está en marcha?
func (a *App) vsxExtActive(id string) bool {
	h := a.vsxHost()
	if h == nil {
		return false
	}
	for _, x := range h.Active() {
		if strings.EqualFold(x, id) {
			return true
		}
	}
	return false
}

// vsxRestart: «Reiniciar extensiones». Para el host (se retira lo que registró), aplica las
// actualizaciones pendientes y lo vuelve a arrancar; también olvida las caídas anteriores.
func (a *App) vsxRestart() map[string]any {
	// Si está arrancando, se espera (si no, el arranque en curso volvería a dejarlo puesto).
	for i := 0; i < 600; i++ {
		vsx.mu.Lock()
		busy := vsx.starting
		vsx.mu.Unlock()
		if !busy {
			break
		}
		time.Sleep(100 * time.Millisecond)
	}
	vsx.mu.Lock()
	vsx.crashes, vsx.crashMsg, vsx.err = nil, "", ""
	vsx.mu.Unlock()
	a.vsStop()
	a.vsxStop()
	updated := a.vsxApplyPending()
	started := vsxRuntime() != "" && a.projectFolder() != ""
	if started {
		a.vsxEnsure()
	}
	a.notify("vscode_changed", map[string]any{})
	return map[string]any{"restarted": started, "updated": updated}
}

// vsxSetActive: la UI cambió de pestaña (rel; "" = repetir el último, p. ej. al arrancar el
// host). Los estados de lenguaje de las extensiones sólo se ven para el archivo activo.
func (a *App) vsxSetActive(rel string) {
	vsx.mu.Lock()
	if rel != "" {
		vsx.active = rel
	}
	rel = vsx.active
	vsx.mu.Unlock()
	if rel == "" {
		return
	}
	if h := a.vsxHost(); h != nil && h.M != nil {
		h.M.SetActive(a.vsxAbs(rel))
	}
}

// vsxDoc: ganchos de doc.* (después de pasar por el core).
func (a *App) vsxDoc(op string, params json.RawMessage) {
	var p struct{ Path string }
	_ = json.Unmarshal(params, &p)
	if p.Path == "" {
		return
	}
	switch op {
	case "open":
		vsxOpen.Lock()
		vsxOpen.m[p.Path] = true
		vsxOpen.Unlock()
		a.vsxEnsure()
		go a.vsxSync(p.Path)
	case "close":
		vsxOpen.Lock()
		delete(vsxOpen.m, p.Path)
		vsxOpen.Unlock()
		if h := a.vsxHost(); h != nil && h.M != nil {
			h.M.CloseDoc(a.vsxAbs(p.Path))
		}
	case "save":
		if h := a.vsxHost(); h != nil && h.M != nil {
			h.M.SavedDoc(a.vsxAbs(p.Path))
		}
	}
}

var reCodicon = regexp.MustCompile(`\$\(([a-z0-9-]+)(~spin)?\)`)

var codicons = map[string]string{"zap": "⚡", "check": "✓", "error": "⛔", "warning": "⚠", "info": "ℹ", "sync": "⟳", "loading": "⟳",
	"gear": "⚙", "bell": "🔔", "debug": "🐞", "play": "▶", "run": "▶", "beaker": "⚗", "python": "🐍", "git-branch": "⎇", "close": "✕",
	"search": "🔍", "pass": "✓", "circle-slash": "⊘", "flame": "🔥", "rocket": "🚀", "server": "▤", "database": "🛢"}

func vsxLabel(s string) string {
	return strings.TrimSpace(reCodicon.ReplaceAllStringFunc(s, func(m string) string {
		name := reCodicon.FindStringSubmatch(m)[1]
		return codicons[name]
	}))
}

// vsxLSP: doc.lsp con lo de las extensiones mezclado.
func (a *App) vsxLSP(ctx context.Context, params json.RawMessage, core func() (json.RawMessage, error)) (any, error) {
	var p struct {
		Method string
		Path   string
		Offset int
	}
	_ = json.Unmarshal(params, &p)
	h := a.vsxHost()
	if h == nil || h.M == nil || p.Path == "" {
		res, err := core()
		if err == nil && p.Method == "tokens" {
			a.vsxRememberLSP(p.Path, res)
		}
		return res, err
	}
	m := h.M
	abs := a.vsxAbs(p.Path)
	switch p.Method {
	case "tokens":
		a.vsxSync(p.Path)
		res, err := core()
		if err != nil && len(a.vsxExtDiags(p.Path)) == 0 {
			return nil, err
		}
		out := map[string]any{}
		if err == nil {
			_ = json.Unmarshal(res, &out)
			a.vsxRememberLSP(p.Path, res)
		} else {
			out["tokens"] = []any{}
		}
		out["diagnostics"] = a.vsxMerged(p.Path)
		return out, nil
	case "hover":
		a.vsxSync(p.Path)
		res, err := core()
		out := map[string]any{}
		if err == nil {
			_ = json.Unmarshal(res, &out)
		}
		texts := m.Hover(abs, p.Offset, ctx.Done())
		if len(texts) > 0 {
			t, _ := out["text"].(string)
			all := append([]string{}, texts...)
			if strings.TrimSpace(t) != "" {
				all = append([]string{t}, texts...)
			}
			out["text"] = strings.Join(all, "\n\n---\n\n")
		} else if err != nil {
			return nil, err
		}
		return out, nil
	case "completion":
		a.vsxSync(p.Path)
		res, err := core()
		out := map[string]any{"items": []any{}}
		if err == nil {
			_ = json.Unmarshal(res, &out)
		}
		cs := m.Complete(abs, p.Offset, "", ctx.Done())
		if len(cs) == 0 && err != nil {
			return nil, err
		}
		items, _ := out["items"].([]any)
		for _, c := range cs {
			ins := c.Insert
			if c.Snippet {
				ins = stripSnippet(ins)
			}
			items = append(items, map[string]any{"label": c.Label, "detail": c.Detail, "kind": completionKind(c.Kind), "insert": ins, "start": c.Start, "end": c.End, "filter": c.Label})
		}
		out["items"] = items
		return out, nil
	case "definition":
		res, err := core()
		if err == nil {
			var r struct{ Found bool }
			if json.Unmarshal(res, &r) == nil && r.Found {
				return res, nil
			}
		}
		a.vsxSync(p.Path)
		for _, l := range m.Definition(abs, p.Offset, ctx.Done()) {
			rel := a.vsxRel(l.Path)
			b, rerr := os.ReadFile(l.Path)
			if rerr != nil {
				continue
			}
			off := exthost.PosToByte(string(b), l.Line, l.Col)
			if rel == "" {
				return map[string]any{"found": true, "external": l.Path, "line": l.Line}, nil
			}
			if t, ok := a.vsxText(rel); ok {
				off = exthost.PosToByte(t, l.Line, l.Col)
			}
			return map[string]any{"found": true, "path": rel, "start": off, "end": off}, nil
		}
		if err != nil {
			return nil, err
		}
		return res, nil
	case "format":
		res, err := core()
		if err == nil {
			return res, nil
		}
		a.vsxSync(p.Path)
		old, _ := m.DocText(abs)
		nt, ok := m.Format(abs, ctx.Done())
		if !ok {
			return nil, err
		}
		if nt == old {
			return map[string]any{"files": 1, "edits": 0}, nil
		}
		return a.vsxApply(p.Path, old, nt)
	}
	return core()
}

// vsxApply: cambia el texto de un documento abierto a través del core (llega a la UI y a la sala).
func (a *App) vsxApply(rel, old, nt string) (json.RawMessage, error) {
	pre := 0
	for pre < len(old) && pre < len(nt) && old[pre] == nt[pre] {
		pre++
	}
	for pre > 0 && !utf8Start(old, pre) {
		pre--
	}
	suf := 0
	for suf < len(old)-pre && suf < len(nt)-pre && old[len(old)-1-suf] == nt[len(nt)-1-suf] {
		suf++
	}
	for suf > 0 && !utf8Start(old, len(old)-suf) {
		suf--
	}
	edits := map[string]any{rel: []any{[]any{pre, len(old) - suf, nt[pre : len(nt)-suf]}}}
	return a.core.Doc(map[string]any{"op": "lsp", "method": "apply", "path": rel, "edits": edits})
}

func utf8Start(s string, i int) bool { return i >= len(s) || s[i]&0xC0 != 0x80 }

func (a *App) vsxRememberLSP(rel string, res json.RawMessage) {
	var r struct{ Diagnostics json.RawMessage }
	if json.Unmarshal(res, &r) == nil && len(r.Diagnostics) > 0 {
		vsx.mu.Lock()
		vsx.lspDiags[rel] = r.Diagnostics
		vsx.mu.Unlock()
	}
}

func (a *App) vsxExtDiags(rel string) []exthost.Diag {
	vsx.mu.Lock()
	defer vsx.mu.Unlock()
	return vsx.extDiags[rel]
}

func (a *App) vsxMerged(rel string) []any {
	vsx.mu.Lock()
	lsp := vsx.lspDiags[rel]
	ext := vsx.extDiags[rel]
	vsx.mu.Unlock()
	var out []any
	_ = json.Unmarshal(lsp, &out)
	for _, d := range ext {
		out = append(out, d)
	}
	if out == nil {
		out = []any{}
	}
	return out
}

var kindNames = []string{"method", "function", "constructor", "field", "variable", "class", "struct", "interface", "module", "property",
	"event", "operator", "unit", "value", "constant", "enum", "enumMember", "keyword", "text", "color", "file", "reference", "customcolor",
	"folder", "typeParameter", "user", "issue", "snippet"}

func completionKind(k int) string {
	if k >= 0 && k < len(kindNames) {
		return kindNames[k]
	}
	return ""
}

var reSnip = regexp.MustCompile(`\$\{\d+(?::([^}]*))?\}|\$\d+`)

func stripSnippet(s string) string {
	return reSnip.ReplaceAllString(s, "$1")
}

// ---------- puente: lo que piden las extensiones, en la UI ----------

type vsxBridge struct {
	a       *App
	project string
	mu      sync.Mutex
	status  map[string]map[string]any
}

// ask: pregunta en la paleta (como el host ligero) y espera la respuesta.
func (b *vsxBridge) ask(p map[string]any) json.RawMessage {
	ch := make(chan json.RawMessage, 1)
	vs.mu.Lock()
	vs.seq++
	id := fmt.Sprintf("x%d", vs.seq)
	vs.asks[id] = ch
	vs.mu.Unlock()
	p["request"] = id
	b.a.notify("vscode_prompt", p)
	var v json.RawMessage
	select {
	case v = <-ch:
	case <-time.After(10 * time.Minute):
	}
	vs.mu.Lock()
	delete(vs.asks, id)
	vs.mu.Unlock()
	return v
}

func (b *vsxBridge) Message(ext string, sev int, text string, items []string, modal bool) int {
	level := map[int]string{1: "info", 2: "warning", 3: "error"}[sev]
	if ext != "" {
		text = ext + ": " + text
	}
	if len(items) == 0 {
		b.a.notify("vscode_message", map[string]any{"level": level, "text": text})
		return -1
	}
	v := b.ask(map[string]any{"kind": "message", "text": text, "items": items})
	var s string
	if json.Unmarshal(v, &s) == nil {
		for i, it := range items {
			if it == s {
				return i
			}
		}
	}
	return -1
}

func (b *vsxBridge) Input(prompt, value, ph string, pw bool) (string, bool) {
	v := b.ask(map[string]any{"kind": "input", "prompt": prompt, "value": value, "placeHolder": ph})
	var s string
	if json.Unmarshal(v, &s) != nil {
		return "", false
	}
	return s, true
}

func (b *vsxBridge) Pick(title string, items []exthost.PickItem, many bool) []int {
	labels := make([]string, len(items))
	for i, it := range items {
		labels[i] = vsxLabel(it.Label)
		if it.Description != "" {
			labels[i] += " — " + it.Description
		}
	}
	v := b.ask(map[string]any{"kind": "pick", "placeHolder": title, "items": labels})
	var s string
	if json.Unmarshal(v, &s) == nil {
		for i, l := range labels {
			if l == s {
				return []int{i}
			}
		}
	}
	return nil
}

func (b *vsxBridge) sendStatus() {
	b.mu.Lock()
	list := make([]map[string]any, 0, len(b.status))
	for _, e := range b.status {
		list = append(list, e)
	}
	b.mu.Unlock()
	sort.Slice(list, func(i, j int) bool {
		pi, _ := list[i]["priority"].(float64)
		pj, _ := list[j]["priority"].(float64)
		if pi != pj {
			return pi > pj
		}
		return fmt.Sprint(list[i]["id"]) < fmt.Sprint(list[j]["id"])
	})
	b.a.notify("vscode_status", map[string]any{"items": list})
}

func (b *vsxBridge) Status(e exthost.StatusEntry) {
	b.mu.Lock()
	if b.status == nil {
		b.status = map[string]map[string]any{}
	}
	if strings.TrimSpace(e.Text) == "" {
		delete(b.status, e.ID)
	} else {
		b.status[e.ID] = map[string]any{"id": e.ID, "text": vsxLabel(e.Text), "tooltip": vsxLabel(e.Tooltip), "command": e.Command, "priority": e.Priority}
	}
	b.mu.Unlock()
	b.sendStatus()
}

func (b *vsxBridge) StatusRemove(id string) {
	b.mu.Lock()
	delete(b.status, id)
	b.mu.Unlock()
	b.sendStatus()
}

func (b *vsxBridge) Output(ch, text string, reveal bool) {
	if text != "" {
		b.a.notify("vscode_output", map[string]any{"channel": ch, "text": text})
	}
}

func (b *vsxBridge) Diagnostics(p string, items []exthost.Diag) {
	rel := b.a.vsxRel(p)
	if rel == "" {
		return
	}
	vsx.mu.Lock()
	if len(items) == 0 {
		delete(vsx.extDiags, rel)
	} else {
		vsx.extDiags[rel] = items
	}
	vsx.mu.Unlock()
	b.a.notify("lsp_diagnostics", map[string]any{"path": rel, "items": b.a.vsxMerged(rel)})
}

func (b *vsxBridge) Open(p string, line, col int) {
	if rel := b.a.vsxRel(p); rel != "" {
		b.a.notify("vscode_open", map[string]any{"path": rel, "line": line})
	}
}

// Terminales de las extensiones (createTerminal): una pestaña más del panel de terminal.
var vsxTerms = struct {
	sync.Mutex
	byExt map[string]string // id de la extensión -> id de term
}{byExt: map[string]string{}}

func (b *vsxBridge) Terminal(id, name, cwd, shell string, args []string, env map[string]string) {
	if name == "" {
		name = "Extensión"
	}
	var argv []string
	if shell != "" {
		argv = append([]string{shell}, args...)
	}
	if cwd != "" {
		if st, err := os.Stat(cwd); err != nil || !st.IsDir() {
			cwd = ""
		}
	}
	var envs []string
	for k, val := range env {
		envs = append(envs, k+"="+val)
	}
	_, err := b.a.startTerm(termOpen{Cols: 120, Rows: 30, Argv: argv, Cwd: cwd, Env: envs, OnStart: func(tid string) {
		vsxTerms.Lock()
		vsxTerms.byExt[id] = tid
		vsxTerms.Unlock()
		b.a.notify("term_adopt", map[string]any{"id": tid, "title": "⧉ " + name})
	}}, "", "", 0)
	if err != nil {
		b.a.notify("vscode_output", map[string]any{"channel": "Extensiones", "text": fmt.Sprintf("No pude abrir la terminal «%s»: %v\n", name, err)})
	}
}

// vsxTermWait: el id de term de una terminal de extensión. $createTerminal y $sendText/$show
// pueden llegar casi juntos y atenderse a la vez: se espera un poco a que exista.
func vsxTermWait(id string) string {
	tid := ""
	for i := 0; i < 50 && tid == ""; i++ {
		vsxTerms.Lock()
		tid = vsxTerms.byExt[id]
		vsxTerms.Unlock()
		if tid == "" {
			time.Sleep(40 * time.Millisecond)
		}
	}
	return tid
}

// TerminalShow: la extensión llamó a terminal.show(); la UI abre el panel en esa pestaña.
func (b *vsxBridge) TerminalShow(id string) {
	if tid := vsxTermWait(id); tid != "" {
		b.a.notify("term_show", map[string]any{"id": tid})
	}
}

func (b *vsxBridge) TerminalSend(id, text string, execute bool) {
	tid := vsxTermWait(id)
	if tid == "" {
		log.Printf("exthost: sendText a una terminal que no existe (%s)", id)
		return
	}
	if execute {
		text += "\r"
	}
	raw, _ := json.Marshal(termIO{ID: tid, Data: base64.StdEncoding.EncodeToString([]byte(text))})
	if _, err := termDo("term.write", raw, ""); err != nil {
		log.Printf("exthost: terminal %s: %v", tid, err)
	}
}

func (b *vsxBridge) Progress(id int, title, msg string, done bool) {
	key := fmt.Sprintf("progreso-%d", id)
	if done {
		b.StatusRemove(key)
		return
	}
	b.Status(exthost.StatusEntry{ID: key, Text: "⟳ " + strings.TrimSpace(title+" "+msg), Priority: 1000})
}

func (b *vsxBridge) Reload(p string) {}

func (b *vsxBridge) ApplyText(p, text string) {
	rel := b.a.vsxRel(p)
	if rel == "" {
		return
	}
	old, ok := b.a.vsxText(rel)
	if !ok || old == text {
		return
	}
	if _, err := b.a.vsxApply(rel, old, text); err != nil {
		log.Printf("exthost: no pude aplicar el cambio en %s: %v", rel, err)
	}
}

func (b *vsxBridge) Clipboard() string   { return "" }
func (b *vsxBridge) SetClipboard(string) {}

// SetSetting: una extensión cambió un ajuste (update de su configuración). Se guarda con
// escritura atómica (temporal + renombrar), igual que desde el overlay de Ajustes.
func (b *vsxBridge) SetSetting(k string, v any) {
	if err := b.a.vsSettingsSet(k, v); err != nil {
		log.Printf("exthost: no pude guardar el ajuste %s: %v", k, err)
	}
}
