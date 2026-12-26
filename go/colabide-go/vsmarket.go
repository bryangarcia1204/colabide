package main

// Gestor de extensiones al estilo VS Code: activar/desactivar, ficha (README) y la tienda
// Open VSX (buscar e instalar .vsix). Lo descargado pasa por vsInstall como cualquier .vsix.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"

	"colabide/go/ipc"
)

const openVSX = "https://open-vsx.org"

var reVSXPart = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,80}$`)

func vsIconPath(dir, icon string) string {
	if icon == "" || strings.Contains(icon, "..") {
		return ""
	}
	p := filepath.Join(dir, icon)
	if st, err := os.Stat(p); err != nil || st.IsDir() || st.Size() > 2<<20 {
		return ""
	}
	return p
}

func (a *App) vsDisabledPath() string { return filepath.Join(a.dataDir, "vscode-disabled.json") }

func (a *App) vsDisabled() map[string]bool {
	out := map[string]bool{}
	b, err := os.ReadFile(a.vsDisabledPath())
	if err != nil {
		return out
	}
	var ids []string
	_ = json.Unmarshal(b, &ids)
	for _, id := range ids {
		out[id] = true
	}
	return out
}

func (a *App) vsSetDisabled(id string, off bool) error {
	m := a.vsDisabled()
	if off {
		m[id] = true
	} else {
		delete(m, id)
	}
	ids := make([]string, 0, len(m))
	for k := range m {
		ids = append(ids, k)
	}
	sort.Strings(ids)
	b, _ := json.MarshalIndent(ids, "", "  ")
	return os.WriteFile(a.vsDisabledPath(), b, 0o600)
}

type vsMarketExt struct {
	ID          string `json:"id"`
	Name        string `json:"name"`
	Publisher   string `json:"publisher"`
	Version     string `json:"version"`
	Description string `json:"description"`
	Downloads   int64  `json:"downloads"`
	Installed   bool   `json:"installed"`
}

var vsxHTTP = &http.Client{Timeout: 60 * time.Second}

func vsxGet(ctx context.Context, u string, max int64) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", "ColabIDE")
	res, err := vsxHTTP.Do(req)
	if err != nil {
		return nil, fmt.Errorf("no hay conexión con Open VSX: %w", err)
	}
	defer res.Body.Close()
	if res.StatusCode == http.StatusNotFound {
		return nil, errors.New("Open VSX no la tiene")
	}
	if res.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("Open VSX respondió %s", res.Status)
	}
	b, err := io.ReadAll(io.LimitReader(res.Body, max+1))
	if err != nil {
		return nil, err
	}
	if int64(len(b)) > max {
		return nil, errors.New("demasiado grande")
	}
	return b, nil
}

func (a *App) vsxSearch(ctx context.Context, q string) ([]vsMarketExt, error) {
	u := openVSX + "/api/-/search?size=30&sortBy=relevance&query=" + url.QueryEscape(q)
	b, err := vsxGet(ctx, u, 4<<20)
	if err != nil {
		return nil, err
	}
	var r struct {
		Extensions []struct {
			Namespace     string `json:"namespace"`
			Name          string `json:"name"`
			DisplayName   string `json:"displayName"`
			Version       string `json:"version"`
			Description   string `json:"description"`
			DownloadCount int64  `json:"downloadCount"`
		} `json:"extensions"`
	}
	if err := json.Unmarshal(b, &r); err != nil {
		return nil, err
	}
	inst, _ := a.vsInstalled()
	have := map[string]bool{}
	for _, e := range inst {
		have[strings.ToLower(e.ID)] = true
	}
	out := []vsMarketExt{}
	for _, e := range r.Extensions {
		id := e.Namespace + "." + e.Name
		name := e.DisplayName
		if name == "" {
			name = e.Name
		}
		out = append(out, vsMarketExt{ID: id, Name: name, Publisher: e.Namespace, Version: e.Version, Description: e.Description, Downloads: e.DownloadCount, Installed: have[strings.ToLower(id)]})
	}
	return out, nil
}

// vsxLatest: ficha de Open VSX de la última versión (enlaces de descarga y README).
func vsxLatest(ctx context.Context, id string) (map[string]any, error) {
	ns, name, ok := strings.Cut(id, ".")
	if !ok || !reVSXPart.MatchString(ns) || !reVSXPart.MatchString(name) {
		return nil, errors.New("id de extensión no válido (editor.nombre)")
	}
	b, err := vsxGet(ctx, openVSX+"/api/"+url.PathEscape(ns)+"/"+url.PathEscape(name)+"/latest", 4<<20)
	if err != nil {
		return nil, err
	}
	var m map[string]any
	return m, json.Unmarshal(b, &m)
}

// La descarga sólo desde Open VSX (o su almacén), siempre https.
func vsxTrusted(u string) bool {
	p, err := url.Parse(u)
	if err != nil || p.Scheme != "https" {
		return false
	}
	h := strings.ToLower(p.Hostname())
	return h == "open-vsx.org" || strings.HasSuffix(h, ".open-vsx.org") || h == "openvsxorg.blob.core.windows.net"
}

func (a *App) vsxMarketInstall(ctx context.Context, id string) (vsExt, error) {
	m, err := vsxLatest(ctx, id)
	if err != nil {
		return vsExt{}, err
	}
	files, _ := m["files"].(map[string]any)
	dl, _ := files["download"].(string)
	if !vsxTrusted(dl) {
		return vsExt{}, errors.New("enlace de descarga no fiable")
	}
	b, err := vsxGet(ctx, dl, 300<<20)
	if err != nil {
		return vsExt{}, err
	}
	tmp, err := os.CreateTemp(a.dataDir, ".descarga-*.vsix")
	if err != nil {
		return vsExt{}, err
	}
	defer os.Remove(tmp.Name())
	if _, err := tmp.Write(b); err != nil {
		tmp.Close()
		return vsExt{}, err
	}
	tmp.Close()
	a.vsStop()
	// El host real no se para aquí: vsInstall decide (si la extensión está activa, la nueva
	// espera a «Reiniciar extensiones»; si no, reinicia el host).
	return a.vsInstall(tmp.Name())
}

// vsReadme: README de una instalada o de las de VS Code (300 KB como mucho).
func vsReadme(dir string) string {
	entries, _ := os.ReadDir(dir)
	for _, e := range entries {
		n := strings.ToLower(e.Name())
		if n == "readme.md" || n == "readme" || n == "readme.txt" {
			f, err := os.Open(filepath.Join(dir, e.Name()))
			if err != nil {
				return ""
			}
			defer f.Close()
			b, _ := io.ReadAll(io.LimitReader(f, 300<<10))
			return string(b)
		}
	}
	return ""
}

func (a *App) registerVSMarket() {
	h := a.srv.Handle
	type idReq struct {
		ID string `json:"id"`
		On bool   `json:"on"`
	}
	h("vscode.enable", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[idReq](raw)
		if err != nil || p.ID == "" {
			return nil, errors.New("falta la extensión")
		}
		if err := a.vsSetDisabled(p.ID, !p.On); err != nil {
			return nil, err
		}
		// Se reinicia el host: lo desactivado deja de cargarse (lo activado arranca al abrir un archivo).
		a.vsStop()
		a.vsxStop()
		a.notify("vscode_changed", map[string]any{})
		return map[string]any{"id": p.ID, "on": p.On}, nil
	})
	// «Reiniciar extensiones» del gestor: para el host, aplica las actualizaciones pendientes
	// y lo vuelve a arrancar.
	h("vscode.restart", func(context.Context, json.RawMessage) (any, error) {
		return a.vsxRestart(), nil
	})
	// La UI enseña otro archivo en el editor (cambio de pestaña).
	h("vscode.active", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Path string `json:"path"`
		}](raw)
		if err != nil {
			return nil, err
		}
		a.vsxSetActive(p.Path)
		return map[string]any{}, nil
	})
	h("vscode.details", func(ctx context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[idReq](raw)
		if err != nil || p.ID == "" {
			return nil, errors.New("falta la extensión")
		}
		inst, _ := a.vsInstalled()
		for _, list := range [][]vsExt{inst, vsAvailable()} {
			for _, e := range list {
				if strings.EqualFold(e.ID, p.ID) {
					return map[string]any{"ext": e, "readme": vsReadme(e.Dir), "source": "local"}, nil
				}
			}
		}
		// En la tienda: su README de Open VSX.
		m, err := vsxLatest(ctx, p.ID)
		if err != nil {
			return nil, err
		}
		files, _ := m["files"].(map[string]any)
		readme := ""
		if u, _ := files["readme"].(string); vsxTrusted(u) {
			if b, err := vsxGet(ctx, u, 300<<10); err == nil {
				readme = string(b)
			}
		}
		name, _ := m["displayName"].(string)
		if name == "" {
			name, _ = m["name"].(string)
		}
		ver, _ := m["version"].(string)
		desc, _ := m["description"].(string)
		pub, _ := m["namespace"].(string)
		return map[string]any{"ext": vsExt{ID: p.ID, Name: name, Version: ver, Description: desc, Publisher: pub}, "readme": readme, "source": "openvsx"}, nil
	})
	h("vscode.search", func(ctx context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			Query string `json:"query"`
		}](raw)
		if err != nil {
			return nil, err
		}
		q := strings.TrimSpace(p.Query)
		if q == "" {
			return map[string]any{"results": []vsMarketExt{}}, nil
		}
		res, err := a.vsxSearch(ctx, q)
		if err != nil {
			return nil, err
		}
		return map[string]any{"results": res, "query": q}, nil
	})
	h("vscode.market_install", func(ctx context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[idReq](raw)
		if err != nil || p.ID == "" {
			return nil, errors.New("falta la extensión")
		}
		e, err := a.vsxMarketInstall(ctx, p.ID)
		if err != nil {
			return nil, err
		}
		a.notify("vscode_changed", map[string]any{})
		return e, nil
	})
}
