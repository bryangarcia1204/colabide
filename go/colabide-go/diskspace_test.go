package main

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestEspacioEnDisco(t *testing.T) {
	root := t.TempDir()
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	must(os.WriteFile(filepath.Join(root, "Cargo.toml"), []byte("[package]"), 0o644))
	must(os.MkdirAll(filepath.Join(root, "target", "debug"), 0o755))
	must(os.WriteFile(filepath.Join(root, "target", "debug", "x"), make([]byte, 5000), 0o644))
	must(os.WriteFile(filepath.Join(root, "package.json"), []byte("{}"), 0o644))
	must(os.MkdirAll(filepath.Join(root, "node_modules", "a"), 0o755))
	must(os.WriteFile(filepath.Join(root, "node_modules", "a", "i.js"), make([]byte, 300), 0o644))
	ro := filepath.Join(root, "node_modules", "ro")
	must(os.MkdirAll(ro, 0o755))
	must(os.WriteFile(filepath.Join(ro, "f"), []byte("x"), 0o444))
	must(os.Chmod(ro, 0o555))
	items := diskScan([]string{root, root, "/no/existe"}, time.Second)
	var tgt, nm *diskItem
	for i := range items {
		switch {
		case items[i].Path == filepath.Join(root, "target"):
			tgt = &items[i]
		case items[i].Path == filepath.Join(root, "node_modules"):
			nm = &items[i]
		}
	}
	if tgt == nil || nm == nil {
		t.Fatalf("faltan entradas del proyecto: %+v", items)
	}
	if tgt.Bytes != 5000 || !tgt.Whole || !tgt.Safe || tgt.Kind != "proyecto" || tgt.Who == "" || tgt.Risk == "" {
		t.Fatalf("target mal: %+v", *tgt)
	}
	if nm.Safe || nm.Bytes != 301 {
		t.Fatalf("node_modules debe avisar (no seguro) y medir 301: %+v", *nm)
	}
	if items[0].Kind != "proyecto" {
		t.Fatal("lo del proyecto va primero")
	}
	n := 0
	for _, it := range items {
		if it.Path == tgt.Path {
			n++
		}
	}
	if n != 1 {
		t.Fatal("rutas repetidas")
	}
	if p := commonParent([]string{"/a/b/c/x", "/a/b/d/y"}); p != "/a/b/… (2 carpetas)" {
		t.Fatal("carpeta común: " + p)
	}
	if _, _, err := diskClean(context.Background(), "/etc"); err == nil {
		t.Fatal("no debe limpiar rutas que no salieron en el escaneo")
	}
	freed, how, err := diskClean(context.Background(), nm.ID)
	if err != nil || freed != 301 || exists(nm.Path) {
		t.Fatalf("limpiar node_modules (con archivos de sólo lectura): %v %d %s", err, freed, how)
	}
	if !exists(filepath.Join(root, "package.json")) {
		t.Fatal("sólo se borra la carpeta generada")
	}
}
