package main

// Instalar extensiones desde un .zip o una URL (Ajustes → Extensiones y
// "colabide ext install <zip|url>"). Go trae zip y HTTP en la biblioteca
// estándar; el core sólo recibe la carpeta ya extraída y la valida como
// siempre (manifiesto, módulo WASM, tamaño).
//
// Defensas: sólo https (http sólo a localhost), 32 MB como mucho al
// descargar y al descomprimir, 2000 entradas, sin enlaces simbólicos ni rutas
// que salgan de la carpeta, y el .zip pasa antes por la verificación de
// archivos recibidos del core (zip slip, bombas, ejecutables dentro, …).

import (
	"archive/zip"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strings"
	"time"
)

const (
	extFetchMax   = 32 << 20
	extUnzipMax   = 32 << 20
	extZipEntries = 2000
)

// isExtArchive: ¿hay que descargar o descomprimir antes de instalar?
func isExtArchive(src string) bool {
	l := strings.ToLower(src)
	return strings.HasPrefix(l, "https://") || strings.HasPrefix(l, "http://") || strings.HasSuffix(l, ".zip")
}

// extSource deja la extensión en una carpeta temporal y devuelve dónde está
// extension.toml; cleanup borra lo temporal.
func extSource(ctx context.Context, src string, verify func(zipPath string) error) (dir string, cleanup func(), err error) {
	tmp, err := os.MkdirTemp("", "colabide-ext-")
	if err != nil {
		return "", nil, err
	}
	remove := func() { _ = os.RemoveAll(tmp) }
	defer func() {
		if err != nil {
			remove()
		}
	}()
	zipPath := src
	l := strings.ToLower(src)
	if strings.HasPrefix(l, "https://") || strings.HasPrefix(l, "http://") {
		zipPath = filepath.Join(tmp, "descarga.zip")
		if err = download(ctx, src, zipPath); err != nil {
			return "", nil, err
		}
	}
	if verify != nil {
		if err = verify(zipPath); err != nil {
			return "", nil, err
		}
	}
	out := filepath.Join(tmp, "ext")
	if err = unzipSafe(zipPath, out); err != nil {
		return "", nil, err
	}
	if dir, err = findManifest(out); err != nil {
		return "", nil, err
	}
	return dir, remove, nil
}

func download(ctx context.Context, raw, dest string) error {
	u, err := url.Parse(raw)
	if err != nil {
		return fmt.Errorf("URL no válida: %w", err)
	}
	if u.Scheme != "https" && !(u.Scheme == "http" && isLoopback(u.Hostname())) {
		return errors.New("sólo se descargan extensiones por https")
	}
	ctx, cancel := context.WithTimeout(ctx, 60*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
	if err != nil {
		return err
	}
	req.Header.Set("User-Agent", "colabide")
	client := &http.Client{CheckRedirect: func(r *http.Request, via []*http.Request) error {
		if len(via) >= 5 {
			return errors.New("demasiadas redirecciones")
		}
		if r.URL.Scheme != "https" && !(r.URL.Scheme == "http" && isLoopback(r.URL.Hostname())) {
			return errors.New("redirección a http: no se sigue")
		}
		return nil
	}}
	resp, err := client.Do(req)
	if err != nil {
		return fmt.Errorf("descarga: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("descarga: %s", resp.Status)
	}
	if resp.ContentLength > extFetchMax {
		return fmt.Errorf("la descarga ocupa %d MB (máx. %d)", resp.ContentLength>>20, extFetchMax>>20)
	}
	f, err := os.OpenFile(dest, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return err
	}
	n, err := io.Copy(f, io.LimitReader(resp.Body, extFetchMax+1))
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	if err != nil {
		return fmt.Errorf("descarga: %w", err)
	}
	if n > extFetchMax {
		return fmt.Errorf("la descarga pasa de %d MB", extFetchMax>>20)
	}
	return nil
}

func isLoopback(host string) bool {
	if host == "localhost" {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// unzipSafe extrae sólo archivos y carpetas normales dentro de dest.
func unzipSafe(zipPath, dest string) error {
	return unzipSafeMax(zipPath, dest, extUnzipMax, extZipEntries)
}

// unzipSafeMax: igual, con otros topes (las extensiones de VS Code pesan cientos de MB).
func unzipSafeMax(zipPath, dest string, maxBytes int64, maxEntries int) error {
	r, err := zip.OpenReader(zipPath)
	if err != nil {
		return fmt.Errorf("no es un .zip válido: %w", err)
	}
	defer r.Close()
	if len(r.File) > maxEntries {
		return fmt.Errorf("el .zip tiene %d entradas (máx. %d)", len(r.File), maxEntries)
	}
	var total int64
	for _, zf := range r.File {
		name := zf.Name
		clean := path.Clean(strings.ReplaceAll(name, "\\", "/"))
		if path.IsAbs(clean) || clean == ".." || strings.HasPrefix(clean, "../") || strings.Contains(clean, ":") {
			return fmt.Errorf("ruta no permitida en el .zip: %q", name)
		}
		mode := zf.Mode()
		if mode&os.ModeSymlink != 0 || !(mode.IsDir() || mode.IsRegular()) {
			return fmt.Errorf("el .zip trae algo que no es un archivo normal: %q", name)
		}
		to := filepath.Join(dest, filepath.FromSlash(clean))
		if mode.IsDir() || strings.HasSuffix(name, "/") {
			if err := os.MkdirAll(to, 0o755); err != nil {
				return err
			}
			continue
		}
		if err := os.MkdirAll(filepath.Dir(to), 0o755); err != nil {
			return err
		}
		rc, err := zf.Open()
		if err != nil {
			return err
		}
		f, err := os.OpenFile(to, os.O_CREATE|os.O_WRONLY|os.O_EXCL, 0o644)
		if err != nil {
			rc.Close()
			return err
		}
		// Se cuenta lo que de verdad sale (no lo que dice la cabecera).
		n, err := io.Copy(f, io.LimitReader(rc, maxBytes-total+1))
		rc.Close()
		if cerr := f.Close(); err == nil {
			err = cerr
		}
		if err != nil {
			return err
		}
		total += n
		if total > maxBytes {
			return fmt.Errorf("descomprimido pasa de %d MB", maxBytes>>20)
		}
	}
	return nil
}

// findManifest: extension.toml en la raíz o dentro de la única carpeta de
// primer nivel (como en los .zip que genera GitHub: repo-rama/…).
func findManifest(root string) (string, error) {
	if _, err := os.Stat(filepath.Join(root, "extension.toml")); err == nil {
		return root, nil
	}
	entries, err := os.ReadDir(root)
	if err != nil {
		return "", err
	}
	var dirs []string
	for _, e := range entries {
		if e.IsDir() {
			dirs = append(dirs, e.Name())
		}
	}
	if len(dirs) == 1 {
		d := filepath.Join(root, dirs[0])
		if _, err := os.Stat(filepath.Join(d, "extension.toml")); err == nil {
			return d, nil
		}
	}
	return "", errors.New("el .zip no trae extension.toml (ni en la raíz ni en su única carpeta)")
}
