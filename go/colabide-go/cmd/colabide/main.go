// colabide: CLI de ColabIDE. Habla con colabide-go por el socket IPC.
//
//	colabide [-instance a] status
//	colabide peers
//	colabide room create [carpeta] [-auto]
//	colabide room join <id> <host:puerto> <huella>
//	colabide room requests | approve <request_id> [perm,...] | deny <request_id>
//	colabide room guests | perms <huella> <perm,...|none> | kick <huella>
//	colabide send <ruta> [<host:puerto> <huella>]
//	colabide quarantine list | release <nombre> | delete <nombre> | scan <nombre>
//	colabide open [carpeta]
//	colabide ext list | install <carpeta> | remove <id>
//	colabide mcp serve | install [claude|opencode|all] | list | tools <srv> | call <srv> <tool> [json]
//	colabide call stats | relay auto|off|<huella>   (llamada en curso de la ventana)
//	colabide completion bash|zsh|fish   (source <(colabide completion bash))
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"colabide/go/ipc"
)

const usage = `uso: colabide [-instance nombre] <comando>

  status                                  estado de este nodo
  peers                                   pares vistos en la red local
  room create [carpeta] [-auto]           crea una sala (-auto: admite sin preguntar)
  room join <id> <host:puerto> <huella>   pide entrar en una sala
  room requests                           solicitudes de entrada pendientes
  room approve <request_id> [perm,...]    admite (permisos por defecto si no se dan)
  room deny <request_id>                  rechaza
  room guests                             invitados y sus permisos
  room perms <huella> <perm,...|none>     cambia permisos (se firma y se envía al invitado)
  room kick <huella>                      expulsa
  send <ruta> [<host:puerto> <huella>]    envía un archivo (por defecto, al anfitrión)
  quarantine list|release|delete|scan     gestiona la cuarentena
  open [carpeta]                          abre la interfaz
  ext list                                extensiones instaladas
  ext install <carpeta|.zip|URL https>    instala (o actualiza) una extensión con extension.toml
  ext remove <id>                         desinstala
  mcp serve|install|list|tools|call       MCP: ColabIDE para Claude Code/opencode y servidores heredados
  call stats                              llamada en curso: micro, altavoz, cámara, red y SFU (JSON)
  call relay auto|off|<huella>            anfitrión: quién reenvía la llamada (relevo)

permisos: read write execute terminal git.commit git.push git.pull chat audio video file.send file.receive
`

func main() {
	home, _ := os.UserHomeDir()
	instance := flag.String("instance", orDefault(testEnv("COLABIDE_INSTANCE"), "default"), "instancia de colabide-go")
	flag.Usage = func() { fmt.Fprint(os.Stderr, usage) }
	flag.Parse()
	args := flag.Args()
	if len(args) == 0 {
		flag.Usage()
		os.Exit(2)
	}
	sock := filepath.Join(home, ".colabide", *instance, "ui.sock")
	if err := run(sock, *instance, args); err != nil {
		fmt.Fprintln(os.Stderr, "error:", err)
		os.Exit(1)
	}
}

func run(sock, instance string, args []string) error {
	if args[0] == "open" {
		return openUI(instance, args[1:])
	}
	if args[0] == "mcp" {
		return runMCP(sock, instance, args[1:])
	}
	if args[0] == "call" {
		if !pruebasOn {
			return errors.New("las estadísticas de la llamada sólo están en las compilaciones de pruebas")
		}
		cmd := "stats"
		if len(args) > 2 && args[1] == "relay" {
			cmd = "relay " + args[2]
		}
		return callDebug(filepath.Dir(sock), cmd)
	}
	if args[0] == "completion" {
		sh := ""
		if len(args) > 1 {
			sh = args[1]
		}
		s, err := completionScript(sh)
		if err != nil {
			return err
		}
		fmt.Print(s)
		return nil
	}
	if args[0] == "__complete" && len(args) > 1 {
		return completeDynamic(sock, args[1])
	}
	c, err := ipc.Dial(sock)
	if err != nil {
		return fmt.Errorf("%w\n¿está arrancado colabide-go -instance %s?", err, instance)
	}
	defer c.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()
	call := func(method string, params any) error {
		var out json.RawMessage
		if err := c.Call(ctx, method, params, &out); err != nil {
			return err
		}
		return printJSON(out)
	}
	need := func(n int) error {
		if len(args) < n {
			return errors.New("faltan argumentos (colabide -h)")
		}
		return nil
	}

	switch args[0] {
	case "status", "peers":
		return call(args[0], map[string]any{})
	case "send":
		if err := need(2); err != nil {
			return err
		}
		path, err := filepath.Abs(args[1])
		if err != nil {
			return err
		}
		params := map[string]string{"path": path}
		if len(args) >= 4 {
			params["addr"], params["fingerprint"] = args[2], args[3]
		}
		var res struct {
			TransferID string `json:"transfer_id"`
		}
		if err := c.Call(ctx, "transfer.send", params, &res); err != nil {
			return err
		}
		fmt.Println("transferencia", res.TransferID)
		return waitTransfer(ctx, c, res.TransferID)
	case "room":
		if err := need(2); err != nil {
			return err
		}
		switch args[1] {
		case "create":
			fs := flag.NewFlagSet("room create", flag.ExitOnError)
			auto := fs.Bool("auto", false, "admitir invitados sin preguntar")
			_ = fs.Parse(args[2:])
			folder := "."
			if fs.NArg() > 0 {
				folder = fs.Arg(0)
			}
			abs, _ := filepath.Abs(folder)
			return call("room.create", map[string]any{"folder": abs, "auto_approve": *auto})
		case "invite":
			// Enlace colabide://join/… para mandar por chat o correo (LAN + internet).
			return call("room.invite", map[string]any{"lan_only": len(args) > 2 && args[2] == "-lan"})
		case "join":
			if len(args) == 3 {
				fmt.Fprintln(os.Stderr, "esperando a que el anfitrión acepte…")
				return call("room.join", map[string]string{"invite": args[2]})
			}
			if err := need(5); err != nil {
				return err
			}
			fmt.Fprintln(os.Stderr, "esperando a que el anfitrión acepte…")
			return call("room.join", map[string]string{"id": args[2], "addr": args[3], "fingerprint": args[4]})
		case "requests", "guests":
			return call("room."+args[1], map[string]any{})
		case "approve", "deny":
			if err := need(3); err != nil {
				return err
			}
			p := map[string]any{"request_id": args[2], "accept": args[1] == "approve"}
			if len(args) >= 4 {
				p["perms"] = strings.Split(args[3], ",")
			}
			return call("room.approve", p)
		case "perms":
			if err := need(4); err != nil {
				return err
			}
			return call("room.set_perms", map[string]any{"fingerprint": args[2], "perms": strings.Split(args[3], ",")})
		case "kick":
			if err := need(3); err != nil {
				return err
			}
			return call("room.kick", map[string]string{"fingerprint": args[2]})
		}
	case "ext":
		if err := need(2); err != nil {
			return err
		}
		switch args[1] {
		case "list":
			return call("ext.list", map[string]any{})
		case "install":
			if err := need(3); err != nil {
				return err
			}
			dir := args[2]
			if l := strings.ToLower(dir); !strings.HasPrefix(l, "https://") && !strings.HasPrefix(l, "http://") {
				abs, err := filepath.Abs(dir)
				if err != nil {
					return err
				}
				dir = abs
			}
			return call("ext.install", map[string]string{"dir": dir})
		case "remove":
			if err := need(3); err != nil {
				return err
			}
			return call("ext.remove", map[string]string{"id": args[2]})
		}
	case "quarantine":
		if err := need(2); err != nil {
			return err
		}
		if args[1] == "list" {
			return call("quarantine.list", map[string]any{})
		}
		if err := need(3); err != nil {
			return err
		}
		switch args[1] {
		case "release", "delete", "scan":
			return call("quarantine."+args[1], map[string]string{"name": args[2]})
		}
	}
	return fmt.Errorf("comando desconocido: %s (colabide -h)", strings.Join(args, " "))
}

// waitTransfer muestra el progreso de un envío hasta que termina.
func waitTransfer(ctx context.Context, c *ipc.Client, id string) error {
	for {
		select {
		case n, ok := <-c.Notes:
			if !ok {
				return errors.New("se cerró la conexión con colabide-go")
			}
			var p struct {
				TransferID string `json:"transfer_id"`
				Bytes      uint64 `json:"bytes"`
				Total      uint64 `json:"total"`
				Error      string `json:"error"`
			}
			if json.Unmarshal(n.Params, &p) != nil || p.TransferID != id {
				continue
			}
			switch n.Method {
			case "transfer_progress":
				if p.Total > 0 {
					fmt.Fprintf(os.Stderr, "\r%5.1f %%  %d / %d bytes", float64(p.Bytes)*100/float64(p.Total), p.Bytes, p.Total)
				}
			case "transfer_completed":
				fmt.Fprintln(os.Stderr, "\nenviado")
				return nil
			case "transfer_failed":
				fmt.Fprintln(os.Stderr)
				return errors.New(p.Error)
			}
		case <-ctx.Done():
			return errors.New("tiempo agotado esperando el final del envío")
		}
	}
}

func printJSON(raw json.RawMessage) error {
	var v any
	if err := json.Unmarshal(raw, &v); err != nil {
		fmt.Println(string(raw))
		return nil
	}
	b, _ := json.MarshalIndent(v, "", "  ")
	fmt.Println(string(b))
	return nil
}

// openUI lanza colabide-ui en `dir` conectada a la instancia indicada.
func openUI(instance string, args []string) error {
	dir := "."
	if len(args) > 0 {
		dir = args[0]
	}
	// Versión final: sólo la UI instalada junto a este ejecutable (nada del PATH: nadie puede
	// colar otro programa con ese nombre).
	bin := ""
	if exe, err := os.Executable(); err == nil {
		if real, err := filepath.EvalSymlinks(exe); err == nil {
			if c := filepath.Join(filepath.Dir(real), "colabide-ui"); fileExists(c) {
				bin = c
			}
		}
	}
	if bin == "" && pruebasOn {
		bin, _ = exec.LookPath("colabide-ui")
	}
	if bin == "" && pruebasOn {
		exe, _ := os.Executable()
		// Durante el desarrollo: <repo>/go/colabide-go/... → <repo>/target/release/colabide-ui
		for _, cand := range []string{
			filepath.Join(filepath.Dir(exe), "colabide-ui"),
			filepath.Join(filepath.Dir(exe), "..", "..", "target", "release", "colabide-ui"),
		} {
			if _, err := os.Stat(cand); err == nil {
				bin = cand
				break
			}
		}
	}
	if bin == "" {
		return errors.New("no encuentro colabide-ui junto a este programa: reinstala ColabIDE")
	}
	cmd := exec.Command(bin)
	cmd.Dir = dir
	if pruebasOn {
		cmd.Env = append(os.Environ(), "COLABIDE_INSTANCE="+instance)
	}
	if err := cmd.Start(); err != nil {
		return err
	}
	return cmd.Process.Release()
}

// callDebug habla con el socket de depuración que abre la ventana al entrar en una llamada:
// "stats" (estadísticas en JSON) o "relay auto|off|<huella>" (quién reenvía; sólo el anfitrión).
func callDebug(dir, cmd string) error {
	c, err := net.DialTimeout("unix", filepath.Join(dir, "call-debug.sock"), 2*time.Second)
	if err != nil {
		return fmt.Errorf("la ventana no tiene ninguna llamada abierta (%v)", err)
	}
	defer c.Close()
	_ = c.SetDeadline(time.Now().Add(5 * time.Second))
	if _, err := io.WriteString(c, cmd+"\n"); err != nil {
		return err
	}
	_, err = io.Copy(os.Stdout, c)
	return err
}

func orDefault(v, def string) string {
	if v == "" {
		return def
	}
	return v
}

func fileExists(p string) bool {
	st, err := os.Stat(p)
	return err == nil && !st.IsDir()
}
