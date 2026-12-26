// e2e: prueba de punta a punta contra tres instancias ya arrancadas:
// a = anfitrión, b = invitado, c = extraño (no está en la sala).
//
//	go run ./cmd/e2e
//
// Comprueba: unión por red con aprobación del anfitrión y política firmada,
// envío íntegro con chunks en paralelo, rechazo de un extraño, cuarentena de un
// ZIP con ejecutable, revocación en caliente de file.send y expulsión.
package main

import (
	"archive/zip"
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"io/fs"
	"log"
	"net"
	"net/http"
	"net/http/cgi"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"time"

	"colabide/go/ipc"
	"colabide/go/mcp"
)

var ctx = context.Background()

type node struct {
	name string
	c    *ipc.Client
}

func dial(name string) *node {
	home, _ := os.UserHomeDir()
	c, err := ipc.Dial(filepath.Join(home, ".colabide", name, "ui.sock"))
	if err != nil {
		log.Fatal(err)
	}
	return &node{name, c}
}

func (n *node) call(method string, params any) map[string]any {
	var out map[string]any
	if err := n.c.Call(ctx, method, params, &out); err != nil {
		log.Fatalf("[%s] %s: %v", n.name, method, err)
	}
	return out
}

func (n *node) callErr(method string, params any) error {
	return n.c.Call(ctx, method, params, nil)
}

// wait espera una notificación `method` cuyos params cumplan `match`.
func (n *node) wait(method string, match func(map[string]any) bool, timeout time.Duration) map[string]any {
	deadline := time.After(timeout)
	for {
		select {
		case note := <-n.c.Notes:
			var p map[string]any
			_ = json.Unmarshal(note.Params, &p)
			if note.Method == method && (match == nil || match(p)) {
				return p
			}
		case <-deadline:
			log.Fatalf("[%s] tiempo agotado esperando %s", n.name, method)
		}
	}
}

func byID(id string) func(map[string]any) bool {
	return func(p map[string]any) bool { return p["transfer_id"] == id }
}

func sum(path string) [32]byte {
	b, err := os.ReadFile(path)
	if err != nil {
		log.Fatal(err)
	}
	return sha256.Sum256(b)
}

func step(format string, a ...any) { log.Printf("▶ "+format, a...) }

func main() {
	size := flag.Int("size", 16<<20, "bytes del archivo de prueba")
	prefix := flag.String("prefix", "", "prefijo de las instancias (dev.sh usa e2e-)")
	only71 := flag.Bool("only71", false, "sólo la fase 7.1 (internet)")
	relayOnly := flag.Bool("relayonly", false, "fase 7.1: la invitación sólo lleva el relay (sin direcciones directas)")
	flag.Parse()
	tmp, _ := os.MkdirTemp("", "colabide-e2e")
	defer os.RemoveAll(tmp)

	a, b, c := dial(*prefix+"a"), dial(*prefix+"b"), dial(*prefix+"c")
	if *only71 {
		fase71(a, b, c, tmp, *relayOnly)
		return
	}

	step("A crea sala (con aprobación manual)")
	room := a.call("room.create", map[string]any{"folder": tmp})
	id, fp, addr := room["id"].(string), room["fingerprint"].(string), room["addr"].(string)

	step("B pide entrar; A ve la solicitud y la aprueba")
	joined := make(chan map[string]any, 1)
	go func() { joined <- b.call("room.join", map[string]string{"id": id, "addr": addr, "fingerprint": fp}) }()
	var reqID string
	for i := 0; i < 50 && reqID == ""; i++ {
		var reqs []map[string]any
		_ = a.c.Call(ctx, "room.requests", map[string]any{}, &reqs)
		if len(reqs) == 1 {
			reqID = reqs[0]["request_id"].(string)
		}
		time.Sleep(100 * time.Millisecond)
	}
	if reqID == "" {
		log.Fatal("A no recibió la solicitud de B")
	}
	a.call("room.approve", map[string]any{"request_id": reqID, "accept": true})
	j := <-joined
	if !strings.Contains(fmt.Sprint(j["perms"]), "file.send") {
		log.Fatalf("B debería tener file.send: %v", j)
	}
	var guests []map[string]any
	_ = a.c.Call(ctx, "room.guests", map[string]any{}, &guests)
	guestFP := guests[0]["fingerprint"].(string)
	log.Printf("  B admitido con %v (política v%v firmada)", j["perms"], j["policy_version"])

	step("B envía %d MiB a A (chunks en paralelo)", *size>>20)
	src := filepath.Join(tmp, "grande.bin")
	data := make([]byte, *size)
	_, _ = rand.Read(data)
	_ = os.WriteFile(src, data, 0o600)
	start := time.Now()
	tid := b.call("transfer.send", map[string]string{"path": src})["transfer_id"].(string)
	done := a.wait("transfer_completed", byID(tid), 60*time.Second)
	dst := done["path"].(string)
	if sum(dst) != sum(src) {
		log.Fatal("el archivo llegó distinto")
	}
	info, _ := os.Stat(dst)
	log.Printf("  íntegro en %v, permisos %v", time.Since(start).Round(time.Millisecond), info.Mode())

	step("C (extraño) intenta enviar a A: debe ser rechazado")
	tidC := c.call("transfer.send", map[string]string{"path": src, "addr": addr, "fingerprint": fp})["transfer_id"].(string)
	fail := c.wait("transfer_failed", byID(tidC), 30*time.Second)
	log.Printf("  rechazado: %v", fail["error"])

	step("B envía un ZIP con un ejecutable dentro: debe ir a cuarentena")
	var zb bytes.Buffer
	zw := zip.NewWriter(&zb)
	w, _ := zw.Create("factura.pdf.exe")
	_, _ = w.Write([]byte("MZ no es un ejecutable de verdad"))
	_ = zw.Close()
	zpath := filepath.Join(tmp, "facturas.zip")
	_ = os.WriteFile(zpath, zb.Bytes(), 0o600)
	tidZ := b.call("transfer.send", map[string]string{"path": zpath})["transfer_id"].(string)
	q := a.wait("transfer_quarantined", byID(tidZ), 30*time.Second)
	log.Printf("  en cuarentena: %v", q["reasons"])
	var items []map[string]any
	_ = a.c.Call(ctx, "quarantine.list", map[string]any{}, &items)
	qname := filepath.Base(q["path"].(string))
	found := false
	for _, it := range items {
		found = found || it["name"] == qname
	}
	if !found {
		log.Fatalf("%s no aparece en la cuarentena: %v", qname, items)
	}

	step("A revoca file.send a B en caliente")
	r := a.call("room.set_perms", map[string]any{"fingerprint": guestFP, "perms": []string{"read", "chat"}})
	if r["pushed"] != true {
		log.Fatalf("la política no llegó a B: %v", r)
	}
	pu := b.wait("policy_updated", nil, 10*time.Second)
	log.Printf("  B recibe y verifica la política v%v: %v", pu["version"], pu["perms"])
	if err := b.callErr("transfer.send", map[string]string{"path": src}); err == nil {
		log.Fatal("B no debería poder enviar sin file.send")
	}
	// Aunque B se salte la comprobación local, A lo rechaza.
	tidB := b.call("transfer.send", map[string]string{"path": src, "addr": addr, "fingerprint": fp})["transfer_id"].(string)
	fb := b.wait("transfer_failed", byID(tidB), 30*time.Second)
	log.Printf("  envío forzado rechazado por A: %v", fb["error"])

	step("A expulsa a B")
	a.call("room.kick", map[string]string{"fingerprint": guestFP})
	pk := b.wait("policy_updated", nil, 10*time.Second)
	if fmt.Sprint(pk["perms"]) != "[]" {
		log.Fatalf("tras la expulsión B no debería tener permisos: %v", pk)
	}

	log.Print("E2E FASE 3 OK")
	fase4(a, b, c, tmp)
}

// text devuelve el texto de un documento abierto en un nodo.
func (n *node) text(path string) string {
	return n.call("doc.text", map[string]string{"path": path})["text"].(string)
}

func converge(path string, timeout time.Duration, nodes ...*node) string {
	deadline := time.Now().Add(timeout)
	for {
		t0 := nodes[0].text(path)
		same := true
		for _, n := range nodes[1:] {
			same = same && n.text(path) == t0
		}
		if same {
			return t0
		}
		if time.Now().After(deadline) {
			for _, n := range nodes {
				log.Printf("  [%s] %q", n.name, n.text(path))
			}
			log.Fatal("los documentos no convergen")
		}
		time.Sleep(20 * time.Millisecond)
	}
}

func fase4(a, b, c *node, tmp string) {
	proj := filepath.Join(tmp, "proyecto")
	_ = os.MkdirAll(filepath.Join(proj, "src"), 0o755)
	_ = os.WriteFile(filepath.Join(proj, "src", "main.go"), []byte("package main\n\nfunc main() {}\n"), 0o644)
	_ = os.WriteFile(filepath.Join(proj, "LEEME.md"), []byte("# Proyecto\n"), 0o644)
	_ = os.MkdirAll(filepath.Join(proj, ".git"), 0o755)
	_ = os.WriteFile(filepath.Join(proj, ".git", "config"), []byte("secreto"), 0o644)

	step("FASE 4: A crea sala con el proyecto; B y C entran (aprobación automática)")
	room := a.call("room.create", map[string]any{"folder": proj, "auto_approve": true})
	id, fp, addr := room["id"].(string), room["fingerprint"].(string), room["addr"].(string)
	bj := b.call("room.join", map[string]string{"id": id, "addr": addr, "fingerprint": fp})
	c.call("room.join", map[string]string{"id": id, "addr": addr, "fingerprint": fp})
	bStatus := b.call("status", map[string]any{})
	bFP, _ := bStatus["fingerprint"].(string)
	if bFP == "" {
		log.Fatalf("no sé la huella de B: %v %v", bStatus, bj)
	}
	a.call("room.set_perms", map[string]any{"fingerprint": bFP, "perms": []string{"read", "write", "chat"}})
	b.wait("policy_updated", nil, 10*time.Second)
	log.Printf("  B puede escribir; C sólo leer")

	step("B lista el proyecto del anfitrión")
	files := b.call("doc.files", map[string]any{})["files"].([]any)
	var names []string
	for _, f := range files {
		names = append(names, f.(map[string]any)["path"].(string))
	}
	// Las carpetas también salen (el explorador es un árbol); .git no.
	if strings.Join(names, ",") != "LEEME.md,src,src/main.go" {
		log.Fatalf("listado inesperado (¿se coló .git?): %v", names)
	}
	log.Printf("  %v", names)

	step("Los tres abren src/main.go")
	const f = "src/main.go"
	for _, n := range []*node{a, b, c} {
		o := n.call("doc.open", map[string]string{"path": f})
		if o["text"] != "package main\n\nfunc main() {}\n" {
			log.Fatalf("[%s] abrió otro texto: %q", n.name, o["text"])
		}
	}
	if err := b.callErr("doc.open", map[string]string{"path": "../../etc/passwd"}); err == nil {
		log.Fatal("no debería poder abrir fuera del proyecto")
	}

	step("C (sólo lectura) pide ayuda del lenguaje al anfitrión (LSP por /room/lsp)")
	// Sin gopls en el anfitrión basta con que la petición llegue y vuelva con su motivo.
	hasLSP := false
	switch err := c.callErr("doc.lsp", map[string]any{"method": "tokens", "path": f}); {
	case err == nil:
		hasLSP = true
		log.Printf("  el anfitrión respondió con tokens")
	case strings.Contains(err.Error(), "servidor de lenguaje"):
		log.Printf("  el anfitrión respondió: %v", err)
	default:
		log.Fatalf("doc.lsp desde el invitado: %v", err)
	}
	if err := c.callErr("doc.lsp", map[string]any{"method": "hover", "path": "../../etc/passwd"}); err == nil {
		log.Fatal("LSP fuera del proyecto")
	}

	if hasLSP {
		step("Errores en vivo: A rompe src/main.go y C (invitado) recibe el diagnóstico sin pedirlo")
		orig := a.text(f)
		bad := "\nvar roto int = \"texto\"\n"
		a.call("doc.edit", map[string]any{"path": f, "index": len(orig), "delete": 0, "insert": bad})
		a.call("doc.lsp", map[string]any{"method": "tokens", "path": f}) // el anfitrión sincroniza con gopls
		hasItems := func(want bool) func(map[string]any) bool {
			return func(p map[string]any) bool {
				items, _ := p["items"].([]any)
				return p["path"] == f && (len(items) > 0) == want
			}
		}
		d := c.wait("lsp_diagnostics", hasItems(true), 30*time.Second)
		first, _ := d["items"].([]any)
		log.Printf("  C recibió %d diagnóstico(s): %v", len(first), first[0].(map[string]any)["message"])
		all := c.call("doc.lsp", map[string]any{"method": "all_diagnostics"})
		if _, ok := all["diagnostics"].(map[string]any)[f]; !ok {
			log.Fatal("all_diagnostics no incluye el archivo roto")
		}
		log.Printf("  y los ve también al pedirlos todos (all_diagnostics)")
		a.call("doc.edit", map[string]any{"path": f, "index": len(orig), "delete": len(bad), "insert": ""})
		a.call("doc.lsp", map[string]any{"method": "tokens", "path": f})
		c.wait("lsp_diagnostics", hasItems(false), 30*time.Second)
		log.Printf("  al arreglarlo, a C se le quitan solos")
	}
	// Formatear cambia el archivo: C (sólo lectura) no puede.
	if err := c.callErr("doc.lsp", map[string]any{"method": "format", "path": f}); err == nil || !strings.Contains(err.Error(), "permiso") {
		log.Fatalf("C no debería poder formatear: %v", err)
	}
	log.Printf("  C no puede formatear (sólo lectura)")

	step("A y B editan a la vez; C ve el resultado")
	a.call("doc.edit", map[string]any{"path": f, "index": 27, "delete": 0, "insert": "\n\tprintln(\"hola\")\n"})
	b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "// colaborativo ñ\n"})
	got := converge(f, 5*time.Second, a, b, c)
	want := "// colaborativo ñ\npackage main\n\nfunc main() {\n\tprintln(\"hola\")\n}\n"
	if got != want {
		log.Fatalf("texto final inesperado:\n%q\nquería\n%q", got, want)
	}
	log.Printf("  convergen los tres")

	step("B crea un build.rs: el anfitrión recibe el aviso (se ejecutaría al compilar)")
	b.call("doc.fs", map[string]any{"action": "create_file", "path": "build.rs"})
	a.wait("guest_build_file", func(p map[string]any) bool { return p["path"] == "build.rs" }, 5*time.Second)
	if al, _ := a.call("doc.build_alerts", map[string]any{})["alerts"].([]any); len(al) != 1 {
		log.Fatalf("avisos: %v", al)
	}
	if al, _ := a.call("doc.build_alerts_clear", map[string]any{})["alerts"].([]any); len(al) != 0 {
		log.Fatalf("tras revisar quedan avisos: %v", al)
	}
	_ = b.callErr("doc.fs", map[string]any{"action": "delete", "path": "build.rs"}) // en /tmp no hay papelera: da igual
	log.Printf("  aviso recibido, listado y marcado como revisado")

	step("Latencia B → C (pasando por el anfitrión)")
	var tot, maxL time.Duration
	const rounds = 20
	for i := 0; i < rounds; i++ {
		start := time.Now()
		b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "x"})
		c.wait("doc_changed", func(p map[string]any) bool { return p["path"] == f }, 5*time.Second)
		l := time.Since(start)
		tot += l
		if l > maxL {
			maxL = l
		}
	}
	log.Printf("  media %v, peor %v (incluye 2 ventanas de agrupado de 15 ms)", (tot / rounds).Round(time.Millisecond), maxL.Round(time.Millisecond))

	step("Ráfaga: B escribe 500 caracteres mientras A borra")
	done := make(chan struct{})
	go func() {
		for i := 0; i < 500; i++ {
			b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": string(rune('a' + i%26))})
		}
		close(done)
	}()
	for i := 0; i < 20; i++ {
		if t := a.text(f); len(t) > 0 {
			a.call("doc.edit", map[string]any{"path": f, "index": len(t) - 1, "delete": 1, "insert": ""})
		}
	}
	<-done
	start := time.Now()
	final := converge(f, 10*time.Second, a, b, c)
	log.Printf("  convergen (%d bytes) %v después de la última tecla", len(final), time.Since(start).Round(time.Millisecond))

	step("Cursores: C ve el cursor de B")
	b.call("doc.cursor", map[string]any{"path": f, "offset": 3})
	cur := c.wait("doc_cursors", func(p map[string]any) bool {
		cs, _ := p["cursors"].([]any)
		for _, x := range cs {
			if x.(map[string]any)["fingerprint"] == bFP {
				return true
			}
		}
		return false
	}, 5*time.Second)
	log.Printf("  %v", cur["cursors"])

	step("C (sólo lectura) intenta escribir")
	if err := c.callErr("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "!"}); err == nil {
		log.Fatal("C no debería poder editar")
	} else {
		log.Printf("  rechazado: %v", err)
	}

	step("Sin autoguardado por tiempo: no se escribe hasta que la UI lo pide")
	time.Sleep(1500 * time.Millisecond)
	if early, _ := os.ReadFile(filepath.Join(proj, f)); string(early) == a.text(f) {
		log.Fatal("se guardó solo sin que nadie lo pidiera")
	}
	log.Printf("  el disco sigue sin los cambios")

	step("El anfitrión guarda en disco (al perder el foco: doc.save_all)")
	if err := a.callErr("doc.save_all", map[string]any{}); err != nil {
		log.Fatal(err)
	}
	disk, _ := os.ReadFile(filepath.Join(proj, f))
	if string(disk) != a.text(f) {
		log.Fatal("el archivo en disco no coincide con el documento")
	}
	log.Printf("  guardado (%d bytes)", len(disk))

	step("Extensión WASM: B instala una de ejemplo y la ejecuta sobre el documento compartido")
	if ex, err := filepath.Abs("examples/extensions/mayusculas"); err == nil && fileExists(filepath.Join(ex, "extension.wasm")) {
		inst := b.call("ext.install", map[string]string{"dir": ex})
		log.Printf("  instalada: %v %v", inst["installed"], inst["version"])
		list := b.call("ext.list", map[string]any{})
		if exts, _ := list["extensions"].([]any); len(exts) != 1 {
			log.Fatalf("ext.list: %v", list)
		}
		// La primera palabra en minúsculas (la ráfaga de antes deja un texto distinto cada vez).
		txt := b.text(f)
		loc := regexp.MustCompile(`[a-z]{3,}`).FindStringIndex(txt)
		if loc == nil {
			log.Fatalf("no hay palabras en minúsculas en %q", txt)
		}
		at, word := loc[0], txt[loc[0]:loc[1]]
		t0 := time.Now()
		out := b.call("ext.run", map[string]any{"command": "mayusculas.upper", "path": f, "selection": []int{at, at + len(word)}})
		log.Printf("  respuesta en %v: %v", time.Since(t0).Round(time.Millisecond), out["edits"])
		ed := out["edits"].([]any)[0].([]any)
		// La UI aplica los cambios con los permisos del usuario (aquí, doc.edit).
		s, e := int(ed[0].(float64)), int(ed[1].(float64))
		b.call("doc.edit", map[string]any{"path": f, "index": s, "delete": e - s, "insert": ed[2]})
		a.wait("doc_changed", func(p map[string]any) bool { return strings.Contains(a.text(f), strings.ToUpper(word)) }, 5*time.Second)
		log.Printf("  A ve el cambio: %q", a.text(f)[at:at+len(word)])
		b.call("doc.edit", map[string]any{"path": f, "index": s, "delete": e - s, "insert": word})
		if err := b.callErr("ext.run", map[string]any{"command": "mayusculas.nada", "path": f}); err == nil {
			log.Fatal("comando inexistente aceptado")
		}
		b.call("ext.remove", map[string]string{"id": "mayusculas"})

		step("Extensión con permiso project: C (sólo lectura) lee LEEME.md del anfitrión")
		lp, _ := filepath.Abs("examples/extensions/leer-proyecto")
		c.call("ext.install", map[string]string{"dir": lp})
		got := c.call("ext.run", map[string]any{"command": "leer-proyecto.leeme", "path": f, "selection": []int{0, 0}})
		st, _ := os.Stat(filepath.Join(proj, "LEEME.md"))
		if want := fmt.Sprintf("LEEME.md: %d bytes", st.Size()); got["message"] != want {
			log.Fatalf("ext leer-proyecto: %v (esperaba %q)", got, want)
		}
		log.Printf("  %v (leído a través del anfitrión)", got["message"])
		c.call("ext.remove", map[string]string{"id": "leer-proyecto"})
	} else {
		log.Printf("  (sin examples/extensions/mayusculas/extension.wasm: se genera con cargo test -p colabide-core)")
	}

	step("Git: A inicia el repo; C (sólo lectura) ve el estado y las marcas pero no puede hacer commit")
	if err := a.callErr("doc.git", map[string]any{"method": "init"}); err != nil {
		log.Fatal(err)
	}
	for _, kv := range [][2]string{{"user.name", "Anfitrión"}, {"user.email", "a@colabide.test"}} {
		if out, err := exec.Command("git", "-C", proj, "config", kv[0], kv[1]).CombinedOutput(); err != nil {
			log.Fatalf("git config: %v %s", err, out)
		}
	}
	gs := c.call("doc.git", map[string]any{"method": "status"})
	log.Printf("  C ve la rama %v y %d archivo(s) sin seguimiento", gs["branch"], len(gs["files"].([]any)))
	if err := c.callErr("doc.git", map[string]any{"method": "commit", "message": "x", "all": true}); err == nil {
		log.Fatal("C no debería poder hacer commit")
	} else {
		log.Printf("  commit de C rechazado: %v", err)
	}
	a.call("doc.git", map[string]any{"method": "commit", "message": "Primer commit", "all": true})
	if id := b.call("doc.git", map[string]any{"method": "identity"}); id["shared"] != true {
		log.Fatalf("B no compartió su identidad de Git: %v", id)
	}
	step("Git: B (con write) edita; A y C ven la marca en el margen; el commit lleva a B como coautor")
	b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "// cambio de B\n"})
	a.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(a.text(f), "// cambio de B\n") }, 5*time.Second)
	gm := c.call("doc.git", map[string]any{"method": "gutter", "path": f})
	marks, _ := gm["marks"].([]any)
	if len(marks) != 1 || marks[0].(map[string]any)["kind"] != "add" {
		log.Fatalf("marcas del margen: %v", gm)
	}
	log.Printf("  marca: %v", marks[0])
	a.call("doc.git", map[string]any{"method": "stage", "paths": []string{f}})
	cm := a.call("doc.git", map[string]any{"method": "commit", "message": "Cambio de B"})
	body, _ := exec.Command("git", "-C", proj, "log", "-1", "--format=%B").Output()
	if !strings.Contains(string(body), "Co-authored-by: Persona de prueba <prueba@colabide.test>") {
		log.Fatalf("falta el coautor: %q", body)
	}
	log.Printf("  commit %v con %v coautor(es): %q", cm["commit"], cm["coauthors"], strings.TrimSpace(strings.SplitN(string(body), "\n\n", 2)[1]))
	if gm := c.call("doc.git", map[string]any{"method": "gutter", "path": f}); len(gm["marks"].([]any)) != 0 {
		log.Fatalf("tras el commit no debería haber marcas: %v", gm)
	}

	step("Git: cambiar de rama recarga los documentos abiertos para todos")
	mainBranch := gs["branch"].(string)
	a.call("doc.git", map[string]any{"method": "checkout", "branch": "prueba", "create": true})
	b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "// en prueba\n"})
	a.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(a.text(f), "// en prueba\n") }, 5*time.Second)
	a.call("doc.git", map[string]any{"method": "commit", "message": "En la rama prueba", "all": true})
	co := a.call("doc.git", map[string]any{"method": "checkout", "branch": mainBranch})
	c.wait("doc_changed", func(map[string]any) bool { return !strings.HasPrefix(c.text(f), "// en prueba") }, 5*time.Second)
	if strings.HasPrefix(a.text(f), "// en prueba") {
		log.Fatal("A sigue viendo el texto de la otra rama")
	}
	if st := a.call("doc.git", map[string]any{"method": "status"}); len(st["files"].([]any)) != 0 {
		log.Fatalf("tras volver a %s no debería haber cambios: %v", mainBranch, st["files"])
	}
	log.Printf("  de vuelta en %s: %v documento(s) recargado(s); C ya no ve la línea de la rama prueba", mainBranch, co["reloaded"])

	step("Git: blame del texto compartido (C), preparar un tramo y descartar")
	bl := c.call("doc.git", map[string]any{"method": "blame", "path": f})
	if l0 := bl["lines"].([]any)[0].(map[string]any); l0["summary"] != "Cambio de B" {
		log.Fatalf("blame de la línea 1: %v", l0)
	}
	clean := a.text(f)
	b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "// tramo 1\n"})
	b.call("doc.edit", map[string]any{"path": f, "index": len(clean) + len("// tramo 1\n"), "delete": 0, "insert": "\n// tramo 2\n"})
	a.wait("doc_changed", func(map[string]any) bool { return strings.HasSuffix(a.text(f), "// tramo 2\n") }, 5*time.Second)
	df := a.call("doc.git", map[string]any{"method": "diff", "path": f})
	hs := df["hunks"].([]any)
	if len(hs) != 2 {
		log.Fatalf("esperaba 2 tramos: %v", hs)
	}
	a.call("doc.git", map[string]any{"method": "stage_hunk", "path": f, "hunk": hs[0]})
	cached, _ := exec.Command("git", "-C", proj, "diff", "--cached").Output()
	if !strings.Contains(string(cached), "tramo 1") || strings.Contains(string(cached), "tramo 2") {
		log.Fatalf("sólo debería estar preparado el tramo 1:\n%s", cached)
	}
	log.Printf("  blame OK; preparado sólo el tramo 1")
	b.call("doc.git", map[string]any{"method": "discard", "paths": []string{f}})
	c.wait("doc_changed", func(map[string]any) bool { return !strings.Contains(c.text(f), "tramo 2") }, 5*time.Second)
	if !strings.Contains(c.text(f), "tramo 1") {
		log.Fatal("descartar debería dejar lo preparado (tramo 1)")
	}
	a.call("doc.git", map[string]any{"method": "unstage", "paths": []string{f}})
	b.call("doc.git", map[string]any{"method": "discard", "paths": []string{f}})
	a.wait("doc_changed", func(map[string]any) bool { return a.text(f) == clean }, 5*time.Second)
	log.Printf("  descartado: C ve el texto preparado y luego el limpio")

	step("Git: stash guarda y quita los cambios; pop los devuelve a todos")
	b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "// en stash\n"})
	a.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(a.text(f), "// en stash") }, 5*time.Second)
	a.call("doc.git", map[string]any{"method": "stash", "message": "a medias"})
	c.wait("doc_changed", func(map[string]any) bool { return !strings.HasPrefix(c.text(f), "// en stash") }, 5*time.Second)
	sl := c.call("doc.git", map[string]any{"method": "stash_list"})["stashes"].([]any)
	if len(sl) != 1 {
		log.Fatalf("stash_list: %v", sl)
	}
	a.call("doc.git", map[string]any{"method": "stash_pop", "ref": sl[0].(map[string]any)["ref"]})
	c.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(c.text(f), "// en stash") }, 5*time.Second)
	a.call("doc.git", map[string]any{"method": "discard", "paths": []string{f}})
	log.Printf("  stash %v: C vio desaparecer y volver el cambio", sl[0].(map[string]any)["message"])

	step("Git: un merge con conflicto deja las marcas en el documento compartido; abortar lo limpia")
	a.call("doc.git", map[string]any{"method": "checkout", "branch": "conflicto", "create": true})
	b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "// versión de la rama\n"})
	a.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(a.text(f), "// versión de la rama") }, 5*time.Second)
	a.call("doc.git", map[string]any{"method": "commit", "message": "rama", "all": true})
	a.call("doc.git", map[string]any{"method": "checkout", "branch": gs["branch"]})
	b.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "// versión principal\n"})
	a.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(a.text(f), "// versión principal") }, 5*time.Second)
	a.call("doc.git", map[string]any{"method": "commit", "message": "principal", "all": true})
	mg := a.call("doc.git", map[string]any{"method": "merge", "branch": "conflicto"})
	if mg["conflicts"] != true {
		log.Fatalf("esperaba conflicto: %v", mg)
	}
	c.wait("doc_changed", func(map[string]any) bool { return strings.Contains(c.text(f), "<<<<<<<") }, 5*time.Second)
	if st := a.call("doc.git", map[string]any{"method": "status"}); st["merging"] != true {
		log.Fatalf("status debería indicar merge en curso: %v", st)
	}
	log.Printf("  conflicto: C ve las marcas <<<<<<< en el documento")
	a.call("doc.git", map[string]any{"method": "merge_abort"})
	c.wait("doc_changed", func(map[string]any) bool { return !strings.Contains(c.text(f), "<<<<<<<") }, 5*time.Second)
	log.Printf("  merge abortado: limpio otra vez")
	if gh := a.call("doc.git", map[string]any{"method": "gh_status"}); gh["available"] != false {
		log.Fatalf("sin remoto no debería haber GitHub: %v", gh)
	} else {
		log.Printf("  GitHub sin remoto: %v", strings.SplitN(fmt.Sprint(gh["reason"]), "\n", 2)[0])
	}

	step("A retira write a B: B ya no puede editar")
	a.call("room.set_perms", map[string]any{"fingerprint": bFP, "perms": []string{"read"}})
	b.wait("policy_updated", nil, 10*time.Second)
	if err := b.callErr("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "!"}); err == nil {
		log.Fatal("B no debería poder editar tras la revocación")
	}
	log.Print("E2E FASE 4 OK")
	fase71(a, b, c, tmp, false)
}

// fase71: invitación con enlace; con la LAN dentro se entra por la LAN; sin ella, por internet
// (iroh; dev.sh arranca las instancias con COLABIDE_RELAY=off: directo, sin salir de la máquina).
func fase71(a, b, c *node, tmp string, relayOnly bool) {
	proj := filepath.Join(tmp, "proyecto71")
	_ = os.MkdirAll(proj, 0o755)
	_ = os.WriteFile(filepath.Join(proj, "app.py"), []byte("print('hola')\n"), 0o644)

	step("FASE 7.1: A invita con un enlace; B entra por la LAN y C por internet (iroh)")
	a.call("room.create", map[string]any{"folder": proj, "auto_approve": true})
	inv := a.call("room.invite", map[string]any{})["invite"].(string)
	if !strings.HasPrefix(inv, "colabide://join/") || a.call("room.invite", map[string]any{})["internet"] != true {
		log.Fatalf("invitación rara: %s", inv)
	}
	bj := b.call("room.join", map[string]string{"invite": inv})
	if ad := fmt.Sprint(bj["addr"]); strings.HasPrefix(ad, "iroh:") {
		log.Fatalf("B está en la misma máquina: debería entrar por la LAN, no %s", ad)
	} else {
		log.Printf("  B entró por la LAN (%s)", ad)
	}

	// Sin direcciones de la LAN: sólo queda internet.
	raw, _ := base64.RawURLEncoding.DecodeString(strings.TrimPrefix(inv, "colabide://join/"))
	var m map[string]any
	_ = json.Unmarshal(raw, &m)
	delete(m, "l")
	if relayOnly {
		// Sólo el relay: así se prueba el camino de internet (luego iroh intenta ir directo).
		n, _ := m["n"].(map[string]any)
		var keep []any
		for _, ad := range n["addrs"].([]any) {
			if strings.Contains(strings.ToLower(fmt.Sprint(ad)), "relay") {
				keep = append(keep, ad)
			}
		}
		if len(keep) == 0 {
			log.Fatalf("la invitación no trae relay: %v", n)
		}
		n["addrs"] = keep
		log.Printf("  invitación sólo con relay: %v", keep)
	}
	raw, _ = json.Marshal(m)
	t0 := time.Now()
	cj := c.call("room.join", map[string]string{"invite": "colabide://join/" + base64.RawURLEncoding.EncodeToString(raw)})
	if ad := fmt.Sprint(cj["addr"]); !strings.HasPrefix(ad, "iroh:") {
		log.Fatalf("C debería haber entrado por iroh: %v", cj)
	}
	log.Printf("  C entró por internet en %v", time.Since(t0).Round(time.Millisecond))
	// La UI de cada lado sabe con quién va por internet y si es directa o por relay.
	direct := func(who string) func(map[string]any) bool {
		return func(p map[string]any) bool {
			peers, _ := p["peers"].([]any)
			for _, q := range peers {
				m, _ := q.(map[string]any)
				if m["path"] == "direct" && (who == "" || m["alias"] == who) {
					return true
				}
			}
			return false
		}
	}
	cn := c.wait("net_paths", direct("anfitrión"), 10*time.Second)
	an := a.wait("net_paths", func(p map[string]any) bool {
		peers, _ := p["peers"].([]any)
		return len(peers) == 1 && direct("")(p) && peers[0].(map[string]any)["alias"] != ""
	}, 10*time.Second)
	log.Printf("  camino: C ve %v; A ve %v", cn["peers"], an["peers"])
	var guests []map[string]any
	_ = a.c.Call(ctx, "room.guests", map[string]any{}, &guests)
	cFP, _ := c.call("status", map[string]any{})["fingerprint"].(string)
	for _, g := range guests {
		if strings.EqualFold(fmt.Sprint(g["fingerprint"]), cFP) && !strings.HasPrefix(fmt.Sprint(g["addr"]), "iroh:") {
			log.Fatalf("A debería contestar a C por el túnel: %v", g)
		}
	}
	// El anfitrión le escribe por el túnel (política nueva) y C la recibe.
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write"}})
	c.wait("policy_updated", nil, 10*time.Second)

	const f = "app.py"
	a.call("doc.open", map[string]string{"path": f})
	if o := c.call("doc.open", map[string]string{"path": f}); o["text"] != "print('hola')\n" {
		log.Fatalf("C abrió otro texto: %q", o["text"])
	}
	var worst time.Duration
	for i := 0; i < 5; i++ {
		t := time.Now()
		ins := fmt.Sprintf("# c%d\n", i)
		c.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": ins})
		a.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(a.text(f), ins) }, 5*time.Second)
		if d := time.Since(t); d > worst {
			worst = d
		}
		t = time.Now()
		ins = fmt.Sprintf("# a%d\n", i)
		a.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": ins})
		c.wait("doc_changed", func(map[string]any) bool { return strings.HasPrefix(c.text(f), ins) }, 5*time.Second)
		if d := time.Since(t); d > worst {
			worst = d
		}
	}
	converge(f, 5*time.Second, a, c)
	log.Printf("  ediciones en los dos sentidos por el túnel; la peor tardó %v", worst.Round(time.Millisecond))
	log.Print("E2E FASE 7.1 OK")

	step("LÍNEA DE TIEMPO: A guarda dos versiones; C (invitado, por internet) las ve, compara y restaura la primera")
	a.call("doc.save_all", map[string]any{})
	v1 := a.text(f)
	time.Sleep(300 * time.Millisecond)
	a.call("doc.edit", map[string]any{"path": f, "index": 0, "delete": 0, "insert": "ROTO = True\n"})
	a.call("doc.save", map[string]string{"path": f})
	var items []any
	for i := 0; i < 30 && len(items) < 2; i++ {
		time.Sleep(100 * time.Millisecond)
		items, _ = c.call("doc.git", map[string]any{"method": "tl_list", "path": f})["items"].([]any)
	}
	if len(items) < 2 {
		log.Fatalf("esperaba 2 versiones en la línea de tiempo: %v", items)
	}
	first := items[len(items)-1].(map[string]any) // lo más nuevo va arriba
	if first["source"] != "focus" || items[0].(map[string]any)["source"] != "save" {
		log.Fatalf("orígenes inesperados: %v", items)
	}
	sh := c.call("doc.git", map[string]any{"method": "tl_show", "path": f, "id": first["id"]})
	if sh["original"] != v1 || len(sh["hunks"].([]any)) != 1 {
		log.Fatalf("comparación rara: %v", sh)
	}
	c.call("doc.git", map[string]any{"method": "tl_restore", "path": f, "id": first["id"]})
	a.wait("doc_changed", func(map[string]any) bool { return a.text(f) == v1 }, 5*time.Second)
	var restored map[string]any
	for i := 0; i < 30 && restored == nil; i++ {
		time.Sleep(100 * time.Millisecond)
		its, _ := a.call("doc.git", map[string]any{"method": "tl_list", "path": f})["items"].([]any)
		if len(its) > 0 && its[0].(map[string]any)["source"] == "restore" {
			restored = its[0].(map[string]any)
		}
	}
	if restored == nil || fmt.Sprint(restored["authors"]) == "[]" {
		log.Fatalf("falta la entrada Restaurado con su autor: %v", restored)
	}
	log.Printf("  %d versiones; C restauró la primera y queda \"Restaurado\" por %v", len(items), restored["authors"])
	if err := c.callErr("doc.git", map[string]any{"method": "tl_dir", "path": f}); err == nil {
		log.Fatal("un invitado no debería pedir la carpeta del historial del anfitrión")
	}
	// Cambio hecho fuera del IDE (otro editor, un script): todos lo ven y queda en el historial.
	a.call("doc.save", map[string]string{"path": f})
	time.Sleep(200 * time.Millisecond)
	ext := v1 + "# cambio hecho fuera del IDE\n"
	if err := os.WriteFile(filepath.Join(proj, f), []byte(ext), 0o644); err != nil {
		log.Fatal(err)
	}
	c.wait("doc_changed", func(map[string]any) bool { return c.text(f) == ext }, 5*time.Second)
	var src any
	for i := 0; i < 30 && src != "external"; i++ {
		time.Sleep(100 * time.Millisecond)
		its, _ := a.call("doc.git", map[string]any{"method": "tl_list", "path": f})["items"].([]any)
		if len(its) > 0 {
			src = its[0].(map[string]any)["source"]
		}
	}
	if src != "external" {
		log.Fatalf("el cambio de fuera debería estar en la línea de tiempo: %v", src)
	}
	log.Printf("  cambio hecho fuera del IDE: C lo ve y queda en el historial")
	log.Print("E2E LÍNEA DE TIEMPO OK")

	step("COPIA LOCAL: C (invitado por internet) clona el remoto del anfitrión, servido por http://127.0.0.1")
	cloneStep(a, c, tmp, proj)
	log.Print("E2E COPIA LOCAL OK")

	step("MCP: un agente edita por \"colabide mcp serve\" y el invitado lo ve en vivo; A usa otro servidor MCP heredado")
	mcpStep(a, b, c, tmp, proj)
	log.Print("E2E MCP OK")

	step("CHAT: Claude (API falsa) usa edit_file y el invitado lo ve en vivo")
	chatStep(a, c)
	claudeCodeStep(a, c)
	log.Print("E2E CHAT OK")
	terminalStep(a, c)
	log.Print("E2E TERMINAL OK")
	vscodeStep(a, c)
	log.Print("E2E VSCODE OK")
	mediaStep(a, c)
	log.Print("E2E LLAMADA OK")
	relayStep(a, b, c)
	log.Print("E2E RELEVO OK")
	recStep(a, b, c)
	log.Print("E2E GRABACIÓN OK")
	apiStep(a, c)
	log.Print("E2E CLIENTE DE APIS OK")
	ctrStep(a, c)
	log.Print("E2E CONTENEDORES OK")

	step("EXTENSIONES DESDE .ZIP Y URL: A instala un tema servido por http://127.0.0.1 y rechaza un .zip con un ejecutable")
	extZip(a, tmp)
	log.Print("E2E EXTENSIONES ZIP OK")
}

func fileExists(p string) bool {
	_, err := os.Stat(p)
	return err == nil
}

// zipDir mete la carpeta src en un .zip dentro de prefix/ (como los de GitHub).
func zipDir(src, prefix string, extra map[string]string) []byte {
	var buf bytes.Buffer
	w := zip.NewWriter(&buf)
	_ = filepath.WalkDir(src, func(p string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		rel, _ := filepath.Rel(src, p)
		fw, _ := w.Create(prefix + "/" + filepath.ToSlash(rel))
		b, _ := os.ReadFile(p)
		_, _ = fw.Write(b)
		return nil
	})
	for name, body := range extra {
		fw, _ := w.Create(name)
		_, _ = fw.Write([]byte(body))
	}
	_ = w.Close()
	return buf.Bytes()
}

func extZip(a *node, tmp string) {
	src, _ := filepath.Abs("examples/extensions/tema-arena")
	good := zipDir(src, "tema-arena-main", nil)
	bad := zipDir(src, "tema-arena-main", map[string]string{"tema-arena-main/factura.pdf.exe": "MZ"})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasSuffix(r.URL.Path, "/malo.zip") {
			_, _ = w.Write(bad)
			return
		}
		_, _ = w.Write(good)
	}))
	defer srv.Close()
	inst := a.call("ext.install", map[string]string{"dir": srv.URL + "/tema.zip"})
	if inst["installed"] != "tema-arena" {
		log.Fatalf("instalar por URL: %v", inst)
	}
	var themes []any
	for _, e := range a.call("ext.list", map[string]any{})["extensions"].([]any) {
		if m := e.(map[string]any); m["id"] == "tema-arena" {
			themes, _ = m["themes"].([]any)
		}
	}
	if len(themes) != 2 {
		log.Fatalf("esperaba 2 temas: %v", themes)
	}
	err := a.callErr("ext.install", map[string]string{"dir": srv.URL + "/malo.zip"})
	if err == nil || !strings.Contains(err.Error(), "verificación") {
		log.Fatalf("el .zip con un .exe debería rechazarse: %v", err)
	}
	// También desde un .zip local.
	zp := filepath.Join(tmp, "tema.zip")
	_ = os.WriteFile(zp, good, 0o600)
	if a.call("ext.install", map[string]string{"dir": zp})["installed"] != "tema-arena" {
		log.Fatal("instalar desde un .zip local")
	}
	a.call("ext.remove", map[string]string{"id": "tema-arena"})
	log.Printf("  tema instalado por URL y desde .zip (2 temas); el .zip con ejecutable: %v", err)
}

func gitRun(dir string, args ...string) {
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "GIT_AUTHOR_NAME=e2e", "GIT_AUTHOR_EMAIL=e2e@example.invalid",
		"GIT_COMMITTER_NAME=e2e", "GIT_COMMITTER_EMAIL=e2e@example.invalid", "GIT_CONFIG_GLOBAL=/dev/null")
	if out, err := cmd.CombinedOutput(); err != nil {
		log.Fatalf("git %v: %v\n%s", args, err, out)
	}
}

// cloneStep: el proyecto de A pasa a tener un remoto http (git-http-backend por CGI) con un
// token en la URL; C lo clona y la URL que recibe no lleva el token.
func cloneStep(a, c *node, tmp, proj string) {
	backend := "/usr/libexec/git-core/git-http-backend"
	if !fileExists(backend) {
		log.Print("  (sin git-http-backend: se salta)")
		return
	}
	if !fileExists(filepath.Join(proj, ".git")) {
		gitRun(proj, "init", "-q", "-b", "main")
	}
	gitRun(proj, "add", "-A")
	gitRun(proj, "commit", "-q", "--allow-empty", "-m", "Para clonar")
	root := filepath.Join(tmp, "remotos")
	_ = os.MkdirAll(root, 0o755)
	gitRun(root, "init", "-q", "--bare", "-b", "main", "proyecto.git")
	srv := httptest.NewServer(&cgi.Handler{Path: backend, Env: []string{"GIT_PROJECT_ROOT=" + root, "GIT_HTTP_EXPORT_ALL=1"}})
	defer srv.Close()
	host := strings.TrimPrefix(srv.URL, "http://")
	// Se sube por ruta (el backend no acepta push sin autenticar); se clona por http.
	gitRun(proj, "push", "-q", filepath.Join(root, "proyecto.git"), "HEAD:refs/heads/main")
	gitRun(proj, "remote", "add", "origin", "http://ana:token-secreto@"+host+"/proyecto.git")
	dest := filepath.Join(tmp, "copia-c")
	res := c.call("room.clone", map[string]string{"dest": dest})
	if u, _ := res["url"].(string); strings.Contains(u, "secreto") || u == "" {
		log.Fatalf("la URL que recibe el invitado no debería llevar el token: %v", res)
	}
	done := c.wait("clone_done", nil, 60*time.Second)
	if e, _ := done["error"].(string); e != "" {
		log.Fatalf("clonar: %s", e)
	}
	entries, _ := os.ReadDir(dest)
	if len(entries) < 2 {
		log.Fatalf("la copia está vacía: %v", entries)
	}
	if err := c.callErr("room.clone", map[string]string{"dest": dest}); err == nil {
		log.Fatal("clonar encima de una carpeta con cosas debería fallar")
	}
	if err := a.callErr("room.clone", map[string]string{"dest": filepath.Join(tmp, "x")}); err == nil {
		log.Fatal("el anfitrión no clona su propio proyecto")
	}
	gitRun(proj, "remote", "remove", "origin")
	log.Printf("  %s → %s (%d entradas, sin el token)", res["url"], dest, len(entries))
}

// mcpStep: (1) un agente conectado por MCP a A lee y edita un archivo: C lo ve sin guardar nada
// a mano; (2) A, como host MCP, usa un servidor configurado en su mcp.json (el de B).
func mcpStep(a, b, c *node, tmp, proj string) {
	bin, _ := filepath.Abs("go/colabide-go/colabide")
	if !fileExists(bin) {
		log.Fatal("falta go/colabide-go/colabide")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	agent, err := mcp.Dial(ctx, mcp.Server{Name: "colabide", Transport: "stdio", Command: bin, Args: []string{"-instance", a.name, "mcp", "serve"}}, "")
	if err != nil {
		log.Fatalf("mcp serve: %v", err)
	}
	defer agent.Close()
	raw, err := agent.Call(ctx, "tools/list", nil)
	if err != nil || !strings.Contains(string(raw), "edit_file") {
		log.Fatalf("tools/list: %v %s", err, raw)
	}
	callTool := func(name string, args any) (string, bool) {
		r, err := agent.Call(ctx, "tools/call", map[string]any{"name": name, "arguments": args})
		if err != nil {
			log.Fatalf("%s: %v", name, err)
		}
		return mcp.TextOf(r)
	}
	files, _ := callTool("list_files", map[string]any{})
	f := strings.Split(files, "\n")[0]
	before, _ := callTool("read_file", map[string]any{"path": f})
	first := strings.SplitN(before, "\n", 2)[0]
	if first == "" {
		log.Fatalf("read_file %s vacío", f)
	}
	c.call("doc.open", map[string]string{"path": f})
	if txt, isErr := callTool("edit_file", map[string]any{"path": f, "old_string": first, "new_string": first + " # editado por un agente"}); isErr {
		log.Fatalf("edit_file: %s", txt)
	}
	c.wait("doc_changed", func(map[string]any) bool { return strings.Contains(c.text(f), "editado por un agente") }, 5*time.Second)
	disk, _ := os.ReadFile(filepath.Join(proj, f))
	if !strings.Contains(string(disk), "editado por un agente") {
		log.Fatal("edit_file debería dejarlo guardado en disco")
	}
	if txt, isErr := callTool("edit_file", map[string]any{"path": f, "old_string": "no-existe-xyz", "new_string": "x"}); !isErr {
		log.Fatalf("old_string inexistente debería ser un error para el modelo: %s", txt)
	}
	if txt, _ := callTool("search", map[string]any{"query": "editado por un agente"}); !strings.Contains(txt, f+":1:") {
		log.Fatalf("search: %s", txt)
	}
	log.Printf("  agente por MCP: %s editado, C lo vio y está en disco", f)

	// A como host: un servidor heredado de su mcp.json (una copia del binario, para que no
	// cuente como "ColabIDE usándose a sí mismo"), que habla con B.
	other := filepath.Join(tmp, "otro-mcp")
	data, _ := os.ReadFile(bin)
	_ = os.WriteFile(other, data, 0o755)
	home, _ := os.UserHomeDir()
	cfg := filepath.Join(home, ".colabide", a.name, "mcp.json")
	_ = os.WriteFile(cfg, []byte(fmt.Sprintf(`{"mcpServers":{"de-b":{"command":%q,"args":["-instance",%q,"mcp","serve"]}}}`, other, b.name)), 0o600)
	defer os.Remove(cfg)
	var found bool
	for _, s := range a.call("mcp.servers", map[string]any{})["servers"].([]any) {
		if m := s.(map[string]any); m["name"] == "de-b" && m["source"] == "colabide" {
			found = true
		}
	}
	if !found {
		log.Fatal("mcp.servers no ve de-b")
	}
	tools := a.call("mcp.tools", map[string]string{"server": "de-b"})["tools"].([]any)
	res := a.call("mcp.call", map[string]any{"server": "de-b", "tool": "colabide_status", "arguments": map[string]any{}})
	if res["is_error"] == true || !strings.Contains(fmt.Sprint(res["text"]), "fingerprint") {
		log.Fatalf("mcp.call: %v", res)
	}
	a.call("mcp.stop", map[string]string{"server": "de-b"})
	log.Printf("  A usó el servidor MCP de-b (%d herramientas) y lo paró", len(tools))
}

// fakeClaude imita /v1/messages en streaming: la primera vez pide edit_file, la segunda
// (ya con el tool_result) contesta con texto. Devuelve lo que recibió en la segunda.
func fakeClaude(path, old, repl string) (*http.Server, chan string) {
	second := make(chan string, 1)
	mux := http.NewServeMux()
	calls := 0
	mux.HandleFunc("/v1/messages", func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		calls++
		w.Header().Set("Content-Type", "text/event-stream")
		ev := func(name, data string) { fmt.Fprintf(w, "event: %s\ndata: %s\n\n", name, data) }
		ev("message_start", `{"type":"message_start","message":{"id":"msg_`+fmt.Sprint(calls)+`","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}`)
		if calls == 1 {
			in, _ := json.Marshal(map[string]any{"path": path, "old_string": old, "new_string": repl})
			part, _ := json.Marshal(string(in))
			ev("content_block_start", `{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`)
			ev("content_block_delta", `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Lo cambio."}}`)
			ev("content_block_stop", `{"type":"content_block_stop","index":0}`)
			ev("content_block_start", `{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"edit_file","input":{}}}`)
			ev("content_block_delta", `{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":`+string(part)+`}}`)
			ev("content_block_stop", `{"type":"content_block_stop","index":1}`)
			ev("message_delta", `{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":5}}`)
		} else {
			select {
			case second <- string(body):
			default:
			}
			ev("content_block_start", `{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`)
			ev("content_block_delta", `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" Hecho."}}`)
			ev("content_block_stop", `{"type":"content_block_stop","index":0}`)
			ev("message_delta", `{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":3}}`)
		}
		ev("message_stop", `{"type":"message_stop"}`)
	})
	srv := &http.Server{Addr: "127.0.0.1:53349", Handler: mux}
	go func() { _ = srv.ListenAndServe() }()
	time.Sleep(100 * time.Millisecond)
	return srv, second
}

func chatStep(a, c *node) {
	f := "app.py"
	text := a.text(f)
	if text == "" {
		a.call("doc.open", map[string]string{"path": f})
		text = a.text(f)
	}
	first := strings.SplitN(text, "\n", 2)[0]
	srv, second := fakeClaude(f, first, first+" # por el chat")
	defer srv.Close()
	c.call("doc.open", map[string]string{"path": f})
	a.call("chat.reset", map[string]any{})
	a.call("chat.send", map[string]any{"provider": "claude", "text": "cambia la primera línea"})
	a.wait("chat_done", func(p map[string]any) bool {
		if e, ok := p["error"]; ok {
			log.Fatalf("chat: %v", e)
		}
		return true
	}, 20*time.Second)
	c.wait("doc_changed", func(map[string]any) bool { return strings.Contains(c.text(f), "# por el chat") }, 5*time.Second)
	select {
	case body := <-second:
		if !strings.Contains(body, "tool_result") || !strings.Contains(body, "toolu_1") {
			log.Fatalf("la segunda petición no lleva el tool_result: %s", body)
		}
		if !strings.Contains(body, "server-side-fallback") && !strings.Contains(body, "fallbacks") {
			log.Fatalf("falta fallbacks: %s", body)
		}
	case <-time.After(5 * time.Second):
		log.Fatal("no hubo segunda petición")
	}
	log.Printf("  el chat editó %s con edit_file y C lo vio", f)
}

// claudeCodeStep: el proveedor por defecto lanza "claude" (aquí uno falso con el mismo
// protocolo) y cada edición pasa por la UI: primero se deniega, luego se permite.
func claudeCodeStep(a, c *node) {
	f := "app.py"
	first := strings.SplitN(a.text(f), "\n", 2)[0]
	a.call("chat.reset", map[string]any{})
	ask := func(allow bool, repl string) {
		msg, _ := json.Marshal([]string{f, first, repl})
		a.call("chat.send", map[string]any{"provider": "claude-code", "text": string(msg)})
		var req string
		a.wait("chat_permission", func(p map[string]any) bool {
			d := fmt.Sprint(p["detail"])
			if !strings.Contains(d, "- "+first) || !strings.Contains(d, "+ "+repl) {
				log.Fatalf("el permiso no enseña el cambio: %q", d)
			}
			req = fmt.Sprint(p["request"])
			return true
		}, 20*time.Second)
		a.call("chat.permission", map[string]any{"request": req, "allow": allow})
		a.wait("chat_done", func(p map[string]any) bool {
			if e, ok := p["error"]; ok {
				log.Fatalf("claude-code: %v", e)
			}
			return true
		}, 20*time.Second)
	}
	ask(false, first+" # denegado")
	time.Sleep(300 * time.Millisecond)
	if strings.Contains(c.text(f), "# denegado") {
		log.Fatal("se aplicó una edición denegada")
	}
	ask(true, first+" # por Claude Code")
	c.wait("doc_changed", func(map[string]any) bool { return strings.Contains(c.text(f), "# por Claude Code") }, 5*time.Second)
	raw, _ := os.ReadFile(os.Getenv("FAKE_CLAUDE_LOG"))
	if !strings.Contains(string(raw), "--disallowedTools") || !strings.Contains(string(raw), "mcpServers") {
		log.Fatalf("argumentos de claude: %s", raw)
	}
	a.call("chat.reset", map[string]any{})
	log.Printf("  Claude Code: denegar no cambia nada; permitir edita %s por MCP y C lo ve", f)
}

// terminalStep: terminal local en A; C (invitado) sin permiso no puede; con permiso, su
// terminal corre en A aislada: escribe en el proyecto pero no fuera.
func terminalStep(a, c *node) {
	step("TERMINAL: local en A; la de C corre en A, en su celda (sólo lo que A permite)")
	collect := func(n *node, id string, want string, timeout time.Duration) string {
		var out strings.Builder
		n.wait("term_output", func(p map[string]any) bool {
			if fmt.Sprint(p["id"]) != id {
				return false
			}
			b, _ := base64.StdEncoding.DecodeString(fmt.Sprint(p["data"]))
			out.Write(b)
			return strings.Contains(out.String(), want)
		}, timeout)
		return out.String()
	}
	t := a.call("term.open", map[string]any{"cols": 80, "rows": 24, "command": "echo hola-$((40+2))"})
	collect(a, fmt.Sprint(t["id"]), "hola-42", 10*time.Second)
	a.wait("term_exit", func(p map[string]any) bool { return p["id"] == t["id"] }, 10*time.Second)

	cFP := c.call("status", map[string]any{})["fingerprint"].(string)
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write"}})
	c.wait("policy_updated", nil, 10*time.Second)
	if err := c.callErr("term.open", map[string]any{"cols": 80, "rows": 24}); err == nil || !strings.Contains(err.Error(), "terminal") {
		log.Fatalf("C sin permiso abrió una terminal: %v", err)
	}
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write", "terminal", "execute"}})
	c.wait("policy_updated", nil, 10*time.Second)

	home, _ := os.UserHomeDir()
	fuera := filepath.Join(home, ".colabide-e2e-fuera")
	_ = os.Remove(fuera)
	_ = os.Setenv("COLABIDE_E2E_SECRETO", "no-debe-verse")                           // A tiene secretos en su entorno
	_ = a.callErr("doc.fs", map[string]any{"action": "create_dir", "path": "notas"}) // donde C podrá crear
	open := func() (string, func(string)) {
		ct := c.call("term.open", map[string]any{"cols": 120, "rows": 24})
		if ct["remote"] != true {
			log.Fatalf("la terminal de C debería ser la del anfitrión: %v", ct)
		}
		id := fmt.Sprint(ct["id"])
		return id, func(s string) {
			c.call("term.write", map[string]any{"id": id, "data": base64.StdEncoding.EncodeToString([]byte(s))})
		}
	}
	// 1) Por defecto: sólo lectura, nada del anfitrión.
	id, send := open()
	send("cat " + filepath.Join(home, ".bashrc") + " >/dev/null 2>&1 && echo VE-HOME; ls /home; " +
		"echo dentro > terminal-c.txt 2>/dev/null || echo SOLO-LECTURA; (echo x > " + fuera + ") 2>/dev/null || echo NO-PUEDO-SALIR; " +
		"env | grep -c E2E_SECRETO; sudo true 2>/dev/null || echo SIN-SUDO; cat .colabide/http/env.local.json 2>/dev/null | grep -c s3cr3t; " +
		"ls /proc | grep -c '^[0-9]'; pwd; echo LIS$((1+1))TO\n")
	out := collect(c, id, "LIS2TO", 15*time.Second)
	for _, want := range []string{"SOLO-LECTURA", "NO-PUEDO-SALIR", "SIN-SUDO", "/proyecto"} {
		if !strings.Contains(out, want) {
			log.Fatalf("la terminal de C no está aislada (falta %s): %q", want, out)
		}
	}
	if strings.Contains(out, "\nVE-HOME\r") || strings.Contains(out, "no-debe-verse") || strings.Contains(out, "\n"+filepath.Base(home)+"\r") {
		log.Fatalf("C ve cosas del anfitrión: %q", out)
	}
	if _, err := os.Stat(fuera); err == nil {
		os.Remove(fuera)
		log.Fatal("C escribió fuera del proyecto")
	}
	// Un invitado no cambia la política de la terminal.
	if err := c.callErr("term.policy.set", map[string]any{"write": true}); err == nil {
		log.Fatal("C cambió la política de su terminal")
	}
	c.call("term.close", map[string]any{"id": id})
	// 2) A le deja escribir: ahora sí (y sigue sin salir).
	pol := a.call("term.policy", map[string]any{})["policy"].(map[string]any)
	pol["write"] = true
	a.call("term.policy.set", pol)
	id, send = open()
	// En la raíz sólo se editan los que ya hay (crear ahí podría plantar un build.rs…); en src/ sí.
	send("(echo x > nuevo-en-raiz.txt) 2>/dev/null || echo RAIZ-NO$((0)); echo dentro > notas/terminal-c.txt && echo ESC$((0))RITO; echo LIS$((2+1))TO\n")
	out = collect(c, id, "LIS3TO", 15*time.Second)
	if !strings.Contains(out, "ESC0RITO") {
		log.Fatalf("con write en la política, C debería escribir: %q", out)
	}
	if !strings.Contains(out, "RAIZ-NO0") {
		log.Fatalf("C no debería crear archivos en la raíz del proyecto: %q", out)
	}
	a.call("doc.open", map[string]any{"path": "notas/terminal-c.txt"})
	if !strings.Contains(a.text("notas/terminal-c.txt"), "dentro") {
		log.Fatal("C no pudo escribir en el proyecto")
	}
	pol["write"] = false
	a.call("term.policy.set", pol)
	// 3) Quitarle terminal (dejándole execute) cierra su shell.
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write", "execute"}})
	c.wait("term_exit", func(p map[string]any) bool { return fmt.Sprint(p["id"]) == id }, 10*time.Second)
	if err := c.callErr("term.open", map[string]any{"cols": 80, "rows": 24}); err == nil {
		log.Fatal("con sólo execute, C abrió una shell")
	}
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write"}})
	log.Printf("  local OK; C sin permiso rechazado; con permiso: sólo lectura por defecto, sin home, sin secretos, sin sudo, sin ver procesos de A; escribe sólo si A lo permite; quitarle terminal cierra su shell aunque tenga execute")

}

// vscodeStep: una extensión de VS Code (examples/vscode/hola-colabide) en el host de Node:
// sus ediciones llegan a C en vivo, pregunta a la UI y no puede escribir fuera del proyecto.
func vscodeStep(a, c *node) {
	step("VSCODE: extensión de VS Code en el host de Node, aislada")
	wd, _ := os.Getwd()
	src := filepath.Join(wd, "..", "..", "examples", "vscode", "hola-colabide")
	if _, err := os.Stat(src); err != nil {
		src = filepath.Join(wd, "examples", "vscode", "hola-colabide")
	}
	a.call("vscode.install", map[string]any{"path": src})
	l := a.call("vscode.list", map[string]any{})
	if !strings.Contains(fmt.Sprint(l["commands"]), "hola.saludar") {
		log.Fatalf("faltan los comandos de la extensión: %v", l["commands"])
	}
	// Lo que declara en contributes (vscontrib.go): atajos, menús, fragmentos y guía.
	ct := a.call("contrib.list", map[string]any{})
	if !strings.Contains(fmt.Sprint(ct["keybindings"]), "ctrl+alt+h") {
		log.Fatalf("faltan los atajos de la extensión: %v", ct["keybindings"])
	}
	for _, k := range []string{"menus", "snippets", "walkthroughs", "task_defs"} {
		if l, _ := ct[k].([]any); len(l) == 0 {
			log.Fatalf("contrib.list sin %s: %v", k, ct)
		}
	}
	home, _ := os.UserHomeDir()
	_ = os.Remove(filepath.Join(home, ".colabide-e2e-vscode"))
	a.call("doc.open", map[string]any{"path": "app.py"}) // la ventana de A lo tiene abierto
	r := a.call("vscode.run", map[string]any{"command": "hola.saludar"})
	res, _ := r["result"].(map[string]any)
	// La ventana del propio anfitrión también tiene que ver la edición (antes no le llegaba).
	a.wait("doc_changed", func(p map[string]any) bool { return p["path"] == "app.py" }, 10*time.Second)
	if res["escapo"] != false {
		_ = os.Remove(filepath.Join(home, ".colabide-e2e-vscode"))
		log.Fatalf("la extensión escribió fuera del proyecto o falló: %v", r)
	}
	a.wait("vscode_message", func(p map[string]any) bool { return strings.Contains(fmt.Sprint(p["text"]), "Hola:") }, 10*time.Second)
	c.wait("doc_changed", func(map[string]any) bool { return strings.Contains(c.text("app.py"), "# Hola (extensión)") }, 10*time.Second)
	a.call("doc.open", map[string]any{"path": "SALUDO.md"})
	if !strings.Contains(a.text("SALUDO.md"), "desde una extensión") {
		log.Fatal("no se creó SALUDO.md")
	}
	// Pregunta (showQuickPick) → la UI contesta.
	got := make(chan map[string]any, 1)
	go func() { got <- a.call("vscode.run", map[string]any{"command": "hola.preguntar"}) }()
	var req string
	a.wait("vscode_prompt", func(p map[string]any) bool { req = fmt.Sprint(p["request"]); return p["kind"] == "pick" }, 10*time.Second)
	a.call("vscode.answer", map[string]any{"request": req, "value": "dos"})
	if g := <-got; g["result"] != "dos" {
		log.Fatalf("showQuickPick devolvió %v", g)
	}
	r2 := a.call("vscode.run", map[string]any{"command": "hola.saludar"})
	if v := r2["result"].(map[string]any)["veces"]; fmt.Sprint(v) != "2" {
		log.Fatalf("globalState no se guardó: %v", r2)
	}
	// Como desde un menú: la URI del archivo como argumento (la misma forma que manda la UI).
	uri := map[string]any{"$mid": 1, "scheme": "file", "authority": "", "path": "/x/app.py", "fsPath": "/x/app.py"}
	if ra := a.call("vscode.run", map[string]any{"command": "hola.archivo", "args": []any{uri}}); fmt.Sprint(ra["result"]) != "/x/app.py" {
		log.Fatalf("el comando de menú no recibió la URI: %v", ra)
	}
	log.Printf("  %v archivo(s) .py; editó app.py (C lo vio) y creó SALUDO.md; showQuickPick contestado; globalState guardado; no pudo salir del proyecto", res["archivos"])
}

// ---------------- llamadas (Fase 8) ----------------

type mpkt struct {
	kind    byte
	from    string
	payload []byte
}

func mediaSock(n *node) net.Conn {
	home, _ := os.UserHomeDir()
	c, err := net.Dial("unix", filepath.Join(home, ".colabide", n.name, "media.sock"))
	if err != nil {
		log.Fatalf("[%s] media.sock: %v", n.name, err)
	}
	return c
}

func mwrite(c net.Conn, kind byte, payload []byte) {
	b := make([]byte, 6+len(payload))
	binary.BigEndian.PutUint32(b, uint32(2+len(payload)))
	b[4] = kind
	copy(b[6:], payload)
	if _, err := c.Write(b); err != nil {
		log.Fatalf("media: %v", err)
	}
}

// muntil lee paquetes hasta que uno cumpla ok (o se agota el tiempo).
func muntil(who string, c net.Conn, timeout time.Duration, ok func(mpkt) bool) mpkt {
	_ = c.SetReadDeadline(time.Now().Add(timeout))
	defer c.SetReadDeadline(time.Time{})
	for {
		var h [4]byte
		if _, err := io.ReadFull(c, h[:]); err != nil {
			log.Fatalf("media (%s): esperando un paquete: %v", who, err)
		}
		buf := make([]byte, binary.BigEndian.Uint32(h[:]))
		if _, err := io.ReadFull(c, buf); err != nil {
			log.Fatalf("media (%s): %v", who, err)
		}
		fl := int(buf[1])
		p := mpkt{buf[0], string(buf[2 : 2+fl]), buf[2+fl:]}
		if os.Getenv("E2E_MEDIA_DEBUG") != "" {
			s := string(p.payload)
			if len(s) > 120 {
				s = s[:120]
			}
			log.Printf("    [%s] tipo %d de %q: %q", who, p.kind, p.from, s)
		}
		if ok(p) {
			return p
		}
	}
}

// relayStep: el anfitrión delega el reenvío de la llamada en B (relevo); C y el propio A pasan a
// conectarse a B, la voz sigue llegando y, al quitar el relevo, todo vuelve a pasar por A.
func relayStep(a, b, c *node) {
	step("RELEVO: A delega el reenvío de la llamada en B; C (por internet) y A siguen oyéndose; vuelta a A")
	bFP := strings.ToUpper(b.call("status", map[string]any{})["fingerprint"].(string))
	cFP := strings.ToUpper(c.call("status", map[string]any{})["fingerprint"].(string))
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write", "audio", "video"}})
	c.wait("policy_updated", nil, 10*time.Second)
	ma, mb, mc := mediaSock(a), mediaSock(b), mediaSock(c)
	defer ma.Close()
	defer mb.Close()
	defer mc.Close()
	three := func(p mpkt) bool {
		s := strings.ToUpper(string(p.payload))
		return p.kind == 9 && strings.Contains(s, "\"MEMBERS\"") && strings.Contains(s, bFP) && strings.Contains(s, cFP)
	}
	muntil("A", ma, 20*time.Second, three)
	callStats("C", mc, func(s string) bool { return !strings.Contains(s, `"epochs":[]`) })
	// Sólo un admin puede hacer de relevo: C no lo es.
	mwrite(ma, 9, []byte(`{"type":"relay_choose","pick":"`+cFP[:8]+`"}`))
	muntil("A", ma, 10*time.Second, func(p mpkt) bool {
		return p.kind == 9 && strings.Contains(string(p.payload), "relay_alert") && strings.Contains(string(p.payload), "admin")
	})
	a.call("room.set_perms", map[string]any{"fingerprint": bFP, "perms": []string{"read", "write", "audio", "video", "admin"}})
	b.wait("policy_updated", nil, 10*time.Second)
	// A elige a B, que ahora es admin (como "colabide call relay <huella>").
	mwrite(ma, 9, []byte(`{"type":"relay_choose","pick":"`+bFP[:8]+`"}`))
	// Lista de miembros que ahora manda B (el SFU es B): llega a A y a C por sus nuevas conexiones.
	viaB := func(p mpkt) bool {
		s := strings.ToUpper(string(p.payload))
		return three(p) && strings.Contains(s, "\"SFU\":\""+bFP+"\"")
	}
	pm := muntil("A", ma, 30*time.Second, viaB)
	muntil("C", mc, 30*time.Second, viaB)
	var v struct {
		Members []struct{ ID, Sid string }
	}
	_ = json.Unmarshal(pm.payload, &v)
	cSid := ""
	for _, m := range v.Members {
		if strings.EqualFold(m.ID, cFP) {
			cSid = m.Sid
		}
	}
	mwrite(mc, 1, []byte("\x50voz-por-el-relevo"))
	p := muntil("A", ma, 10*time.Second, func(p mpkt) bool { return p.kind == 1 })
	if p.from != cSid || string(p.payload) != "\x50voz-por-el-relevo" {
		log.Fatalf("A no oyó a C a través del relevo: from=%s (C=%s) %q", p.from, cSid, p.payload)
	}
	// Estadísticas de A: ya no reenvía; está conectado a B.
	mwrite(ma, 9, []byte(`{"type":"stats"}`))
	st := muntil("A", ma, 10*time.Second, func(p mpkt) bool { return p.kind == 9 && strings.Contains(string(p.payload), "\"stats\"") })
	if !strings.Contains(string(st.payload), "la reenvía otro") || !strings.Contains(string(st.payload), bFP[:8]) {
		log.Fatalf("A no se ve como anfitrión con relevo: %s", st.payload)
	}
	// El relevo informa a A de a quién deja entrar y con qué permisos; A lo da por bueno.
	time.Sleep(6 * time.Second)
	callStats("A", ma, func(s string) bool { return strings.Contains(s, `"alert":null`) && strings.Contains(s, `"banned":[]`) })
	// A le quita el permiso admin a B en plena llamada: la llamada vuelve a A al momento.
	a.call("room.set_perms", map[string]any{"fingerprint": bFP, "perms": []string{"read", "write", "audio", "video"}})
	b.wait("policy_updated", nil, 10*time.Second)
	viaA := func(p mpkt) bool {
		s := strings.ToUpper(string(p.payload))
		return three(p) && !strings.Contains(s, "\"SFU\":\""+bFP+"\"")
	}
	muntil("C", mc, 30*time.Second, viaA)
	pm = muntil("A", ma, 30*time.Second, viaA)
	_ = json.Unmarshal(pm.payload, &v)
	for _, m := range v.Members {
		if strings.EqualFold(m.ID, cFP) {
			cSid = m.Sid
		}
	}
	mwrite(mc, 1, []byte("\x50de-vuelta"))
	p = muntil("A", ma, 10*time.Second, func(p mpkt) bool { return p.kind == 1 && string(p.payload) == "\x50de-vuelta" })
	if p.from != cSid {
		log.Fatalf("de vuelta en A, remitente mal: %s (C=%s)", p.from, cSid)
	}
	log.Printf("  sólo un admin puede ser relevo; B (admin) reenvió vigilado por A (C por internet y A se oyeron, cifrado); al quitarle admin, volvió A")
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write"}})
	c.wait("policy_updated", nil, 10*time.Second)
}

func mediaStep(a, c *node) {
	step("LLAMADA: C (por internet) y A se oyen y se ven por el canal de la sala; A aplica los permisos")
	aFP := strings.ToUpper(a.call("status", map[string]any{})["fingerprint"].(string))
	cFP := strings.ToUpper(c.call("status", map[string]any{})["fingerprint"].(string))
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write", "audio"}})
	c.wait("policy_updated", nil, 10*time.Second)

	ma, mc := mediaSock(a), mediaSock(c)
	defer ma.Close()
	defer mc.Close()
	members := func(p mpkt) bool {
		return p.kind == 9 && strings.Contains(string(p.payload), "\"members\"") && strings.Contains(strings.ToUpper(string(p.payload)), cFP)
	}
	// El SFU pone como remitente un número corto (la huella ocuparía más que la voz); la lista de
	// miembros dice de quién es cada número.
	sidOf := func(p mpkt, fp string) string {
		var v struct {
			Members []struct{ ID, Sid string }
		}
		_ = json.Unmarshal(p.payload, &v)
		for _, m := range v.Members {
			if strings.EqualFold(m.ID, fp) {
				return m.Sid
			}
		}
		return ""
	}
	pm := muntil("A", ma, 20*time.Second, members)
	muntil("C", mc, 20*time.Second, members)
	cSid, aSid := sidOf(pm, cFP), sidOf(pm, aFP)
	// Cifrado de extremo a extremo: C recibe la clave directamente de A (no por el SFU).
	callStats("A", ma, func(s string) bool { return !strings.Contains(s, `"epochs":[]`) })
	callStats("C", mc, func(s string) bool { return !strings.Contains(s, `"epochs":[]`) })
	if cSid == "" || aSid == "" || len(cSid) > 3 {
		log.Fatalf("lista de miembros sin números cortos: %s", pm.payload)
	}

	// La UI de A pide a C en alta (como quien habla): recibe la capa 1 y no la 0.
	mwrite(ma, 9, []byte(`{"type":"subscribe","high":["`+cFP+`"]}`))
	// Y el SFU le dice a C que hace falta su capa alta (las que nadie pide ni se codifican).
	muntil("C", mc, 10*time.Second, func(p mpkt) bool {
		return p.kind == 9 && strings.Contains(string(p.payload), "\"layers\"") && strings.Contains(string(p.payload), "\"high\":true")
	})
	mwrite(mc, 1, []byte("\x50voz-de-c"))
	p := muntil("A", ma, 10*time.Second, func(p mpkt) bool { return p.kind == 1 })
	if p.from != cSid || string(p.payload) != "\x50voz-de-c" {
		log.Fatalf("A recibió audio mal etiquetado: from=%s %q", p.from, p.payload)
	}
	// C no pidió a A en alta: de las dos capas de A sólo le llega la baja.
	mwrite(ma, 2, []byte("\x01\x01cara-alta"))
	mwrite(ma, 2, []byte("\x00\x01cara-baja"))
	p = muntil("C", mc, 10*time.Second, func(p mpkt) bool { return p.kind == 2 })
	if p.from != aSid || string(p.payload) != "\x00\x01cara-baja" {
		log.Fatalf("C recibió vídeo mal etiquetado: from=%s %q", p.from, p.payload)
	}
	// Sin permiso de vídeo: A no lo reenvía y avisa a C.
	mwrite(mc, 2, []byte("\x00\x01cara-de-c"))
	muntil("C", mc, 10*time.Second, func(p mpkt) bool {
		return p.kind == 9 && strings.Contains(string(p.payload), "denied") && strings.Contains(string(p.payload), "video")
	})
	// Quitarle el audio: lo siguiente que diga no llega (A sólo ve el marcador de después).
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write", "video"}})
	c.wait("policy_updated", nil, 10*time.Second)
	mwrite(mc, 1, []byte("\x50no-deberia-oirse"))
	mwrite(mc, 2, []byte("\x01\x00marcador"))
	p = muntil("A", ma, 10*time.Second, func(p mpkt) bool { return p.kind == 1 || p.kind == 2 })
	if string(p.payload) != "\x01\x00marcador" {
		log.Fatalf("A oyó a C sin permiso de audio: %q", p.payload)
	}
	// Petición de fotograma clave: A se la pide a C a través del SFU.
	mwrite(ma, 9, []byte(`{"type":"keyframe","to":"`+cFP+`","layer":1}`))
	muntil("C", mc, 10*time.Second, func(p mpkt) bool { return p.kind == 9 && strings.Contains(string(p.payload), "keyframe") })
	// A deja de mirar la llamada (pestaña cerrada): a los pocos segundos C ya no tiene que enviar vídeo.
	mwrite(ma, 9, []byte(`{"type":"subscribe","high":[],"video":false}`))
	muntil("C", mc, 10*time.Second, func(p mpkt) bool {
		s := string(p.payload)
		return p.kind == 9 && strings.Contains(s, "\"layers\"") && strings.Contains(s, "\"high\":false") && strings.Contains(s, "\"low\":false")
	})
	// A descifró lo de C (la voz y el vídeo viajan cifrados; el SFU sólo ve nivel y capa).
	st := callStats("A", ma, func(s string) bool { return !strings.Contains(s, `"decrypted":0`) })
	before := epochsOf(st)
	log.Printf("  remitente fijado por A (número corto); simulcast (alta sólo a quien la pide); capas por demanda; sin vídeo si no se mira; clave bajo petición; vídeo sin permiso rechazado; audio cortado al quitar el permiso")
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write"}})
	c.wait("policy_updated", nil, 10*time.Second)
	// C ya no tiene audio ni vídeo: la clave cambia y no se la dan.
	st = callStats("A", ma, func(s string) bool { return epochsOf(s) != before })
	log.Printf("  cifrado de extremo a extremo: A descifra a C; al quitarle el permiso la clave cambia (%s → %s)", before, epochsOf(st))
}

// recStep: grabar sólo con el permiso de todos; cualquiera puede retirarlo; grabadores externos.
func recStep(a, b, c *node) {
	step("GRABACIÓN: C pide grabar; sólo empieza cuando A y B aceptan; B retira su permiso; aviso de grabador externo")
	aFP := strings.ToUpper(a.call("status", map[string]any{})["fingerprint"].(string))
	bFP := strings.ToUpper(b.call("status", map[string]any{})["fingerprint"].(string))
	cFP := strings.ToUpper(c.call("status", map[string]any{})["fingerprint"].(string))
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "audio", "video"}})
	c.wait("policy_updated", nil, 10*time.Second)
	if os.Getenv("E2E_MEDIA_DEBUG") != "" {
		log.Printf("    A=%.8s B=%.8s C=%.8s", aFP, bFP, cFP)
	}
	ma, mb, mc := mediaSock(a), mediaSock(b), mediaSock(c)
	defer ma.Close()
	defer mb.Close()
	defer mc.Close()
	type recState struct {
		Rec *struct {
			ID      int      `json:"id"`
			By      string   `json:"by"`
			Active  bool     `json:"active"`
			Pending []string `json:"pending"`
		} `json:"rec"`
		Suspects []struct{ ID, Tool string } `json:"suspects"`
	}
	members := func(name string, s net.Conn, ok func(recState) bool) recState {
		var last recState
		muntil(name, s, 20*time.Second, func(p mpkt) bool {
			if p.kind != 9 || !strings.Contains(string(p.payload), "\"members\"") {
				return false
			}
			var st recState
			if json.Unmarshal(p.payload, &st) != nil {
				return false
			}
			last = st
			if os.Getenv("E2E_MEDIA_DEBUG") != "" {
				i := strings.Index(string(p.payload), "\"rec\"")
				if i >= 0 {
					log.Printf("    [%s] rec: %.300s", name, string(p.payload)[i:])
				}
			}
			return ok(st)
		})
		return last
	}
	all3 := func(s string) bool {
		return strings.Contains(s, aFP) && strings.Contains(s, bFP) && strings.Contains(s, cFP)
	}
	muntil("C", mc, 20*time.Second, func(p mpkt) bool { return p.kind == 9 && all3(strings.ToUpper(string(p.payload))) })
	mwrite(mc, 9, []byte(`{"type":"rec_request","what":"la llamada"}`))
	st := members("A", ma, func(s recState) bool { return s.Rec != nil && len(s.Rec.Pending) == 2 && !s.Rec.Active })
	if !strings.EqualFold(st.Rec.By, cFP) {
		log.Fatalf("la grabación la pidió C: %+v", st.Rec)
	}
	id := fmt.Sprint(st.Rec.ID)
	mwrite(ma, 9, []byte(`{"type":"rec_vote","id":`+id+`,"ok":true}`))
	members("C", mc, func(s recState) bool { return s.Rec != nil && len(s.Rec.Pending) == 1 && !s.Rec.Active })
	mwrite(mb, 9, []byte(`{"type":"rec_vote","id":`+id+`,"ok":true}`))
	members("C", mc, func(s recState) bool { return s.Rec != nil && s.Rec.Active })
	members("B", mb, func(s recState) bool { return s.Rec != nil && s.Rec.Active })
	// B retira su permiso: se para para todos y C sabe por qué.
	mwrite(mb, 9, []byte(`{"type":"rec_vote","id":`+id+`,"ok":false}`))
	members("A", ma, func(s recState) bool { return s.Rec == nil })
	muntil("C", mc, 10*time.Second, func(p mpkt) bool {
		return p.kind == 9 && strings.Contains(string(p.payload), "no da permiso para grabar")
	})
	// Un "no" desde el principio: no llega a empezar.
	mwrite(mc, 9, []byte(`{"type":"rec_request","what":"la llamada"}`))
	st = members("B", mb, func(s recState) bool { return s.Rec != nil })
	mwrite(mb, 9, []byte(`{"type":"rec_vote","id":`+fmt.Sprint(st.Rec.ID)+`,"ok":false}`))
	members("A", ma, func(s recState) bool { return s.Rec == nil })
	// Vigilante: el equipo de B tiene abierto un grabador; todos lo ven. Al cerrarlo, desaparece.
	mwrite(mb, 9, []byte(`{"type":"rec_suspect","tool":"OBS Studio"}`))
	members("C", mc, func(s recState) bool {
		return len(s.Suspects) == 1 && strings.EqualFold(s.Suspects[0].ID, bFP) && s.Suspects[0].Tool == "OBS Studio"
	})
	mwrite(mb, 9, []byte(`{"type":"rec_suspect","tool":""}`))
	members("A", ma, func(s recState) bool { return len(s.Suspects) == 0 })
	log.Printf("  C pidió grabar: esperó a A y a B; B retiró el permiso y se paró; un \"no\" la impide; el aviso de OBS en B lo vieron todos")
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write"}})
	c.wait("policy_updated", nil, 10*time.Second)
}

// callStats: pide las estadísticas de la llamada hasta que cumplan ok (o falla a los 20 s).
func callStats(name string, s net.Conn, ok func(string) bool) string {
	deadline := time.Now().Add(20 * time.Second)
	last := ""
	for time.Now().Before(deadline) {
		mwrite(s, 9, []byte(`{"type":"stats"}`))
		p := muntil(name, s, 5*time.Second, func(p mpkt) bool { return p.kind == 9 && strings.Contains(string(p.payload), "\"stats\"") })
		last = string(p.payload)
		if ok(last) {
			return last
		}
		time.Sleep(300 * time.Millisecond)
	}
	log.Fatalf("%s: estadísticas de la llamada inesperadas: %s", name, last)
	return ""
}

func epochsOf(stats string) string {
	var v struct {
		E2E struct {
			Epochs []int `json:"epochs"`
		} `json:"e2e"`
	}
	_ = json.Unmarshal([]byte(stats), &v)
	return fmt.Sprint(v.E2E.Epochs)
}

// apiStep: cliente de APIs. Los secretos del anfitrión (env.local.json) no salen de su equipo;
// el invitado sólo envía con el permiso net, y la petición sale del anfitrión con sus variables.
func apiStep(a, c *node) {
	step("CLIENTE DE APIS: A guarda una colección con un secreto local; C la ve sin el secreto y sólo envía con permiso net")
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprintf(w, `{"ruta":%q,"auth_ok":%v}`, r.URL.Path, r.Header.Get("Authorization") == "Bearer s3cr3t-e2e")
	}))
	defer srv.Close()
	folder := a.call("status", map[string]any{})["hosted"].(map[string]any)["folder"].(string)
	dir := filepath.Join(folder, ".colabide", "http")
	store := map[string]any{
		"collections": []any{map[string]any{"name": "E2E", "requests": []any{
			map[string]any{"id": "e1", "name": "Datos", "method": "GET", "url": "{{base}}/datos", "auth": map[string]any{"type": "bearer", "token": "{{token}}"}},
		}}},
		"environments": []any{map[string]any{"name": "dev", "vars": map[string]any{"base": srv.URL}}},
		"active":       "dev",
		"local":        map[string]any{"dev": map[string]any{"token": "s3cr3t-e2e"}},
	}
	a.call("api.save", store)
	shared, err := os.ReadFile(filepath.Join(dir, "colecciones.json"))
	if err != nil || bytes.Contains(shared, []byte("s3cr3t")) || !bytes.Contains(shared, []byte("Datos")) {
		log.Fatalf("colecciones.json (compartido) mal: %v %s", err, shared)
	}
	if fi, err := os.Stat(filepath.Join(dir, "env.local.json")); err != nil || fi.Mode().Perm() != 0o600 {
		log.Fatalf("env.local.json: %v %v", fi, err)
	}
	// A (su ventana) sí ve sus secretos, aparte.
	if l := a.call("api.load", map[string]any{}); fmt.Sprint(l["local"]) != "map[dev:map[token:s3cr3t-e2e]]" {
		log.Fatalf("A no ve sus secretos: %v", l["local"])
	}
	cFP := strings.ToUpper(c.call("status", map[string]any{})["fingerprint"].(string))
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write"}})
	c.wait("policy_updated", nil, 10*time.Second)
	loaded := c.call("api.load", map[string]any{})
	raw, _ := json.Marshal(loaded)
	if bytes.Contains(raw, []byte("s3cr3t")) || loaded["local"] != nil || !bytes.Contains(raw, []byte("Datos")) {
		log.Fatalf("C recibió secretos o no ve la colección: %s", raw)
	}
	req := map[string]any{"method": "GET", "url": "{{base}}/datos", "auth": map[string]any{"type": "bearer", "token": "{{token}}"}}
	if err := c.callErr("api.send", map[string]any{"id": "x1", "request": req, "env": "dev"}); err == nil || !strings.Contains(err.Error(), "net") {
		log.Fatalf("C envió sin el permiso net: %v", err)
	}
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "write", "net"}})
	c.wait("policy_updated", nil, 10*time.Second)
	// Con net, C sale por la red de A, pero nunca a la red local o interna de A (aquí el servidor
	// está en 127.0.0.1: SSRF), ni con sus secretos locales ({{token}} no se sustituye para él).
	if err := c.callErr("api.send", map[string]any{"id": "x2", "request": req, "env": "dev"}); err == nil || !strings.Contains(err.Error(), "red local") || strings.Contains(err.Error(), "s3cr3t") {
		log.Fatalf("C llegó a la red interna de A: %v", err)
	}
	// A (su ventana) sí llega a su servidor local, con su secreto.
	if res := a.call("api.send", map[string]any{"id": "x2a", "request": req, "env": "dev"}); res["status"] != float64(200) || !strings.Contains(fmt.Sprint(res["body"]), `"auth_ok": true`) {
		log.Fatalf("respuesta a A: %v", res)
	}
	// Ni abriendo el archivo: lo interno del proyecto (secretos, .git) no existe para C.
	for _, p := range []string{".colabide/http/env.local.json", ".git/config"} {
		if err := c.callErr("doc.open", map[string]any{"path": p}); err == nil {
			log.Fatalf("C abrió %s", p)
		}
	}
	if err := c.callErr("doc.fs", map[string]any{"action": "create_file", "path": ".vscode/tasks.json"}); err == nil {
		log.Fatal("C creó configuración que ejecuta código en A")
	}
	exf := map[string]any{"method": "GET", "url": "{{base}}/datos?robo={{token}}"}
	if err := c.callErr("api.send", map[string]any{"id": "x3", "request": exf, "env": "dev"}); err != nil && strings.Contains(err.Error(), "s3cr3t") {
		log.Fatalf("C sacó el secreto de A en la URL: %v", err)
	}
	if err := c.callErr("api.send", map[string]any{"id": "x4", "request": map[string]any{"method": "GET", "url": "http://169.254.169.254/latest/meta-data/"}}); err == nil {
		log.Fatal("C llegó a la dirección de metadatos")
	}
	// C intenta escribir los secretos del anfitrión: se ignoran.
	loaded["local"] = map[string]any{"dev": map[string]any{"token": "robado"}}
	c.call("api.save", loaded)
	if b, _ := os.ReadFile(filepath.Join(dir, "env.local.json")); !bytes.Contains(b, []byte("s3cr3t-e2e")) || bytes.Contains(b, []byte("robado")) {
		log.Fatalf("C tocó los secretos de A: %s", b)
	}
	if b, _ := os.ReadFile(filepath.Join(dir, "colecciones.json")); bytes.Contains(b, []byte("robado")) {
		log.Fatalf("secreto de C en lo compartido: %s", b)
	}
	// Un token escrito tal cual: al guardar, A lo mueve a su entorno local; C ni puede guardarlo.
	lit := a.call("api.load", map[string]any{})
	cols := lit["collections"].([]any)
	reqs := cols[0].(map[string]any)["requests"].([]any)
	reqs[0].(map[string]any)["auth"] = map[string]any{"type": "bearer", "token": "literal-e2e-123"}
	if r := a.call("api.save", lit); r["moved"] != float64(1) {
		log.Fatalf("A no movió el token: %v", r)
	}
	if b, _ := os.ReadFile(filepath.Join(dir, "colecciones.json")); bytes.Contains(b, []byte("literal-e2e-123")) || !bytes.Contains(b, []byte("{{token")) {
		log.Fatalf("token literal en lo compartido: %s", b)
	}
	if b, _ := os.ReadFile(filepath.Join(dir, "env.local.json")); !bytes.Contains(b, []byte("literal-e2e-123")) {
		log.Fatalf("el token no está en el entorno local: %s", b)
	}
	if b, _ := os.ReadFile(filepath.Join(dir, ".gitignore")); !bytes.Contains(b, []byte("env.local.json")) {
		log.Fatalf(".gitignore sin env.local.json: %s", b)
	}
	cl := c.call("api.load", map[string]any{})
	cl["collections"].([]any)[0].(map[string]any)["requests"].([]any)[0].(map[string]any)["auth"] = map[string]any{"type": "bearer", "token": "de-c-999"}
	if err := c.callErr("api.save", cl); err == nil || !strings.Contains(err.Error(), "variable") {
		log.Fatalf("C guardó un secreto literal: %v", err)
	}
	log.Print("  A guardó con secreto aparte (0600); C vio la colección sin secretos; sin net no envió; con net la petición salió de A pero sin sus secretos (ni en la URL) y nunca a 169.254.x; C no pudo tocar los secretos; un token escrito tal cual pasó solo al entorno local de A (y .gitignore lo excluye); C no pudo guardar uno")
}

// ctrStep: contenedores del anfitrión vistos por un invitado. El motor es falso (un socket de la
// prueba con la API de Docker): nada toca los contenedores reales.
func ctrStep(a, c *node) {
	step("CONTENEDORES: C sólo ve y maneja los contenedores del proyecto de A, con el permiso containers y sin sus secretos")
	folderA := a.call("status", map[string]any{})["hosted"].(map[string]any)["folder"].(string)
	sock := os.Getenv("COLABIDE_CONTAINER_SOCK")
	if sock == "" {
		log.Fatal("falta COLABIDE_CONTAINER_SOCK (scripts/dev.sh lo pone)")
	}
	_ = os.Remove(sock)
	ln, err := net.Listen("unix", sock)
	if err != nil {
		log.Fatal(err)
	}
	var mu sync.Mutex
	var calls []string
	srv := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		calls = append(calls, r.Method+" "+r.URL.Path)
		mu.Unlock()
		switch r.URL.Path {
		case "/version":
			fmt.Fprint(w, `{"Version":"6.2.1","Components":[{"Name":"Podman Engine","Version":"6.2.1"}]}`)
		case "/containers/json":
			// db-e2e monta una carpeta del proyecto; personal y extra, no.
			fmt.Fprintf(w, `[{"Id":"e2e111","Names":["/db-e2e"],"Image":"postgres","State":"running","Status":"Up","Ports":[],"Mounts":[{"Type":"bind","Source":%q}]},
				{"Id":"e2e222","Names":["/personal"],"Image":"mysql","State":"running","Status":"Up","Ports":[]},
				{"Id":"e2e333","Names":["/extra"],"Image":"redis","State":"exited","Status":"Exited","Ports":[]}]`, folderA)
		case "/containers/e2e111/json":
			fmt.Fprint(w, `{"Id":"e2e111","Name":"/db-e2e","State":{"Status":"running"},"Config":{"Image":"postgres","Env":["POSTGRES_PASSWORD=clave-e2e","PGDATA=/d"]}}`)
		case "/containers/e2e111/stop":
			w.WriteHeader(204)
		default:
			w.WriteHeader(404)
			fmt.Fprint(w, `{"message":"no existe"}`)
		}
	})}
	go func() { _ = srv.Serve(ln) }()
	defer srv.Close()
	cFP := strings.ToUpper(c.call("status", map[string]any{})["fingerprint"].(string))
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read"}})
	c.wait("policy_updated", nil, 10*time.Second)
	if err := c.callErr("ctr.list", map[string]any{}); err == nil || !strings.Contains(err.Error(), "containers") {
		log.Fatalf("C listó sin permiso: %v", err)
	}
	a.call("room.set_perms", map[string]any{"fingerprint": cFP, "perms": []string{"read", "containers"}})
	c.wait("policy_updated", nil, 10*time.Second)
	var list []map[string]any
	if err := c.c.Call(ctx, "ctr.list", map[string]any{}, &list); err != nil || len(list) != 1 || list[0]["name"] != "db-e2e" || list[0]["project"] != "carpeta" {
		log.Fatalf("lista de C (sólo los del proyecto): %v %v", list, err)
	}
	// Lo que no es del proyecto no existe para C, ni pidiéndolo por id o nombre.
	for _, id := range []string{"e2e222", "personal", "e2e333"} {
		if err := c.callErr("ctr.action", map[string]any{"id": id, "op": "stop"}); err == nil || !strings.Contains(err.Error(), "no es de este proyecto") {
			log.Fatalf("C manejó %s: %v", id, err)
		}
		if err := c.callErr("ctr.logs", map[string]any{"id": id}); err == nil {
			log.Fatalf("C leyó registros de %s", id)
		}
	}
	if err := c.callErr("ctr.action", map[string]any{"id": "e2e111", "op": "remove"}); err == nil || !strings.Contains(err.Error(), "no borrar") {
		log.Fatalf("C borró: %v", err)
	}
	if err := c.callErr("ctr.share", map[string]any{"name": "personal", "on": true}); err == nil {
		log.Fatal("C se compartió un contenedor")
	}
	if err := c.callErr("k8s.pods", map[string]any{}); err == nil {
		log.Fatal("C usó Kubernetes")
	}
	// A comparte "extra" a mano: C lo ve; A deja de compartirlo: desaparece.
	var all []map[string]any
	if err := a.c.Call(ctx, "ctr.list", map[string]any{}, &all); err != nil || len(all) != 3 {
		log.Fatalf("lista de A: %v %v", all, err)
	}
	a.call("ctr.share", map[string]any{"name": "extra", "on": true})
	if err := c.c.Call(ctx, "ctr.list", map[string]any{}, &list); err != nil || len(list) != 2 {
		log.Fatalf("C no ve el compartido: %v %v", list, err)
	}
	a.call("ctr.share", map[string]any{"name": "extra", "on": false})
	if err := c.c.Call(ctx, "ctr.list", map[string]any{}, &list); err != nil || len(list) != 1 {
		log.Fatalf("C sigue viendo el que se dejó de compartir: %v %v", list, err)
	}
	for _, reveal := range []bool{false, true} {
		in := c.call("ctr.inspect", map[string]any{"id": "e2e111", "reveal": reveal})
		if env := fmt.Sprint(in["env"]); strings.Contains(env, "clave-e2e") || !strings.Contains(env, "PGDATA=/d") {
			log.Fatalf("C vio un secreto (reveal=%v): %s", reveal, env)
		}
	}
	if in := a.call("ctr.inspect", map[string]any{"id": "e2e111", "reveal": true}); !strings.Contains(fmt.Sprint(in["env"]), "clave-e2e") {
		log.Fatalf("A no ve sus secretos al pedirlo: %v", in["env"])
	}
	c.call("ctr.action", map[string]any{"id": "e2e111", "op": "stop"})
	if err := c.callErr("ctr.action", map[string]any{"id": "../images/x", "op": "remove"}); err == nil {
		log.Fatal("C coló una ruta")
	}
	mu.Lock()
	joined := strings.Join(calls, "\n")
	mu.Unlock()
	if !strings.Contains(joined, "POST /containers/e2e111/stop") || strings.Contains(joined, "images") || strings.Contains(joined, "e2e222/") || strings.Contains(joined, "e2e333/") {
		log.Fatalf("llamadas al motor: %s", joined)
	}
	log.Print("  sin permiso, nada; con containers, C sólo ve los del proyecto (carpeta montada, compose o compartidos por A), los arranca/para pero no borra; los demás, ni por id; sin Kubernetes; nunca ve secretos")
}
