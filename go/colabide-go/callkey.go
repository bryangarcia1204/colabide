package main

// Clave de la llamada (cifrado de extremo a extremo de la voz, el vídeo y la pantalla; ver
// crates/colabide-core/src/media.rs). La crea el anfitrión y se la da a cada invitado con permiso
// de audio o vídeo por su canal directo con él (/room/app, mTLS con la huella fijada), nunca por el
// relevo. Cuando alguien que la tenía sale o pierde el permiso, se crea otra (época nueva) y se
// reparte a los que quedan: quien se fue no puede descifrar lo que viene después.

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"log"
	"strings"
	"sync"
	"time"

	"colabide/go/session"
)

var callKey struct {
	mu      sync.Mutex
	room    string
	epoch   uint8
	key     []byte
	holders map[string]bool
	// signers: huella → clave pública Ed25519 (hex) con la que firma sus paquetes. Cada invitado
	// da la suya por su propio canal mTLS; el anfitrión reparte la tabla sólo por canales
	// directos. Sin ella, cualquiera con la clave de la llamada (o un relevo) podría hablar «como»
	// el anfitrión u otro invitado.
	signers map[string]string
}

// signersLocked: la tabla vigente (anfitrión incluido). Con callKey.mu cogido.
func (a *App) signersLocked() map[string]string {
	out := map[string]string{strings.ToUpper(a.fp): a.signKey}
	for k, v := range callKey.signers {
		out[k] = v
	}
	return out
}

func (a *App) setCoreSigners(m map[string]string) {
	if _, err := a.core.Doc(map[string]any{"op": "media_signers", "signers": m}); err != nil {
		log.Printf("firmas de la llamada: %v", err)
	}
}

// validSignKey: 32 bytes en hex.
func validSignKey(s string) bool {
	b, err := hex.DecodeString(s)
	return err == nil && len(b) == 32
}

func (a *App) setCoreKey(epoch uint8, key []byte) {
	if _, err := a.core.Doc(map[string]any{"op": "media_key", "epoch": epoch, "key": hex.EncodeToString(key)}); err != nil {
		log.Printf("clave de la llamada: %v", err)
	}
}

// callKeySync: tras cada cambio de la sala (anfitrión). Reparte o cambia la clave.
func (a *App) callKeySync() {
	r := a.rooms.Hosted()
	callKey.mu.Lock()
	if r == nil {
		callKey.room, callKey.key, callKey.holders, callKey.signers = "", nil, nil, nil
		callKey.mu.Unlock()
		return
	}
	cur := map[string]session.Guest{}
	for _, g := range r.Guests() {
		if g.Perms&(session.PermAudio|session.PermVideo) != 0 {
			cur[g.Fingerprint] = g
		}
	}
	rotate := callKey.key == nil || callKey.room != r.ID
	for fp := range callKey.holders {
		if _, ok := cur[fp]; !ok {
			rotate = true // salió o perdió el permiso: clave nueva para los demás
		}
	}
	if rotate {
		k := make([]byte, 32)
		if _, err := rand.Read(k); err != nil {
			callKey.mu.Unlock()
			log.Printf("clave de la llamada: %v", err)
			return
		}
		callKey.room, callKey.key, callKey.holders = r.ID, k, map[string]bool{}
		callKey.epoch++
		a.setCoreKey(callKey.epoch, k)
		// Quien ya no está, fuera de la tabla de firmas.
		for fp := range callKey.signers {
			if _, ok := cur[fp]; !ok {
				delete(callKey.signers, fp)
			}
		}
		a.setCoreSigners(a.signersLocked())
		a.audit.Record("call_key_rotated", map[string]any{"room": r.ID, "epoch": callKey.epoch, "members": len(cur)})
	}
	var send []session.Guest
	for fp, g := range cur {
		if !callKey.holders[fp] {
			callKey.holders[fp] = true
			send = append(send, g)
		}
	}
	epoch, key, signers := callKey.epoch, callKey.key, a.signersLocked()
	callKey.mu.Unlock()
	for _, g := range send {
		go a.pushCallKey(g, epoch, key, signers)
	}
}

// pushCallKey: al invitado por su canal directo (con reintentos; si no llega, la pedirá él).
func (a *App) pushCallKey(g session.Guest, epoch uint8, key []byte, signers map[string]string) {
	body := map[string]any{"method": "call_key", "params": map[string]any{"epoch": epoch, "key": hex.EncodeToString(key), "signers": signers}}
	for i, wait := 0, time.Second; i < 5; i, wait = i+1, wait*2 {
		if res, err := a.core.Request(g.Addr, g.Fingerprint, "/room/app", body); err == nil {
			// El invitado contesta con su clave de firma (por este mismo canal mTLS, con su huella).
			var r struct {
				OK     bool `json:"ok"`
				Result struct {
					SignKey string `json:"sign_key"`
				} `json:"result"`
			}
			if json.Unmarshal(res.Body, &r) == nil && r.OK && validSignKey(r.Result.SignKey) {
				a.registerSigner(g.Fingerprint, strings.ToUpper(r.Result.SignKey))
			}
			return
		}
		time.Sleep(wait)
	}
	callKey.mu.Lock()
	if callKey.epoch == epoch && callKey.holders != nil {
		delete(callKey.holders, g.Fingerprint)
	}
	callKey.mu.Unlock()
}

// callKeyFor: un invitado la pide (al unirse o si no le llegó) y da su clave de firma.
func (a *App) callKeyFor(g session.Guest, params json.RawMessage) (map[string]any, error) {
	if g.Perms&(session.PermAudio|session.PermVideo) == 0 {
		return nil, errors.New("sin permiso de audio ni de vídeo")
	}
	var p struct {
		SignKey string `json:"sign_key"`
	}
	_ = json.Unmarshal(params, &p)
	if p.SignKey != "" && !validSignKey(p.SignKey) {
		return nil, errors.New("clave de firma inválida")
	}
	if p.SignKey != "" {
		a.registerSigner(g.Fingerprint, strings.ToUpper(p.SignKey))
	}
	callKey.mu.Lock()
	if callKey.key == nil {
		callKey.mu.Unlock()
		a.callKeySync()
		callKey.mu.Lock()
	}
	defer callKey.mu.Unlock()
	if callKey.key == nil {
		return nil, errors.New("aún no hay clave")
	}
	if callKey.holders != nil {
		callKey.holders[g.Fingerprint] = true
	}
	return map[string]any{"epoch": callKey.epoch, "key": hex.EncodeToString(callKey.key), "signers": a.signersLocked()}, nil
}

// registerSigner: guarda la clave de firma de un invitado (la da él por su canal autenticado:
// sólo puede hablar por sí mismo) y, si es nueva, reparte la tabla a los demás.
func (a *App) registerSigner(fp, key string) {
	fp = strings.ToUpper(fp)
	callKey.mu.Lock()
	if callKey.signers == nil {
		callKey.signers = map[string]string{}
	}
	if callKey.signers[fp] == key {
		callKey.mu.Unlock()
		return
	}
	callKey.signers[fp] = key
	signers := a.signersLocked()
	var to []string
	for h := range callKey.holders {
		if !strings.EqualFold(h, fp) {
			to = append(to, h)
		}
	}
	callKey.mu.Unlock()
	a.setCoreSigners(signers)
	r := a.rooms.Hosted()
	if r == nil {
		return
	}
	for _, h := range to {
		if g, ok := r.Guest(h); ok {
			go func(g session.Guest) {
				body := map[string]any{"method": "call_signers", "params": map[string]any{"signers": signers}}
				_, _ = a.core.Request(g.Addr, g.Fingerprint, "/room/app", body)
			}(g)
		}
	}
}

// pullCallKey: invitado, al entrar en la sala.
func (a *App) pullCallKey() {
	for i := 0; i < 5; i++ {
		j, ok := a.remoteRoom()
		if !ok {
			return
		}
		res, err := a.askHost(j, "call.key", map[string]any{"sign_key": a.signKey})
		if err == nil {
			a.applyCallKey(res)
			return
		}
		time.Sleep(time.Duration(i+1) * time.Second)
	}
}

func (a *App) applyCallKey(raw []byte) {
	var p struct {
		Epoch   uint8             `json:"epoch"`
		Key     string            `json:"key"`
		Signers map[string]string `json:"signers"`
	}
	if json.Unmarshal(raw, &p) != nil {
		return
	}
	a.applySigners(p.Signers)
	k, err := hex.DecodeString(p.Key)
	if err != nil || len(k) != 32 {
		return
	}
	a.setCoreKey(p.Epoch, k)
}

// applySigners: invitado; la tabla de firmas que manda el anfitrión por su canal directo.
func (a *App) applySigners(m map[string]string) {
	clean := map[string]string{}
	for fp, k := range m {
		if validSignKey(k) {
			clean[strings.ToUpper(fp)] = strings.ToUpper(k)
		}
	}
	// La del anfitrión, la de la invitación (firmada), no la que diga la tabla.
	if j, ok := a.remoteRoom(); ok && validSignKey(j.HostSignKey) {
		clean[strings.ToUpper(j.HostFingerprint)] = strings.ToUpper(j.HostSignKey)
	}
	a.setCoreSigners(clean)
}
