// colabide-go: orquestador. Arranca el core Rust, aplica permisos y sirve IPC
// a la UI y a la CLI.
//
//	colabide-go -instance a -port 53328
//	colabide-go -instance b -port 53329
//
// Socket IPC: ~/.colabide/<instancia>/ui.sock · Auditoría: ~/.colabide/<instancia>/audit.log
package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"log"
	"os"
	"os/signal"
	"path/filepath"
	"syscall"

	"colabide/go/audit"
	"colabide/go/bridge"
	"colabide/go/ipc"
	"colabide/go/mcp"
	"colabide/go/quarantine"
	"colabide/go/session"
	"colabide/go/term"
)

type coreConfig struct {
	Alias         string       `json:"alias"`
	DataDir       string       `json:"data_dir"`
	DownloadDir   string       `json:"download_dir"`
	Port          int          `json:"port"`
	DiscoveryPort int          `json:"discovery_port"`
	Multicast     bool         `json:"multicast"`
	WorkerThreads int          `json:"worker_threads"`
	Verify        verifyConfig `json:"verify"`
}

type verifyConfig struct {
	BlocklistPath string `json:"blocklist_path,omitempty"`
	YaraRules     string `json:"yara_rules,omitempty"`
}

func main() {
	// Terminal y órdenes de un invitado: dentro de la cárcel (ver term/jail.go).
	if len(os.Args) > 1 && os.Args[1] == "sandbox-jail" {
		if err := term.JailMain(); err != nil {
			fmt.Fprintln(os.Stderr, "\r\n\x1b[31m"+err.Error()+"\x1b[0m\r")
			os.Exit(97)
		}
	}
	// Relanzado para ejecutar algo de un invitado, aislado (ver term/sandbox.go).
	if len(os.Args) > 1 && os.Args[1] == "sandbox-exec" {
		if err := term.SandboxMain(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, "colabide: no se pudo aislar:", err)
			os.Exit(126)
		}
	}
	// El core Rust escribe en sockets desde hilos que no son de Go. Si el otro
	// extremo se cae, el kernel manda SIGPIPE y, en un programa con cgo, eso mata
	// el proceso. Ignorándolo, la escritura falla con EPIPE y el core lo gestiona.
	signal.Ignore(syscall.SIGPIPE)

	home, _ := os.UserHomeDir()
	instance := flag.String("instance", "default", "nombre de instancia (permite varias en la misma máquina)")
	port := flag.Int("port", 53328, "puerto mTLS del core")
	alias := flag.String("alias", "", "nombre visible (por defecto hostname/instancia)")
	download := flag.String("download", "", "carpeta de descargas (por defecto ~/.colabide/<instancia>/recibidos)")
	multicast := flag.Bool("multicast", true, "descubrimiento por multicast en la LAN")
	blocklist := flag.String("blocklist", "", "lista de SHA-256 bloqueados (.txt, uno por línea); por defecto ~/.colabide/blocklist-sha256.txt si existe")
	yara := flag.String("yara", "", "reglas YARA (.yar o carpeta) para los archivos de riesgo; por defecto ~/.colabide/yara si existe (el core debe compilarse con la feature yara)")
	flag.Parse()

	dataDir := filepath.Join(home, ".colabide", *instance)
	// Sólo el usuario: aquí van identidad, salas, registro y el socket de la UI.
	_ = os.MkdirAll(dataDir, 0o700)
	_ = os.Chmod(filepath.Join(home, ".colabide"), 0o700)
	_ = os.Chmod(dataDir, 0o700)
	// Ajustes guardados desde la UI; las opciones explícitas mandan sobre ellos.
	set := map[string]bool{}
	flag.Visit(func(f *flag.Flag) { set[f.Name] = true })
	var st struct {
		Alias       string          `json:"alias"`
		Port        int             `json:"port"`
		DownloadDir string          `json:"download_dir"`
		YaraRules   string          `json:"yara_rules"`
		Lsp         json.RawMessage `json:"lsp"`
	}
	if b, err := os.ReadFile(filepath.Join(dataDir, "settings.json")); err == nil {
		if err := json.Unmarshal(b, &st); err != nil {
			log.Printf("settings.json: %v", err)
		}
	}
	if !set["alias"] && st.Alias != "" {
		*alias = st.Alias
	}
	if !set["port"] && st.Port > 0 && st.Port < 65536 {
		*port = st.Port
	}
	if !set["download"] && st.DownloadDir != "" {
		*download = st.DownloadDir
	}
	if *download == "" {
		*download = filepath.Join(dataDir, "recibidos")
	}
	if *alias == "" {
		h, _ := os.Hostname()
		*alias = fmt.Sprintf("%s/%s", h, *instance)
	}
	if !set["yara"] && st.YaraRules != "" {
		*yara = st.YaraRules
	}
	if *yara == "" {
		if p := filepath.Join(home, ".colabide", "yara"); fileExists(p) {
			*yara = p
		}
	}
	if *blocklist == "" {
		if p := filepath.Join(home, ".colabide", "blocklist-sha256.txt"); fileExists(p) {
			*blocklist = p
		}
	}
	if err := os.MkdirAll(*download, 0o700); err != nil {
		log.Fatal(err)
	}

	core, err := bridge.Init(coreConfig{
		Alias: *alias, DataDir: dataDir, DownloadDir: *download,
		Port: *port, DiscoveryPort: 53328, Multicast: *multicast, WorkerThreads: 2,
		Verify: verifyConfig{BlocklistPath: *blocklist, YaraRules: *yara},
	})
	if err != nil {
		log.Fatalf("init: %v", err)
	}
	if err := core.Start(); err != nil {
		log.Fatalf("start: %v", err)
	}
	defer core.Shutdown()
	// Servidores de lenguaje de settings.json ("lsp": {"python": ["pylsp"], "rust": false}).
	if len(st.Lsp) > 0 {
		if _, err := core.Doc(map[string]any{"op": "lsp_config", "servers": st.Lsp}); err != nil {
			log.Printf("lsp: %v", err)
		}
	}

	_, signKey, err := core.Sign("colabide")
	if err != nil {
		log.Fatalf("clave de firma: %v", err)
	}
	app := &App{
		core:       core,
		srv:        ipc.NewServer(filepath.Join(dataDir, "ui.sock")),
		rooms:      &session.Manager{},
		audit:      audit.Open(filepath.Join(dataDir, "audit.log")),
		quarantine: quarantine.New(*download),
		fp:         core.Fingerprint(),
		signKey:    signKey,
		alias:      *alias,
		port:       *port,
		peers:      map[string]Peer{},
		statePath:  filepath.Join(dataDir, "rooms.json"),
		docReaders: map[string]bool{},
		dataDir:    dataDir,
	}
	app.newFanouts()
	if err := app.rooms.Load(app.statePath); err != nil {
		log.Printf("no se pudo cargar %s: %v", app.statePath, err)
	} else if r := app.rooms.Hosted(); r != nil {
		log.Printf("sala %s restaurada con %d invitados", r.ID, len(r.Guests()))
	}
	app.pushDocRoom() // la sala restaurada vuelve a servir documentos
	log.Printf("colabide-core %s · huella %s · puerto %d", bridge.Version(), app.fp, *port)

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	app.mcp = mcp.NewHost(mcp.DefaultPaths(dataDir, app.projectFolder()))
	defer app.mcp.Close()
	app.registerHandlers()
	go app.eventLoop()
	go app.watchFiles()

	log.Printf("IPC en %s", filepath.Join(dataDir, "ui.sock"))
	if err := app.srv.Serve(ctx); err != nil {
		log.Fatal(err)
	}
}

func fileExists(p string) bool {
	_, err := os.Stat(p)
	return err == nil
}
