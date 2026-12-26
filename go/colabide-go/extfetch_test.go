package main

import (
	"archive/zip"
	"context"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func makeZip(t *testing.T, files map[string]string) string {
	t.Helper()
	p := filepath.Join(t.TempDir(), "x.zip")
	f, err := os.Create(p)
	if err != nil {
		t.Fatal(err)
	}
	w := zip.NewWriter(f)
	for name, body := range files {
		fw, err := w.Create(name)
		if err != nil {
			t.Fatal(err)
		}
		_, _ = fw.Write([]byte(body))
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	f.Close()
	return p
}

func TestExtSource(t *testing.T) {
	ctx := context.Background()
	// Como los de GitHub: todo dentro de una carpeta.
	ok := makeZip(t, map[string]string{"tema-main/extension.toml": "id = \"x\"", "tema-main/LEEME.md": "hola"})
	dir, cleanup, err := extSource(ctx, ok, nil)
	if err != nil {
		t.Fatal(err)
	}
	if filepath.Base(dir) != "tema-main" {
		t.Fatalf("carpeta: %s", dir)
	}
	cleanup()
	if _, err := os.Stat(dir); !os.IsNotExist(err) {
		t.Fatal("no se limpió lo temporal")
	}
	for name, files := range map[string]map[string]string{
		"zip slip":      {"../fuera.txt": "x", "extension.toml": ""},
		"absoluta":      {"/etc/x": "x"},
		"sin manifesto": {"a/b.txt": "x"},
	} {
		if _, _, err := extSource(ctx, makeZip(t, files), nil); err == nil {
			t.Fatalf("%s: debería fallar", name)
		}
	}
	// Por URL (http sólo a localhost) y con la verificación del core por medio.
	body, _ := os.ReadFile(ok)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { _, _ = w.Write(body) }))
	defer srv.Close()
	called := false
	dir, cleanup, err = extSource(ctx, srv.URL+"/tema.zip", func(p string) error { called = true; return nil })
	if err != nil || !called {
		t.Fatalf("url: %v (verificado: %v)", err, called)
	}
	cleanup()
	if _, _, err := extSource(ctx, "http://example.com/x.zip", nil); err == nil || !strings.Contains(err.Error(), "https") {
		t.Fatalf("http fuera de localhost: %v", err)
	}
}
