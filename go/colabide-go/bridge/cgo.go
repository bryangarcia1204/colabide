// Package bridge envuelve la API C de colabide-core (libcolabide_core.so).
//
// Requisitos de compilación: cargo build --release -p colabide-core antes de go build.
// El rpath apunta a target/release para desarrollo; con -tags dist (scripts/package.sh), a la
// carpeta del propio ejecutable ($ORIGIN), donde va la librería en el paquete.
package bridge

/*
#cgo CFLAGS: -I${SRCDIR}/../../../crates/colabide-core/include
#cgo LDFLAGS: -L${SRCDIR}/../../../target/release -lcolabide_core
#cgo !dist LDFLAGS: -Wl,-rpath,${SRCDIR}/../../../target/release
#cgo dist LDFLAGS: -Wl,-rpath,$ORIGIN
#include <stdint.h>
#include <stdlib.h>
#include "colabide_core.h"

extern void goCoreEvent(void *user_data, uint32_t kind, char *json);

static int32_t bridge_core_init(const char *cfg, uintptr_t handle) {
	return core_init(cfg, (EventCallback)goCoreEvent, (void *)handle);
}
*/
import "C"

import (
	"encoding/json"
	"errors"
	"fmt"
	"runtime/cgo"
	"sync/atomic"
	"unsafe"
)

// Tipos de evento (espejo de EventKind en crates/colabide-core/src/protocol.rs).
const (
	EvStarted             uint32 = 1
	EvPeerDiscovered      uint32 = 10
	EvPeerLost            uint32 = 11
	EvTransferIncoming    uint32 = 20
	EvTransferProgress    uint32 = 21
	EvTransferVerified    uint32 = 22
	EvTransferCompleted   uint32 = 23
	EvTransferFailed      uint32 = 24
	EvTransferQuarantined uint32 = 25
	EvTransferRequest     uint32 = 26
	EvJoinRequest         uint32 = 30
	EvPolicyReceived      uint32 = 31
	EvDocUpdate           uint32 = 40
	EvDocChanged          uint32 = 41
	EvDocCursors          uint32 = 42
	EvDocReset            uint32 = 43
	EvFilesChanged        uint32 = 44
	EvDocSaved            uint32 = 45
	EvLspDiagnostics      uint32 = 46
	EvLspStatus           uint32 = 47
	EvNetPath             uint32 = 48
	EvAppRequest          uint32 = 49
	EvGuestBuildFile      uint32 = 50
	EvLog                 uint32 = 90
)

// Event es una copia en memoria de Go del evento emitido por Rust.
type Event struct {
	Kind uint32
	JSON []byte
}

// Type devuelve el campo "type" del JSON (p. ej. "transfer_progress").
func (e Event) Type() string {
	var v struct {
		Type string `json:"type"`
	}
	_ = json.Unmarshal(e.JSON, &v)
	return v.Type
}

// Core es el único core del proceso (la librería Rust es un singleton).
type Core struct {
	handle  cgo.Handle
	events  chan Event
	dropped atomic.Uint64
}

var statusText = map[int32]string{
	-1: "argumento inválido", -2: "no inicializado", -3: "ya inicializado",
	-4: "error de runtime", -5: "error de cripto", -6: "error de E/S", -7: "no encontrado",
	-99: "panic en el core", -100: "no implementado",
}

func statusErr(op string, s C.int32_t) error {
	if s == 0 {
		return nil
	}
	msg, ok := statusText[int32(s)]
	if !ok {
		msg = "desconocido"
	}
	return fmt.Errorf("%s: %s (%d)", op, msg, int32(s))
}

// Init carga la configuración (cualquier valor serializable a JSON, ver CoreConfig).
func Init(config any) (*Core, error) {
	raw, err := json.Marshal(config)
	if err != nil {
		return nil, err
	}
	c := &Core{events: make(chan Event, 1024)}
	c.handle = cgo.NewHandle(c)
	cs := C.CString(string(raw))
	defer C.free(unsafe.Pointer(cs))
	if err := statusErr("core_init", C.bridge_core_init(cs, C.uintptr_t(c.handle))); err != nil {
		c.handle.Delete()
		return nil, err
	}
	return c, nil
}

// Events entrega los eventos del core. Los de progreso se descartan si nadie lee.
func (c *Core) Events() <-chan Event { return c.events }

// Dropped cuenta los eventos de progreso descartados por saturación.
func (c *Core) Dropped() uint64 { return c.dropped.Load() }

func (c *Core) Start() error { return statusErr("core_start", C.core_start()) }

func takeString(p *C.char) string {
	if p == nil {
		return ""
	}
	defer C.core_free_string(p)
	return C.GoString(p)
}

func (c *Core) Fingerprint() string { return takeString(C.core_fingerprint()) }

func Version() string { return takeString(C.core_version()) }

// SendFile pide al core que envíe `path` a `addr` comprobando la huella `fingerprint`.
func (c *Core) SendFile(addr, fingerprint, path string) (string, error) {
	req, _ := json.Marshal(map[string]string{"addr": addr, "fingerprint": fingerprint, "path": path})
	cs := C.CString(string(req))
	defer C.free(unsafe.Pointer(cs))
	var resp struct {
		TransferID string `json:"transfer_id"`
		Error      string `json:"error"`
	}
	if err := json.Unmarshal([]byte(takeString(C.core_send_file(cs))), &resp); err != nil {
		return "", err
	}
	if resp.Error != "" {
		return "", errors.New(resp.Error)
	}
	return resp.TransferID, nil
}

// ErrExpired: la pregunta del core ya no existe (caducó o ya se respondió).
var ErrExpired = errors.New("la solicitud ya no está pendiente")

// Respond contesta a una pregunta del core (transfer_request, join_request).
func (c *Core) Respond(requestID string, accept bool, reason string, payload any) error {
	b, err := json.Marshal(map[string]any{"request_id": requestID, "accept": accept, "reason": reason, "payload": payload})
	if err != nil {
		return err
	}
	cs := C.CString(string(b))
	defer C.free(unsafe.Pointer(cs))
	st := C.core_respond(cs)
	if st == -7 {
		return ErrExpired
	}
	return statusErr("core_respond", st)
}

// PeerResponse es la respuesta de otro par a Request.
type PeerResponse struct {
	Status int             `json:"status"`
	Body   json.RawMessage `json:"body"`
	Error  string          `json:"error"`
}

// Request hace un POST por mTLS con pinning a `addr` (sólo rutas /room/*).
// Bloquea hasta la respuesta: llamar desde una goroutine.
func (c *Core) Request(addr, fingerprint, path string, body any) (PeerResponse, error) {
	var out PeerResponse
	b, err := json.Marshal(map[string]any{"addr": addr, "fingerprint": fingerprint, "path": path, "body": body})
	if err != nil {
		return out, err
	}
	cs := C.CString(string(b))
	defer C.free(unsafe.Pointer(cs))
	if err := json.Unmarshal([]byte(takeString(C.core_request(cs))), &out); err != nil {
		return out, err
	}
	if out.Error != "" {
		return out, errors.New(out.Error)
	}
	return out, nil
}

// Sign firma `msg` con la clave Ed25519 del core. Devuelve firma y clave pública (hex).
func (c *Core) Sign(msg string) (signature, publicKey string, err error) {
	cs := C.CString(msg)
	defer C.free(unsafe.Pointer(cs))
	var out struct {
		Signature string `json:"signature"`
		PublicKey string `json:"public_key"`
		Error     string `json:"error"`
	}
	if err := json.Unmarshal([]byte(takeString(C.core_sign(cs))), &out); err != nil {
		return "", "", err
	}
	if out.Error != "" {
		return "", "", errors.New(out.Error)
	}
	return out.Signature, out.PublicKey, nil
}

// Doc llama a core_doc (documentos colaborativos). `req` lleva "op" y sus
// parámetros; devuelve el JSON de respuesta. Las operaciones que hablan con el
// anfitrión (open, close, files, sync en un invitado) bloquean.
func (c *Core) Doc(req map[string]any) (json.RawMessage, error) {
	b, err := json.Marshal(req)
	if err != nil {
		return nil, err
	}
	cs := C.CString(string(b))
	defer C.free(unsafe.Pointer(cs))
	out := takeString(C.core_doc(cs))
	var e struct {
		Error string `json:"error"`
	}
	if json.Unmarshal([]byte(out), &e) == nil && e.Error != "" {
		return nil, errors.New(e.Error)
	}
	return json.RawMessage(out), nil
}

// CancelFrom corta las transferencias entrantes de un emisor (permiso revocado).
// Bloquea un momento si hay un chunk escribiéndose.
func (c *Core) CancelFrom(fingerprint, reason string) int {
	b, _ := json.Marshal(map[string]string{"sender_fingerprint": fingerprint, "reason": reason})
	cs := C.CString(string(b))
	defer C.free(unsafe.Pointer(cs))
	return int(C.core_cancel_from(cs))
}

// Verify comprueba una firma Ed25519 hecha por cualquier core.
func Verify(msg, signature, publicKey string) bool {
	b, _ := json.Marshal(map[string]string{"message": msg, "signature": signature, "public_key": publicKey})
	cs := C.CString(string(b))
	defer C.free(unsafe.Pointer(cs))
	return C.core_verify(cs) == 1
}

// Shutdown para el core. Después no se debe usar c.
func (c *Core) Shutdown() error {
	err := statusErr("core_shutdown", C.core_shutdown())
	c.handle.Delete()
	return err
}

//export goCoreEvent
func goCoreEvent(userData unsafe.Pointer, kind C.uint32_t, js *C.char) {
	// Se ejecuta en un hilo de tokio: copiar y volver sin bloquear.
	c, ok := cgo.Handle(uintptr(userData)).Value().(*Core)
	if !ok {
		return
	}
	ev := Event{Kind: uint32(kind), JSON: []byte(C.GoString(js))}
	select {
	case c.events <- ev:
	default:
		if ev.Kind == EvTransferProgress {
			c.dropped.Add(1) // el progreso se puede perder; llegará otro
			return
		}
		go func() { c.events <- ev }() // los eventos de estado no se pierden
	}
}
