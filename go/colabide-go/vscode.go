package main

// Extensiones de VS Code (subconjunto de la API) en un proceso Node aparte, aislado con
// Landlock/seccomp: lee su carpeta y el proyecto, escribe sólo en el proyecto y en su
// almacenamiento. Lo que toca archivos va por las herramientas del IDE (en vivo para la sala).
// Se instalan desde un .vsix o copiando una ya instalada en VS Code; se guardan en
// <datos>/vscode-extensions/<publisher.name>/. Sus comandos salen en la paleta.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"

	"colabide/go/ipc"
	"colabide/go/mcp"
	"colabide/go/term"
	"colabide/go/vscodehost"
)

type vsExt struct {
	ID          string `json:"id"`
	Name        string `json:"name"`
	Version     string `json:"version"`
	Description string `json:"description,omitempty"`
	Dir         string `json:"dir"`
	Main        bool   `json:"main"` // tiene código (si no, sólo aporta gramáticas/temas)
	Publisher   string `json:"publisher,omitempty"`
	Icon        string `json:"icon,omitempty"`     // ruta absoluta del icono (png/svg)
	Disabled    bool   `json:"disabled,omitempty"` // desactivada por el usuario: no se carga
	Commands    int    `json:"commands,omitempty"`
	// Lo que aporta (iconThemes, customEditors…): la ficha dice qué funciona aquí.
	IconThemes []vsIconTheme `json:"icon_themes,omitempty"`
	// Editores propios (webview) y vistas laterales webview que aporta.
	CustomEditors []vsCustomEditor `json:"custom_editors,omitempty"`
	WebViews      []vsWebView      `json:"web_views,omitempty"`
	// Contenedores de la barra de actividad que tienen vistas web (un botón por contenedor).
	ViewContainers []vsViewContainer `json:"view_containers,omitempty"`
	Contributes    []string          `json:"contributes,omitempty"`
	// La versión nueva espera a «Reiniciar extensiones» (la vieja estaba activa en el host).
	RestartNeeded bool `json:"restart_needed,omitempty"`
}

type vsCustomEditor struct {
	ViewType string   `json:"view_type"`
	Label    string   `json:"label"`
	Patterns []string `json:"patterns"`
	Priority string   `json:"priority"` // default | option
}

type vsWebView struct {
	ID        string `json:"id"`
	Name      string `json:"name"`
	Container string `json:"container"`
}

// vsViewContainer: contenedor (viewsContainers.activitybar/panel) con alguna vista web. Las
// vistas web puestas en contenedores de VS Code (explorer, scm…) van en uno propio de la extensión.
type vsViewContainer struct {
	ID    string `json:"id"`
	Title string `json:"title"`
	Icon  string `json:"icon,omitempty"` // ruta absoluta (dentro de la extensión)
	Mono  bool   `json:"mono,omitempty"` // icono de la barra (monocromo: se tiñe con el tema)
}

func (p vsPkg) viewContainers(dir string) []vsViewContainer {
	have := map[string]string{} // contenedor → nombre de su primera vista web
	for _, v := range p.webViews() {
		if _, ok := have[v.Container]; !ok {
			have[v.Container] = v.Name
		}
	}
	if len(have) == 0 {
		return nil
	}
	extName := p.DisplayName
	if extName == "" || strings.HasPrefix(extName, "%") {
		extName = p.Name
	}
	var out []vsViewContainer
	seen := map[string]bool{}
	for _, where := range []string{"activitybar", "panel"} {
		for _, c := range p.Contributes.ViewsContainers[where] {
			if _, ok := have[c.ID]; !ok || seen[c.ID] {
				continue
			}
			seen[c.ID] = true
			title := c.Title
			if title == "" || strings.HasPrefix(title, "%") {
				title = extName
			}
			vc := vsViewContainer{ID: c.ID, Title: title}
			// «$(codicon)» no es un archivo: se queda sin icono (la UI pone la inicial).
			if icon, _ := c.Icon.(string); !strings.HasPrefix(icon, "$(") {
				if ic := vsIconPath(dir, icon); ic != "" {
					vc.Icon, vc.Mono = ic, true
				}
			}
			out = append(out, vc)
		}
	}
	// Vistas web en contenedores de VS Code (explorer, scm, debug, test…): uno con el icono de la extensión.
	var rest []string
	for id := range have {
		if !seen[id] {
			rest = append(rest, id)
		}
	}
	sort.Strings(rest)
	for _, id := range rest {
		out = append(out, vsViewContainer{ID: id, Title: extName + " · " + have[id], Icon: vsIconPath(dir, p.Icon)})
	}
	return out
}

func (p vsPkg) customEditors() []vsCustomEditor {
	var out []vsCustomEditor
	for _, c := range p.Contributes.CustomEditors {
		e := vsCustomEditor{ViewType: c.ViewType, Label: c.DisplayName, Priority: c.Priority}
		if e.Priority == "" {
			e.Priority = "default"
		}
		if e.Label == "" || strings.HasPrefix(e.Label, "%") {
			e.Label = c.ViewType
		}
		for _, s := range c.Selector {
			if s.FilenamePattern != "" {
				e.Patterns = append(e.Patterns, s.FilenamePattern)
			}
		}
		if e.ViewType != "" && len(e.Patterns) > 0 {
			out = append(out, e)
		}
	}
	return out
}

func (p vsPkg) webViews() []vsWebView {
	var out []vsWebView
	for container, list := range p.Contributes.Views {
		for _, v := range list {
			if v.Type == "webview" && v.ID != "" {
				name := v.Name
				if name == "" || strings.HasPrefix(name, "%") {
					name = v.ID
				}
				out = append(out, vsWebView{ID: v.ID, Name: name, Container: container})
			}
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].ID < out[j].ID })
	return out
}

type vsIconTheme struct {
	ID    string `json:"id"`
	Label string `json:"label"`
	Path  string `json:"path"` // ruta absoluta del .json (siempre dentro de la extensión)
}

type vsCommand struct {
	Command   string `json:"command"`
	Title     string `json:"title"`
	Category  string `json:"category"`
	Extension string `json:"extension"`
}

type vsPkg struct {
	Name             string   `json:"name"`
	DisplayName      string   `json:"displayName"`
	Publisher        string   `json:"publisher"`
	Version          string   `json:"version"`
	Description      string   `json:"description"`
	Main             string   `json:"main"`
	Icon             string   `json:"icon"`
	ActivationEvents []string `json:"activationEvents"`
	Engines          struct {
		VSCode string `json:"vscode"`
	} `json:"engines"`
	Contributes struct {
		Commands []struct {
			Command  string `json:"command"`
			Title    any    `json:"title"`
			Category any    `json:"category"`
		} `json:"commands"`
		IconThemes []struct {
			ID    string `json:"id"`
			Label string `json:"label"`
			Path  string `json:"path"`
		} `json:"iconThemes"`
		CustomEditors []struct {
			ViewType    string `json:"viewType"`
			DisplayName string `json:"displayName"`
			Priority    string `json:"priority"`
			Selector    []struct {
				FilenamePattern string `json:"filenamePattern"`
			} `json:"selector"`
		} `json:"customEditors"`
		Views map[string][]struct {
			ID   string `json:"id"`
			Name string `json:"name"`
			Type string `json:"type"`
		} `json:"views"`
		ViewsContainers map[string][]struct {
			ID    string `json:"id"`
			Title string `json:"title"`
			Icon  any    `json:"icon"` // ruta o «$(codicon)»; any: un formato raro no rompe el manifiesto
		} `json:"viewsContainers"`
	} `json:"contributes"`
	contribKeys []string // qué puntos de contribución trae (para la ficha)
}

// iconThemes con la ruta absoluta del .json, sólo si queda dentro de la extensión.
func (p vsPkg) iconThemes(dir string) []vsIconTheme {
	var out []vsIconTheme
	root, err := filepath.EvalSymlinks(dir)
	if err != nil {
		return nil
	}
	for _, t := range p.Contributes.IconThemes {
		abs, err := filepath.EvalSymlinks(filepath.Join(dir, t.Path))
		if err != nil || !strings.HasPrefix(abs, root+string(filepath.Separator)) {
			continue
		}
		label := t.Label
		if label == "" || strings.HasPrefix(label, "%") {
			label = t.ID
		}
		out = append(out, vsIconTheme{ID: t.ID, Label: label, Path: abs})
	}
	return out
}

func readVSPkg(dir string) (vsPkg, error) {
	var p vsPkg
	b, err := os.ReadFile(filepath.Join(dir, "package.json"))
	if err != nil {
		return p, err
	}
	if err := json.Unmarshal(b, &p); err != nil {
		return p, fmt.Errorf("package.json: %w", err)
	}
	if p.Name == "" || p.Engines.VSCode == "" {
		return p, errors.New("no es una extensión de VS Code (falta name o engines.vscode)")
	}
	var raw struct {
		Contributes map[string]json.RawMessage `json:"contributes"`
	}
	if json.Unmarshal(b, &raw) == nil {
		for k := range raw.Contributes {
			p.contribKeys = append(p.contribKeys, k)
		}
		sort.Strings(p.contribKeys)
	}
	return p, nil
}

func (p vsPkg) id() string {
	pub := p.Publisher
	if pub == "" {
		pub = "local"
	}
	return strings.ToLower(pub + "." + p.Name)
}

func str(v any) string {
	if s, ok := v.(string); ok {
		return s
	}
	// Títulos localizados: {"value": "…", "original": "…"}
	if m, ok := v.(map[string]any); ok {
		if s, ok := m["value"].(string); ok {
			return s
		}
	}
	return ""
}

// reVSID: editor.nombre como los de VS Code (sin barras ni «..»).
var reVSID = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9_-]{0,100}\.[A-Za-z0-9][A-Za-z0-9._-]{0,100}$`)

func (a *App) vsDir() string { return filepath.Join(a.dataDir, "vscode-extensions") }

func (a *App) vsInstalled() ([]vsExt, []vsCommand) {
	var exts []vsExt
	var cmds []vsCommand
	off := a.vsDisabled()
	entries, _ := os.ReadDir(a.vsDir())
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), ".") {
			continue // a medio instalar o a medio borrar
		}
		dir := filepath.Join(a.vsDir(), e.Name())
		p, err := readVSPkg(dir)
		if err != nil {
			continue
		}
		name := p.DisplayName
		if name == "" || strings.HasPrefix(name, "%") {
			name = p.Name
		}
		exts = append(exts, vsExt{ID: p.id(), Name: name, Version: p.Version, Description: p.Description, Dir: dir, Main: p.Main != "",
			Publisher: p.Publisher, Icon: vsIconPath(dir, p.Icon), Disabled: off[p.id()], Commands: len(p.Contributes.Commands),
			IconThemes: p.iconThemes(dir), Contributes: p.contribKeys, CustomEditors: p.customEditors(), WebViews: p.webViews(), ViewContainers: p.viewContainers(dir)})
		if off[p.id()] {
			continue // desactivada: sus comandos no salen en la paleta
		}
		var nls vscNLS
		for _, c := range p.Contributes.Commands {
			if nls == nil {
				nls = vscReadNLS(dir) // sólo si la extensión trae comandos
			}
			t, cat := nls.str(str(c.Title)), nls.str(str(c.Category))
			if t == "" || strings.HasPrefix(t, "%") {
				continue // sin título legible: VS Code tampoco lo enseña con su id en crudo
			}
			if cat == "" || strings.HasPrefix(cat, "%") {
				cat = name
			}
			cmds = append(cmds, vsCommand{Command: c.Command, Title: t, Category: cat, Extension: p.id()})
		}
	}
	return exts, cmds
}

// vsAvailable: las instaladas en VS Code (para copiarlas con un clic).
func vsAvailable() []vsExt {
	home, _ := os.UserHomeDir()
	var out []vsExt
	seen := map[string]bool{}
	for _, d := range []string{
		filepath.Join(home, ".vscode/extensions"),
		filepath.Join(home, ".var/app/com.visualstudio.code/data/vscode/extensions"),
		filepath.Join(home, ".vscode-oss/extensions"),
	} {
		entries, _ := os.ReadDir(d)
		for _, e := range entries {
			dir := filepath.Join(d, e.Name())
			p, err := readVSPkg(dir)
			if err != nil || p.Main == "" || seen[p.id()] {
				continue
			}
			seen[p.id()] = true
			out = append(out, vsExt{ID: p.id(), Name: p.DisplayName, Version: p.Version, Description: p.Description, Dir: dir, Main: true,
				Publisher: p.Publisher, Icon: vsIconPath(dir, p.Icon), Commands: len(p.Contributes.Commands),
				IconThemes: p.iconThemes(dir), Contributes: p.contribKeys, CustomEditors: p.customEditors(), WebViews: p.webViews(), ViewContainers: p.viewContainers(dir)})
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].ID < out[j].ID })
	return out
}

// vsInstall: un .vsix (zip con extension/ dentro) o una carpeta con package.json.
func (a *App) vsInstall(src string) (vsExt, error) {
	tmp, err := os.MkdirTemp(a.dataDir, ".vsix-")
	if err != nil {
		return vsExt{}, err
	}
	defer os.RemoveAll(tmp)
	root := tmp
	st, err := os.Stat(src)
	if err != nil {
		return vsExt{}, err
	}
	if st.IsDir() {
		if err := copyTreeMax(src, filepath.Join(tmp, "x"), vsInstallMax, vsInstallFiles); err != nil {
			return vsExt{}, err
		}
		root = filepath.Join(tmp, "x")
	} else {
		if err := a.verifyExtZip(src); err != nil {
			return vsExt{}, err
		}
		if err := unzipSafeMax(src, tmp, vsInstallMax, vsInstallFiles); err != nil {
			return vsExt{}, err
		}
		if _, err := os.Stat(filepath.Join(tmp, "extension", "package.json")); err == nil {
			root = filepath.Join(tmp, "extension")
		}
	}
	p, err := readVSPkg(root)
	if err != nil {
		return vsExt{}, err
	}
	// El id sale del package.json (de un .vsix o de la tienda): se comprueba antes de usarlo
	// como nombre de carpeta, o un «name: "../../x"» escribiría fuera de las extensiones.
	if !reVSID.MatchString(p.id()) {
		return vsExt{}, fmt.Errorf("id de extensión no válido: %q", p.id())
	}
	dest := filepath.Join(a.vsDir(), p.id())
	if err := os.MkdirAll(a.vsDir(), 0o755); err != nil {
		return vsExt{}, err
	}
	// Ya activa en el host en marcha: como VS Code, no se reemplaza hasta reiniciar las
	// extensiones; la nueva se aparta y entra en el próximo arranque del host.
	if a.vsxExtActive(p.id()) {
		pend := a.vsxPendingDir(p.id())
		_ = os.RemoveAll(pend)
		if err := os.Rename(root, pend); err != nil {
			return vsExt{}, err
		}
		a.audit.Record("vscode_ext_installed", map[string]any{"id": p.id(), "version": p.Version, "from": src, "bytes": vsDirSize(pend), "pending": true})
		return vsExt{ID: p.id(), Name: p.DisplayName, Version: p.Version, Dir: dest, Main: p.Main != "", RestartNeeded: true}, nil
	}
	// Cambio atómico: la vieja se aparta con un rename y la nueva entra con otro; quien lea la
	// carpeta a la vez nunca ve una extensión a medias.
	old := ""
	if _, err := os.Stat(dest); err == nil {
		old = filepath.Join(a.vsDir(), "."+p.id()+".vieja")
		_ = os.RemoveAll(old)
		if err := os.Rename(dest, old); err != nil {
			return vsExt{}, err
		}
	}
	if err := os.Rename(root, dest); err != nil {
		if old != "" {
			_ = os.Rename(old, dest)
		}
		return vsExt{}, err
	}
	if old != "" {
		_ = os.RemoveAll(old)
	}
	a.audit.Record("vscode_ext_installed", map[string]any{"id": p.id(), "version": p.Version, "from": src, "bytes": vsDirSize(dest)})
	a.vsStop() // la próxima vez arranca con la nueva
	// El host real no añade extensiones en marcha: si estaba arrancado se reinicia para que la
	// nueva entre ya (antes sólo se paraba y no volvía hasta abrir otro archivo).
	running := a.vsxHost() != nil
	a.vsxStop()
	if running {
		a.vsxEnsure()
	}
	return vsExt{ID: p.id(), Name: p.DisplayName, Version: p.Version, Dir: dest, Main: p.Main != ""}, nil
}

// vsDirSize: lo que ocupa una carpeta (para decir cuánto disco usa una extensión).
func vsDirSize(dir string) int64 {
	var n int64
	_ = filepath.WalkDir(dir, func(_ string, d fs.DirEntry, err error) error {
		if err == nil && d.Type().IsRegular() {
			if i, err := d.Info(); err == nil {
				n += i.Size()
			}
		}
		return nil
	})
	return n
}

// Topes de una extensión de VS Code: las grandes (C#, C++, mssql…) pasan de 400 MB y Pylance
// trae ~8000 archivos. Las propias de ColabIDE siguen con 32 MB (extUnzipMax).
const (
	vsInstallMax   = 1 << 30
	vsInstallFiles = 50000
)

func copyTree(src, dst string) error { return copyTreeMax(src, dst, extUnzipMax, extZipEntries) }

func copyTreeMax(src, dst string, maxBytes int64, maxFiles int) error {
	var total int64
	files := 0
	return filepath.WalkDir(src, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		rel, _ := filepath.Rel(src, p)
		to := filepath.Join(dst, rel)
		if d.Type()&fs.ModeSymlink != 0 {
			return nil
		}
		if d.IsDir() {
			return os.MkdirAll(to, 0o755)
		}
		info, err := d.Info()
		if err != nil {
			return err
		}
		if total += info.Size(); total > maxBytes {
			return fmt.Errorf("la extensión pasa de %d MB", maxBytes>>20)
		}
		if files++; files > maxFiles {
			return fmt.Errorf("la extensión tiene más de %d archivos", maxFiles)
		}
		in, err := os.Open(p)
		if err != nil {
			return err
		}
		defer in.Close()
		out, err := os.OpenFile(to, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, info.Mode().Perm())
		if err != nil {
			return err
		}
		_, err = io.Copy(out, in)
		if cerr := out.Close(); err == nil {
			err = cerr
		}
		return err
	})
}

// ---------------- el proceso host ----------------

type vsHost struct {
	mu      sync.Mutex
	cmd     *exec.Cmd
	stdin   io.WriteCloser
	project string
	seq     int
	pending map[string]chan json.RawMessage // mis peticiones al host
	asks    map[string]chan json.RawMessage // preguntas del host a la UI
	init    json.RawMessage
}

var vs = vsHost{pending: map[string]chan json.RawMessage{}, asks: map[string]chan json.RawMessage{}}

func nodeBin() (string, error) {
	if b := testEnv("COLABIDE_NODE"); b != "" {
		return b, nil
	}
	if b, err := exec.LookPath("node"); err == nil {
		return b, nil
	}
	home, _ := os.UserHomeDir()
	matches, _ := filepath.Glob(filepath.Join(home, ".nvm/versions/node/*/bin/node"))
	if len(matches) > 0 {
		sort.Strings(matches)
		return matches[len(matches)-1], nil
	}
	return "", errors.New("las extensiones de VS Code necesitan Node.js (no encuentro node)")
}

func (a *App) vsStart() error {
	project := a.projectFolder()
	vs.mu.Lock()
	if vs.cmd != nil && vs.project == project {
		vs.mu.Unlock()
		return nil
	}
	vs.mu.Unlock()
	a.vsStop()
	if project == "" {
		return errors.New("abre una carpeta (sala propia) para usar extensiones de VS Code")
	}
	exts, _ := a.vsInstalled()
	if len(exts) == 0 {
		return errors.New("no hay extensiones de VS Code instaladas")
	}
	node, err := nodeBin()
	if err != nil {
		return err
	}
	hostDir := filepath.Join(a.dataDir, "vscode-host")
	storage := filepath.Join(a.dataDir, "vscode-storage")
	_ = os.MkdirAll(hostDir, 0o755)
	_ = os.MkdirAll(storage, 0o700)
	hostJS := filepath.Join(hostDir, "host.js")
	if err := os.WriteFile(hostJS, vscodehost.Script, 0o644); err != nil {
		return err
	}
	self, err := os.Executable()
	if err != nil {
		return err
	}
	argv := term.SandboxArgsExtra(self, project, []string{hostDir, a.vsDir(), filepath.Dir(filepath.Dir(node))}, []string{storage},
		[]string{node, "--max-old-space-size=256", hostJS})
	cmd := exec.Command(argv[0], argv[1:]...)
	cmd.Dir = project
	cmd.Env = append(term.SafeEnv(), "COLABIDE_PROJECT="+project, "COLABIDE_VSCODE_STORAGE="+storage, "NODE_OPTIONS=")
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return err
	}
	cmd.Stderr = &prefixLog{prefix: "vscode-host: "}
	if err := cmd.Start(); err != nil {
		return err
	}
	vs.mu.Lock()
	vs.cmd, vs.stdin, vs.project, vs.init = cmd, stdin, project, nil
	vs.mu.Unlock()
	go a.vsRead(stdout)
	go func() {
		_ = cmd.Wait()
		vs.mu.Lock()
		if vs.cmd == cmd {
			vs.cmd, vs.stdin = nil, nil
		}
		for id, ch := range vs.pending {
			close(ch)
			delete(vs.pending, id)
		}
		vs.mu.Unlock()
	}()
	dirs := make([]string, 0, len(exts))
	for _, e := range exts {
		dirs = append(dirs, e.Dir)
	}
	res, err := a.vsCall("init", map[string]any{"dirs": dirs}, 30*time.Second)
	if err != nil {
		a.vsStop()
		return fmt.Errorf("el host de extensiones no arrancó: %w", err)
	}
	vs.mu.Lock()
	vs.init = res
	vs.mu.Unlock()
	return nil
}

type prefixLog struct{ prefix string }

func (p *prefixLog) Write(b []byte) (int, error) {
	for _, l := range strings.Split(strings.TrimRight(string(b), "\n"), "\n") {
		log.Print(p.prefix + l)
	}
	return len(b), nil
}

func (a *App) vsStop() {
	vs.mu.Lock()
	cmd, stdin := vs.cmd, vs.stdin
	vs.cmd, vs.stdin = nil, nil
	vs.mu.Unlock()
	if cmd == nil {
		return
	}
	_ = stdin.Close()
	done := make(chan struct{})
	go func() { _ = cmd.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		_ = cmd.Process.Kill()
	}
}

func (a *App) vsWrite(v any) error {
	b, err := json.Marshal(v)
	if err != nil {
		return err
	}
	vs.mu.Lock()
	defer vs.mu.Unlock()
	if vs.stdin == nil {
		return errors.New("el host de extensiones no está en marcha")
	}
	_, err = vs.stdin.Write(append(b, '\n'))
	return err
}

func (a *App) vsCall(method string, params any, timeout time.Duration) (json.RawMessage, error) {
	vs.mu.Lock()
	vs.seq++
	id := fmt.Sprintf("g%d", vs.seq)
	ch := make(chan json.RawMessage, 1)
	vs.pending[id] = ch
	vs.mu.Unlock()
	if err := a.vsWrite(map[string]any{"jsonrpc": "2.0", "id": id, "method": method, "params": params}); err != nil {
		return nil, err
	}
	select {
	case raw, ok := <-ch:
		if !ok {
			return nil, errors.New("el host de extensiones se cerró")
		}
		var r struct {
			Result json.RawMessage `json:"result"`
			Error  *struct {
				Message string `json:"message"`
			} `json:"error"`
		}
		_ = json.Unmarshal(raw, &r)
		if r.Error != nil {
			return nil, errors.New(r.Error.Message)
		}
		return r.Result, nil
	case <-time.After(timeout):
		vs.mu.Lock()
		delete(vs.pending, id)
		vs.mu.Unlock()
		return nil, errors.New("la extensión no respondió a tiempo")
	}
}

func (a *App) vsRead(r io.Reader) {
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 64<<10), 16<<20)
	for sc.Scan() {
		line := append([]byte(nil), sc.Bytes()...)
		var m struct {
			ID     json.RawMessage `json:"id"`
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
		}
		if json.Unmarshal(line, &m) != nil {
			continue
		}
		var id string
		_ = json.Unmarshal(m.ID, &id)
		if m.Method == "" {
			vs.mu.Lock()
			ch := vs.pending[id]
			delete(vs.pending, id)
			vs.mu.Unlock()
			if ch != nil {
				ch <- line
			}
			continue
		}
		go a.vsHandle(id, m.Method, m.Params)
	}
}

// vsHandle: peticiones y avisos del host.
func (a *App) vsHandle(id, method string, params json.RawMessage) {
	reply := func(result any, err error) {
		if id == "" {
			return
		}
		msg := map[string]any{"jsonrpc": "2.0", "id": id}
		if err != nil {
			msg["error"] = map[string]any{"code": -32000, "message": err.Error()}
		} else {
			msg["result"] = result
		}
		_ = a.vsWrite(msg)
	}
	switch method {
	case "tool":
		var p struct {
			Name string          `json:"name"`
			Args json.RawMessage `json:"args"`
		}
		_ = json.Unmarshal(params, &p)
		invoke := func(ctx context.Context, m string, params any) (json.RawMessage, error) {
			return a.srv.Invoke(ctx, m, params)
		}
		for _, t := range mcp.IDETools(invoke) {
			if t.Name == p.Name {
				ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
				defer cancel()
				out, err := t.Handler(ctx, p.Args)
				reply(out, err)
				return
			}
		}
		reply(nil, errors.New("herramienta desconocida: "+p.Name))
	case "message", "input", "pick":
		var p map[string]any
		_ = json.Unmarshal(params, &p)
		items, _ := p["items"].([]any)
		if method == "message" && len(items) == 0 {
			a.notify("vscode_message", p)
			reply(nil, nil)
			return
		}
		// Espera la respuesta de la UI (vscode.answer).
		ch := make(chan json.RawMessage, 1)
		vs.mu.Lock()
		vs.seq++
		ask := fmt.Sprintf("q%d", vs.seq)
		vs.asks[ask] = ch
		vs.mu.Unlock()
		p["request"], p["kind"] = ask, method
		a.notify("vscode_prompt", p)
		var v json.RawMessage = []byte("null")
		select {
		case got := <-ch:
			v = got
		case <-time.After(10 * time.Minute):
		}
		vs.mu.Lock()
		delete(vs.asks, ask)
		vs.mu.Unlock()
		reply(v, nil)
	case "command":
		var p struct {
			ID string `json:"id"`
		}
		_ = json.Unmarshal(params, &p)
		a.notify("vscode_output", map[string]any{"channel": "extensiones", "text": "comando de VS Code no disponible: " + p.ID + "\n"})
		reply(nil, nil)
	case "output", "log":
		var p map[string]any
		_ = json.Unmarshal(params, &p)
		if method == "log" {
			p["channel"] = "extensiones"
			p["text"] = fmt.Sprint(p["text"]) + "\n"
		}
		a.notify("vscode_output", p)
	case "status":
		a.notify("vscode_status", json.RawMessage(params))
	case "open":
		a.notify("vscode_open", json.RawMessage(params))
	default:
		reply(nil, errors.New("método desconocido: "+method))
	}
}

func (a *App) registerVSCode() {
	h := a.srv.Handle
	a.registerVSMarket()
	a.registerVSWebviews()
	a.registerVSContrib() // atajos, menús, snippets, guías y tareas (vscontrib.go)
	a.registerVSSettings()
	a.registerVSTreeViews() // vistas de árbol y rendimiento del host (vstreeview.go)
	h("vscode.list", func(context.Context, json.RawMessage) (any, error) {
		exts, cmds := a.vsInstalled()
		vs.mu.Lock()
		running := vs.cmd != nil
		vs.mu.Unlock()
		_, nodeErr := nodeBin()
		real := vsxRuntime() != ""
		if real {
			nodeErr = nil // el runtime trae su propio Node
			running = running || a.vsxHost() != nil
		}
		vsx.mu.Lock()
		crashed := vsx.crashMsg
		vsx.mu.Unlock()
		return map[string]any{"installed": exts, "commands": cmds, "available": vsAvailable(), "running": running, "node": nodeErr == nil, "real": real,
			"restart_needed": a.vsxPendingIDs(), "crashed": crashed}, nil
	})
	h("vscode.install", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Path string `json:"path"`
		}](raw)
		if err != nil {
			return nil, err
		}
		e, err := a.vsInstall(p.Path)
		if err != nil {
			return nil, err
		}
		a.notify("vscode_changed", map[string]any{})
		return e, nil
	})
	h("vscode.remove", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			ID string `json:"id"`
		}](raw)
		if err != nil {
			return nil, err
		}
		if !reVSID.MatchString(p.ID) {
			return nil, errors.New("id no válido")
		}
		a.vsStop()
		a.vsxStop()
		// Primero se aparta con un rename (atómico) y luego se borra: nadie ve una a medias.
		dir := filepath.Join(a.vsDir(), p.ID)
		tmp := filepath.Join(a.vsDir(), "."+p.ID+".borrar")
		_ = os.RemoveAll(tmp)
		if err := os.Rename(dir, tmp); err != nil {
			return nil, err
		}
		if err := os.RemoveAll(tmp); err != nil {
			return nil, err
		}
		// Una versión nueva que esperaba a reiniciar tampoco debe volver a instalarla.
		_ = os.RemoveAll(a.vsxPendingDir(p.ID))
		a.notify("vscode_changed", map[string]any{})
		return map[string]any{}, nil
	})
	h("vscode.run", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Command string            `json:"command"`
			Args    []json.RawMessage `json:"args"`
		}](raw)
		if err != nil {
			return nil, err
		}
		if vsxRuntime() != "" {
			a.vsxEnsure()
			for i := 0; i < 300 && a.vsxHost() == nil; i++ {
				vsx.mu.Lock()
				busy := vsx.starting
				vsx.mu.Unlock()
				if !busy {
					break
				}
				time.Sleep(100 * time.Millisecond)
			}
			if h := a.vsxHost(); h != nil && h.M != nil {
				args := make([]any, len(p.Args))
				for i := range p.Args {
					args[i] = p.Args[i]
				}
				res, err := h.M.Exec(p.Command, args...)
				if err != nil {
					return nil, err
				}
				return map[string]any{"result": res}, nil
			}
			vsx.mu.Lock()
			e := vsx.err
			vsx.mu.Unlock()
			if e != "" {
				return nil, errors.New(e)
			}
		}
		if err := a.vsStart(); err != nil {
			return nil, err
		}
		res, err := a.vsCall("execute", map[string]any{"command": p.Command, "args": p.Args}, 10*time.Minute)
		if err != nil {
			return nil, err
		}
		return map[string]any{"result": res}, nil
	})
	h("vscode.editor", func(_ context.Context, raw json.RawMessage) (any, error) {
		vs.mu.Lock()
		running := vs.cmd != nil
		vs.mu.Unlock()
		if running {
			go func() { _, _ = a.vsCall("editor", json.RawMessage(raw), 5*time.Second) }()
		}
		return map[string]any{}, nil
	})
	h("vscode.answer", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Request string          `json:"request"`
			Value   json.RawMessage `json:"value"`
		}](raw)
		if err != nil {
			return nil, err
		}
		vs.mu.Lock()
		ch := vs.asks[p.Request]
		vs.mu.Unlock()
		if ch == nil {
			return nil, errors.New("esa pregunta ya no está pendiente")
		}
		if len(p.Value) == 0 {
			p.Value = []byte("null")
		}
		ch <- p.Value
		return map[string]any{}, nil
	})
}
