package exthost

import (
	"encoding/json"
	"slices"
	"testing"
)

type termBridge struct {
	Bridge
	events []string
}

func (b *termBridge) Terminal(id, name, cwd, shell string, args []string, env map[string]string) {
	b.events = append(b.events, "crear "+id+" "+name)
}
func (b *termBridge) TerminalShow(id string) { b.events = append(b.events, "mostrar "+id) }

// Crear una terminal no la muestra; sólo terminal.show() ($show) pide abrir el panel.
func TestTerminalSoloSeMuestraConShow(t *testing.T) {
	b := &termBridge{}
	m := &Main{b: b}
	raw := func(v any) json.RawMessage { j, _ := json.Marshal(v); return j }
	if _, err := m.terminal("$createTerminal", []json.RawMessage{raw("7"), raw(map[string]any{"name": "Python"})}, nil); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(b.events, []string{"crear 7 Python"}) {
		t.Fatalf("crear no debe mostrar: %v", b.events)
	}
	if _, err := m.terminal("$show", []json.RawMessage{raw("7"), raw(true)}, nil); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(b.events, []string{"crear 7 Python", "mostrar 7"}) {
		t.Fatalf("show() no llegó: %v", b.events)
	}
}
