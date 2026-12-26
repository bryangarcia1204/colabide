package main

// Vistas web de las extensiones de VS Code: el puente las manda a la UI (que las pinta con
// WebKit) y la UI devuelve los mensajes de la página, los cierres y lo que hay que abrir.

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"time"

	"colabide/go/exthost"
	"colabide/go/ipc"
)

func (b *vsxBridge) Webview(ev exthost.WebviewEvent) {
	b.a.notify("vscode_webview", ev)
}

// vsxMainReady: el host real con su hilo principal (arrancándolo si hace falta).
func (a *App) vsxMainReady() (*exthost.Main, error) {
	if vsxRuntime() == "" {
		return nil, errors.New("falta el runtime de extensiones de VS Code")
	}
	a.vsxEnsure()
	for i := 0; i < 300; i++ {
		if h := a.vsxHost(); h != nil && h.M != nil {
			return h.M, nil
		}
		vsx.mu.Lock()
		busy := vsx.starting
		vsx.mu.Unlock()
		if !busy && i > 10 {
			break
		}
		time.Sleep(100 * time.Millisecond)
	}
	return nil, errors.New("el host de extensiones no arrancó")
}

// projectPath: ruta de un archivo del proyecto abierto (relativa), sin salirse de él.
func (a *App) projectPath(rel string) (string, error) {
	root := a.projectFolder()
	if root == "" {
		return "", errors.New("abre una carpeta para usar los editores de las extensiones")
	}
	p := filepath.Join(root, filepath.Clean("/"+rel))
	if filepath.IsAbs(rel) {
		// Absoluta: vale sólo si (ya resueltos los enlaces) cae dentro del proyecto.
		r, err1 := filepath.EvalSymlinks(root)
		q, err2 := filepath.EvalSymlinks(filepath.Clean(rel))
		if err1 != nil || err2 != nil {
			return "", errors.New("no encuentro el archivo " + rel)
		}
		if q != r && !strings.HasPrefix(q, r+string(filepath.Separator)) {
			return "", errors.New("el archivo está fuera del proyecto")
		}
		p = q
	}
	if st, err := os.Stat(p); err != nil || st.IsDir() {
		return "", errors.New("no encuentro el archivo " + rel)
	}
	return p, nil
}

func (a *App) registerVSWebviews() {
	h := a.srv.Handle
	type req struct {
		Handle   string   `json:"handle"`
		Message  string   `json:"message"`
		Buffers  []string `json:"buffers"`
		Path     string   `json:"path"`
		ViewType string   `json:"view_type"`
		Title    string   `json:"title"`
		Href     string   `json:"href"`
		Visible  bool     `json:"visible"`
	}
	h("vscode.webview_msg", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		total := len(p.Message)
		bufs := make([][]byte, 0, len(p.Buffers))
		for _, s := range p.Buffers {
			b, err := base64.StdEncoding.DecodeString(s)
			if err != nil {
				return nil, errors.New("buffer no válido")
			}
			total += len(b)
			bufs = append(bufs, b)
		}
		if total > 256<<20 {
			return nil, errors.New("mensaje demasiado grande")
		}
		if h := a.vsxHost(); h != nil && h.M != nil {
			h.M.WebviewMessage(p.Handle, p.Message, bufs)
		}
		return map[string]any{}, nil
	})
	h("vscode.webview_closed", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		if h := a.vsxHost(); h != nil && h.M != nil {
			h.M.WebviewClosed(p.Handle)
		}
		return map[string]any{}, nil
	})
	// Enlace «command:» pulsado en una vista web (la vista decide si lo permite).
	h("vscode.webview_command", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		h := a.vsxHost()
		if h == nil || h.M == nil {
			return nil, errors.New("el host de extensiones no está en marcha")
		}
		res, err := h.M.WebviewCommand(p.Handle, p.Href)
		if err != nil {
			return nil, err
		}
		return map[string]any{"result": res}, nil
	})
	// La UI destruyó (oculta) o recreó una vista web sin retainContextWhenHidden.
	h("vscode.webview_visible", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		if h := a.vsxHost(); h != nil && h.M != nil {
			h.M.WebviewVisible(p.Handle, p.Visible)
		}
		return map[string]any{}, nil
	})
	h("vscode.open_custom", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		path, err := a.projectPath(p.Path)
		if err != nil {
			return nil, err
		}
		m, err := a.vsxMainReady()
		if err != nil {
			return nil, err
		}
		rel := filepath.Clean(p.Path)
		if filepath.IsAbs(p.Path) {
			root, _ := filepath.EvalSymlinks(a.projectFolder())
			if r, err := filepath.Rel(root, path); err == nil {
				rel = r
			}
		}
		if err := m.OpenCustomEditor(path, rel, p.ViewType); err != nil {
			return nil, err
		}
		return map[string]any{"path": p.Path, "view_type": p.ViewType}, nil
	})
	h("vscode.resolve_view", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		m, err := a.vsxMainReady()
		if err != nil {
			return nil, err
		}
		hd, err := m.ResolveView(p.ViewType, p.Title)
		if err != nil {
			return nil, err
		}
		return map[string]any{"handle": hd, "view_type": p.ViewType}, nil
	})
}
