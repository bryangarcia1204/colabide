package main

// Copia local del proyecto en el invitado (opcional): si el anfitrión tiene un
// remoto de red, el invitado lo clona con su propio git y sus propias
// credenciales (el anfitrión sólo le pasa la URL, sin usuario ni contraseña).
// La sesión, el repositorio "de verdad" y los commits siguen en el anfitrión;
// la copia sirve para compilar, ejecutar o tener el código a mano.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"
)

// cloneURLOK repite en Go la comprobación del core (el anfitrión podría no ser de fiar).
func cloneURLOK(u string) bool {
	if u == "" || strings.HasPrefix(u, "-") || strings.ContainsAny(u, " \t\n\r") {
		return false
	}
	l := strings.ToLower(u)
	for _, p := range []string{"https://", "http://", "ssh://", "git://"} {
		if strings.HasPrefix(l, p) {
			return true
		}
	}
	// usuario@host:ruta
	at, colon := strings.Index(u, "@"), strings.Index(u, ":")
	return !strings.Contains(u, "://") && colon > 1 && (at < 0 || at < colon) && !strings.Contains(u[:colon], "/")
}

func expandHome(p string) string {
	if p == "~" || strings.HasPrefix(p, "~/") {
		if h, err := os.UserHomeDir(); err == nil {
			return filepath.Join(h, strings.TrimPrefix(p, "~"))
		}
	}
	return p
}

func (a *App) ipcRoomClone(ctx context.Context, params json.RawMessage) (any, error) {
	var p struct {
		Dest string `json:"dest"`
	}
	if err := json.Unmarshal(params, &p); err != nil {
		return nil, err
	}
	if _, err := a.rooms.Joined(); err != nil {
		return nil, errors.New("sólo un invitado clona el proyecto del anfitrión")
	}
	dest := filepath.Clean(expandHome(strings.TrimSpace(p.Dest)))
	if !filepath.IsAbs(dest) {
		return nil, errors.New("la carpeta de destino tiene que ser una ruta completa")
	}
	if entries, err := os.ReadDir(dest); err == nil && len(entries) > 0 {
		return nil, fmt.Errorf("%s ya existe y no está vacía", dest)
	}
	raw, err := a.core.Doc(map[string]any{"op": "git", "method": "remote"})
	if err != nil {
		return nil, err
	}
	var rem struct {
		URL    string `json:"url"`
		Branch string `json:"branch"`
	}
	if err := json.Unmarshal(raw, &rem); err != nil {
		return nil, err
	}
	if !cloneURLOK(rem.URL) {
		return nil, fmt.Errorf("remoto no válido para clonar: %q", rem.URL)
	}
	args := []string{"-c", "protocol.file.allow=never", "clone", "--quiet"}
	if rem.Branch != "" && rem.Branch != "HEAD" && !strings.HasPrefix(rem.Branch, "-") {
		args = append(args, "--branch", rem.Branch)
	}
	args = append(args, "--", rem.URL, dest)
	go func() {
		// Puede tardar: fuera del IPC, con prioridad baja y sin preguntar contraseñas por terminal.
		cctx, cancel := context.WithTimeout(context.Background(), 30*time.Minute)
		defer cancel()
		name := "git"
		cargs := args
		if nice, err := exec.LookPath("nice"); err == nil {
			name, cargs = nice, append([]string{"-n", "10", "git"}, args...)
		}
		cmd := exec.CommandContext(cctx, name, cargs...)
		cmd.Env = append(os.Environ(), "GIT_TERMINAL_PROMPT=0", "GIT_ALLOW_PROTOCOL=https:http:ssh:git", "GCM_INTERACTIVE=never")
		out, err := cmd.CombinedOutput()
		res := map[string]any{"dest": dest, "url": rem.URL, "branch": rem.Branch}
		if err != nil {
			msg := strings.TrimSpace(string(out))
			if msg == "" {
				msg = err.Error()
			}
			if len(msg) > 400 {
				msg = msg[len(msg)-400:]
			}
			res["error"] = msg
		}
		a.notify("clone_done", res)
	}()
	return map[string]any{"started": true, "url": rem.URL, "dest": dest, "branch": rem.Branch}, nil
}
