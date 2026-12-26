// Package session gestiona salas, invitados, solicitudes de entrada y
// políticas de permisos firmadas. Ver docs/security-model.md.
package session

import (
	"crypto/rand"
	"encoding/base32"
	"errors"
	"fmt"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode"
)

// Permission es un conjunto de bits.
type Permission uint32

const (
	PermRead Permission = 1 << iota
	PermWrite
	PermExecute
	PermTerminal
	PermGitCommit
	PermGitPush
	PermGitPull
	PermChat
	PermAudio
	PermVideo
	PermFileSend
	PermFileReceive
	PermNet        // peticiones HTTP desde la red del anfitrión (cliente de APIs)
	PermAdmin      // puede elegir el relevo de la llamada y hacer de relevo
	PermContainers // ver y manejar los contenedores (Podman/Docker/Kubernetes) del anfitrión
)

// DefaultGuest: mínimo privilegio. El anfitrión amplía a mano.
// Audio y vídeo: entrar en la llamada es decisión del invitado; el anfitrión puede quitarlos.
const DefaultGuest = PermRead | PermChat | PermFileSend | PermFileReceive | PermAudio | PermVideo

// PolicyTTL: una política caduca si el anfitrión no la renueva.
const PolicyTTL = 30 * 24 * time.Hour

const pendingTTL = 2 * time.Minute

var permNames = map[Permission]string{
	PermRead: "read", PermWrite: "write", PermExecute: "execute", PermTerminal: "terminal",
	PermGitCommit: "git.commit", PermGitPush: "git.push", PermGitPull: "git.pull", PermChat: "chat",
	PermAudio: "audio", PermVideo: "video", PermFileSend: "file.send", PermFileReceive: "file.receive",
	PermNet: "net", PermAdmin: "admin", PermContainers: "containers",
}

// Names devuelve los nombres de los permisos activos, en orden fijo.
func (p Permission) Names() []string {
	out := []string{}
	for bit := PermRead; bit <= PermContainers; bit <<= 1 {
		if p&bit != 0 {
			out = append(out, permNames[bit])
		}
	}
	return out
}

// ParsePerms convierte nombres en bits. "none" o lista vacía = sin permisos.
func ParsePerms(names []string) (Permission, error) {
	var p Permission
	for _, n := range names {
		n = strings.TrimSpace(strings.ToLower(n))
		if n == "" || n == "none" {
			continue
		}
		found := false
		for bit, name := range permNames {
			if name == n {
				p |= bit
				found = true
			}
		}
		if !found {
			return 0, fmt.Errorf("permiso desconocido: %q", n)
		}
	}
	return p, nil
}

type Guest struct {
	Fingerprint   string     `json:"fingerprint"`
	Alias         string     `json:"alias"`
	Addr          string     `json:"addr"`
	Perms         Permission `json:"-"`
	PermNames     []string   `json:"perms"`
	PolicyVersion uint64     `json:"policy_version"`
	JoinedAt      time.Time  `json:"joined_at"`
	// LastSeen: última vez que entró. Quien lleva más de GuestIdleTTL sin venir vuelve a
	// necesitar la aprobación del anfitrión.
	LastSeen time.Time `json:"last_seen"`
}

// GuestIdleTTL: tras este tiempo sin entrar, el acceso automático caduca.
const GuestIdleTTL = 30 * 24 * time.Hour

// BanTTL: lo que dura el veto tras una expulsión (por huella y por dirección).
const BanTTL = 24 * time.Hour

// maxPendingPerIP: solicitudes vivas desde una misma dirección (crear huellas es gratis).
const maxPendingPerIP = 3

// JoinRequest es una solicitud de entrada esperando al anfitrión.
type JoinRequest struct {
	RequestID   string    `json:"request_id"`
	RoomID      string    `json:"room_id"`
	Fingerprint string    `json:"fingerprint"`
	Alias       string    `json:"alias"`
	Addr        string    `json:"addr"`
	At          time.Time `json:"at"`
}

// Policy es lo que el anfitrión firma para cada invitado. Se firma el JSON
// exacto que se transmite, así que no hace falta canonicalizar.
type Policy struct {
	RoomID           string   `json:"room_id"`
	HostFingerprint  string   `json:"host_fingerprint"`
	HostSignKey      string   `json:"host_sign_key"`
	GuestFingerprint string   `json:"guest_fingerprint"`
	Perms            []string `json:"perms"`
	Version          uint64   `json:"version"`
	IssuedAt         int64    `json:"issued_at"`
	ExpiresAt        int64    `json:"expires_at"`
}

// Check valida los campos de una política ya verificada criptográficamente.
func (p Policy) Check(roomID, hostFP, guestFP string, now time.Time) error {
	switch {
	case roomID != "" && p.RoomID != roomID:
		return errors.New("la política es de otra sala")
	case !strings.EqualFold(p.HostFingerprint, hostFP):
		return errors.New("la política no es del anfitrión de la sala")
	case !strings.EqualFold(p.GuestFingerprint, guestFP):
		return errors.New("la política es para otro invitado")
	case now.Unix() >= p.ExpiresAt:
		return errors.New("la política ha caducado")
	}
	return nil
}

// Room es una sala alojada por este nodo.
type Room struct {
	mu              sync.RWMutex
	ID              string `json:"id"`
	Folder          string `json:"folder"`
	HostFingerprint string `json:"host_fingerprint"`
	HostAddr        string `json:"host_addr"`
	AutoApprove     bool   `json:"auto_approve"`
	guests          map[string]*Guest
	pending         map[string]JoinRequest
	banned          map[string]time.Time // "fp:<HUELLA>" / "ip:<dirección>" → hasta
}

func addrHost(addr string) string {
	if i := strings.LastIndex(addr, ":"); i > 0 && !strings.HasSuffix(addr, "]") {
		addr = addr[:i]
	}
	return strings.Trim(addr, "[]")
}

// Ban veta una huella (y su dirección) durante d. Lo usa la expulsión.
func (r *Room) Ban(fp, addr string, d time.Duration) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.banned == nil {
		r.banned = map[string]time.Time{}
	}
	until := time.Now().Add(d)
	r.banned["fp:"+key(fp)] = until
	if h := addrHost(addr); h != "" {
		r.banned["ip:"+h] = until
	}
}

// Unban levanta el veto de una huella.
func (r *Room) Unban(fp string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.banned, "fp:"+key(fp))
}

// Banned: ¿está vetada esta huella o esta dirección?
func (r *Room) Banned(fp, addr string) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	now := time.Now()
	for k, t := range r.banned {
		if now.After(t) {
			delete(r.banned, k)
		}
	}
	if _, ok := r.banned["fp:"+key(fp)]; ok {
		return true
	}
	h := addrHost(addr)
	_, ok := r.banned["ip:"+h]
	return h != "" && ok
}

// Stale: el invitado existe pero lleva demasiado sin entrar (pide aprobación otra vez).
func (r *Room) Stale(fp string, now time.Time) bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	g, ok := r.guests[key(fp)]
	if !ok {
		return false
	}
	last := g.LastSeen
	if last.IsZero() {
		last = g.JoinedAt
	}
	return now.Sub(last) > GuestIdleTTL
}

func newID() string {
	b := make([]byte, 5)
	_, _ = rand.Read(b)
	return strings.ToLower(base32.StdEncoding.WithPadding(base32.NoPadding).EncodeToString(b))
}

func key(fp string) string { return strings.ToUpper(fp) }

// maxPending: solicitudes de entrada vivas a la vez (contra quien inunde al anfitrión).
const maxPending = 16

// AddPending apunta una solicitud: una por huella (la nueva sustituye a la vieja) y como mucho
// maxPending. Devuelve false si se descarta.
func (r *Room) AddPending(j JoinRequest) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	sameIP := 0
	for id, p := range r.pending {
		if time.Since(p.At) > pendingTTL || strings.EqualFold(p.Fingerprint, j.Fingerprint) {
			delete(r.pending, id)
			continue
		}
		if h := addrHost(j.Addr); h != "" && addrHost(p.Addr) == h {
			sameIP++
		}
	}
	if len(r.pending) >= maxPending || sameIP >= maxPendingPerIP {
		return false
	}
	r.pending[j.RequestID] = j
	return true
}

// CleanAlias: imprimible, sin saltos ni marcas de dirección de texto, como mucho 40 caracteres,
// y nunca haciéndose pasar por el anfitrión.
func CleanAlias(s string) string {
	var b strings.Builder
	n, marks := 0, 0
	for _, c := range s {
		if n >= 40 {
			break
		}
		// Fuera: control, formato (marcas de dirección, ZWJ, ZWSP…), privados, sustitutos y
		// montones de marcas combinadas («zalgo»).
		if unicode.In(c, unicode.Cc, unicode.Cf, unicode.Co, unicode.Cs) || c == '<' || c == '>' || c == 0xfffd {
			continue
		}
		if unicode.Is(unicode.Mn, c) || unicode.Is(unicode.Me, c) {
			if marks >= 1 {
				continue
			}
			marks++
		} else {
			marks = 0
		}
		if unicode.IsSpace(c) {
			c = ' '
		}
		b.WriteRune(c)
		n++
	}
	out := strings.Join(strings.Fields(b.String()), " ")
	sk := AliasSkeleton(out)
	if sk == "" {
		return "invitado"
	}
	for _, w := range reservedAliases {
		if strings.Contains(sk, w) {
			return "invitado"
		}
	}
	return out
}

// reservedAliases: nadie se llama (ni parecido) así; ya en forma AliasSkeleton.
var reservedAliases = func() []string {
	var out []string
	for _, w := range []string{"anfitri", "host", "admin", "colabide", "sistema", "system", "root", "soporte", "support"} {
		out = append(out, AliasSkeleton(w))
	}
	return out
}()

// homoglyphs: letras de otros alfabetos (y dígitos) que se ven como latinas.
var homoglyphs = map[rune]rune{
	'а': 'a', 'е': 'e', 'о': 'o', 'р': 'p', 'с': 'c', 'у': 'y', 'х': 'x', 'і': 'i', 'ј': 'j', 'ѕ': 's',
	'һ': 'h', 'ԁ': 'd', 'ԛ': 'q', 'ԝ': 'w', 'к': 'k', 'м': 'm', 'н': 'h', 'т': 't', 'в': 'b', 'ӏ': 'i',
	'α': 'a', 'ο': 'o', 'ρ': 'p', 'ν': 'v', 'τ': 't', 'ι': 'i', 'κ': 'k', 'χ': 'x', 'υ': 'u', 'ε': 'e', 'η': 'n',
	'0': 'o', '1': 'i', 'l': 'i', '3': 'e', '4': 'a', '5': 's', '7': 't', '@': 'a', '$': 's', '|': 'i', '!': 'i',
	'ı': 'i', 'ł': 'i', 'ø': 'o', 'đ': 'd', 'ß': 's', 'æ': 'a', 'œ': 'o',
}

// AliasSkeleton: forma «como se ve» para comparar nombres: minúsculas, sin acentos ni marcas,
// letras parecidas unificadas (Cyrillic «а» = «a», «0» = «o», anchos completos…) y sin
// espacios ni signos. «Ana», «АNA», «A n a» y «Ána» dan lo mismo.
func AliasSkeleton(s string) string {
	var b strings.Builder
	for _, c := range strings.ToLower(s) {
		if c >= 0xff01 && c <= 0xff5e { // ancho completo → ASCII
			c -= 0xfee0
		}
		if unicode.Is(unicode.Mn, c) || unicode.Is(unicode.Me, c) {
			continue
		}
		if r, ok := homoglyphs[c]; ok {
			c = r
		}
		// letras latinas con diacrítico precompuesto → base (á→a, ñ→n…)
		if r, ok := latinBase[c]; ok {
			c = r
		}
		if unicode.IsLetter(c) || unicode.IsDigit(c) {
			b.WriteRune(c)
		}
	}
	return b.String()
}

var latinBase = func() map[rune]rune {
	m := map[rune]rune{}
	groups := map[rune]string{
		'a': "àáâãäåāăąǎ", 'c': "çćĉċč", 'd': "ď", 'e': "èéêëēĕėęě", 'g': "ĝğġģ", 'h': "ĥħ",
		'i': "ìíîïĩīĭįǐ", 'j': "ĵ", 'k': "ķ", 'l': "ĺļľŀ", 'n': "ñńņňŉ", 'o': "òóôõöōŏőǒ",
		'r': "ŕŗř", 's': "śŝşš", 't': "ţťŧ", 'u': "ùúûüũūŭůűųǔ", 'w': "ŵ", 'y': "ýÿŷ", 'z': "źżž",
	}
	for base, s := range groups {
		for _, c := range s {
			m[c] = base
		}
	}
	return m
}()

func (r *Room) TakePending(id string) (JoinRequest, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	j, ok := r.pending[id]
	delete(r.pending, id)
	return j, ok
}

// Pending lista las solicitudes vivas (las caducadas se descartan).
func (r *Room) Pending() []JoinRequest {
	r.mu.Lock()
	defer r.mu.Unlock()
	out := []JoinRequest{}
	for id, j := range r.pending {
		if time.Since(j.At) > pendingTTL {
			delete(r.pending, id)
			continue
		}
		out = append(out, j)
	}
	sort.Slice(out, func(a, b int) bool { return out[a].At.Before(out[b].At) })
	return out
}

func snapshot(g *Guest) Guest {
	c := *g
	c.PermNames = g.Perms.Names()
	return c
}

// Admit da de alta (o actualiza) a un invitado y sube la versión de su política.
// Si ya era invitado conserva sus permisos.
func (r *Room) Admit(fp, alias, addr string, perms Permission) Guest {
	r.mu.Lock()
	defer r.mu.Unlock()
	g, ok := r.guests[key(fp)]
	if !ok {
		g = &Guest{Fingerprint: key(fp), Perms: perms, JoinedAt: time.Now()}
		r.guests[key(fp)] = g
	}
	alias = CleanAlias(alias)
	// Sin dos invitados con el mismo nombre visible.
	base, n := alias, 2
	for taken := true; taken; {
		taken = false
		for k, o := range r.guests {
			if k != key(fp) && AliasSkeleton(o.Alias) == AliasSkeleton(alias) {
				taken = true
				alias = fmt.Sprintf("%s (%d)", base, n)
				n++
				break
			}
		}
	}
	g.Alias, g.Addr = alias, addr
	g.LastSeen = time.Now()
	g.PolicyVersion++
	return snapshot(g)
}

func (r *Room) Guest(fp string) (Guest, bool) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	g, ok := r.guests[key(fp)]
	if !ok {
		return Guest{}, false
	}
	return snapshot(g), true
}

// SetPerms reemplaza los permisos (revocación en caliente = quitar bits).
func (r *Room) SetPerms(fp string, p Permission) (Guest, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	g, ok := r.guests[key(fp)]
	if !ok {
		return Guest{}, false
	}
	g.Perms = p
	g.PolicyVersion++
	return snapshot(g), true
}

// Remove expulsa a un invitado. Devuelve su estado final (permisos vacíos,
// versión nueva) para firmar y enviarle la política de expulsión.
func (r *Room) Remove(fp string) (Guest, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	g, ok := r.guests[key(fp)]
	if !ok {
		return Guest{}, false
	}
	delete(r.guests, key(fp))
	g.Perms = 0
	g.PolicyVersion++
	return snapshot(g), true
}

// Allowed: el anfitrión puede todo; un invitado sólo lo que diga su política.
func (r *Room) Allowed(fp string, p Permission) bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if strings.EqualFold(fp, r.HostFingerprint) {
		return true
	}
	g, ok := r.guests[key(fp)]
	return ok && g.Perms&p == p
}

func (r *Room) Guests() []Guest {
	r.mu.RLock()
	defer r.mu.RUnlock()
	out := make([]Guest, 0, len(r.guests))
	for _, g := range r.guests {
		out = append(out, snapshot(g))
	}
	sort.Slice(out, func(a, b int) bool { return out[a].JoinedAt.Before(out[b].JoinedAt) })
	return out
}

// PolicyFor construye la política (sin firmar) de un invitado.
func (r *Room) PolicyFor(g Guest, hostSignKey string, now time.Time) Policy {
	return Policy{
		RoomID:           r.ID,
		HostFingerprint:  r.HostFingerprint,
		HostSignKey:      hostSignKey,
		GuestFingerprint: g.Fingerprint,
		Perms:            g.Perms.Names(),
		Version:          g.PolicyVersion,
		IssuedAt:         now.Unix(),
		ExpiresAt:        now.Add(PolicyTTL).Unix(),
	}
}

// RemoteRoom es una sala a la que este nodo se ha unido como invitado.
type RemoteRoom struct {
	ID              string     `json:"id"`
	HostAddr        string     `json:"host_addr"`
	HostFingerprint string     `json:"host_fingerprint"`
	HostSignKey     string     `json:"host_sign_key"`
	Policy          Policy     `json:"policy"`
	Perms           Permission `json:"-"`
}

// Manager guarda la sala propia y la sala remota (si se unió a una).
type Manager struct {
	mu     sync.RWMutex
	hosted *Room
	joined *RemoteRoom
}

var ErrNoRoom = errors.New("no estás en ninguna sala")

func (m *Manager) Create(folder, hostFingerprint, hostAddr string, autoApprove bool) *Room {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.hosted = &Room{
		ID: newID(), Folder: folder, HostFingerprint: key(hostFingerprint), HostAddr: hostAddr,
		AutoApprove: autoApprove, guests: map[string]*Guest{}, pending: map[string]JoinRequest{},
	}
	return m.hosted
}

func (m *Manager) Hosted() *Room {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.hosted
}

// SetJoined guarda la sala remota con su política ya verificada.
func (m *Manager) SetJoined(rr RemoteRoom) {
	m.mu.Lock()
	defer m.mu.Unlock()
	rr.HostFingerprint = key(rr.HostFingerprint)
	m.joined = &rr
}

// UpdatePolicy aplica una política nueva (ya verificada) si es más reciente.
func (m *Manager) UpdatePolicy(p Policy, perms Permission) bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.joined == nil || p.Version <= m.joined.Policy.Version {
		return false
	}
	m.joined.Policy, m.joined.Perms = p, perms
	return true
}

func (m *Manager) Joined() (RemoteRoom, error) {
	m.mu.RLock()
	defer m.mu.RUnlock()
	if m.joined == nil {
		return RemoteRoom{}, ErrNoRoom
	}
	return *m.joined, nil
}
