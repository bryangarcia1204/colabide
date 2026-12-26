package ipc

import (
	"encoding/json"
	"testing"
	"time"
)

// Con la UI atrasada los avisos esperan su turno en vez de perderse; con la UI cerrada no se cuelga.
func TestNotifySinPerderAvisos(t *testing.T) {
	s := NewServer("")
	c := &client{out: make(chan []byte, 1)}
	s.clients[c] = struct{}{}
	got := make(chan int, 100)
	go func() {
		n := 0
		for range c.out {
			n++
			time.Sleep(5 * time.Millisecond) // UI lenta
			got <- n
		}
	}()
	for i := 0; i < 20; i++ {
		s.Notify("term_output", json.RawMessage("{}"))
	}
	deadline := time.After(3 * time.Second)
	for n := 0; n < 20; {
		select {
		case n = <-got:
		case <-deadline:
			t.Fatalf("sólo llegaron %d de 20 avisos", n)
		}
	}
	close(c.out)
	t0 := time.Now()
	s.Notify("x", json.RawMessage("{}")) // canal cerrado: vuelve enseguida
	if time.Since(t0) > time.Second {
		t.Fatal("se colgó con la UI cerrada")
	}
}
