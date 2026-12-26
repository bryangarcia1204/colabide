package main

import (
	"os"
	"path/filepath"
	"testing"
)

// Contenedores de vistas web: los de la barra de actividad con su icono (dentro de la extensión)
// y uno propio para las vistas web puestas en contenedores de VS Code (explorer…).
func TestVSContenedoresDeVistasWeb(t *testing.T) {
	dir := t.TempDir()
	if err := os.MkdirAll(filepath.Join(dir, "media"), 0o755); err != nil {
		t.Fatal(err)
	}
	_ = os.WriteFile(filepath.Join(dir, "media", "chat.svg"), []byte("<svg xmlns='http://www.w3.org/2000/svg'/>"), 0o644)
	_ = os.WriteFile(filepath.Join(dir, "icon.png"), []byte("png"), 0o644)
	pkg := `{"name":"chat","displayName":"Chat IA","publisher":"pub","version":"1.0.0","engines":{"vscode":"^1.80.0"},"icon":"icon.png",
	 "contributes":{
	  "viewsContainers":{"activitybar":[
	    {"id":"chat-side","title":"Chat","icon":"media/chat.svg"},
	    {"id":"solo-arbol","title":"Árbol","icon":"media/chat.svg"},
	    {"id":"codicon","title":"%nls.key%","icon":"$(comment)"},
	    {"id":"fuera","title":"Fuera","icon":"../secreto.svg"},
	    {"id":"raro","title":"Raro","icon":{"light":"a.svg","dark":"b.svg"}}]},
	  "views":{
	    "chat-side":[{"id":"chat.vista","name":"Conversación","type":"webview"}],
	    "solo-arbol":[{"id":"arbol","name":"Árbol"}],
	    "codicon":[{"id":"cod.vista","name":"Cod","type":"webview"}],
	    "fuera":[{"id":"fuera.vista","name":"F","type":"webview"}],
	    "explorer":[{"id":"exp.vista","name":"Resumen","type":"webview"}]}}}`
	if err := os.WriteFile(filepath.Join(dir, "package.json"), []byte(pkg), 0o644); err != nil {
		t.Fatal(err)
	}
	p, err := readVSPkg(dir)
	if err != nil {
		t.Fatalf("un icono con formato raro no debe romper el manifiesto: %v", err)
	}
	got := p.viewContainers(dir)
	byID := map[string]vsViewContainer{}
	for _, c := range got {
		byID[c.ID] = c
	}
	if len(got) != 4 {
		t.Fatalf("esperaba 4 contenedores (chat-side, codicon, fuera, explorer): %+v", got)
	}
	if c := byID["chat-side"]; c.Title != "Chat" || c.Icon != filepath.Join(dir, "media", "chat.svg") || !c.Mono {
		t.Errorf("contenedor con icono: %+v", c)
	}
	if _, ok := byID["solo-arbol"]; ok {
		t.Error("un contenedor sin vistas web no lleva botón")
	}
	if c := byID["codicon"]; c.Icon != "" || c.Title != "Chat IA" {
		t.Errorf("codicon y título sin traducir: sin icono y con el nombre de la extensión: %+v", c)
	}
	if c := byID["fuera"]; c.Icon != "" {
		t.Errorf("un icono fuera de la extensión no se usa: %+v", c)
	}
	if c := byID["explorer"]; c.Title != "Chat IA · Resumen" || c.Icon != filepath.Join(dir, "icon.png") || c.Mono {
		t.Errorf("vista web en un contenedor de VS Code: %+v", c)
	}
	if got[len(got)-1].ID != "explorer" {
		t.Errorf("los de la barra van antes que los de VS Code: %+v", got)
	}
}
