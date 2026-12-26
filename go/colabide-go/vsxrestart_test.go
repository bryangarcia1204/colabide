package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// Una versión nueva apartada (".id.pendiente") entra al aplicar las pendientes, en el
// arranque del host o con «Reiniciar extensiones».
func TestVSXActualizacionPendiente(t *testing.T) {
	a := &App{dataDir: t.TempDir()}
	put := func(dir, ver string) {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "package.json"), []byte(`{"name":"b","publisher":"a","version":"`+ver+`"}`), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	put(filepath.Join(a.vsDir(), "a.b"), "1.0.0")
	put(a.vsxPendingDir("a.b"), "2.0.0")
	put(a.vsxPendingDir("c.d"), "1.0.0") // nueva del todo
	_ = os.MkdirAll(filepath.Join(a.vsDir(), ".x.vieja"), 0o755)
	if got := a.vsxPendingIDs(); strings.Join(got, ",") != "a.b,c.d" {
		t.Fatalf("pendientes = %v", got)
	}
	if a.vsxExtActive("a.b") {
		t.Fatal("sin host no hay nada activo")
	}
	done := a.vsxApplyPending()
	if strings.Join(done, ",") != "a.b,c.d" {
		t.Fatalf("aplicadas = %v", done)
	}
	b, _ := os.ReadFile(filepath.Join(a.vsDir(), "a.b", "package.json"))
	if !strings.Contains(string(b), "2.0.0") {
		t.Fatalf("no entró la versión nueva: %s", b)
	}
	if _, err := os.Stat(filepath.Join(a.vsDir(), "c.d", "package.json")); err != nil {
		t.Fatal("no entró la extensión nueva")
	}
	if len(a.vsxPendingIDs()) != 0 {
		t.Fatal("quedan pendientes")
	}
	if _, err := os.Stat(filepath.Join(a.vsDir(), ".a.b.vieja")); err == nil {
		t.Fatal("quedó la versión vieja apartada")
	}
}

// Tres caídas en pocos minutos: ya no se arranca solo y el aviso lo dice.
func TestVSXCaidasSeguidas(t *testing.T) {
	vsx.mu.Lock()
	old := vsx.crashes
	vsx.crashes = nil
	vsx.mu.Unlock()
	t.Cleanup(func() {
		vsx.mu.Lock()
		vsx.crashes = old
		vsx.mu.Unlock()
	})
	now := time.Now()
	if vsxNoteCrash(now.Add(-time.Hour)) {
		t.Fatal("una caída sola no son muchas")
	}
	if vsxNoteCrash(now.Add(-time.Minute)) {
		t.Fatal("la de hace una hora ya no cuenta")
	}
	if vsxNoteCrash(now.Add(-30 * time.Second)) {
		t.Fatal("dos recientes (la de hace una hora ya no cuenta) aún no son muchas")
	}
	vsx.mu.Lock()
	n := len(vsxRecentCrashes(now))
	vsx.mu.Unlock()
	if n != 2 {
		t.Fatalf("caídas recientes = %d, quería 2", n)
	}
	if !vsxNoteCrash(now) {
		t.Fatal("tres caídas en 5 minutos deberían parar el arranque automático")
	}
	if txt := vsxCrashText("exit status 1", true); !strings.Contains(txt, "Reiniciar extensiones") || !strings.Contains(txt, "exit status 1") || !strings.Contains(txt, "no se volverá a arrancar solo") {
		t.Fatalf("aviso: %q", txt)
	}
	if txt := vsxCrashText("signal: killed", false); strings.Contains(txt, "no se volverá") {
		t.Fatalf("aviso de una sola caída: %q", txt)
	}
}
