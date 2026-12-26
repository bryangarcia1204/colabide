package main

// Depurador (2): configuración (.vscode/launch.json o una por defecto), adaptadores disponibles
// (extensiones y sistema) y los métodos que usa la UI (debug.*). El protocolo está en dap.go.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"
)

// ---------------- launch.json (JSONC: comentarios y comas finales) ----------------

// jsoncClean quita comentarios (// y /* */) y comas finales sin tocar el interior de las cadenas.
func jsoncClean(b []byte) []byte {
	if len(b) >= 3 && b[0] == 0xEF && b[1] == 0xBB && b[2] == 0xBF {
		b = b[3:] // BOM
	}
	out := make([]byte, 0, len(b))
	inStr, esc := false, false
	for i := 0; i < len(b); i++ {
		c := b[i]
		if inStr {
			out = append(out, c)
			switch {
			case esc:
				esc = false
			case c == '\\':
				esc = true
			case c == '"':
				inStr = false
			}
			continue
		}
		switch {
		case c == '"':
			inStr = true
			out = append(out, c)
		case c == '/' && i+1 < len(b) && b[i+1] == '/':
			for i < len(b) && b[i] != '\n' {
				i++
			}
			if i < len(b) {
				out = append(out, '\n')
			}
		case c == '/' && i+1 < len(b) && b[i+1] == '*':
			i += 2
			for i+1 < len(b) && !(b[i] == '*' && b[i+1] == '/') {
				i++
			}
			i++ // queda sobre la '/' del cierre
			out = append(out, ' ')
		case c == ']' || c == '}':
			j := len(out) - 1
			for j >= 0 && (out[j] == ' ' || out[j] == '\t' || out[j] == '\n' || out[j] == '\r') {
				j--
			}
			if j >= 0 && out[j] == ',' {
				out = append(out[:j], out[j+1:]...)
			}
			out = append(out, c)
		default:
			out = append(out, c)
		}
	}
	return out
}

// parseLaunchJSON: las configuraciones de un launch.json (las que tienen type).
func parseLaunchJSON(b []byte) ([]map[string]any, error) {
	var f struct {
		Configurations []map[string]any `json:"configurations"`
	}
	if err := json.Unmarshal(jsoncClean(b), &f); err != nil {
		return nil, fmt.Errorf(".vscode/launch.json no se entiende: %w", err)
	}
	out := make([]map[string]any, 0, len(f.Configurations))
	for _, c := range f.Configurations {
		if t, _ := c["type"].(string); t != "" {
			out = append(out, c)
		}
	}
	return out, nil
}

// loadLaunch lee .vscode/launch.json del proyecto (exists = false si no hay).
func loadLaunch(root string) (cfgs []map[string]any, exists bool, err error) {
	b, err := os.ReadFile(filepath.Join(root, ".vscode", "launch.json"))
	if errors.Is(err, os.ErrNotExist) {
		return nil, false, nil
	}
	if err != nil {
		return nil, true, err
	}
	cfgs, err = parseLaunchJSON(b)
	return cfgs, true, err
}

// ---------------- variables: ${workspaceFolder}, ${file}, ${env:X}… ----------------

var reDapVar = regexp.MustCompile(`\$\{([^}]+)\}`)

type dapVars struct {
	Root string // carpeta del proyecto
	File string // archivo activo (absoluto) o ""
	Line int    // línea del cursor (desde 1) o 0
}

func (v dapVars) str(s string) (string, error) {
	var bad []string
	out := reDapVar.ReplaceAllStringFunc(s, func(m string) string {
		k := m[2 : len(m)-1]
		needFile := func() string {
			if v.File == "" {
				bad = append(bad, m+" (no hay ningún archivo abierto)")
			}
			return v.File
		}
		switch {
		case k == "workspaceFolder" || k == "workspaceRoot" || k == "cwd":
			return v.Root
		case k == "workspaceFolderBasename":
			return filepath.Base(v.Root)
		case k == "file":
			return needFile()
		case k == "fileBasename":
			return filepath.Base(needFile())
		case k == "fileBasenameNoExtension":
			b := filepath.Base(needFile())
			return strings.TrimSuffix(b, filepath.Ext(b))
		case k == "fileExtname":
			return filepath.Ext(needFile())
		case k == "fileDirname":
			return filepath.Dir(needFile())
		case k == "fileDirnameBasename":
			return filepath.Base(filepath.Dir(needFile()))
		case k == "relativeFile" || k == "relativeFileDirname":
			f := needFile()
			r, err := filepath.Rel(v.Root, f)
			if err != nil {
				r = f
			}
			if k == "relativeFileDirname" {
				r = filepath.Dir(r)
			}
			return r
		case k == "lineNumber":
			return fmt.Sprint(v.Line)
		case k == "userHome":
			h, _ := os.UserHomeDir()
			return h
		case k == "pathSeparator" || k == "/":
			return string(filepath.Separator)
		case strings.HasPrefix(k, "env:"):
			return os.Getenv(k[4:])
		default: // command:…, input:…, config:… : no se pueden resolver aquí
			bad = append(bad, m)
			return m
		}
	})
	if len(bad) > 0 {
		return out, fmt.Errorf("la configuración usa %s, que ColabIDE no sabe resolver", strings.Join(bad, ", "))
	}
	return out, nil
}

// expand sustituye las variables en todas las cadenas (también dentro de listas y objetos).
func (v dapVars) expand(x any) (any, error) {
	switch t := x.(type) {
	case string:
		return v.str(t)
	case []any:
		out := make([]any, len(t))
		for i, e := range t {
			r, err := v.expand(e)
			if err != nil {
				return nil, err
			}
			out[i] = r
		}
		return out, nil
	case map[string]any:
		out := make(map[string]any, len(t))
		for k, e := range t {
			r, err := v.expand(e)
			if err != nil {
				return nil, err
			}
			out[k] = r
		}
		return out, nil
	}
	return x, nil
}

// ---------------- configuración por defecto según el lenguaje ----------------

const dapAutoName = "Automático (archivo actual)"

var reCargoName = regexp.MustCompile(`(?m)^\s*name\s*=\s*"([^"]+)"`)

// defaultDAPConfig: lo que haría VS Code con F5 sin launch.json, según la extensión del archivo.
func defaultDAPConfig(root, file string) (map[string]any, error) {
	if file == "" {
		return nil, errors.New("abre el archivo que quieres depurar o crea .vscode/launch.json")
	}
	ext := strings.ToLower(filepath.Ext(file))
	switch ext {
	case ".py", ".pyw":
		return map[string]any{"name": "Python: archivo actual", "type": "debugpy", "request": "launch",
			"program": "${file}", "cwd": "${workspaceFolder}", "console": "internalConsole", "justMyCode": true}, nil
	case ".go":
		return map[string]any{"name": "Go: paquete del archivo", "type": "go", "request": "launch",
			"mode": "debug", "program": "${fileDirname}", "cwd": "${workspaceFolder}"}, nil
	case ".c", ".cc", ".cpp", ".cxx", ".c++", ".h", ".hpp":
		return map[string]any{"name": "C/C++: ejecutable compilado con -g", "type": "cppdbg", "request": "launch",
			"program": "${fileDirname}/${fileBasenameNoExtension}", "cwd": "${workspaceFolder}", "args": []any{}}, nil
	case ".rs":
		name := filepath.Base(root)
		if b, err := os.ReadFile(filepath.Join(root, "Cargo.toml")); err == nil {
			if m := reCargoName.FindSubmatch(b); m != nil {
				name = string(m[1])
			}
		}
		return map[string]any{"name": "Rust: target/debug/" + name, "type": "lldb", "request": "launch",
			"program": "${workspaceFolder}/target/debug/" + name, "cwd": "${workspaceFolder}", "args": []any{}}, nil
	case ".js", ".mjs", ".cjs", ".ts":
		return map[string]any{"name": "Node: archivo actual", "type": "node", "request": "launch",
			"program": "${file}", "cwd": "${workspaceFolder}"}, nil
	}
	return nil, fmt.Errorf("no sé depurar archivos %s sin configuración: crea .vscode/launch.json", ext)
}

// resolveDAPConfig elige la configuración (por nombre de launch.json, o la automática), aplica la
// parte de "linux" y sustituye las variables.
func resolveDAPConfig(root, file, name string, line int) (map[string]any, []string, error) {
	var notes []string
	cfgs, _, err := loadLaunch(root)
	if err != nil && name != "" && name != dapAutoName {
		return nil, nil, err
	}
	var cfg map[string]any
	if name != "" && name != dapAutoName {
		for _, c := range cfgs {
			if n, _ := c["name"].(string); n == name {
				cfg = c
				break
			}
		}
		if cfg == nil {
			return nil, nil, fmt.Errorf("no hay ninguna configuración «%s» en .vscode/launch.json", name)
		}
	}
	// F5 sin elegir: la primera de launch.json (como VS Code); si no hay, la automática.
	if cfg == nil && name == "" && len(cfgs) > 0 {
		cfg = cfgs[0]
	}
	if cfg == nil {
		if cfg, err = defaultDAPConfig(root, file); err != nil {
			return nil, nil, err
		}
	}
	merged := make(map[string]any, len(cfg))
	for k, v := range cfg {
		merged[k] = v
	}
	if l, ok := cfg["linux"].(map[string]any); ok {
		for k, v := range l {
			merged[k] = v
		}
	}
	for _, k := range []string{"linux", "windows", "osx"} {
		delete(merged, k)
	}
	for _, k := range []string{"preLaunchTask", "postDebugTask"} {
		if t, ok := merged[k]; ok {
			notes = append(notes, fmt.Sprintf("%s («%v») no se ejecuta en ColabIDE: compila o prepara antes desde la terminal.", k, t))
			delete(merged, k)
		}
	}
	if r, _ := merged["request"].(string); r == "" {
		merged["request"] = "launch"
	}
	out, err := dapVars{Root: root, File: file, Line: line}.expand(merged)
	if err != nil {
		return nil, notes, err
	}
	return out.(map[string]any), notes, nil
}

// ---------------- adaptadores ----------------

// dapNormType agrupa los tipos que comparten adaptador.
func dapNormType(t string) string {
	switch strings.ToLower(t) {
	case "python", "debugpy":
		return "debugpy"
	case "go", "delve":
		return "go"
	case "lldb", "lldb-dap", "lldb-vscode", "codelldb", "cppdbg", "cppvsdbg", "gdb", "rust", "c", "cpp":
		return "native"
	case "node", "pwa-node", "node-terminal", "chrome", "pwa-chrome", "msedge", "pwa-msedge", "extensionhost", "pwa-extensionhost":
		return "js"
	}
	return strings.ToLower(t)
}

type dapExtDebugger struct {
	Type        string   `json:"type"`
	Label       string   `json:"label"`
	Program     string   `json:"program"`
	Runtime     string   `json:"runtime"`
	Args        []string `json:"args"`
	RuntimeArgs []string `json:"runtimeArgs"`
	Linux       struct {
		Program     string   `json:"program"`
		Runtime     string   `json:"runtime"`
		Args        []string `json:"args"`
		RuntimeArgs []string `json:"runtimeArgs"`
	} `json:"linux"`
}

func dapFirst(a, b string) string {
	if a != "" {
		return a
	}
	return b
}

// dapInside: la ruta (relativa a dir) resuelta, sólo si existe y queda dentro de dir.
func dapInside(dir, rel string) (string, bool) {
	root, err := filepath.EvalSymlinks(dir)
	if err != nil {
		return "", false
	}
	abs, err := filepath.EvalSymlinks(filepath.Join(dir, rel))
	if err != nil || !strings.HasPrefix(abs, root+string(filepath.Separator)) {
		return "", false
	}
	return abs, true
}

// extDebugger busca en la extensión de dir un adaptador para typ. found = la extensión declara
// ese tipo (aunque no se pueda usar: err dice por qué).
func extDebugger(dir, typ string, node func() (string, error)) (ad *dapAdapter, found bool, err error) {
	b, err := os.ReadFile(filepath.Join(dir, "package.json"))
	if err != nil {
		return nil, false, nil
	}
	var p struct {
		DisplayName string `json:"displayName"`
		Name        string `json:"name"`
		Contributes struct {
			Debuggers []dapExtDebugger `json:"debuggers"`
		} `json:"contributes"`
	}
	if json.Unmarshal(b, &p) != nil {
		return nil, false, nil
	}
	ext := dapFirst(p.DisplayName, p.Name)
	if strings.HasPrefix(ext, "%") {
		ext = p.Name
	}
	var why error
	for _, d := range p.Contributes.Debuggers {
		same := strings.EqualFold(d.Type, typ) || (dapNormType(d.Type) == "debugpy" && dapNormType(typ) == "debugpy")
		if !same {
			continue
		}
		label := dapFirst(d.Label, d.Type)
		if strings.HasPrefix(label, "%") {
			label = d.Type
		}
		label += " (extensión " + ext + ")"
		prog := dapFirst(d.Linux.Program, d.Program)
		if prog == "" {
			// debugpy: la extensión lleva debugpy dentro y su adaptador se lanza con Python.
			adapter := filepath.Join(dir, "bundled", "libs", "debugpy", "adapter")
			if st, err := os.Stat(adapter); err == nil && st.IsDir() && dapNormType(d.Type) == "debugpy" {
				py, err := exec.LookPath("python3")
				if err != nil {
					return nil, true, errors.New("la extensión de Python trae debugpy, pero no encuentro python3")
				}
				return &dapAdapter{Name: label, Argv: []string{py, adapter}}, true, nil
			}
			why = fmt.Errorf("la extensión %s implementa su depurador dentro de VS Code (sin programa aparte) y ColabIDE no puede usarlo", ext)
			continue
		}
		abs, ok := dapInside(dir, prog)
		if !ok {
			return nil, true, fmt.Errorf("el adaptador de %s (%s) no existe o queda fuera de su carpeta", ext, prog)
		}
		rt := dapFirst(d.Linux.Runtime, d.Runtime)
		args := d.Args
		if len(d.Linux.Args) > 0 {
			args = d.Linux.Args
		}
		rargs := d.RuntimeArgs
		if len(d.Linux.RuntimeArgs) > 0 {
			rargs = d.Linux.RuntimeArgs
		}
		var argv []string
		switch {
		case rt == "node" || (rt == "" && strings.HasSuffix(abs, ".js")):
			n, err := node()
			if err != nil {
				return nil, true, fmt.Errorf("el adaptador de %s necesita Node.js: %w", ext, err)
			}
			argv = append(append(append([]string{n}, rargs...), abs), args...)
		case rt != "":
			r, err := exec.LookPath(rt)
			if err != nil {
				return nil, true, fmt.Errorf("el adaptador de %s necesita «%s», que no está instalado", ext, rt)
			}
			argv = append(append(append([]string{r}, rargs...), abs), args...)
		default:
			argv = append([]string{abs}, args...)
		}
		return &dapAdapter{Name: label, Argv: argv, Dir: dir}, true, nil
	}
	if why != nil {
		return nil, true, why
	}
	return nil, false, nil
}

// dapNode: el Node del runtime de VS Code (~/.colabide/runtime/<reh>/node) o el del sistema.
func dapNode() (string, error) {
	if rt := vsxRuntime(); rt != "" {
		return filepath.Join(rt, "node"), nil
	}
	return nodeBin()
}

// dapLook: un programa del PATH (o de ~/go/bin y ~/.local/bin, donde suelen quedar).
func dapLook(name string) string {
	if p, err := exec.LookPath(name); err == nil {
		return p
	}
	home, _ := os.UserHomeDir()
	for _, d := range []string{filepath.Join(home, "go", "bin"), filepath.Join(home, ".local", "bin")} {
		p := filepath.Join(d, name)
		if st, err := os.Stat(p); err == nil && !st.IsDir() && st.Mode()&0o111 != 0 {
			return p
		}
	}
	return ""
}

// dapSystemAdapter: adaptadores instalados en el sistema (nil si no hay ninguno para ese tipo).
func dapSystemAdapter(typ string) *dapAdapter {
	switch dapNormType(typ) {
	case "debugpy":
		py := dapLook("python3")
		if py == "" {
			return nil
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if exec.CommandContext(ctx, py, "-c", "import debugpy").Run() != nil {
			return nil
		}
		return &dapAdapter{Name: "debugpy", Argv: []string{py, "-m", "debugpy.adapter"}}
	case "go":
		if dlv := dapLook("dlv"); dlv != "" {
			return &dapAdapter{Name: "Delve (dlv dap)", Argv: []string{dlv, "dap", "--listen=127.0.0.1:0"}, TCP: true}
		}
	case "native":
		lldb := func() *dapAdapter {
			for _, n := range []string{"lldb-dap", "lldb-vscode"} {
				if p := dapLook(n); p != "" {
					return &dapAdapter{Name: n, Argv: []string{p}}
				}
			}
			return nil
		}
		gdb := func() *dapAdapter {
			if p := dapLook("gdb"); p != "" {
				return &dapAdapter{Name: "gdb (DAP)", Argv: []string{p, "-q", "--interpreter=dap"}}
			}
			return nil
		}
		t := strings.ToLower(typ)
		first, second := gdb, lldb
		if strings.HasPrefix(t, "lldb") || t == "codelldb" || t == "rust" {
			first, second = lldb, gdb
		}
		if ad := first(); ad != nil {
			return ad
		}
		return second()
	}
	return nil
}

// dapMissing: qué falta instalar para ese tipo.
func dapMissing(typ string) error {
	var hint string
	switch dapNormType(typ) {
	case "debugpy":
		hint = "instala debugpy (python3 -m pip install --user debugpy) o la extensión «Python Debugger» (ms-python.debugpy)"
	case "go":
		hint = "instala Delve (go install github.com/go-delve/delve/cmd/dlv@latest)"
	case "native":
		hint = "instala gdb (14 o más nuevo, que trae DAP) o lldb-dap"
	case "js":
		hint = "el depurador de JavaScript de VS Code (js-debug) funciona dentro de VS Code y ColabIDE aún no puede usarlo"
	default:
		hint = "instala una extensión que declare ese depurador con su programa (contributes.debuggers)"
	}
	return fmt.Errorf("no hay adaptador de depuración para «%s»: %s", typ, hint)
}

// dapAdapterFor: primero las extensiones instaladas (y las que trae el runtime de VS Code),
// luego los adaptadores del sistema.
func (a *App) dapAdapterFor(typ string) (*dapAdapter, error) {
	if v := testEnv("COLABIDE_DAP_ADAPTER"); v != "" { // sólo pruebas: un adaptador falso
		return &dapAdapter{Name: "adaptador de pruebas", Argv: strings.Fields(v)}, nil
	}
	var dirs []string
	off := a.vsDisabled()
	entries, _ := os.ReadDir(a.vsDir())
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), ".") || off[strings.ToLower(e.Name())] {
			continue
		}
		dirs = append(dirs, filepath.Join(a.vsDir(), e.Name()))
	}
	if rt := vsxRuntime(); rt != "" {
		builtin, _ := os.ReadDir(filepath.Join(rt, "extensions"))
		for _, e := range builtin {
			if e.IsDir() && !strings.HasPrefix(e.Name(), ".") {
				dirs = append(dirs, filepath.Join(rt, "extensions", e.Name()))
			}
		}
	}
	var why error
	for _, d := range dirs {
		ad, found, err := extDebugger(d, typ, dapNode)
		if !found {
			continue
		}
		if err != nil {
			why = err
			continue
		}
		return ad, nil
	}
	if ad := dapSystemAdapter(typ); ad != nil {
		return ad, nil
	}
	if why != nil {
		return nil, fmt.Errorf("%w; %v", dapMissing(typ), why)
	}
	return nil, dapMissing(typ)
}

// ---------------- gestor (una sesión a la vez) y métodos de la UI ----------------

type dapStartReq struct {
	Name        string           `json:"name"`
	File        string           `json:"file"`
	Line        int              `json:"line"`
	Breakpoints map[string][]int `json:"breakpoints"`
}

var dbgMgr = struct {
	mu      sync.Mutex
	startMu sync.Mutex
	s       *dapSession
	bps     map[string][]int // ruta absoluta → líneas (desde 1)
	last    *dapStartReq
}{bps: map[string][]int{}}

func dapAbs(root, p string) string {
	if p == "" || filepath.IsAbs(p) {
		return p
	}
	return filepath.Join(root, filepath.FromSlash(p))
}

func dapCleanLines(lines []int) []int {
	seen := map[int]bool{}
	out := make([]int, 0, len(lines))
	for _, l := range lines {
		if l > 0 && !seen[l] {
			seen[l] = true
			out = append(out, l)
		}
	}
	sort.Ints(out)
	return out
}

func dapCurrent() *dapSession {
	dbgMgr.mu.Lock()
	defer dbgMgr.mu.Unlock()
	return dbgMgr.s
}

func (a *App) dapStart(p dapStartReq) (any, error) {
	dbgMgr.startMu.Lock()
	defer dbgMgr.startMu.Unlock()
	root := a.projectFolder()
	if root == "" {
		return nil, errors.New("abre una carpeta propia para depurar (en una sala ajena depura el anfitrión)")
	}
	file := dapAbs(root, p.File)
	cfg, notes, err := resolveDAPConfig(root, file, p.Name, p.Line)
	if err != nil {
		return nil, err
	}
	typ, _ := cfg["type"].(string)
	request, _ := cfg["request"].(string)
	name, _ := cfg["name"].(string)
	if request != "launch" && request != "attach" {
		return nil, fmt.Errorf("request «%s» no válido: usa launch o attach", request)
	}
	ad, err := a.dapAdapterFor(typ)
	if err != nil {
		return nil, err
	}
	dbgMgr.mu.Lock()
	old := dbgMgr.s
	dbgMgr.s = nil
	if p.Breakpoints != nil {
		dbgMgr.bps = map[string][]int{}
		for f, l := range p.Breakpoints {
			if l = dapCleanLines(l); len(l) > 0 {
				dbgMgr.bps[dapAbs(root, f)] = l
			}
		}
	}
	bps := make(map[string][]int, len(dbgMgr.bps))
	for f, l := range dbgMgr.bps {
		bps[f] = append([]int(nil), l...)
	}
	last := p
	dbgMgr.last = &last
	dbgMgr.mu.Unlock()
	if old != nil {
		old.stop()
	}
	out := &dapOut{notify: a.notify}
	for _, n := range notes {
		out.add("console", n+"\n")
	}
	r, w, kill, err := startDAPAdapter(ad, root, out)
	if err != nil {
		return nil, err
	}
	s := newDAPSession(root, name, request, a.notify, out, r, w, kill)
	s.onEnd = func() {
		dbgMgr.mu.Lock()
		if dbgMgr.s == s {
			dbgMgr.s = nil
		}
		dbgMgr.mu.Unlock()
	}
	dbgMgr.mu.Lock()
	dbgMgr.s = s
	dbgMgr.mu.Unlock()
	a.notify("debug_state", map[string]any{"state": "starting", "name": name, "adapter": ad.Name})
	out.add("console", fmt.Sprintf("Iniciando «%s» con %s…\n", name, ad.Name))
	// dlv compila antes de arrancar: hay que darle tiempo.
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()
	if err := s.begin(ctx, typ, cfg, bps); err != nil {
		s.disconnect()
		s.end("no arrancó: " + err.Error())
		return nil, fmt.Errorf("no se pudo iniciar la depuración con %s: %w", ad.Name, err)
	}
	return map[string]any{"name": name, "type": typ, "adapter": ad.Name}, nil
}

func (a *App) registerDebug() {
	h := a.srv.Handle
	decode := func(raw json.RawMessage, v any) {
		if len(raw) > 0 {
			_ = json.Unmarshal(raw, v)
		}
	}
	need := func() (*dapSession, error) {
		if s := dapCurrent(); s != nil {
			return s, nil
		}
		return nil, errors.New("no hay ninguna sesión de depuración")
	}
	// Configuraciones para elegir: las de launch.json y la automática.
	h("debug.configs", func(_ context.Context, raw json.RawMessage) (any, error) {
		root := a.projectFolder()
		names := []string{}
		res := map[string]any{"names": names, "has_launch": false}
		if root == "" {
			res["names"] = []string{dapAutoName}
			return res, nil
		}
		cfgs, exists, err := loadLaunch(root)
		for _, c := range cfgs {
			if n, _ := c["name"].(string); n != "" {
				names = append(names, n)
			}
		}
		res["names"] = append(names, dapAutoName)
		res["has_launch"] = exists
		if err != nil {
			res["error"] = err.Error()
		}
		return res, nil
	})
	h("debug.start", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p dapStartReq
		decode(raw, &p)
		return a.dapStart(p)
	})
	h("debug.restart", func(_ context.Context, raw json.RawMessage) (any, error) {
		dbgMgr.mu.Lock()
		last := dbgMgr.last
		dbgMgr.mu.Unlock()
		if last == nil {
			return nil, errors.New("todavía no se ha depurado nada")
		}
		p := *last
		p.Breakpoints = nil // los de ahora (dbgMgr.bps), no los del primer arranque
		return a.dapStart(p)
	})
	h("debug.stop", func(_ context.Context, _ json.RawMessage) (any, error) {
		if s := dapCurrent(); s != nil {
			s.stop()
		}
		return map[string]any{}, nil
	})
	// Puntos de un archivo (todos: DAP los sustituye por archivo). Sin sesión, se guardan.
	h("debug.breakpoints", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			Path  string `json:"path"`
			Lines []int  `json:"lines"`
		}
		decode(raw, &p)
		if p.Path == "" {
			return nil, errors.New("falta path")
		}
		root := a.projectFolder()
		abs := dapAbs(root, p.Path)
		lines := dapCleanLines(p.Lines)
		dbgMgr.mu.Lock()
		if len(lines) == 0 {
			delete(dbgMgr.bps, abs)
		} else {
			dbgMgr.bps[abs] = lines
		}
		dbgMgr.mu.Unlock()
		s := dapCurrent()
		if s == nil || !s.isReady() {
			return map[string]any{"path": p.Path, "sent": false}, nil
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		res, err := s.sendBreakpoints(ctx, abs, lines)
		if err != nil {
			return nil, err
		}
		return map[string]any{"path": p.Path, "sent": true, "result": res}, nil
	})
	for _, c := range []struct{ method, cmd string }{
		{"debug.continue", "continue"}, {"debug.next", "next"}, {"debug.stepIn", "stepIn"},
		{"debug.stepOut", "stepOut"}, {"debug.pause", "pause"},
	} {
		cmd := c.cmd
		h(c.method, func(_ context.Context, raw json.RawMessage) (any, error) {
			var p struct {
				Thread int `json:"thread_id"`
			}
			decode(raw, &p)
			s, err := need()
			if err != nil {
				return nil, err
			}
			return map[string]any{}, s.step(cmd, p.Thread)
		})
	}
	h("debug.threads", func(_ context.Context, _ json.RawMessage) (any, error) {
		s, err := need()
		if err != nil {
			return nil, err
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		t, err := s.threads(ctx)
		return map[string]any{"threads": t}, err
	})
	h("debug.stack", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			Thread int `json:"thread_id"`
		}
		decode(raw, &p)
		s, err := need()
		if err != nil {
			return nil, err
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		f, err := s.stack(ctx, p.Thread)
		return map[string]any{"thread_id": p.Thread, "frames": f}, err
	})
	// Ámbitos de un marco (al elegirlo en la pila) con las variables del primero.
	h("debug.scopes", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			Frame int `json:"frame_id"`
		}
		decode(raw, &p)
		s, err := need()
		if err != nil {
			return nil, err
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		scopes, vars, err := s.scopesAndVars(ctx, p.Frame)
		if err == nil {
			s.mu.Lock()
			s.frame = p.Frame
			s.mu.Unlock()
		}
		return map[string]any{"frame_id": p.Frame, "scopes": scopes, "vars": vars}, err
	})
	// Hijos de una variable (carga perezosa al expandir).
	h("debug.variables", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			Ref int `json:"ref"`
		}
		decode(raw, &p)
		if p.Ref <= 0 {
			return nil, errors.New("variable sin hijos")
		}
		s, err := need()
		if err != nil {
			return nil, err
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		v, err := s.variables(ctx, p.Ref)
		return map[string]any{"ref": p.Ref, "vars": v}, err
	})
	h("debug.evaluate", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			Expr  string `json:"expression"`
			Frame int    `json:"frame_id"`
		}
		decode(raw, &p)
		if strings.TrimSpace(p.Expr) == "" {
			return nil, errors.New("escribe una expresión")
		}
		s, err := need()
		if err != nil {
			return nil, err
		}
		return s.evaluate(p.Expr, p.Frame)
	})
	h("debug.state", func(_ context.Context, _ json.RawMessage) (any, error) {
		if s := dapCurrent(); s != nil {
			return s.snapshot(), nil
		}
		return map[string]any{"state": "ended"}, nil
	})
}
