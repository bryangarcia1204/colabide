package main

import (
	"colabide/go/audit"
	"os"
	"path/filepath"
	"testing"
)

func TestVSDesactivarYTopes(t *testing.T) {
	a := &App{dataDir: t.TempDir()}
	if a.vsDisabled()["x.y"] {
		t.Fatal("nada desactivado al principio")
	}
	if err := a.vsSetDisabled("x.y", true); err != nil {
		t.Fatal(err)
	}
	if !a.vsDisabled()["x.y"] {
		t.Fatal("no quedó desactivada")
	}
	_ = a.vsSetDisabled("x.y", false)
	if a.vsDisabled()["x.y"] {
		t.Fatal("no se reactivó")
	}
	// Una extensión de 40 MB (pasa de los 32 de las propias) se copia entera.
	src := filepath.Join(t.TempDir(), "ext")
	_ = os.MkdirAll(src, 0o755)
	big := make([]byte, 40<<20)
	if err := os.WriteFile(filepath.Join(src, "grande.bin"), big, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := copyTree(src, filepath.Join(t.TempDir(), "a")); err == nil {
		t.Fatal("las propias siguen con 32 MB")
	}
	if err := copyTreeMax(src, filepath.Join(t.TempDir(), "b"), vsInstallMax, vsInstallFiles); err != nil {
		t.Fatalf("las de VS Code deberían caber: %v", err)
	}
	if !vsxTrusted("https://open-vsx.org/api/a/b/1/file/x.vsix") || vsxTrusted("http://open-vsx.org/x") || vsxTrusted("https://evil.com/x.vsix") {
		t.Fatal("vsxTrusted")
	}
	if vsIconPath(src, "../../etc/passwd") != "" {
		t.Fatal("icono fuera de la carpeta")
	}
}

// Un package.json con un nombre tramposo no puede escribir fuera de las extensiones, y una
// reinstalación cambia la carpeta de golpe (sin restos «.vieja» que salgan en la lista).
func TestVSInstalarIdSeguroYAtomico(t *testing.T) {
	d := t.TempDir()
	a := &App{dataDir: d, audit: audit.Open(filepath.Join(d, "audit.log"))}
	mk := func(name, ver string) string {
		d := filepath.Join(t.TempDir(), "e")
		_ = os.MkdirAll(d, 0o755)
		js := `{"name":"` + name + `","publisher":"pub","version":"` + ver + `","engines":{"vscode":"*"}}`
		_ = os.WriteFile(filepath.Join(d, "package.json"), []byte(js), 0o644)
		return d
	}
	if _, err := a.vsInstall(mk("../../fuera", "1.0.0")); err == nil {
		t.Fatal("aceptó un id con ..")
	}
	if _, err := os.Stat(filepath.Join(a.dataDir, "fuera")); err == nil {
		t.Fatal("escribió fuera")
	}
	if _, err := a.vsInstall(mk("buena", "1.0.0")); err != nil {
		t.Fatal(err)
	}
	if _, err := a.vsInstall(mk("buena", "2.0.0")); err != nil {
		t.Fatal(err)
	}
	exts, _ := a.vsInstalled()
	if len(exts) != 1 || exts[0].Version != "2.0.0" {
		t.Fatalf("esperaba solo la 2.0.0: %+v", exts)
	}
	// Restos de una instalación cortada a medias no salen en la lista.
	_ = os.MkdirAll(filepath.Join(a.vsDir(), ".pub.otra.vieja"), 0o755)
	_ = os.WriteFile(filepath.Join(a.vsDir(), ".pub.otra.vieja", "package.json"), []byte(`{"name":"otra","publisher":"pub"}`), 0o644)
	if exts, _ := a.vsInstalled(); len(exts) != 1 {
		t.Fatalf("salió un resto: %d", len(exts))
	}
}

// Los títulos «%clave%» se traducen con package.nls.json; los que no tienen traducción no salen
// en la paleta (antes salía el id en crudo, «debugpy.debugInTerminal»).
func TestVSComandosConTituloTraducido(t *testing.T) {
	d := t.TempDir()
	a := &App{dataDir: d, audit: audit.Open(filepath.Join(d, "audit.log"))}
	dir := filepath.Join(a.vsDir(), "pub.ext-1.0.0")
	_ = os.MkdirAll(dir, 0o755)
	js := `{"name":"ext","publisher":"pub","version":"1.0.0","engines":{"vscode":"*"},"contributes":{"commands":[
		{"command":"ext.uno","title":"%uno.t%","category":"%cat%"},
		{"command":"ext.dos","title":"%falta%"},
		{"command":"ext.tres","title":{"value":"Tres"}},
		{"command":"ext.cuatro"}]}}`
	_ = os.WriteFile(filepath.Join(dir, "package.json"), []byte(js), 0o644)
	_ = os.WriteFile(filepath.Join(dir, "package.nls.json"), []byte(`{"uno.t":"Depurar en terminal","cat":"Depurador"}`), 0o644)
	_, cmds := a.vsInstalled()
	got := map[string]string{}
	for _, c := range cmds {
		got[c.Command] = c.Category + ": " + c.Title
	}
	if got["ext.uno"] != "Depurador: Depurar en terminal" {
		t.Fatalf("no tradujo: %v", got)
	}
	if got["ext.tres"] != "ext: Tres" {
		t.Fatalf("título con value: %v", got)
	}
	if _, ok := got["ext.dos"]; ok {
		t.Fatalf("salió un título sin traducir: %v", got)
	}
	if _, ok := got["ext.cuatro"]; ok {
		t.Fatalf("salió un comando sin título: %v", got)
	}
}
