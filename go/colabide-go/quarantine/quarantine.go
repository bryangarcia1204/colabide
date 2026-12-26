// Package quarantine gestiona los archivos que la verificación marcó como
// sospechosos: listar, liberar, borrar y, si ClamAV está instalado, un escaneo
// profundo BAJO DEMANDA (nunca en el camino de la transferencia).
package quarantine

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

// Dir es el nombre de la carpeta de cuarentena dentro de la de descargas
// (mismo nombre que QUARANTINE_DIR en el core).
const Dir = ".colabide-quarantine"

type Store struct {
	downloads string
}

type Item struct {
	Name    string    `json:"name"`
	Size    int64     `json:"size"`
	ModTime time.Time `json:"mod_time"`
}

type ScanResult struct {
	Engine string `json:"engine"`
	Clean  bool   `json:"clean"`
	Output string `json:"output"`
}

var ErrNoClamAV = errors.New("ClamAV no está instalado (es opcional: sudo dnf install clamav clamd clamav-update)")

func New(downloads string) *Store { return &Store{downloads: downloads} }

func (s *Store) dir() string { return filepath.Join(s.downloads, Dir) }

// path valida que `name` sea un nombre simple dentro de la cuarentena.
func (s *Store) path(name string) (string, error) {
	if name == "" || name != filepath.Base(name) || name == "." || name == ".." || strings.ContainsAny(name, "/\\") {
		return "", fmt.Errorf("nombre no válido: %q", name)
	}
	p := filepath.Join(s.dir(), name)
	if _, err := os.Lstat(p); err != nil {
		return "", fmt.Errorf("no está en cuarentena: %s", name)
	}
	return p, nil
}

func (s *Store) List() ([]Item, error) {
	entries, err := os.ReadDir(s.dir())
	if errors.Is(err, os.ErrNotExist) {
		return []Item{}, nil
	}
	if err != nil {
		return nil, err
	}
	out := []Item{}
	for _, e := range entries {
		info, err := e.Info()
		if err != nil || !info.Mode().IsRegular() {
			continue
		}
		out = append(out, Item{Name: e.Name(), Size: info.Size(), ModTime: info.ModTime()})
	}
	sort.Slice(out, func(a, b int) bool { return out[a].ModTime.After(out[b].ModTime) })
	return out, nil
}

// Release mueve el archivo a la carpeta de descargas (rename, sin copiar).
// Sigue sin permiso de ejecución.
func (s *Store) Release(name string) (string, error) {
	src, err := s.path(name)
	if err != nil {
		return "", err
	}
	dst := filepath.Join(s.downloads, name)
	ext := filepath.Ext(name)
	stem := strings.TrimSuffix(name, ext)
	for i := 1; ; i++ {
		if _, err := os.Lstat(dst); errors.Is(err, os.ErrNotExist) {
			break
		}
		dst = filepath.Join(s.downloads, fmt.Sprintf("%s (%d)%s", stem, i, ext))
	}
	return dst, os.Rename(src, dst)
}

func (s *Store) Delete(name string) error {
	p, err := s.path(name)
	if err != nil {
		return err
	}
	return os.Remove(p)
}

// DeepScan usa clamdscan (demonio ya cargado, rápido) o, si no, clamscan.
func (s *Store) DeepScan(ctx context.Context, name string) (ScanResult, error) {
	p, err := s.path(name)
	if err != nil {
		return ScanResult{}, err
	}
	var cmd *exec.Cmd
	if bin, err := exec.LookPath("clamdscan"); err == nil {
		cmd = exec.CommandContext(ctx, bin, "--fdpass", "--no-summary", p)
	} else if bin, err := exec.LookPath("clamscan"); err == nil {
		cmd = exec.CommandContext(ctx, bin, "--no-summary", p)
	} else {
		return ScanResult{}, ErrNoClamAV
	}
	out, err := cmd.CombinedOutput()
	res := ScanResult{Engine: filepath.Base(cmd.Path), Output: strings.TrimSpace(string(out))}
	var exit *exec.ExitError
	switch {
	case err == nil:
		res.Clean = true
	case errors.As(err, &exit) && exit.ExitCode() == 1:
		res.Clean = false // encontró algo
	default:
		return res, fmt.Errorf("%s falló: %v", res.Engine, err)
	}
	return res, nil
}
