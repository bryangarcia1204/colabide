package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// vscWrite crea un archivo (y sus carpetas) para las pruebas.
func vscWrite(t *testing.T, path, body string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestVSContribAtajosMenusSnippetsGuias(t *testing.T) {
	a := &App{dataDir: t.TempDir()}
	dir := filepath.Join(a.vsDir(), "acme.demo")
	vscWrite(t, filepath.Join(dir, "package.json"), `{
		"name": "demo", "publisher": "acme", "version": "1.0.0", "engines": {"vscode": "^1.80.0"},
		"contributes": {
			"commands": [
				{"command": "demo.saludar", "title": "%cmd.saludar%"},
				{"command": "demo.abrir", "title": {"value": "Abrir demo", "original": "Open demo"}}
			],
			"keybindings": [
				{"key": "ctrl+alt+h", "command": "demo.saludar", "when": "editorTextFocus && editorLangId == markdown"},
				{"key": "cmd+k", "linux": "ctrl+shift+9", "command": "demo.abrir", "args": {"x": 1}},
				{"key": "ctrl+s", "command": "-workbench.action.files.save"}
			],
			"menus": {
				"editor/context": [{"command": "demo.saludar", "when": "resourceExtname == .md", "group": "navigation@1"}],
				"explorer/context": [{"command": "demo.abrir", "when": "explorerResourceIsFolder"}, {"submenu": "demo.sub"}],
				"editor/title": [{"command": "demo.abrir", "group": "navigation"}],
				"commandPalette": [{"command": "demo.abrir", "when": "false"}]
			},
			"snippets": [
				{"language": "markdown", "path": "./snippets/md.code-snippets"},
				{"language": "markdown", "path": "../../fuera.json"},
				{"language": "", "path": "snippets/global.code-snippets"}
			],
			"languages": [{"id": "demo", "extensions": [".dm"]}],
			"walkthroughs": [{"id": "inicio", "title": "%wt.title%", "description": "Primeros pasos",
				"steps": [{"id": "uno", "title": "Paso uno", "description": "Pulsa **aquí**", "media": {"markdown": "media/uno.md"}},
				          {"id": "dos", "title": "Paso dos", "description": "Fuera", "media": {"markdown": "../../../etc/passwd"}}]}],
			"taskDefinitions": [{"type": "demo-task", "required": ["target"]}]
		}
	}`)
	vscWrite(t, filepath.Join(dir, "package.nls.json"), `{"cmd.saludar": "Saludar", "wt.title": {"message": "Empezar con Demo"}}`)
	vscWrite(t, filepath.Join(dir, "snippets", "md.code-snippets"), `{
		// comentario
		"Tabla": {"prefix": ["tabla", "tbl"], "body": ["| ${1:a} | $2 |", "$0"], "description": "Una tabla",},
	}`)
	vscWrite(t, filepath.Join(dir, "snippets", "global.code-snippets"), `{"Fecha": {"prefix": "fecha", "body": "hoy", "scope": "markdown, plaintext"}}`)
	vscWrite(t, filepath.Join(dir, "media", "uno.md"), "# Uno\nTexto del paso.")
	vscWrite(t, filepath.Join(a.dataDir, "fuera.json"), `{"X": {"prefix": "x", "body": "x"}}`)

	c := a.vscContribAll()
	if len(c.Keybindings) != 2 {
		t.Fatalf("atajos: %+v", c.Keybindings)
	}
	if k := c.Keybindings[1]; k.Key != "ctrl+shift+9" || k.Command != "demo.abrir" || string(k.Args) != `{"x": 1}` {
		t.Fatalf("en Linux manda «linux» y llegan los args: %+v", k)
	}
	if len(c.Menus) != 3 {
		t.Fatalf("menús (sin submenús ni commandPalette): %+v", c.Menus)
	}
	// Orden: editor/context, editor/title, explorer/context.
	if m := c.Menus[0]; m.Menu != "editor/context" || m.Title != "Saludar" || m.Group != "navigation@1" {
		t.Fatalf("título traducido con package.nls.json: %+v", m)
	}
	if c.Menus[2].Menu != "explorer/context" || c.Menus[1].Title != "Abrir demo" {
		t.Fatalf("orden y título {value}: %+v", c.Menus)
	}
	// fecha en 2 lenguajes (global) + 2 prefijos de la tabla; el de fuera de la carpeta no entra.
	if len(c.Snippets) != 4 {
		t.Fatalf("snippets: %+v", c.Snippets)
	}
	var tabla *vscSnippet
	for i, s := range c.Snippets {
		if s.Prefix == "x" {
			t.Fatal("se leyó un snippet de fuera de la extensión")
		}
		if s.Prefix == "tabla" {
			tabla = &c.Snippets[i]
		}
	}
	if tabla == nil || tabla.Body != "| ${1:a} | $2 |\n$0" || tabla.Description != "Una tabla" || tabla.Language != "markdown" {
		t.Fatalf("snippet JSONC con body en lista: %+v", c.Snippets)
	}
	if len(c.Languages) != 1 || c.Languages[0].ID != "demo" {
		t.Fatalf("lenguajes: %+v", c.Languages)
	}
	if len(c.Walkthroughs) != 1 || c.Walkthroughs[0].Title != "Empezar con Demo" || len(c.Walkthroughs[0].Steps) != 2 {
		t.Fatalf("guías: %+v", c.Walkthroughs)
	}
	if st := c.Walkthroughs[0].Steps; st[0].Markdown != "# Uno\nTexto del paso." || st[1].Markdown != "" {
		t.Fatalf("markdown del paso (y nada de fuera): %+v", st)
	}
	if len(c.TaskDefs) != 1 || c.TaskDefs[0].Type != "demo-task" {
		t.Fatalf("tipos de tarea: %+v", c.TaskDefs)
	}
	// Desactivada: no aporta nada.
	if err := a.vsSetDisabled("acme.demo", true); err != nil {
		t.Fatal(err)
	}
	if c := a.vscContribAll(); len(c.Keybindings)+len(c.Menus)+len(c.Snippets)+len(c.Walkthroughs) != 0 {
		t.Fatalf("una desactivada no debe aportar: %+v", c)
	}
}

func TestVSContribEnlaceFuera(t *testing.T) {
	dir := t.TempDir()
	out := filepath.Join(t.TempDir(), "secreto.json")
	vscWrite(t, out, "{}")
	if err := os.Symlink(out, filepath.Join(dir, "enlace.json")); err != nil {
		t.Skip("sin enlaces simbólicos")
	}
	if _, ok := vscInside(dir, "enlace.json"); ok {
		t.Fatal("un enlace que sale de la carpeta no vale")
	}
	if _, ok := vscInside(dir, "/etc/passwd"); ok {
		t.Fatal("ruta absoluta")
	}
	vscWrite(t, filepath.Join(dir, "dentro.json"), "{}")
	if _, ok := vscInside(dir, "./dentro.json"); !ok {
		t.Fatal("la de dentro sí vale")
	}
}

func TestVSContribJSONC(t *testing.T) {
	in := "{\n // c\n \"a\": \"x // no es comentario, }\", /* b */ \"l\": [1, 2,],\n}"
	var v map[string]any
	if err := json.Unmarshal([]byte(vscStripJSONC(in)), &v); err != nil {
		t.Fatal(err)
	}
	if v["a"] != "x // no es comentario, }" || len(v["l"].([]any)) != 2 {
		t.Fatalf("%v", v)
	}
}

func TestVSContribTareas(t *testing.T) {
	b := []byte(`{
		// Tareas del proyecto
		"version": "2.0.0",
		"options": {"env": {"GLOBAL": "1"}},
		"tasks": [
			{"label": "compilar", "type": "shell", "command": "make", "args": ["all", {"value": "con espacio", "quoting": "strong"}],
			 "group": {"kind": "build", "isDefault": true}, "options": {"cwd": "${workspaceFolder}/sub", "env": {"A": "b"}}},
			{"label": "lin", "type": "process", "command": "win.exe", "linux": {"command": "./run.sh", "args": ["-v"]}, "group": "test"},
			{"type": "npm", "script": "build", "path": "web"},
			{"label": "otra", "type": "demo-task", "target": "x"},
			{"label": "rara", "type": "gulp"},
			{"label": "vacía", "type": "shell"},
		],
	}`)
	tasks, err := vscParseTasks(b, map[string]string{"demo-task": "acme.demo"})
	if err != nil {
		t.Fatal(err)
	}
	if len(tasks) != 6 {
		t.Fatalf("%+v", tasks)
	}
	c := tasks[0]
	if !c.Runnable || c.Command != "make" || len(c.Args) != 2 || c.Args[1] != "con espacio" || c.Group != "build" || !c.Default ||
		c.Cwd != "${workspaceFolder}/sub" || c.Env["A"] != "b" || c.Env["GLOBAL"] != "1" {
		t.Fatalf("compilar: %+v", c)
	}
	if l := tasks[1]; l.Command != "./run.sh" || len(l.Args) != 1 || l.Group != "test" || !l.Runnable {
		t.Fatalf("linux manda: %+v", l)
	}
	if n := tasks[2]; n.Label != "npm: build" || n.Command != "npm" || n.Args[1] != "build" || n.Cwd != filepath.Join("${workspaceFolder}", "web") || !n.Runnable {
		t.Fatalf("npm: %+v", n)
	}
	if o := tasks[3]; o.Runnable || !strings.Contains(o.Reason, "acme.demo") {
		t.Fatalf("tipo de extensión: %+v", o)
	}
	if r := tasks[4]; r.Runnable || !strings.Contains(r.Reason, "desconocido") {
		t.Fatalf("tipo desconocido: %+v", r)
	}
	if v := tasks[5]; v.Runnable {
		t.Fatalf("sin orden no se lanza: %+v", v)
	}
	if _, err := vscParseTasks([]byte("{ no es json"), nil); err == nil {
		t.Fatal("un tasks.json roto da error")
	}
}
