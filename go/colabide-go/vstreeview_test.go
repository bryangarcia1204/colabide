package main

import (
	"os"
	"path/filepath"
	"testing"
	"time"

	"colabide/go/exthost"
)

func TestArbolContenedoresDeExtension(t *testing.T) {
	dir := t.TempDir()
	_ = os.WriteFile(filepath.Join(dir, "cont.svg"), []byte("<svg/>"), 0o644)
	_ = os.WriteFile(filepath.Join(dir, "icono.png"), []byte("png"), 0o644)
	man := map[string]any{
		"name": "ext", "displayName": "Mi Ext", "icon": "icono.png",
		"contributes": map[string]any{
			"viewsContainers": map[string]any{
				"activitybar": []any{
					map[string]any{"id": "mio", "title": "Mío", "icon": "cont.svg"},
					map[string]any{"id": "mixto", "title": "%sin.traducir%", "icon": "$(beaker)"},
					map[string]any{"id": "soloweb", "title": "Web"},
				},
			},
			"views": map[string]any{
				"mio":      []any{map[string]any{"id": "v.uno", "name": "Uno"}, map[string]any{"id": "v.dos"}},
				"mixto":    []any{map[string]any{"id": "v.web", "name": "Web", "type": "webview"}, map[string]any{"id": "v.arbol", "name": "Árbol", "type": "tree"}},
				"soloweb":  []any{map[string]any{"id": "v.w2", "type": "webview"}},
				"explorer": []any{map[string]any{"id": "v.exp", "name": "En el explorador"}},
			},
		},
	}
	got := treeContainers(exthost.Ext{ID: "pub.ext", Dir: dir, Manifest: man})
	if len(got) != 3 {
		t.Fatalf("contenedores: %+v", got)
	}
	c := got[0]
	if c.Key != "pub.ext/mio" || c.Title != "Mío" || c.Icon != filepath.Join(dir, "cont.svg") || len(c.Views) != 2 || c.Views[1].Name != "v.dos" {
		t.Errorf("contenedor propio: %+v", c)
	}
	c = got[1]
	if c.Key != "pub.ext/mixto" || c.Title != "Mi Ext" || c.Codicon != "beaker" || c.Icon != "" || len(c.Views) != 1 || len(c.WebViews) != 1 {
		t.Errorf("contenedor mixto (árbol y web, un solo botón): %+v", c)
	}
	c = got[2]
	if c.Key != "pub.ext/explorer" || c.Title != "Mi Ext · En el explorador" || c.Icon != filepath.Join(dir, "icono.png") {
		t.Errorf("vista en un contenedor de VS Code: %+v", c)
	}
	if treeContainers(exthost.Ext{ID: "x.y", Manifest: map[string]any{}}) != nil {
		t.Error("sin vistas no hay contenedores")
	}
}

func TestInactividadMinutosYDecision(t *testing.T) {
	a := &App{dataDir: t.TempDir()}
	if n := a.vsxIdleMinutes(); n != 10 {
		t.Errorf("sin ui.json: %d", n)
	}
	for txt, want := range map[string]int{
		`{"vscode_idle_minutes": 0}`:     0,
		`{"vscode_idle_minutes": 25}`:    25,
		`{"vscode_idle_minutes": -3}`:    0,
		`{"vscode_idle_minutes": 99999}`: 1440,
		`{"otra": 1}`:                    10,
		`no es json`:                     10,
	} {
		_ = os.WriteFile(filepath.Join(a.dataDir, "ui.json"), []byte(txt), 0o600)
		if n := a.vsxIdleMinutes(); n != want {
			t.Errorf("%s → %d, quería %d", txt, n, want)
		}
	}
	now := time.Now()
	if !vsxIdleDue(now.Add(-11*time.Minute), now, 10) || vsxIdleDue(now.Add(-9*time.Minute), now, 10) {
		t.Error("10 minutos sin uso")
	}
	if vsxIdleDue(now.Add(-48*time.Hour), now, 0) {
		t.Error("0 = nunca")
	}
	if (vsxIdleUse{}).busy() {
		t.Error("sin nada abierto no está ocupado")
	}
	for _, u := range []vsxIdleUse{{Docs: 1}, {Webviews: 1}, {Trees: 1}, {Terms: 1}, {Waiting: 1}} {
		if !u.busy() {
			t.Errorf("%v debería mantener el host", u)
		}
	}
	vsxIdleTouch()
	vsxIdle.Lock()
	ok := time.Since(vsxIdle.touched) < time.Minute
	vsxIdle.Unlock()
	if !ok {
		t.Error("vsxIdleTouch no apuntó el uso")
	}
}
