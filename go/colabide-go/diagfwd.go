package main

import (
	"encoding/json"
	"sync"
	"time"

	"colabide/go/session"
)

// Diagnósticos en vivo para los invitados: el anfitrión junta lo que publica su
// servidor de lenguaje durante un momento (rust-analyzer manda muchos seguidos al
// indexar) y lo envía a cada invitado con permiso de lectura en un solo POST.
type diagQueue struct {
	mu      sync.Mutex
	pending map[string]json.RawMessage // ruta → lista; sólo la última de cada ruta
	timer   *time.Timer
}

var diagQ = &diagQueue{pending: map[string]json.RawMessage{}}

const diagBatch = 150 * time.Millisecond

func (a *App) onLspDiagnostics(raw json.RawMessage) {
	if a.rooms.Hosted() == nil {
		return // en el invitado, sólo los ve su UI
	}
	var ev struct {
		Path  string          `json:"path"`
		Items json.RawMessage `json:"items"`
	}
	if json.Unmarshal(raw, &ev) != nil || ev.Path == "" {
		return
	}
	diagQ.mu.Lock()
	defer diagQ.mu.Unlock()
	diagQ.pending[ev.Path] = ev.Items
	if diagQ.timer == nil {
		diagQ.timer = time.AfterFunc(diagBatch, a.sendDiagnostics)
	}
}

func (a *App) sendDiagnostics() {
	diagQ.mu.Lock()
	batch := diagQ.pending
	diagQ.pending = map[string]json.RawMessage{}
	diagQ.timer = nil
	diagQ.mu.Unlock()
	r := a.rooms.Hosted()
	if r == nil || len(batch) == 0 {
		return
	}
	body := map[string]any{"room_id": r.ID, "diagnostics": batch}
	var wg sync.WaitGroup
	for _, g := range r.Guests() {
		if g.Perms&session.PermRead == 0 || g.Addr == "" {
			continue
		}
		wg.Add(1)
		go func(g session.Guest) {
			defer wg.Done()
			_, _ = a.core.Request(g.Addr, g.Fingerprint, "/room/lsp/diagnostics", body)
		}(g)
	}
	// Se espera a que salgan antes del siguiente lote: así no llega uno viejo detrás de uno nuevo.
	wg.Wait()
}
