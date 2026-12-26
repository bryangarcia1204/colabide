package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// Mensajes con cabecera Content-Length: varios seguidos, cabeceras en minúsculas y extra.
func TestDAPFraming(t *testing.T) {
	var buf bytes.Buffer
	if err := writeDAP(&buf, []byte(`{"seq":1,"type":"event","event":"initialized"}`)); err != nil {
		t.Fatal(err)
	}
	buf.WriteString("content-length: 2\r\nContent-Type: application/vscode-jsonrpc\r\n\r\n{}")
	_ = writeDAP(&buf, []byte(`{"texto":"año ñ"}`))
	br := bufio.NewReader(&buf)
	want := []string{`{"seq":1,"type":"event","event":"initialized"}`, `{}`, `{"texto":"año ñ"}`}
	for i, w := range want {
		b, err := readDAP(br)
		if err != nil {
			t.Fatalf("mensaje %d: %v", i, err)
		}
		if string(b) != w {
			t.Fatalf("mensaje %d = %q, quería %q", i, b, w)
		}
	}
	if _, err := readDAP(br); err == nil {
		t.Fatal("tras el último mensaje debía llegar EOF")
	}
	if _, err := readDAP(bufio.NewReader(strings.NewReader("Content-Length: -4\r\n\r\n"))); err == nil {
		t.Fatal("un Content-Length negativo debía fallar")
	}
}

// launch.json con comentarios, comas finales, la parte de linux y variables.
func TestDAPLaunchJSON(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, ".vscode"), 0o755); err != nil {
		t.Fatal(err)
	}
	launch := `{
	// Comentario de línea
	"version": "0.2.0",
	/* comentario
	   de bloque */
	"configurations": [
		{
			"name": "Mi programa",
			"type": "debugpy",
			"request": "launch",
			"program": "${workspaceFolder}/src/${fileBasename}",
			"url": "http://localhost:8080/a//b", // dentro de una cadena no es comentario
			"patron": "/* tampoco */",
			"args": ["${file}", "${env:COLABIDE_DAP_PRUEBA}", "${fileBasenameNoExtension}",],
			"preLaunchTask": "compilar",
			"linux": { "args": ["--linux", "${relativeFile}"], },
		},
		{ "name": "Con comando", "type": "debugpy", "request": "attach", "processId": "${command:pickProcess}" },
		{ "name": "sin tipo" },
	],
}`
	if err := os.WriteFile(filepath.Join(root, ".vscode", "launch.json"), []byte(launch), 0o644); err != nil {
		t.Fatal(err)
	}
	cfgs, exists, err := loadLaunch(root)
	if err != nil || !exists {
		t.Fatalf("loadLaunch: %v (existe=%v)", err, exists)
	}
	if len(cfgs) != 2 {
		t.Fatalf("configuraciones = %d, quería 2 (la que no tiene tipo se ignora)", len(cfgs))
	}
	if cfgs[0]["url"] != "http://localhost:8080/a//b" || cfgs[0]["patron"] != "/* tampoco */" {
		t.Fatalf("las cadenas no deben perder // ni /* */: %v %v", cfgs[0]["url"], cfgs[0]["patron"])
	}
	t.Setenv("COLABIDE_DAP_PRUEBA", "valor-env")
	file := filepath.Join(root, "src", "main.py")
	cfg, notes, err := resolveDAPConfig(root, file, "Mi programa", 3)
	if err != nil {
		t.Fatal(err)
	}
	if cfg["program"] != filepath.Join(root, "src", "main.py") {
		t.Fatalf("program = %v", cfg["program"])
	}
	args, _ := cfg["args"].([]any)
	if len(args) != 2 || args[0] != "--linux" || args[1] != filepath.Join("src", "main.py") {
		t.Fatalf("la parte de linux debía sustituir args: %v", cfg["args"])
	}
	if _, ok := cfg["linux"]; ok {
		t.Fatal("la clave linux no se manda al adaptador")
	}
	if _, ok := cfg["preLaunchTask"]; ok || len(notes) != 1 {
		t.Fatalf("preLaunchTask debía quitarse con un aviso: %v %v", cfg["preLaunchTask"], notes)
	}
	// Sin la parte de linux: las variables de args.
	vars := dapVars{Root: root, File: file}
	got, err := vars.expand([]any{"${file}", "${env:COLABIDE_DAP_PRUEBA}", "${fileBasenameNoExtension}", "${fileDirname}", "${workspaceFolderBasename}"})
	if err != nil {
		t.Fatal(err)
	}
	want := []any{file, "valor-env", "main", filepath.Join(root, "src"), filepath.Base(root)}
	for i := range want {
		if got.([]any)[i] != want[i] {
			t.Fatalf("variable %d = %v, quería %v", i, got.([]any)[i], want[i])
		}
	}
	if _, _, err := resolveDAPConfig(root, file, "Con comando", 0); err == nil || !strings.Contains(err.Error(), "command:pickProcess") {
		t.Fatalf("${command:…> debía dar un error claro: %v", err)
	}
	if _, _, err := resolveDAPConfig(root, file, "No existe", 0); err == nil {
		t.Fatal("una configuración que no existe debía fallar")
	}
	if _, err := (dapVars{Root: root}).str("${file}"); err == nil {
		t.Fatal("${file} sin archivo abierto debía fallar")
	}
	// JSON roto: error que dice qué archivo.
	if _, err := parseLaunchJSON([]byte(`{"configurations": [`)); err == nil || !strings.Contains(err.Error(), "launch.json") {
		t.Fatalf("error de launch.json roto: %v", err)
	}
}

// Sin launch.json: configuración por defecto según el lenguaje.
func TestDAPDefaultConfig(t *testing.T) {
	root := t.TempDir()
	py := filepath.Join(root, "a.py")
	cfg, _, err := resolveDAPConfig(root, py, "", 0)
	if err != nil {
		t.Fatal(err)
	}
	if cfg["type"] != "debugpy" || cfg["program"] != py || cfg["cwd"] != root || cfg["request"] != "launch" {
		t.Fatalf("python por defecto: %v", cfg)
	}
	_ = os.WriteFile(filepath.Join(root, "Cargo.toml"), []byte("[package]\nname = \"mi-bin\"\nversion = \"0.1.0\"\n"), 0o644)
	cfg, _, err = resolveDAPConfig(root, filepath.Join(root, "src", "main.rs"), dapAutoName, 0)
	if err != nil {
		t.Fatal(err)
	}
	if cfg["program"] != filepath.Join(root, "target", "debug", "mi-bin") {
		t.Fatalf("rust: program = %v", cfg["program"])
	}
	cfg, _, _ = resolveDAPConfig(root, filepath.Join(root, "x", "prog.c"), "", 0)
	if cfg["program"] != filepath.Join(root, "x", "prog") || dapNormType(cfg["type"].(string)) != "native" {
		t.Fatalf("c: %v", cfg)
	}
	if _, _, err := resolveDAPConfig(root, filepath.Join(root, "notas.txt"), "", 0); err == nil {
		t.Fatal("un .txt no se puede depurar sin configuración")
	}
	if _, _, err := resolveDAPConfig(root, "", "", 0); err == nil {
		t.Fatal("sin archivo ni launch.json debía fallar")
	}
	if err := dapMissing("python"); !strings.Contains(err.Error(), "debugpy") {
		t.Fatalf("falta de adaptador sin pista: %v", err)
	}
}

// Adaptadores declarados por extensiones (contributes.debuggers).
func TestDAPExtDebugger(t *testing.T) {
	dir := t.TempDir()
	_ = os.MkdirAll(filepath.Join(dir, "out"), 0o755)
	_ = os.WriteFile(filepath.Join(dir, "out", "linux.js"), []byte("// adaptador\n"), 0o644)
	pkg := `{"name":"falsa","displayName":"Depurador falso","contributes":{"debuggers":[
		{"type":"falso","label":"Falso","program":"./out/otro.js","runtime":"node","args":["--stdio"],
		 "linux":{"program":"./out/linux.js"}},
		{"type":"fuera","program":"../fuera.js"},
		{"type":"solojs","label":"Sólo JS"}
	]}}`
	_ = os.WriteFile(filepath.Join(dir, "package.json"), []byte(pkg), 0o644)
	node := func() (string, error) { return "/opt/node-falso", nil }
	ad, found, err := extDebugger(dir, "falso", node)
	if err != nil || !found {
		t.Fatalf("extDebugger: %v (found=%v)", err, found)
	}
	real, _ := filepath.EvalSymlinks(filepath.Join(dir, "out", "linux.js"))
	if len(ad.Argv) != 3 || ad.Argv[0] != "/opt/node-falso" || ad.Argv[1] != real || ad.Argv[2] != "--stdio" {
		t.Fatalf("argv = %v", ad.Argv)
	}
	if _, found, err := extDebugger(dir, "fuera", node); !found || err == nil {
		t.Fatal("un programa fuera de la carpeta de la extensión no se lanza")
	}
	if _, found, err := extDebugger(dir, "solojs", node); !found || err == nil {
		t.Fatal("un depurador sin programa debía explicar por qué no sirve")
	}
	if _, found, _ := extDebugger(dir, "otro", node); found {
		t.Fatal("un tipo que no declara no debía encontrarse")
	}
	// debugpy dentro de la extensión de Python.
	py := t.TempDir()
	_ = os.MkdirAll(filepath.Join(py, "bundled", "libs", "debugpy", "adapter"), 0o755)
	_ = os.WriteFile(filepath.Join(py, "package.json"), []byte(`{"name":"debugpy","contributes":{"debuggers":[{"type":"debugpy","label":"Python Debugger"}]}}`), 0o644)
	ad, found, err = extDebugger(py, "python", node)
	if !found {
		t.Fatal("la extensión de debugpy sirve también para type python")
	}
	if err == nil && ad.Argv[len(ad.Argv)-1] != filepath.Join(py, "bundled", "libs", "debugpy", "adapter") {
		t.Fatalf("argv debugpy = %v", ad.Argv)
	}
	// dlv dap anuncia dónde escucha.
	m := reDapListen.FindStringSubmatch("DAP server listening at: 127.0.0.1:43567")
	if m == nil || m[1] != "127.0.0.1" || m[2] != "43567" {
		t.Fatalf("dirección de dlv: %v", m)
	}
}

// La salida se agrupa y, si un programa escribe sin parar, se recorta con aviso.
func TestDAPOutputLimit(t *testing.T) {
	var mu sync.Mutex
	var got []dapSeg
	o := &dapOut{notify: func(m string, v any) {
		mu.Lock()
		defer mu.Unlock()
		got = append(got, v.(map[string]any)["segs"].([]dapSeg)...)
	}}
	o.add("stdout", "a")
	o.add("stdout", "b")
	o.add("stderr", "c")
	o.add("stdout", strings.Repeat("x", dapOutMax))
	o.flush()
	mu.Lock()
	defer mu.Unlock()
	if len(got) != 3 || got[0].Text != "ab" || got[1].Cat != "stderr" || !strings.Contains(got[2].Text, "omitidos") {
		t.Fatalf("segmentos = %+v", got)
	}
}

// ---------------- adaptador DAP falso para probar la sesión entera ----------------

type fakeDAP struct {
	r    *bufio.Reader
	w    io.Writer
	root string
	seq  int
	mu   sync.Mutex
	cmds []string
	bps  map[string][]int
}

func (f *fakeDAP) send(v map[string]any) {
	f.seq++
	v["seq"] = f.seq
	b, _ := json.Marshal(v)
	_ = writeDAP(f.w, b)
}

func (f *fakeDAP) reply(req dapMsg, body any) {
	f.send(map[string]any{"type": "response", "request_seq": req.Seq, "command": req.Command, "success": true, "body": body})
}

func (f *fakeDAP) event(name string, body any) {
	f.send(map[string]any{"type": "event", "event": name, "body": body})
}

func (f *fakeDAP) commands() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.cmds...)
}

// run se porta como debugpy: la respuesta a launch llega después de configurationDone.
func (f *fakeDAP) run() {
	var launch *dapMsg
	for {
		b, err := readDAP(f.r)
		if err != nil {
			return
		}
		var m dapMsg
		_ = json.Unmarshal(b, &m)
		f.mu.Lock()
		f.cmds = append(f.cmds, m.Command)
		f.mu.Unlock()
		switch m.Command {
		case "initialize":
			f.reply(m, map[string]any{"supportsConfigurationDoneRequest": true})
			f.event("initialized", nil)
		case "launch":
			mm := m
			launch = &mm
		case "setBreakpoints":
			var a struct {
				Source struct {
					Path string `json:"path"`
				} `json:"source"`
				Lines []int `json:"lines"`
			}
			_ = json.Unmarshal(m.Arguments, &a)
			f.mu.Lock()
			f.bps[a.Source.Path] = a.Lines
			f.mu.Unlock()
			res := []map[string]any{}
			for _, l := range a.Lines {
				res = append(res, map[string]any{"verified": true, "line": l})
			}
			f.reply(m, map[string]any{"breakpoints": res})
		case "setExceptionBreakpoints":
			f.reply(m, map[string]any{})
		case "configurationDone":
			f.reply(m, nil)
			if launch != nil {
				f.reply(*launch, nil)
			}
			f.event("output", map[string]any{"category": "stdout", "output": "hola\n"})
			f.event("stopped", map[string]any{"reason": "breakpoint", "threadId": 1})
		case "threads":
			f.reply(m, map[string]any{"threads": []map[string]any{{"id": 1, "name": "MainThread"}}})
		case "stackTrace":
			f.reply(m, map[string]any{"stackFrames": []map[string]any{
				{"id": 7, "name": "<module>", "line": 3, "column": 1, "source": map[string]any{"path": filepath.Join(f.root, "prog.py")}},
				{"id": 8, "name": "fuera", "line": 1, "column": 1, "source": map[string]any{"path": "/usr/lib/otro.py"}},
			}})
		case "scopes":
			f.reply(m, map[string]any{"scopes": []map[string]any{{"name": "Locales", "variablesReference": 10, "expensive": false}}})
		case "variables":
			var a struct {
				Ref int `json:"variablesReference"`
			}
			_ = json.Unmarshal(m.Arguments, &a)
			if a.Ref == 10 {
				f.reply(m, map[string]any{"variables": []map[string]any{
					{"name": "x", "value": "42", "type": "int", "variablesReference": 0},
					{"name": "lista", "value": "[1, 2]", "type": "list", "variablesReference": 11},
				}})
			} else {
				f.reply(m, map[string]any{"variables": []map[string]any{{"name": "0", "value": "1"}, {"name": "1", "value": "2"}}})
			}
		case "evaluate":
			f.reply(m, map[string]any{"result": "84", "type": "int"})
		case "continue":
			f.reply(m, map[string]any{"allThreadsContinued": true})
			f.event("output", map[string]any{"category": "stdout", "output": "adiós\n"})
			f.event("exited", map[string]any{"exitCode": 0})
			f.event("terminated", nil)
		case "disconnect":
			f.reply(m, nil)
			return
		default:
			f.send(map[string]any{"type": "response", "request_seq": m.Seq, "command": m.Command, "success": false, "message": "no lo sé hacer"})
		}
	}
}

type dapNote struct {
	method string
	body   map[string]any
}

// Ciclo completo: initialize → launch → setBreakpoints → stopped → stackTrace → variables →
// continue → terminated.
func TestDAPSessionCycle(t *testing.T) {
	root := t.TempDir()
	prog := filepath.Join(root, "prog.py")
	_ = os.WriteFile(prog, []byte("a = 1\nb = 2\nx = 42\nprint(x)\n"), 0o644)

	toAdapter, fromClient := io.Pipe() // lo que escribe la sesión lo lee el adaptador
	fromAdapter, toClient := io.Pipe() // y al revés
	fake := &fakeDAP{r: bufio.NewReader(toAdapter), w: toClient, root: root, bps: map[string][]int{}}
	go fake.run()
	kill := func() {
		_ = toClient.Close()
		_ = toAdapter.Close()
	}
	notes := make(chan dapNote, 256)
	notify := func(m string, v any) {
		b, _ := json.Marshal(v)
		var body map[string]any
		_ = json.Unmarshal(b, &body)
		notes <- dapNote{m, body}
	}
	var output strings.Builder
	var seen []string
	wait := func(method string, cond func(map[string]any) bool) map[string]any {
		t.Helper()
		deadline := time.After(5 * time.Second)
		for {
			select {
			case n := <-notes:
				seen = append(seen, n.method)
				if n.method == "debug_output" {
					for _, s := range n.body["segs"].([]any) {
						output.WriteString(s.(map[string]any)["text"].(string))
					}
				}
				if n.method == method && (cond == nil || cond(n.body)) {
					return n.body
				}
			case <-deadline:
				t.Fatalf("no llegó %s (llegaron %v)", method, seen)
			}
		}
	}

	s := newDAPSession(root, "Prueba", "launch", notify, nil, fromAdapter, fromClient, kill)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	cfg := map[string]any{"name": "Prueba", "type": "falso", "request": "launch", "program": prog}
	if err := s.begin(ctx, "falso", cfg, map[string][]int{prog: {3}}); err != nil {
		t.Fatalf("begin: %v", err)
	}
	bp := wait("debug_breakpoints", nil)
	if bp["path"] != "prog.py" {
		t.Fatalf("puntos: %v", bp)
	}
	st := wait("debug_stopped", nil)
	frames := st["frames"].([]any)
	top := frames[0].(map[string]any)
	if top["path"] != "prog.py" || top["line"].(float64) != 3 || top["offset"].(float64) != 12 {
		t.Fatalf("marco de arriba: %v", top)
	}
	if other := frames[1].(map[string]any); other["path"] != "/usr/lib/otro.py" || other["offset"].(float64) != -1 {
		t.Fatalf("un marco fuera del proyecto conserva su ruta absoluta: %v", other)
	}
	vars := st["vars"].([]any)
	if len(vars) != 2 || vars[0].(map[string]any)["value"] != "42" || vars[1].(map[string]any)["ref"].(float64) != 11 {
		t.Fatalf("variables: %v", vars)
	}
	if st["thread_id"].(float64) != 1 || s.getState() != "stopped" {
		t.Fatalf("hilo %v estado %s", st["thread_id"], s.getState())
	}
	kids, err := s.variables(ctx, 11)
	if err != nil || len(kids) != 2 || kids[1].Value != "2" {
		t.Fatalf("hijos de lista: %v %v", kids, err)
	}
	ev, err := s.evaluate("x*2", 0)
	if err != nil || ev["result"] != "84" {
		t.Fatalf("evaluate: %v %v", ev, err)
	}
	fake.mu.Lock()
	gotBPs := fake.bps[prog]
	fake.mu.Unlock()
	if got := gotBPs; len(got) != 1 || got[0] != 3 {
		t.Fatalf("el adaptador recibió los puntos %v", got)
	}
	if err := s.step("next", 99); err != nil && !strings.Contains(err.Error(), "no lo sé") {
		t.Fatalf("next: %v", err)
	}
	// El falso no sabe hacer next: la sesión vuelve a «parado» con la misma parada.
	wait("debug_stopped", nil)
	if err := s.step("continue", 0); err != nil {
		t.Fatalf("continue: %v", err)
	}
	wait("debug_state", func(b map[string]any) bool { return b["state"] == "running" })
	end := wait("debug_state", func(b map[string]any) bool { return b["state"] == "ended" })
	if end["message"] == "" {
		t.Fatal("al terminar se dice por qué")
	}
	// La salida puede llegar justo después del aviso de fin.
	deadline := time.After(2 * time.Second)
	for !strings.Contains(output.String(), "código 0") {
		select {
		case n := <-notes:
			if n.method == "debug_output" {
				for _, s := range n.body["segs"].([]any) {
					output.WriteString(s.(map[string]any)["text"].(string))
				}
			}
		case <-deadline:
			t.Fatalf("salida incompleta: %q", output.String())
		}
	}
	if !strings.Contains(output.String(), "hola") || !strings.Contains(output.String(), "adiós") {
		t.Fatalf("salida: %q", output.String())
	}
	want := []string{"initialize", "launch", "setBreakpoints", "setExceptionBreakpoints", "configurationDone", "threads", "stackTrace", "scopes", "variables"}
	got := fake.commands()
	if len(got) < len(want) {
		t.Fatalf("órdenes: %v", got)
	}
	for i, w := range want {
		if got[i] != w {
			t.Fatalf("orden %d = %s, quería %s (todas: %v)", i, got[i], w, got)
		}
	}
	s.stop() // ya terminada: no hace nada ni se cuelga
}

// Si el adaptador muere, la sesión termina y avisa (no se queda colgada).
func TestDAPAdapterDies(t *testing.T) {
	toAdapter, fromClient := io.Pipe()
	fromAdapter, toClient := io.Pipe()
	notes := make(chan string, 16)
	s := newDAPSession("", "x", "launch", func(m string, v any) {
		if m == "debug_state" {
			notes <- v.(map[string]any)["state"].(string)
		}
	}, nil, fromAdapter, fromClient, func() { _ = toAdapter.Close() })
	go func() {
		br := bufio.NewReader(toAdapter)
		_, _ = readDAP(br) // initialize… y se muere
		_ = toClient.Close()
	}()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := s.begin(ctx, "x", map[string]any{}, nil); err == nil {
		t.Fatal("begin debía fallar si el adaptador se cierra")
	}
	select {
	case st := <-notes:
		if st != "ended" {
			t.Fatalf("estado %s", st)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("no avisó del final")
	}
}

// Los avisos de gdb sobre puntos pendientes no llegan a la consola (la UI los agrupa atenuados).
func TestDAPQuietPending(t *testing.T) {
	in := "Reading symbols\nNo source file named /tmp/p/prog.c.\nBreakpoint 1 (-source /tmp/p/prog.c -line 5) pending.\nhola\n"
	if got := dapQuiet(in); got != "Reading symbols\nhola\n" {
		t.Fatalf("dapQuiet = %q", got)
	}
	if got := dapQuiet("❌️ No source file named /tmp/p/prog.c.\nhola\n"); got != "hola\n" {
		t.Fatalf("con prefijo: %q", got)
	}
	if got := dapQuiet("todo pending.\n"); got != "todo pending.\n" {
		t.Fatalf("no debía tocar otras líneas: %q", got)
	}
}
