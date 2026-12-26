package main

// Política de la terminal de los invitados: la decide el anfitrión, por proyecto, y se guarda
// en SU carpeta de datos (fuera del proyecto: un invitado con permiso write no puede tocarla).
//
// Por defecto: sólo órdenes de lectura y programas inofensivos (term.DefaultGuestPrograms), el
// proyecto en sólo lectura y sin ejecutar nada suyo, sin red, sin nada fuera del proyecto. sudo,
// su, pkexec… no existen dentro y, aunque existieran, no_new_privs los deja sin efecto.

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"

	"colabide/go/session"
	"colabide/go/term"
)

type termPolicy struct {
	Programs []string `json:"programs"`  // programas que pueden ejecutar
	Write    bool     `json:"write"`     // escribir en el proyecto (además, el invitado necesita write)
	Exec     bool     `json:"exec"`      // ejecutar programas/scripts del proyecto (además, execute)
	Net      bool     `json:"net"`       // red dentro de la terminal (además, net)
	ReadDirs []string `json:"read_dirs"` // carpetas de fuera del proyecto que pueden ver (sólo lectura)
}

var termPolMu sync.Mutex

func (a *App) termPolicyFile() string { return filepath.Join(a.dataDir, "terminal-invitados.json") }

func defaultTermPolicy() termPolicy {
	return termPolicy{Programs: append([]string(nil), term.DefaultGuestPrograms...)}
}

func (a *App) termPolicy(folder string) termPolicy {
	termPolMu.Lock()
	defer termPolMu.Unlock()
	var all map[string]termPolicy
	if b, err := os.ReadFile(a.termPolicyFile()); err == nil {
		_ = json.Unmarshal(b, &all)
	}
	if p, ok := all[folder]; ok {
		return p
	}
	return defaultTermPolicy()
}

func (a *App) setTermPolicy(folder string, p termPolicy) error {
	if folder == "" {
		return errors.New("no hay proyecto abierto")
	}
	// Normalizar: nombres válidos, sin repetir; carpetas absolutas, existentes, nunca el home
	// entero ni la raíz, ni la carpeta de datos de ColabIDE (claves, identidad).
	seen := map[string]bool{}
	progs := []string{}
	for _, n := range p.Programs {
		n = strings.TrimSpace(n)
		if n != "" && !seen[n] {
			seen[n] = true
			progs = append(progs, n)
		}
	}
	sort.Strings(progs)
	p.Programs = progs
	home, _ := os.UserHomeDir()
	dirs := []string{}
	for _, d := range p.ReadDirs {
		d = filepath.Clean(strings.TrimSpace(d))
		real, err := filepath.EvalSymlinks(d)
		if err != nil || !filepath.IsAbs(d) {
			return errors.New("carpeta no válida: " + d)
		}
		if real == "/" || real == home || real == filepath.Dir(home) || inside(a.dataDir, real) || inside(real, a.dataDir) ||
			inside(filepath.Join(home, ".ssh"), real) || inside(real, filepath.Join(home, ".ssh")) || inside(real, filepath.Join(home, ".gnupg")) {
			return errors.New("esa carpeta no se puede compartir con la terminal de un invitado: " + d)
		}
		dirs = append(dirs, real)
	}
	p.ReadDirs = dirs
	termPolMu.Lock()
	defer termPolMu.Unlock()
	all := map[string]termPolicy{}
	if b, err := os.ReadFile(a.termPolicyFile()); err == nil {
		_ = json.Unmarshal(b, &all)
	}
	all[folder] = p
	b, _ := json.MarshalIndent(all, "", "  ")
	tmp := a.termPolicyFile() + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, a.termPolicyFile())
}

// guestTermCmd: la orden que abre la terminal (o la orden suelta) de un invitado, en la cárcel.
func (a *App) guestTermCmd(dir string, perms session.Permission, argv []string) (*exec.Cmd, func(), error) {
	self, err := os.Executable()
	if err != nil {
		return nil, nil, err
	}
	if perms&session.PermRead == 0 {
		return nil, nil, errors.New("sin el permiso read no hay terminal: no podrías ver el proyecto")
	}
	pol := a.termPolicy(dir)
	home, _ := os.UserHomeDir()
	progs, execDirs, pathDirs, _ := term.ResolvePrograms(pol.Programs, home)
	root, err := os.MkdirTemp("", "colabide-celda-")
	if err != nil {
		return nil, nil, err
	}
	spec := term.JailSpec{
		Root:     root,
		Project:  dir,
		Write:    pol.Write && perms&session.PermWrite != 0,
		Exec:     pol.Exec && perms&session.PermExecute != 0,
		Programs: progs,
		ExecDirs: execDirs,
		ReadDirs: pol.ReadDirs,
		PathDirs: pathDirs,
		Argv:     argv,
		Lang:     os.Getenv("LANG"),
	}
	cmd, err := term.JailCmd(self, spec, pol.Net && perms&session.PermNet != 0)
	if err != nil {
		os.Remove(root)
		return nil, nil, err
	}
	return cmd, func() { os.Remove(root) }, nil
}

func (a *App) registerTermPolicy() {
	h := a.srv.Handle
	h("term.policy", func(_ context.Context, _ json.RawMessage) (any, error) {
		dir := a.projectFolder()
		p := a.termPolicy(dir)
		home, _ := os.UserHomeDir()
		_, _, _, notes := term.ResolvePrograms(p.Programs, home)
		return map[string]any{"policy": p, "notes": notes, "defaults": term.DefaultGuestPrograms, "folder": dir}, nil
	})
	h("term.policy.set", func(_ context.Context, raw json.RawMessage) (any, error) {
		if _, ok := a.remoteRoom(); ok {
			return nil, errors.New("sólo el anfitrión decide la terminal de los invitados")
		}
		var p termPolicy
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		if err := a.setTermPolicy(a.projectFolder(), p); err != nil {
			return nil, err
		}
		home, _ := os.UserHomeDir()
		_, _, _, notes := term.ResolvePrograms(p.Programs, home)
		return map[string]any{"notes": notes}, nil
	})
}
