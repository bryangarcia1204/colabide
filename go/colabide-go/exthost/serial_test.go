package exthost

import (
	"encoding/json"
	"io"
	"net"
	"sync"
	"testing"
	"time"
)

// Las llamadas de las vistas web se atienden en el orden en que llegan (las demás, en paralelo).
func TestVistasWebEnOrden(t *testing.T) {
	a, b := net.Pipe()
	defer a.Close()
	defer b.Close()
	go io.Copy(io.Discard, b)
	r := newRPC([]string{"", "MainThreadWebviews", "MainThreadWebviewPanels"})
	r.p = newProto(a, nil)
	var mu sync.Mutex
	var got []string
	var wg sync.WaitGroup
	h := func(method string, args []json.RawMessage, _ <-chan struct{}) (any, error) {
		if method == "$createWebviewPanel" {
			time.Sleep(20 * time.Millisecond) // lenta: en paralelo, los mensajes la adelantarían
		}
		mu.Lock()
		got = append(got, method)
		mu.Unlock()
		wg.Done()
		return nil, nil
	}
	r.handlers["MainThreadWebviews"] = h
	r.handlers["MainThreadWebviewPanels"] = h
	want := []string{"$createWebviewPanel", "$setHtml", "$postMessage", "$postMessage"}
	ids := []int{2, 1, 1, 1}
	wg.Add(len(want))
	for i, m := range want {
		r.dispatch(uint32(i+1), ids[i], m, nil, nil)
	}
	wg.Wait()
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("orden %v, quería %v", got, want)
		}
	}
}
