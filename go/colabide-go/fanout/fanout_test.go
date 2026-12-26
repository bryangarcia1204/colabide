package fanout

import (
	"encoding/json"
	"errors"
	"sync"
	"testing"
	"time"
)

type recorder struct {
	mu      sync.Mutex
	batches map[string][]Batch
	block   chan struct{}
	fail    bool
}

func (r *recorder) send(t Target, b Batch) error {
	if r.block != nil {
		<-r.block
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.fail {
		return errors.New("red caída")
	}
	r.batches[t.Fingerprint] = append(r.batches[t.Fingerprint], b)
	return nil
}

func (r *recorder) get(fp string) []Batch {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]Batch(nil), r.batches[fp]...)
}

func waitFor(t *testing.T, cond func() bool) {
	t.Helper()
	for i := 0; i < 200; i++ {
		if cond() {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("no se cumplió a tiempo")
}

func cur(fp string, pos int) Cursor {
	b, _ := json.Marshal(map[string]any{"fingerprint": fp, "sticky": pos})
	return b
}

func TestAgrupaYDejaElUltimoCursor(t *testing.T) {
	r := &recorder{batches: map[string][]Batch{}}
	f := New(r.send)
	defer f.Close()
	g := Target{"G", "g:1"}
	for i := 0; i < 20; i++ {
		f.Publish(g, Item{Path: "a.go", Epoch: "e", Update: "u", Cursors: []Cursor{cur("X", i)}})
	}
	f.Publish(g, Item{Path: "b.go", Epoch: "e", Update: "v"})
	waitFor(t, func() bool { return len(r.get("G")) == 2 })
	bs := r.get("G")
	if bs[0].Path != "a.go" || len(bs[0].Updates) != 20 || len(bs[0].Cursors) != 1 || bs[1].Path != "b.go" {
		t.Fatalf("lotes: %+v", bs)
	}
	if string(bs[0].Cursors[0]) != string(cur("X", 19)) {
		t.Fatalf("cursor: %s", bs[0].Cursors[0])
	}
}

func TestDesbordeMarcaResyncSinFrenarAOtros(t *testing.T) {
	r := &recorder{batches: map[string][]Batch{}, block: make(chan struct{})}
	f := New(r.send)
	f.Cap = 4
	defer f.Close()
	lento, rapido := Target{"L", "l:1"}, Target{"R", "r:1"}
	// El primer envío al lento se queda colgado; el resto llena su cola y desborda.
	for i := 0; i < 50; i++ {
		f.Publish(lento, Item{Path: "a.go", Epoch: "e", Update: "u"})
	}
	close(r.block) // la "red" vuelve
	f.Publish(rapido, Item{Path: "a.go", Epoch: "e", Update: "u"})
	waitFor(t, func() bool { return len(r.get("R")) == 1 })
	waitFor(t, func() bool {
		for _, b := range r.get("L") {
			if b.Resync {
				return true
			}
		}
		return false
	})
}

func TestFalloLlamaOnLost(t *testing.T) {
	r := &recorder{batches: map[string][]Batch{}, fail: true}
	f := New(r.send)
	defer f.Close()
	lost := make(chan string, 4)
	f.OnLost = func(t Target, path string) { lost <- t.Fingerprint + ":" + path }
	f.Publish(Target{"H", "h:1"}, Item{Path: "x.rs", Epoch: "e", Update: "u"})
	select {
	case got := <-lost:
		if got != "H:x.rs" {
			t.Fatal(got)
		}
	case <-time.After(time.Second):
		t.Fatal("OnLost no se llamó")
	}
}
