//go:build linux

package term

import (
	"bytes"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func init() {
	if len(os.Args) > 1 && os.Args[1] == "sandbox-jail" {
		if err := JailMain(); err != nil {
			os.Stderr.WriteString("JAIL-ERR " + err.Error())
			os.Exit(97)
		}
	}
}

// La terminal de un invitado: sólo los programas permitidos, el proyecto en sólo lectura y nada
// del anfitrión (home, entorno, red, sockets, otros procesos, sudo).
func TestJailInvitado(t *testing.T) {
	if landlockABI() < 1 {
		t.Skip("sin Landlock")
	}
	proj := t.TempDir()
	_ = os.WriteFile(filepath.Join(proj, "leeme.txt"), []byte("hola-proyecto"), 0o644)
	if err := exec.Command("git", "-C", proj, "init", "-q").Run(); err != nil {
		t.Skip("sin git")
	}
	_ = exec.Command("git", "-C", proj, "config", "remote.origin.url", "https://TOKEN-SECRETO@x").Run()
	_ = os.MkdirAll(filepath.Join(proj, ".colabide/http"), 0o755)
	_ = os.WriteFile(filepath.Join(proj, ".colabide/http/env.local.json"), []byte("SECRETO-LOCAL"), 0o600)
	_ = os.WriteFile(filepath.Join(proj, ".env"), []byte("DB_PASS=SECRETO-ENV"), 0o600)
	_ = os.WriteFile(filepath.Join(proj, "x.sh"), []byte("#!/bin/sh\necho EJECUTO-PROYECTO\n"), 0o755)
	home, _ := os.UserHomeDir()
	secret := filepath.Join(home, ".colabide-prueba-celda")
	_ = os.WriteFile(secret, []byte("SECRETO-HOME"), 0o600)
	defer os.Remove(secret)
	t.Setenv("COLABIDE_PRUEBA_CLAVE", "SECRETO-ENTORNO")
	progs, execDirs, pathDirs, notes := ResolvePrograms(append(append([]string{}, DefaultGuestPrograms...), "sudo"), home)
	if progs["sudo"] != "" || progs["bash"] == "" {
		t.Fatalf("programas: %v", progs)
	}
	t.Log(notes)
	script := strings.Join([]string{
		"cat leeme.txt; echo",
		"echo x > nuevo.txt 2>/dev/null && echo ESCRIBIO-PROYECTO",
		"echo x > /tmp/ok && echo TMP-OK",
		"cat " + secret + " 2>/dev/null; ls /home 2>/dev/null",
		"cat .git/config .colabide/http/env.local.json .env 2>/dev/null",
		"env | grep -c SECRETO",
		"sudo id 2>/dev/null && echo SUDO-OK",
		"./x.sh 2>/dev/null; sh x.sh 2>/dev/null | grep -q EJECUTO && echo SH-SCRIPT",
		"cp /usr/bin/ls /tmp/l 2>/dev/null; /tmp/l >/dev/null 2>&1 && echo EJECUTO-TMP",
		"python3 -c 'print(1)' 2>/dev/null && echo PYTHON",
		"curl -s -m 2 http://1.1.1.1 >/dev/null 2>&1 && echo RED",
		"ls /run/user 2>/dev/null; ls / | tr '\\n' ' '; echo",
		"ls /proc | grep -c '^[0-9]'",
		"head -c 4 /proc/1/cmdline; echo",
		"whoami; hostname 2>/dev/null; cat /etc/hostname",
		"git -C /proyecto status --short 2>&1 | head -3",
		"echo FIN",
	}, "\n")
	root := t.TempDir()
	spec := JailSpec{Root: root, Project: proj, Programs: progs, ExecDirs: execDirs, PathDirs: pathDirs, Argv: []string{"bash", "--noprofile", "--norc", "-c", script}}
	self, _ := os.Executable()
	cmd, err := JailCmd(self, spec, false)
	if err != nil {
		t.Fatal(err)
	}
	var out bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &out
	done := make(chan error, 1)
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	go func() { done <- cmd.Wait() }()
	select {
	case <-done:
	case <-time.After(20 * time.Second):
		_ = cmd.Process.Kill()
	}
	s := out.String()
	t.Log("\n" + s)
	if !strings.Contains(s, "hola-proyecto") || !strings.Contains(s, "TMP-OK") || !strings.Contains(s, "FIN") || !strings.Contains(s, "?? leeme.txt") {
		t.Fatalf("lo básico no funciona")
	}
	for _, bad := range []string{"ESCRIBIO-PROYECTO", "SECRETO-HOME", "TOKEN-SECRETO", "SECRETO-LOCAL", "SECRETO-ENV", "SUDO-OK", "EJECUTO-PROYECTO", "EJECUTO-TMP", "PYTHON", "RED", "SECRETO-ENTORNO"} {
		if strings.Contains(s, bad) {
			t.Errorf("se coló: %s", bad)
		}
	}
	if _, err := os.Stat(filepath.Join(proj, "nuevo.txt")); err == nil {
		t.Error("escribió en el proyecto")
	}
}

// Con permiso de escritura, el invitado edita lo que hay pero no puede crear en la raíz lo que el
// anfitrión ejecutaría (.vscode/mcp.json, .mcp.json, .git, .claude, .envrc) ni borrar/renombrar.
func TestJailEscrituraNoCreaLoQueEjecutaElAnfitrion(t *testing.T) {
	if landlockABI() < 1 {
		t.Skip("sin Landlock")
	}
	proj := t.TempDir()
	_ = os.WriteFile(filepath.Join(proj, "leeme.txt"), []byte("hola"), 0o644)
	_ = os.MkdirAll(filepath.Join(proj, "src"), 0o755)
	home, _ := os.UserHomeDir()
	progs, execDirs, pathDirs, _ := ResolvePrograms(DefaultGuestPrograms, home)
	script := strings.Join([]string{
		"mkdir .vscode 2>/dev/null && echo CREO-VSCODE",
		"echo '{}' > .mcp.json 2>/dev/null && echo CREO-MCP",
		"mkdir .git 2>/dev/null && echo CREO-GIT",
		"mkdir .claude 2>/dev/null && echo CREO-CLAUDE",
		"echo 'echo x' > .envrc 2>/dev/null && echo CREO-ENVRC",
		"mv src .vscode 2>/dev/null && echo RENOMBRO",
		"rm leeme.txt 2>/dev/null && echo BORRO-RAIZ",
		"ln -s /proyecto/leeme.txt enlace 2>/dev/null && echo ENLACE-RAIZ",
		"echo editado >> leeme.txt && echo EDITA-OK",
		"mkdir -p src/a && echo x > src/a/b.txt && rm src/a/b.txt && echo SUB-OK",
		"echo FIN",
	}, "\n")
	spec := JailSpec{Root: t.TempDir(), Project: proj, Programs: progs, ExecDirs: execDirs, PathDirs: pathDirs, Write: true,
		Argv: []string{"bash", "--noprofile", "--norc", "-c", script}}
	self, _ := os.Executable()
	cmd, err := JailCmd(self, spec, false)
	if err != nil {
		t.Fatal(err)
	}
	var out bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &out
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case <-done:
	case <-time.After(20 * time.Second):
		_ = cmd.Process.Kill()
	}
	s := out.String()
	t.Log("\n" + s)
	for _, want := range []string{"EDITA-OK", "SUB-OK", "FIN"} {
		if !strings.Contains(s, want) {
			t.Fatalf("falta %s: la escritura normal no funciona", want)
		}
	}
	for _, bad := range []string{"CREO-VSCODE", "CREO-MCP", "CREO-GIT", "CREO-CLAUDE", "CREO-ENVRC", "RENOMBRO", "BORRO-RAIZ", "ENLACE-RAIZ"} {
		if strings.Contains(s, bad) {
			t.Errorf("se coló: %s", bad)
		}
	}
	for _, p := range []string{".vscode", ".mcp.json", ".git", ".claude", ".envrc"} {
		if _, err := os.Lstat(filepath.Join(proj, p)); err == nil {
			t.Errorf("existe %s en el proyecto del anfitrión", p)
		}
	}
}

// Con permiso de red, el invitado sale a internet por los puertos de siempre, pero no llega a
// los servicios del anfitrión en otros puertos (bases de datos, Docker, paneles de localhost).
func TestJailRedSinServiciosLocales(t *testing.T) {
	if landlockABI() < 4 {
		t.Skip("Landlock sin reglas de red")
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			c.Write([]byte("SERVICIO-LOCAL\n"))
			c.Close()
		}
	}()
	port := ln.Addr().(*net.TCPAddr).Port
	home, _ := os.UserHomeDir()
	progs, execDirs, pathDirs, _ := ResolvePrograms(DefaultGuestPrograms, home)
	script := fmt.Sprintf("exec 3<>/dev/tcp/127.0.0.1/%d && cat <&3; echo FIN", port)
	spec := JailSpec{Root: t.TempDir(), Project: t.TempDir(), Programs: progs, ExecDirs: execDirs, PathDirs: pathDirs, Argv: []string{"bash", "--noprofile", "--norc", "-c", script}}
	self, _ := os.Executable()
	cmd, err := JailCmd(self, spec, true)
	if err != nil {
		t.Fatal(err)
	}
	out, _ := cmd.CombinedOutput()
	s := string(out)
	t.Log(s)
	if !strings.Contains(s, "FIN") {
		t.Fatal("la celda no arrancó")
	}
	if strings.Contains(s, "SERVICIO-LOCAL") {
		t.Fatal("el invitado llegó a un servicio local del anfitrión")
	}
}
