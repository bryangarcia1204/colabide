package exthost

import (
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"
)

// Tipos de mensaje del RPCProtocol (src/vs/workbench/services/extensions/common/rpcProtocol.ts).
const (
	msgRequestJSON        = 1
	msgRequestJSONCancel  = 2
	msgRequestMixed       = 3
	msgRequestMixedCancel = 4
	msgAck                = 5
	msgCancel             = 6
	msgReplyOKEmpty       = 7
	msgReplyOKBuffer      = 8
	msgReplyOKJSON        = 9
	msgReplyOKJSONBuffers = 10
	msgReplyErrError      = 11
	msgReplyErrEmpty      = 12
	argString             = 1
	argBuffer             = 2
	argSerializedWithBufs = 3
	argUndefined          = 4
)

// Buffer: lo que en VS Code es un VSBuffer (en JSON va como {"$buf": base64}).
type Buffer []byte

func (b Buffer) MarshalJSON() ([]byte, error) {
	return json.Marshal(map[string]string{"$buf": base64.StdEncoding.EncodeToString(b)})
}

// Handler contesta las llamadas del host a una interfaz MainThread…; ctxCancel se cierra si el
// host cancela la petición.
type Handler func(method string, args []json.RawMessage, cancel <-chan struct{}) (any, error)

// NamedError: error con nombre propio (p. ej. «EntryNotFound (FileSystemError)»), que el host
// usa para distinguir el tipo.
type NamedError struct{ Name, Msg string }

func (e NamedError) Error() string { return e.Name + ": " + e.Msg }

// Undefined: respuesta «undefined» (ReplyOKEmpty) en vez de null.
type undefinedT struct{}

var Undefined = undefinedT{}

type reply struct {
	val json.RawMessage
	err error
}

// pendingReq: una petición nuestra que aún no tiene respuesta. Con ch, alguien la espera
// (Call); sin ch es una notificación (Notify): no ocupa ninguna goroutine y, si llega un
// error, sólo se apunta en el registro.
type pendingReq struct {
	ch            chan reply
	proxy, method string
	at            time.Time
}

// notifyTTL: una notificación sin respuesta en este tiempo se olvida (el host no la va a
// contestar ya); la limpieza pasa como mucho una vez por minuto, al hacer otra petición.
var notifyTTL = 5 * time.Minute

// errHostGone: lo que reciben las llamadas pendientes cuando el host se cae o se para.
var errHostGone = errors.New("el host de extensiones se ha cerrado")

type rpc struct {
	p        *proto
	names    []string // nid → nombre
	ids      map[string]int
	mu       sync.Mutex
	req      uint32
	pending  map[uint32]pendingReq
	sweptAt  time.Time
	closed   error         // no nil: el host ya no está y las peticiones fallan al momento
	dead     chan struct{} // se cierra con closeAll (para la cola de las vistas web)
	cancels  map[uint32]chan struct{}
	handlers map[string]Handler
	fallback func(proxy, method string, args []json.RawMessage) (any, error)
	logf     func(format string, a ...any)
	serial   chan func() // llamadas que deben atenderse en orden (vistas web)
	serialMu sync.Once
	stats    rpcStats // llamadas por extensión y activaciones (perf.go)
}

// serialProxies: interfaces cuyas llamadas se atienden una tras otra, en el orden en que llegan.
// Una vista web recibe «crear», «html» y «mensaje» seguidos: en goroutines sueltas el mensaje
// podía adelantarse a la vista y perderse (VS Code tiene una sola cola, un solo orden).
var serialProxies = map[string]bool{"MainThreadWebviews": true, "MainThreadWebviewPanels": true, "MainThreadWebviewViews": true, "MainThreadCustomEditors": true}

// dispatch atiende una llamada del host: en paralelo, salvo las de serialProxies (en cola).
func (r *rpc) dispatch(req uint32, id int, method string, args []json.RawMessage, cancel chan struct{}) {
	if id < len(r.names) && serialProxies[r.names[id]] {
		r.serialMu.Do(func() {
			r.serial = make(chan func(), 1<<14)
			go func() {
				for {
					select {
					case f := <-r.serial:
						f()
					case <-r.dead:
						return // el host se fue: la goroutine de la cola no se queda viva
					}
				}
			}()
		})
		select {
		case r.serial <- func() { r.handle(req, id, method, args, cancel) }:
		case <-r.dead:
		}
		return
	}
	go r.handle(req, id, method, args, cancel)
}

func newRPC(names []string) *rpc {
	r := &rpc{names: names, ids: map[string]int{}, pending: map[uint32]pendingReq{}, cancels: map[uint32]chan struct{}{}, handlers: map[string]Handler{}, dead: make(chan struct{})}
	for i, n := range names {
		if n != "" {
			r.ids[n] = i
		}
	}
	return r
}

func (r *rpc) log(format string, a ...any) {
	if r.logf != nil {
		r.logf(format, a...)
	}
}

// Call llama a un método de una interfaz ExtHost… y espera la respuesta.
func (r *rpc) Call(proxy, method string, timeout time.Duration, args ...any) (json.RawMessage, error) {
	id, ok := r.ids[proxy]
	if !ok {
		return nil, fmt.Errorf("interfaz desconocida %s", proxy)
	}
	ch, req, err := r.request(id, method, args, false, true)
	if err != nil {
		return nil, err
	}
	return r.wait(proxy, method, ch, req, timeout, nil)
}

// CallCancel: como Call para métodos con CancellationToken al final (el host añade el token);
// si cancel se cierra antes, se cancela en el host.
func (r *rpc) CallCancel(proxy, method string, timeout time.Duration, cancel <-chan struct{}, args ...any) (json.RawMessage, error) {
	id, ok := r.ids[proxy]
	if !ok {
		return nil, fmt.Errorf("interfaz desconocida %s", proxy)
	}
	ch, req, err := r.request(id, method, args, true, true)
	if err != nil {
		return nil, err
	}
	return r.wait(proxy, method, ch, req, timeout, cancel)
}

// Trazas de cada llamada (EXTHOST_DEBUG=1): sólo en la versión de pruebas (pruebas_on.go).
var rpcDebug = debugEnv("EXTHOST_DEBUG")

func (r *rpc) wait(proxy, method string, ch chan reply, req uint32, timeout time.Duration, cancel <-chan struct{}) (json.RawMessage, error) {
	if rpcDebug {
		t0 := time.Now()
		r.log("→ %s.%s #%d", proxy, method, req)
		defer func() { r.log("← %s.%s #%d en %v", proxy, method, req, time.Since(t0).Round(time.Millisecond)) }()
	}
	if timeout <= 0 {
		timeout = 2 * time.Minute
	}
	select {
	case rep := <-ch:
		return rep.val, rep.err
	case <-cancel:
		r.mu.Lock()
		delete(r.pending, req)
		r.mu.Unlock()
		_ = r.p.send(msgHeader(msgCancel, req, 0))
		return nil, fmt.Errorf("%s.%s: cancelada", proxy, method)
	case <-time.After(timeout):
		r.mu.Lock()
		delete(r.pending, req)
		r.mu.Unlock()
		_ = r.p.send(msgHeader(msgCancel, req, 0))
		return nil, fmt.Errorf("%s.%s: sin respuesta", proxy, method)
	}
}

// WithBuffers: argumento «SerializableObjectWithBuffers» (JSON con {"$$ref$$": i} y los bytes aparte).
type WithBuffers struct {
	JSON any
	Bufs [][]byte
}

// NotifyMixed: como Notify, pero con argumentos binarios (los mensajes de las vistas web con
// ArrayBuffers). Cada argumento es JSON salvo los WithBuffers.
func (r *rpc) NotifyMixed(proxy, method string, args ...any) {
	id, ok := r.ids[proxy]
	if !ok {
		return
	}
	b := []byte{byte(id), byte(len(method))}
	b = append(b, method...)
	b = append(b, byte(len(args)))
	for _, a := range args {
		if wb, ok := a.(WithBuffers); ok {
			js, _ := json.Marshal(wb.JSON)
			b = append(b, argSerializedWithBufs)
			b = binary.BigEndian.AppendUint32(b, uint32(len(wb.Bufs)))
			b = binary.BigEndian.AppendUint32(b, uint32(len(js)))
			b = append(b, js...)
			for _, buf := range wb.Bufs {
				b = binary.BigEndian.AppendUint32(b, uint32(len(buf)))
				b = append(b, buf...)
			}
			continue
		}
		js, _ := json.Marshal(a)
		b = append(b, argString)
		b = binary.BigEndian.AppendUint32(b, uint32(len(js)))
		b = append(b, js...)
	}
	req, err := r.addPending(nil, proxy, method)
	if err != nil {
		return
	}
	msg := append(msgHeader(msgRequestMixed, req, len(b)), b...)
	if err := r.p.send(msg); err != nil {
		r.dropPending(req)
	}
}

// Notify: llamada cuya respuesta no importa. No deja goroutines esperando: la respuesta (o su
// error) se atiende al llegar, y si no llega nunca la entrada caduca a los notifyTTL.
func (r *rpc) Notify(proxy, method string, args ...any) {
	id, ok := r.ids[proxy]
	if !ok {
		return
	}
	_, _, _ = r.request(id, method, args, false, false)
}

// addPending apunta una petición nueva (ch nil = nadie espera la respuesta).
func (r *rpc) addPending(ch chan reply, proxy, method string) (uint32, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed != nil {
		return 0, r.closed
	}
	now := time.Now()
	if now.Sub(r.sweptAt) > time.Minute {
		r.sweptAt = now
		for k, p := range r.pending {
			if p.ch == nil && now.Sub(p.at) > notifyTTL {
				delete(r.pending, k)
			}
		}
	}
	r.req++
	r.pending[r.req] = pendingReq{ch: ch, proxy: proxy, method: method, at: now}
	return r.req, nil
}

func (r *rpc) dropPending(req uint32) {
	r.mu.Lock()
	delete(r.pending, req)
	r.mu.Unlock()
}

// closeAll: el host se fue (caído o parado). Quien espera una respuesta recibe ya un error,
// sin agotar su plazo; las peticiones nuevas fallan al momento, los manejadores que esperan
// una cancelación la reciben y la goroutine de la cola de vistas web termina.
func (r *rpc) closeAll(err error) {
	r.mu.Lock()
	if r.closed != nil {
		r.mu.Unlock()
		return
	}
	r.closed = err
	pend := r.pending
	r.pending = map[uint32]pendingReq{}
	cancels := r.cancels
	r.cancels = map[uint32]chan struct{}{}
	close(r.dead)
	r.mu.Unlock()
	for _, p := range pend {
		if p.ch != nil {
			p.ch <- reply{err: err}
		}
	}
	for _, c := range cancels {
		close(c)
	}
}

// request manda una petición; wait=false para las notificaciones (sin canal de respuesta).
func (r *rpc) request(id int, method string, args []any, cancellable, wait bool) (chan reply, uint32, error) {
	if args == nil {
		args = []any{}
	}
	js, err := json.Marshal(args)
	if err != nil {
		return nil, 0, err
	}
	var ch chan reply
	if wait {
		ch = make(chan reply, 1)
	}
	proxy := ""
	if id < len(r.names) {
		proxy = r.names[id]
	}
	req, err := r.addPending(ch, proxy, method)
	if err != nil {
		return nil, 0, err
	}
	t := byte(msgRequestJSON)
	if cancellable {
		t = msgRequestJSONCancel
	}
	b := msgHeader(t, req, 1+1+len(method)+4+len(js))
	b = append(b, byte(id), byte(len(method)))
	b = append(b, method...)
	b = binary.BigEndian.AppendUint32(b, uint32(len(js)))
	b = append(b, js...)
	if err := r.p.send(b); err != nil {
		r.dropPending(req)
		return nil, 0, err
	}
	return ch, req, nil
}

func msgHeader(t byte, req uint32, extra int) []byte {
	b := make([]byte, 5, 5+extra)
	b[0] = t
	binary.BigEndian.PutUint32(b[1:], req)
	return b
}

type reader struct {
	b   []byte
	off int
	err error
}

func (r *reader) u8() int {
	if r.off+1 > len(r.b) {
		r.err = errors.New("corto")
		return 0
	}
	v := r.b[r.off]
	r.off++
	return int(v)
}

func (r *reader) u32() int {
	if r.off+4 > len(r.b) {
		r.err = errors.New("corto")
		return 0
	}
	v := binary.BigEndian.Uint32(r.b[r.off:])
	r.off += 4
	return int(v)
}

func (r *reader) bytes(n int) []byte {
	if n < 0 || r.off+n > len(r.b) {
		r.err = errors.New("corto")
		return nil
	}
	v := r.b[r.off : r.off+n]
	r.off += n
	return v
}

// restoreBuffers cambia {"$$ref$$": n} por el buffer n (como {"$buf": base64}) y -1 por null.
func restoreBuffers(js []byte, bufs [][]byte) json.RawMessage {
	if !strings.Contains(string(js), "$$ref$$") {
		return js
	}
	var v any
	if json.Unmarshal(js, &v) != nil {
		return js
	}
	var walk func(any) any
	walk = func(x any) any {
		switch t := x.(type) {
		case map[string]any:
			if ref, ok := t["$$ref$$"].(float64); ok && len(t) == 1 {
				if int(ref) >= 0 && int(ref) < len(bufs) {
					return map[string]string{"$buf": base64.StdEncoding.EncodeToString(bufs[int(ref)])}
				}
				return nil
			}
			for k, v := range t {
				t[k] = walk(v)
			}
		case []any:
			for i := range t {
				t[i] = walk(t[i])
			}
		}
		return x
	}
	out, _ := json.Marshal(walk(v))
	return out
}

func (r *rpc) onMessage(b []byte) {
	rd := &reader{b: b}
	t := rd.u8()
	req := uint32(rd.u32())
	switch t {
	case msgRequestJSON, msgRequestJSONCancel, msgRequestMixed, msgRequestMixedCancel:
		id := rd.u8()
		method := string(rd.bytes(rd.u8()))
		var args []json.RawMessage
		if t == msgRequestJSON || t == msgRequestJSONCancel {
			raw := rd.bytes(rd.u32())
			_ = json.Unmarshal(raw, &args)
		} else {
			n := rd.u8()
			for i := 0; i < n && rd.err == nil; i++ {
				switch rd.u8() {
				case argString:
					args = append(args, json.RawMessage(append([]byte(nil), rd.bytes(rd.u32())...)))
				case argBuffer:
					buf := rd.bytes(rd.u32())
					js, _ := json.Marshal(Buffer(buf))
					args = append(args, js)
				case argSerializedWithBufs:
					nb := rd.u32()
					js := append([]byte(nil), rd.bytes(rd.u32())...)
					var bufs [][]byte
					for k := 0; k < nb; k++ {
						bufs = append(bufs, rd.bytes(rd.u32()))
					}
					args = append(args, restoreBuffers(js, bufs))
				case argUndefined:
					args = append(args, json.RawMessage("null"))
				}
			}
		}
		if rd.err != nil {
			r.log("petición mal formada: %v", rd.err)
			return
		}
		var cancel chan struct{}
		if t == msgRequestJSONCancel || t == msgRequestMixedCancel {
			cancel = make(chan struct{})
			r.mu.Lock()
			r.cancels[req] = cancel
			r.mu.Unlock()
		}
		_ = r.p.send(msgHeader(msgAck, req, 0))
		r.dispatch(req, id, method, args, cancel)
	case msgAck:
	case msgCancel:
		r.mu.Lock()
		if c, ok := r.cancels[req]; ok {
			close(c)
			delete(r.cancels, req)
		}
		r.mu.Unlock()
	case msgReplyOKEmpty, msgReplyOKJSON, msgReplyOKJSONBuffers, msgReplyOKBuffer, msgReplyErrError, msgReplyErrEmpty:
		var rep reply
		switch t {
		case msgReplyOKEmpty:
			rep.val = json.RawMessage("null")
		case msgReplyOKJSON:
			rep.val = append([]byte(nil), rd.bytes(rd.u32())...)
		case msgReplyOKJSONBuffers:
			nb := rd.u32()
			js := append([]byte(nil), rd.bytes(rd.u32())...)
			var bufs [][]byte
			for k := 0; k < nb; k++ {
				bufs = append(bufs, rd.bytes(rd.u32()))
			}
			rep.val = restoreBuffers(js, bufs)
		case msgReplyOKBuffer:
			rep.val, _ = json.Marshal(Buffer(rd.bytes(rd.u32())))
		case msgReplyErrError:
			var e struct {
				Message string `json:"message"`
				Name    string `json:"name"`
			}
			_ = json.Unmarshal(rd.bytes(rd.u32()), &e)
			rep.err = errors.New(strings.TrimSpace(e.Name + ": " + e.Message))
		case msgReplyErrEmpty:
			rep.err = errors.New("error sin detalle")
		}
		r.mu.Lock()
		pr, ok := r.pending[req]
		delete(r.pending, req)
		r.mu.Unlock()
		switch {
		case !ok:
		case pr.ch != nil:
			pr.ch <- rep
		case rep.err != nil:
			r.log("%s.%s: %v", pr.proxy, pr.method, rep.err)
		}
	default:
		r.log("mensaje RPC desconocido %d", t)
	}
}

func (r *rpc) handle(req uint32, id int, method string, args []json.RawMessage, cancel chan struct{}) {
	name := ""
	if id < len(r.names) {
		name = r.names[id]
	}
	if rpcDebug {
		r.log("⇐ %s.%s", name, method)
	}
	r.stats.count(extOfCall(name, method, args))
	var res any
	var err error
	func() {
		defer func() {
			if p := recover(); p != nil {
				err = fmt.Errorf("fallo interno en %s.%s: %v", name, method, p)
			}
		}()
		if h := r.handlers[name]; h != nil {
			res, err = h(method, args, cancel)
		} else if r.fallback != nil {
			res, err = r.fallback(name, method, args)
		}
	}()
	if cancel != nil {
		r.mu.Lock()
		delete(r.cancels, req)
		r.mu.Unlock()
	}
	if err != nil {
		name, msg := "Error", err.Error()
		var ne NamedError
		if errors.As(err, &ne) {
			name, msg = ne.Name, ne.Msg
		}
		js, _ := json.Marshal(map[string]any{"$isError": true, "name": name, "message": msg})
		b := msgHeader(msgReplyErrError, req, 4+len(js))
		b = binary.BigEndian.AppendUint32(b, uint32(len(js)))
		_ = r.p.send(append(b, js...))
		return
	}
	if res == nil || res == Undefined {
		_ = r.p.send(msgHeader(msgReplyOKEmpty, req, 0))
		return
	}
	if buf, ok := res.(Buffer); ok {
		b := msgHeader(msgReplyOKBuffer, req, 4+len(buf))
		b = binary.BigEndian.AppendUint32(b, uint32(len(buf)))
		_ = r.p.send(append(b, buf...))
		return
	}
	js, mErr := json.Marshal(res)
	if mErr != nil {
		_ = r.p.send(msgHeader(msgReplyOKEmpty, req, 0))
		return
	}
	b := msgHeader(msgReplyOKJSON, req, 4+len(js))
	b = binary.BigEndian.AppendUint32(b, uint32(len(js)))
	_ = r.p.send(append(b, js...))
}
