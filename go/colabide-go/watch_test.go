package main

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestDirStampVeCambiosDeFuera(t *testing.T) {
	d := t.TempDir()
	os.MkdirAll(filepath.Join(d, "src"), 0o755)
	os.MkdirAll(filepath.Join(d, "node_modules", "x"), 0o755)
	a, _ := dirStamp(d)
	time.Sleep(20 * time.Millisecond)
	os.WriteFile(filepath.Join(d, "src", "nuevo.txt"), []byte("x"), 0o644)
	b, _ := dirStamp(d)
	if a == b {
		t.Fatal("crear un archivo debe cambiar la huella")
	}
	time.Sleep(20 * time.Millisecond)
	os.WriteFile(filepath.Join(d, "node_modules", "x", "y.js"), []byte("x"), 0o644)
	c, _ := dirStamp(d)
	if b != c {
		t.Fatal("node_modules no se mira")
	}
}
