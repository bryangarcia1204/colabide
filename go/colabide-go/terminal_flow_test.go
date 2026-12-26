package main

import (
	"testing"
	"time"
)

// Con más de termHigh bytes sin confirmar se deja de leer; se sigue al bajar de termLow, o si la
// UI deja de confirmar del todo (no puede quedarse colgada para siempre).
func TestTerminalControlDeFlujo(t *testing.T) {
	s := &termSess{flow: true}
	s.addUnacked(termHigh - 1)
	done := make(chan struct{})
	go func() { s.waitWindow(); close(done) }()
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatal("por debajo del límite no debe esperar")
	}

	s.addUnacked(50_000)
	done = make(chan struct{})
	go func() { s.waitWindow(); close(done) }()
	select {
	case <-done:
		t.Fatal("por encima del límite tenía que esperar")
	case <-time.After(100 * time.Millisecond):
	}
	s.ack(termHigh + 49_999 - termLow) // quedan justo termLow: aún no basta
	select {
	case <-done:
		t.Fatal("se reanudó demasiado pronto")
	case <-time.After(50 * time.Millisecond):
	}
	s.ack(10)
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatal("no se reanudó al bajar de termLow")
	}

	// Sin confirmaciones: a los termStall se sigue leyendo.
	s2 := &termSess{flow: true}
	s2.addUnacked(termHigh + 1)
	t0 := time.Now()
	s2.waitWindow()
	if d := time.Since(t0); d < termStall || d > termStall+time.Second {
		t.Fatalf("esperó %v, quería ~%v", d, termStall)
	}
}
