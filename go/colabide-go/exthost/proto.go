// Package exthost ejecuta el «extension host» original de Code-OSS (MIT) y hace de «main thread»:
// contesta a lo que piden las extensiones a la interfaz y lo traduce al IDE.
package exthost

import (
	"encoding/binary"
	"io"
	"net"
	"sync"
	"time"
)

// Tipos de trama del PersistentProtocol de VS Code (src/vs/base/parts/ipc/common/ipc.net.ts).
const (
	frameRegular    = 1
	frameControl    = 2
	frameAck        = 3
	frameDisconnect = 5
	frameReplay     = 6
	framePause      = 7
	frameResume     = 8
	frameKeepAlive  = 9
	headerLen       = 13
)

type frame struct {
	typ     byte
	id, ack uint32
	data    []byte
}

// proto: tramas con número y acuse sobre un socket local.
type proto struct {
	sendMu  sync.Mutex
	c       net.Conn
	wmu     sync.Mutex
	mu      sync.Mutex
	outID   uint32
	inID    uint32
	acked   uint32
	unacked []frame
	onMsg   func([]byte)
	onClose func() // se llama (una vez, en otra goroutine) cuando la conexión se corta
	closed  chan struct{}
	once    sync.Once
}

func newProto(c net.Conn, onMsg func([]byte)) *proto { return newProtoClose(c, onMsg, nil) }

// newProtoClose: como newProto, avisando con onClose cuando la conexión se corta.
func newProtoClose(c net.Conn, onMsg func([]byte), onClose func()) *proto {
	p := &proto{c: c, onMsg: onMsg, onClose: onClose, closed: make(chan struct{})}
	go p.readLoop()
	go p.tick()
	return p
}

func (p *proto) write(f frame) error {
	h := make([]byte, headerLen+len(f.data))
	h[0] = f.typ
	binary.BigEndian.PutUint32(h[1:], f.id)
	binary.BigEndian.PutUint32(h[5:], f.ack)
	binary.BigEndian.PutUint32(h[9:], uint32(len(f.data)))
	copy(h[headerLen:], f.data)
	p.wmu.Lock()
	defer p.wmu.Unlock()
	_ = p.c.SetWriteDeadline(time.Now().Add(30 * time.Second))
	_, err := p.c.Write(h)
	return err
}

// send manda un mensaje normal (se guarda hasta que el otro lado lo confirma).
func (p *proto) send(b []byte) error {
	// Número y escritura juntos: si dos respuestas salen a la vez y la 5 llega antes que la 4, el
	// host da la 4 por repetida, la descarta y se queda esperándola.
	p.sendMu.Lock()
	defer p.sendMu.Unlock()
	p.mu.Lock()
	p.outID++
	p.acked = p.inID
	f := frame{typ: frameRegular, id: p.outID, ack: p.inID, data: b}
	p.unacked = append(p.unacked, f)
	p.mu.Unlock()
	return p.write(f)
}

func (p *proto) readLoop() {
	defer p.close()
	h := make([]byte, headerLen)
	for {
		if _, err := io.ReadFull(p.c, h); err != nil {
			return
		}
		f := frame{typ: h[0], id: binary.BigEndian.Uint32(h[1:]), ack: binary.BigEndian.Uint32(h[5:])}
		n := binary.BigEndian.Uint32(h[9:])
		if n > 256<<20 {
			return
		}
		f.data = make([]byte, n)
		if _, err := io.ReadFull(p.c, f.data); err != nil {
			return
		}
		p.mu.Lock()
		if f.ack > 0 {
			k := 0
			for k < len(p.unacked) && p.unacked[k].id <= f.ack {
				k++
			}
			p.unacked = p.unacked[k:]
		}
		deliver := false
		switch f.typ {
		case frameRegular:
			if f.id == p.inID+1 {
				p.inID = f.id
				deliver = true
			}
		case frameReplay:
			for _, u := range p.unacked {
				go p.write(u)
			}
		case frameDisconnect:
			p.mu.Unlock()
			return
		}
		p.mu.Unlock()
		if deliver {
			p.onMsg(f.data)
		}
	}
}

// tick: acuses (como mucho cada medio segundo) y «sigo vivo» cada 5 s.
func (p *proto) tick() {
	t := time.NewTicker(500 * time.Millisecond)
	defer t.Stop()
	n := 0
	for {
		select {
		case <-p.closed:
			return
		case <-t.C:
		}
		n++
		p.mu.Lock()
		need := p.inID > p.acked
		ack := p.inID
		if need {
			p.acked = ack
		}
		p.mu.Unlock()
		if need {
			_ = p.write(frame{typ: frameAck, ack: ack})
		}
		if n%10 == 0 {
			_ = p.write(frame{typ: frameKeepAlive})
		}
	}
}

func (p *proto) close() {
	p.once.Do(func() {
		close(p.closed)
		p.c.Close()
		if p.onClose != nil {
			go p.onClose()
		}
	})
}
