// Package fanout difunde los cambios de los documentos a los pares.
//
// Una cola y una goroutine por destino: un invitado lento o caído no frena a
// los demás. Cada cola agrupa durante Window (15 ms) todo lo que llega —varios
// updates del mismo archivo viajan en una sola petición, y de cada cursor sólo
// el último— y así una ráfaga de teclas cuesta una petición, no veinte.
//
// Backpressure: si la cola de un destino se llena (red lenta), lo nuevo no se
// encola: se marca ese archivo como "perdido". Como un CRDT se recupera con un
// intercambio de vectores de estado, no hace falta guardar nada: OnLost decide
// cómo resincronizar (el anfitrión manda resync al invitado; un invitado se
// resincroniza él mismo con el anfitrión). Lo mismo si un envío falla.
package fanout

import (
	"encoding/json"
	"sync"
	"time"
)

type Target struct {
	Fingerprint string
	Addr        string
}

type Cursor = json.RawMessage

// Item es un cambio de un archivo: un update yrs (base64) y/o cursores.
type Item struct {
	Path    string
	Epoch   string
	Update  string
	Cursors []Cursor
}

// Batch es lo que se envía en una petición (POST /room/doc/update).
type Batch struct {
	Path    string   `json:"path"`
	Epoch   string   `json:"epoch"`
	Updates []string `json:"updates"`
	Cursors []Cursor `json:"cursors"`
	Resync  bool     `json:"resync"`
}

// SendFunc entrega un lote. Bloquea (core_request).
type SendFunc func(t Target, b Batch) error

type Fanout struct {
	Send   SendFunc
	Window time.Duration
	// Cap: items en cola por destino antes de empezar a descartar.
	Cap int
	// MaxBatch: items por lote como mucho.
	MaxBatch int
	// OnLost: se perdió algo para (destino, archivo). Si es nil, el siguiente
	// lote de ese archivo lleva resync=true (lo usa el anfitrión).
	OnLost func(t Target, path string)

	mu     sync.Mutex
	queues map[string]*queue
	closed bool
}

type queue struct {
	target Target
	ch     chan Item
	wake   chan struct{}
	stop   chan struct{}
	mu     sync.Mutex
	lost   map[string]string // path → epoch
}

func New(send SendFunc) *Fanout {
	return &Fanout{Send: send, Window: 15 * time.Millisecond, Cap: 512, MaxBatch: 256, queues: map[string]*queue{}}
}

// Publish encola un cambio para un destino. Nunca bloquea.
func (f *Fanout) Publish(t Target, it Item) {
	q := f.queue(t)
	if q == nil {
		return
	}
	select {
	case q.ch <- it:
	default:
		f.lose(q, it.Path, it.Epoch)
	}
}

func (f *Fanout) lose(q *queue, path, epoch string) {
	if f.OnLost != nil {
		go f.OnLost(q.target, path)
		return
	}
	q.mu.Lock()
	q.lost[path] = epoch
	q.mu.Unlock()
	select {
	case q.wake <- struct{}{}:
	default:
	}
}

func (f *Fanout) queue(t Target) *queue {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.closed {
		return nil
	}
	q, ok := f.queues[t.Fingerprint]
	if ok && q.target.Addr == t.Addr {
		return q
	}
	if ok { // cambió de dirección: cola nueva
		close(q.stop)
	}
	q = &queue{target: t, ch: make(chan Item, f.Cap), wake: make(chan struct{}, 1), stop: make(chan struct{}), lost: map[string]string{}}
	f.queues[t.Fingerprint] = q
	go f.run(q)
	return q
}

// Drop deja de enviar a un destino (expulsado o sin permiso de lectura).
func (f *Fanout) Drop(fingerprint string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if q, ok := f.queues[fingerprint]; ok {
		close(q.stop)
		delete(f.queues, fingerprint)
	}
}

func (f *Fanout) Close() {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.closed = true
	for fp, q := range f.queues {
		close(q.stop)
		delete(f.queues, fp)
	}
}

func (f *Fanout) run(q *queue) {
	for {
		var first Item
		select {
		case <-q.stop:
			return
		case first = <-q.ch:
		case <-q.wake:
			f.flushLost(q, nil)
			continue
		}
		items := []Item{first}
		timer := time.NewTimer(f.Window)
	collect:
		for len(items) < f.MaxBatch {
			select {
			case it := <-q.ch:
				items = append(items, it)
			case <-timer.C:
				break collect
			case <-q.stop:
				timer.Stop()
				return
			}
		}
		timer.Stop()
		sent := map[string]bool{}
		for _, b := range group(items) {
			q.mu.Lock()
			if _, ok := q.lost[b.Path]; ok {
				b.Resync = true
				delete(q.lost, b.Path)
			}
			q.mu.Unlock()
			if err := f.Send(q.target, b); err != nil {
				f.lose(q, b.Path, b.Epoch)
			}
			sent[b.Path] = true
		}
		f.flushLost(q, sent)
	}
}

// flushLost avisa con un lote vacío (sólo resync) de los archivos perdidos
// que no tenían nada nuevo que enviar.
func (f *Fanout) flushLost(q *queue, skip map[string]bool) {
	q.mu.Lock()
	pending := map[string]string{}
	for p, e := range q.lost {
		if !skip[p] {
			pending[p] = e
			delete(q.lost, p)
		}
	}
	q.mu.Unlock()
	for p, e := range pending {
		if err := f.Send(q.target, Batch{Path: p, Epoch: e, Updates: []string{}, Cursors: []Cursor{}, Resync: true}); err != nil {
			q.mu.Lock()
			q.lost[p] = e // se reintenta con el siguiente cambio
			q.mu.Unlock()
		}
	}
}

// group junta los items por archivo conservando el orden de llegada y deja
// sólo el último cursor de cada par.
func group(items []Item) []Batch {
	var order []string
	byPath := map[string]*Batch{}
	cursorIdx := map[string]map[string]int{}
	for _, it := range items {
		key := it.Path + "\x00" + it.Epoch
		b, ok := byPath[key]
		if !ok {
			b = &Batch{Path: it.Path, Epoch: it.Epoch, Updates: []string{}, Cursors: []Cursor{}}
			byPath[key] = b
			cursorIdx[key] = map[string]int{}
			order = append(order, key)
		}
		if it.Update != "" {
			b.Updates = append(b.Updates, it.Update)
		}
		for _, c := range it.Cursors {
			var who struct {
				Fingerprint string `json:"fingerprint"`
			}
			_ = json.Unmarshal(c, &who)
			if i, ok := cursorIdx[key][who.Fingerprint]; ok {
				b.Cursors[i] = c
			} else {
				cursorIdx[key][who.Fingerprint] = len(b.Cursors)
				b.Cursors = append(b.Cursors, c)
			}
		}
	}
	out := make([]Batch, 0, len(order))
	for _, k := range order {
		out = append(out, *byPath[k])
	}
	return out
}
