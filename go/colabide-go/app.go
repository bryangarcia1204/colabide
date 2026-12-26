package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"colabide/go/audit"
	"colabide/go/bridge"
	"colabide/go/fanout"
	"colabide/go/ipc"
	"colabide/go/mcp"
	"colabide/go/quarantine"
	"colabide/go/session"
)

// App une el core, las salas, el IPC y la auditoría.
type App struct {
	core       *bridge.Core
	srv        *ipc.Server
	rooms      *session.Manager
	audit      *audit.Log
	quarantine *quarantine.Store
	fp         string
	signKey    string
	alias      string
	port       int

	peersMu sync.Mutex
	peers   map[string]Peer

	statePath string

	fan, up    *fanout.Fanout
	docMu      sync.Mutex
	docReaders map[string]bool

	netMu    sync.Mutex
	netPaths map[string]netPath // id iroh → último camino
	netSent  bool

	dataDir string
	mcp     *mcp.Host // servidores MCP (Fase 6): arrancan al primer uso
	mcpMu   sync.Mutex
	mcpProj string
}

// save guarda salas e invitados tras cada cambio (rooms.json).
func (a *App) save() {
	if err := a.rooms.Save(a.statePath); err != nil {
		log.Printf("guardar salas: %v", err)
	}
	a.pushDocRoom()
	a.pushNet() // los nombres de las conexiones por internet pueden haber cambiado
	a.mcpReload()
}

// ---------------- conexiones por internet (Fase 7.1) ----------------

type netPath struct {
	ID    string `json:"id"`
	Path  string `json:"path"`
	RTTms int    `json:"rtt_ms"`
}

func (a *App) onNetPath(raw []byte) {
	var p netPath
	if json.Unmarshal(raw, &p) != nil || p.ID == "" {
		return
	}
	a.netMu.Lock()
	if a.netPaths == nil {
		a.netPaths = map[string]netPath{}
	}
	if p.Path == "closed" {
		delete(a.netPaths, p.ID)
	} else {
		a.netPaths[p.ID] = p
	}
	a.netMu.Unlock()
	a.pushNet()
}

// pushNet manda a la UI cada conexión por internet con quién es (invitado o anfitrión).
func (a *App) pushNet() {
	a.netMu.Lock()
	paths := make([]netPath, 0, len(a.netPaths))
	for _, p := range a.netPaths {
		paths = append(paths, p)
	}
	// Sin conexiones por internet (lo normal en la LAN) no se molesta a la UI.
	if len(paths) == 0 && !a.netSent {
		a.netMu.Unlock()
		return
	}
	a.netSent = len(paths) > 0
	a.netMu.Unlock()
	a.notify("net_paths", a.netPayload(paths))
}

// netPayload pone nombre a cada conexión (invitado o anfitrión) para la UI.
func (a *App) netPayload(paths []netPath) map[string]any {
	sort.Slice(paths, func(i, j int) bool { return paths[i].ID < paths[j].ID })
	who := map[string][2]string{} // dirección → alias, huella
	if r := a.rooms.Hosted(); r != nil {
		for _, g := range r.Guests() {
			who[g.Addr] = [2]string{g.Alias, g.Fingerprint}
		}
	}
	if j, err := a.rooms.Joined(); err == nil {
		who[j.HostAddr] = [2]string{"anfitrión", j.HostFingerprint}
	}
	out := make([]map[string]any, 0, len(paths))
	for _, p := range paths {
		w := who["iroh:"+p.ID]
		out = append(out, map[string]any{"id": p.ID, "alias": w[0], "fingerprint": w[1], "path": p.Path, "rtt_ms": p.RTTms})
	}
	return map[string]any{"peers": out}
}

// ipcNetPaths: el estado actual, para una UI que se abre con la conexión ya hecha.
func (a *App) ipcNetPaths(ctx context.Context, _ json.RawMessage) (any, error) {
	a.netMu.Lock()
	paths := make([]netPath, 0, len(a.netPaths))
	for _, p := range a.netPaths {
		paths = append(paths, p)
	}
	a.netMu.Unlock()
	return a.netPayload(paths), nil
}

type Peer struct {
	Alias       string    `json:"alias"`
	Fingerprint string    `json:"fingerprint"`
	Addr        string    `json:"addr"`
	SeenAt      time.Time `json:"seen_at"`
}

// ---------------- eventos del core ----------------

func (a *App) eventLoop() {
	for ev := range a.core.Events() {
		switch ev.Kind {
		case bridge.EvTransferProgress, bridge.EvDocUpdate, bridge.EvDocChanged, bridge.EvDocCursors:
			// frecuentes: no se escriben en el log
		case bridge.EvAppRequest, bridge.EvPolicyReceived:
			// llevan cabeceras Authorization, claves de terminal o de llamada: sólo el tipo
			log.Printf("evento %d (%d bytes, contenido no registrado)", ev.Kind, len(ev.JSON))
		default:
			log.Printf("evento %s", logRedact(ev.JSON))
		}
		switch ev.Kind {
		case bridge.EvDocUpdate:
			a.onDocUpdate(ev.JSON)
			continue // interno: la UI recibe doc_changed / doc_cursors
		case bridge.EvFilesChanged:
			go a.onFilesChanged()
		case bridge.EvNetPath:
			a.onNetPath(ev.JSON)
			continue // a la UI le llega net_paths, con el nombre de cada par
		case bridge.EvLspDiagnostics:
			a.onLspDiagnostics(ev.JSON)
		case bridge.EvTransferRequest:
			go a.onTransferRequest(ev.JSON)
		case bridge.EvJoinRequest:
			go a.onJoinRequest(ev.JSON)
		case bridge.EvAppRequest:
			go a.onAppRequest(ev.JSON)
			continue
		case bridge.EvPolicyReceived:
			go a.onPolicyReceived(ev.JSON)
			continue // a la UI sólo llega la política ya verificada (policy_updated)
		case bridge.EvPeerDiscovered, bridge.EvPeerLost:
			a.trackPeer(ev)
		case bridge.EvGuestBuildFile:
			var f map[string]any
			_ = json.Unmarshal(ev.JSON, &f)
			a.audit.Record("guest_build_file", f)
		case bridge.EvTransferCompleted, bridge.EvTransferFailed, bridge.EvTransferQuarantined:
			var f map[string]any
			_ = json.Unmarshal(ev.JSON, &f)
			a.audit.Record(ev.Type(), f)
		}
		a.srv.Notify(ev.Type(), json.RawMessage(ev.JSON))
	}
}

func (a *App) notify(method string, v any) {
	aiAdm.tap(method, v) // la respuesta del chat también va al historial de Gestionar IA
	b, err := json.Marshal(v)
	if err == nil {
		a.srv.Notify(method, b)
	}
}

func (a *App) trackPeer(ev bridge.Event) {
	var p Peer
	if json.Unmarshal(ev.JSON, &p) != nil {
		return
	}
	a.peersMu.Lock()
	defer a.peersMu.Unlock()
	if ev.Kind == bridge.EvPeerLost {
		delete(a.peers, p.Fingerprint)
		return
	}
	p.SeenAt = time.Now()
	a.peers[p.Fingerprint] = p
}

// onTransferRequest decide si se acepta un archivo entrante:
//   - soy anfitrión y el emisor es invitado con file.send → sí
//   - soy invitado, el emisor es mi anfitrión y tengo file.receive → sí
//   - en cualquier otro caso → no (par desconocido o sin permiso)
func (a *App) onTransferRequest(raw json.RawMessage) {
	var r struct {
		RequestID         string `json:"request_id"`
		SenderFingerprint string `json:"sender_fingerprint"`
		SenderAlias       string `json:"sender_alias"`
		FileName          string `json:"file_name"`
		Size              uint64 `json:"size"`
	}
	if json.Unmarshal(raw, &r) != nil {
		return
	}
	accept, reason := false, "el emisor no pertenece a ninguna sala de este equipo"
	if room := a.rooms.Hosted(); room != nil {
		if _, isGuest := room.Guest(r.SenderFingerprint); isGuest {
			accept = room.Allowed(r.SenderFingerprint, session.PermFileSend)
			if !accept {
				reason = "el anfitrión no te ha dado permiso file.send"
			}
		}
	}
	if !accept {
		if j, err := a.rooms.Joined(); err == nil && strings.EqualFold(j.HostFingerprint, r.SenderFingerprint) {
			accept = j.Perms&session.PermFileReceive != 0
			if !accept {
				reason = "este invitado no tiene permiso file.receive"
			}
		}
	}
	// Nadie llena el disco de este equipo: siempre 1 GiB libre contando lo que ya se está
	// recibiendo (varias transferencias a la vez), y a los invitados además un tope por archivo
	// y por invitado. También vale contra un anfitrión que mande sin parar.
	if accept {
		var st syscall.Statfs_t
		free := uint64(0)
		if syscall.Statfs(a.dataDir, &st) == nil {
			free = st.Bavail * uint64(st.Bsize)
		}
		total, mine := incoming.reserved(r.SenderFingerprint)
		guest := !strings.EqualFold(r.SenderFingerprint, a.hostOfJoined())
		switch {
		case guest && r.Size > maxGuestFile():
			accept, reason = false, fmt.Sprintf("el archivo pasa del máximo para invitados (%d MiB)", maxGuestFile()>>20)
		case guest && mine+r.Size > 2*maxGuestFile():
			accept, reason = false, "ya estás enviando mucho a la vez: espera a que terminen"
		case free > 0 && r.Size+total+1<<30 > free:
			accept, reason = false, "no hay espacio libre suficiente en el equipo de destino"
		default:
			incoming.reserve(r.SenderFingerprint, r.Size)
		}
	}
	if accept {
		reason = ""
	}
	if err := a.core.Respond(r.RequestID, accept, reason, nil); err != nil {
		log.Printf("respond %s: %v", r.RequestID, err)
	}
	a.audit.Record("transfer_decision", map[string]any{
		"transfer_id": r.RequestID, "sender": r.SenderFingerprint, "alias": r.SenderAlias,
		"file": r.FileName, "size": r.Size, "accepted": accept, "reason": reason,
	})
}

func (a *App) onJoinRequest(raw json.RawMessage) {
	var j session.JoinRequest
	if json.Unmarshal(raw, &j) != nil {
		return
	}
	j.At = time.Now()
	j.Alias = session.CleanAlias(j.Alias)
	room := a.rooms.Hosted()
	if room == nil || room.ID != j.RoomID {
		_ = a.core.Respond(j.RequestID, false, "sala desconocida", nil)
		a.audit.Record("join_rejected", map[string]any{"fingerprint": j.Fingerprint, "room": j.RoomID, "reason": "sala desconocida"})
		return
	}
	if room.Banned(j.Fingerprint, j.Addr) {
		_ = a.core.Respond(j.RequestID, false, "el anfitrión te ha expulsado de esta sala", nil)
		a.audit.Record("join_rejected", map[string]any{"fingerprint": j.Fingerprint, "room": j.RoomID, "reason": "vetado"})
		return
	}
	// Quien ya es invitado (p. ej. tras reiniciar) vuelve a entrar con sus permisos, salvo que
	// lleve mucho sin venir: entonces el anfitrión lo aprueba otra vez.
	_, known := room.Guest(j.Fingerprint)
	if known && room.Stale(j.Fingerprint, time.Now()) {
		known = false
	}
	if known || room.AutoApprove {
		if known {
			a.notify("guest_rejoined", map[string]any{"fingerprint": j.Fingerprint, "alias": j.Alias, "addr": j.Addr})
		}
		if err := a.admit(room, j, session.DefaultGuest); err != nil {
			log.Printf("admitir %s: %v", j.Fingerprint, err)
		}
		return
	}
	if !room.AddPending(j) {
		_ = a.core.Respond(j.RequestID, false, "demasiadas solicitudes pendientes: inténtalo en un rato", nil)
		a.audit.Record("join_rejected", map[string]any{"fingerprint": j.Fingerprint, "room": j.RoomID, "reason": "cola llena"})
		return
	}
	a.audit.Record("join_pending", map[string]any{"request_id": j.RequestID, "fingerprint": j.Fingerprint, "alias": j.Alias, "addr": j.Addr})
}

// admit da de alta al invitado, firma su política y se la entrega al core.
func (a *App) admit(room *session.Room, j session.JoinRequest, perms session.Permission) error {
	_, existed := room.Guest(j.Fingerprint)
	g := room.Admit(j.Fingerprint, j.Alias, j.Addr, perms)
	// Si no llega a confirmarse, quien era nuevo no se queda dado de alta con permisos.
	undo := func() {
		if !existed {
			room.Remove(j.Fingerprint)
		}
	}
	policy, sig, err := a.signPolicy(room, g)
	if err != nil {
		undo()
		_ = a.core.Respond(j.RequestID, false, "error interno al firmar", nil)
		return err
	}
	if err := a.core.Respond(j.RequestID, true, "", map[string]string{"policy": policy, "signature": sig}); err != nil {
		undo()
		return err
	}
	a.save()
	a.audit.Record("join_accepted", map[string]any{"fingerprint": g.Fingerprint, "alias": g.Alias, "perms": g.PermNames, "version": g.PolicyVersion})
	a.notify("guests_changed", room.Guests())
	return nil
}

func (a *App) signPolicy(room *session.Room, g session.Guest) (string, string, error) {
	b, err := json.Marshal(room.PolicyFor(g, a.signKey, time.Now()))
	if err != nil {
		return "", "", err
	}
	sig, _, err := a.core.Sign(string(b))
	return string(b), sig, err
}

// pushPolicy firma la política actual del invitado y se la envía. El anfitrión
// ya la aplica en su lado aunque el envío falle (invitado desconectado).
func (a *App) pushPolicy(room *session.Room, g session.Guest) error {
	policy, sig, err := a.signPolicy(room, g)
	if err != nil {
		return err
	}
	res, err := a.core.Request(g.Addr, g.Fingerprint, "/room/policy", map[string]string{"policy": policy, "signature": sig})
	if err != nil {
		return err
	}
	if res.Status != 202 {
		return fmt.Errorf("el invitado respondió %d", res.Status)
	}
	return nil
}

// verifyPolicy comprueba firma, anfitrión, destinatario y caducidad.
// expectedKey vacío = primera vez (la clave llega por el canal mTLS fijado por huella).
func (a *App) verifyPolicy(text, sig, roomID, hostFP, expectedKey string) (session.Policy, session.Permission, error) {
	var p session.Policy
	if err := json.Unmarshal([]byte(text), &p); err != nil {
		return p, 0, fmt.Errorf("política ilegible: %w", err)
	}
	if expectedKey != "" && !strings.EqualFold(p.HostSignKey, expectedKey) {
		return p, 0, errors.New("la clave de firma del anfitrión ha cambiado")
	}
	if !bridge.Verify(text, sig, p.HostSignKey) {
		return p, 0, errors.New("firma de la política no válida")
	}
	if err := p.Check(roomID, hostFP, a.fp, time.Now()); err != nil {
		return p, 0, err
	}
	perms, err := session.ParsePerms(p.Perms)
	return p, perms, err
}

func (a *App) onPolicyReceived(raw json.RawMessage) {
	var r struct {
		SenderFingerprint string `json:"sender_fingerprint"`
		Policy            string `json:"policy"`
		Signature         string `json:"signature"`
	}
	if json.Unmarshal(raw, &r) != nil {
		return
	}
	j, err := a.rooms.Joined()
	if err != nil || !strings.EqualFold(r.SenderFingerprint, j.HostFingerprint) {
		a.audit.Record("policy_rejected", map[string]any{"sender": r.SenderFingerprint, "reason": "no viene del anfitrión de mi sala"})
		return
	}
	p, perms, err := a.verifyPolicy(r.Policy, r.Signature, j.ID, j.HostFingerprint, j.HostSignKey)
	if err != nil {
		a.audit.Record("policy_rejected", map[string]any{"sender": r.SenderFingerprint, "reason": err.Error()})
		return
	}
	if !a.rooms.UpdatePolicy(p, perms) {
		return // versión antigua o repetida
	}
	a.save()
	a.audit.Record("policy_updated", map[string]any{"room": p.RoomID, "perms": p.Perms, "version": p.Version})
	a.notify("policy_updated", map[string]any{"room_id": p.RoomID, "perms": p.Perms, "version": p.Version})
}

// ---------------- IPC ----------------

func (a *App) registerHandlers() {
	h := a.srv.Handle
	h("status", a.ipcStatus)
	h("peers", a.ipcPeers)
	h("room.create", a.ipcRoomCreate)
	h("room.join", a.ipcRoomJoin)
	h("room.invite", a.ipcRoomInvite)
	a.registerMCP()
	a.registerChat()
	a.registerAIAdmin()
	a.registerTerminal()
	a.registerTermPolicy()
	a.registerTools()
	a.registerDB()
	a.registerAPIClient()
	a.registerContainers()
	a.registerVSCode()
	a.registerDebug()
	h("room.clone", a.ipcRoomClone) // invitado: copia local con git clone del remoto del anfitrión
	h("net.paths", a.ipcNetPaths)
	// Un enlace colabide:// abierto desde el navegador o el chat: se lo pasa a las ventanas abiertas
	// (no entra solo: la ventana muestra la invitación y el usuario pulsa Unirse).
	h("ui.invite", func(ctx context.Context, p json.RawMessage) (any, error) {
		args, err := ipc.Decode[struct {
			Invite string `json:"invite"`
		}](p)
		if err != nil {
			return nil, err
		}
		if _, err := parseInvite(args.Invite); err != nil {
			return nil, err
		}
		a.notify("open_invite", map[string]string{"invite": strings.TrimSpace(args.Invite)})
		return map[string]any{"delivered": a.srv.Clients() - 1}, nil
	})
	h("net.status", func(ctx context.Context, _ json.RawMessage) (any, error) {
		return a.core.Doc(map[string]any{"op": "net_status"})
	})
	h("room.requests", a.ipcRoomRequests)
	h("room.approve", a.ipcRoomApprove)
	h("room.guests", a.ipcRoomGuests)
	h("room.set_perms", a.ipcRoomSetPerms)
	h("room.kick", a.ipcRoomKick)
	h("transfer.send", a.ipcTransferSend)
	a.registerDocHandlers()
	h("quarantine.list", func(ctx context.Context, _ json.RawMessage) (any, error) { return a.quarantine.List() })
	h("quarantine.release", a.quarantineAction("release"))
	h("quarantine.delete", a.quarantineAction("delete"))
	h("quarantine.scan", a.quarantineAction("scan"))
}

func (a *App) ipcStatus(ctx context.Context, _ json.RawMessage) (any, error) {
	st := map[string]any{
		"alias": a.alias, "fingerprint": a.fp, "sign_key": a.signKey, "port": a.port,
		"addrs": localAddrs(a.port), "dropped_progress": a.core.Dropped(),
	}
	if r := a.rooms.Hosted(); r != nil {
		st["hosted"] = map[string]any{"id": r.ID, "folder": r.Folder, "auto_approve": r.AutoApprove, "guests": r.Guests(), "requests": r.Pending()}
	}
	if j, err := a.rooms.Joined(); err == nil {
		st["joined"] = map[string]any{"id": j.ID, "host_addr": j.HostAddr, "host_fingerprint": j.HostFingerprint, "perms": j.Perms.Names(), "policy_version": j.Policy.Version}
	}
	return st, nil
}

func (a *App) ipcPeers(ctx context.Context, _ json.RawMessage) (any, error) {
	a.peersMu.Lock()
	defer a.peersMu.Unlock()
	out := make([]Peer, 0, len(a.peers))
	for _, p := range a.peers {
		out = append(out, p)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Alias < out[j].Alias })
	return out, nil
}

func (a *App) ipcRoomCreate(ctx context.Context, p json.RawMessage) (any, error) {
	args, _ := ipc.Decode[struct {
		Folder      string `json:"folder"`
		AutoApprove bool   `json:"auto_approve"`
	}](p)
	if err := roomFolderOK(args.Folder); err != nil {
		return nil, err
	}
	r := a.rooms.Create(args.Folder, a.fp, fmt.Sprintf("127.0.0.1:%d", a.port), args.AutoApprove)
	a.save()
	a.audit.Record("room_created", map[string]any{"room": r.ID, "folder": r.Folder, "auto_approve": r.AutoApprove})
	return map[string]any{"id": r.ID, "fingerprint": a.fp, "addr": r.HostAddr, "addrs": localAddrs(a.port), "auto_approve": r.AutoApprove}, nil
}

func (a *App) ipcRoomJoin(ctx context.Context, p json.RawMessage) (any, error) {
	args, err := ipc.Decode[struct {
		ID          string `json:"id"`
		Addr        string `json:"addr"`
		Fingerprint string `json:"fingerprint"`
		Invite      string `json:"invite"`
	}](p)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(args.Invite) != "" {
		return a.joinInvite(args.Invite)
	}
	if args.Addr == "" || args.Fingerprint == "" || args.ID == "" {
		return nil, errors.New("hacen falta id, addr y fingerprint (o una invitación)")
	}
	res, _, err := a.joinAt(args.ID, args.Addr, args.Fingerprint)
	return res, err
}

// joinAt pide entrar a la sala en una dirección concreta. retry = no se llegó a hablar con el
// anfitrión (red o huella), así que se puede probar otra dirección de la invitación.
func (a *App) joinAt(id, addr, fingerprint string) (any, bool, error) {
	args := struct{ ID, Addr string }{id, addr}
	hostFP := strings.ToUpper(strings.TrimSpace(fingerprint))
	res, err := a.core.Request(args.Addr, hostFP, "/room/join", map[string]any{"room_id": args.ID, "alias": a.alias, "port": a.port})
	if err != nil {
		return nil, true, err
	}
	var jr struct {
		Accepted bool   `json:"accepted"`
		Reason   string `json:"reason"`
		Payload  struct {
			Policy    string `json:"policy"`
			Signature string `json:"signature"`
		} `json:"payload"`
	}
	if res.Status != 200 || json.Unmarshal(res.Body, &jr) != nil {
		return nil, false, fmt.Errorf("respuesta inesperada del anfitrión (%d)", res.Status)
	}
	if !jr.Accepted {
		a.audit.Record("join_denied", map[string]any{"room": args.ID, "host": hostFP, "reason": jr.Reason})
		return nil, false, fmt.Errorf("el anfitrión no te admitió: %s", jr.Reason)
	}
	pol, perms, err := a.verifyPolicy(jr.Payload.Policy, jr.Payload.Signature, args.ID, hostFP, "")
	if err != nil {
		return nil, false, err
	}
	a.rooms.SetJoined(session.RemoteRoom{ID: args.ID, HostAddr: args.Addr, HostFingerprint: hostFP, HostSignKey: pol.HostSignKey, Policy: pol, Perms: perms})
	if perms&(session.PermAudio|session.PermVideo) != 0 {
		go a.pullCallKey() // clave de la llamada, directamente del anfitrión
	}
	a.save()
	a.audit.Record("joined", map[string]any{"room": args.ID, "host": hostFP, "perms": pol.Perms, "version": pol.Version})
	return map[string]any{"id": args.ID, "addr": args.Addr, "perms": pol.Perms, "policy_version": pol.Version}, false, nil
}

// ---------------- invitaciones (Fase 7.1) ----------------

const invitePrefix = "colabide://join/"

// invite va en base64url dentro del enlace: sala, huella del anfitrión, direcciones de la LAN y
// la dirección iroh (id, relay y direcciones directas) para entrar por internet.
type invite struct {
	V    int             `json:"v"`
	Room string          `json:"r"`
	FP   string          `json:"f"`
	LAN  []string        `json:"l,omitempty"`
	Node json.RawMessage `json:"n,omitempty"`
}

func (a *App) ipcRoomInvite(ctx context.Context, p json.RawMessage) (any, error) {
	args, _ := ipc.Decode[struct {
		LANOnly bool `json:"lan_only"`
	}](p)
	r, err := a.hostedRoom()
	if err != nil {
		return nil, err
	}
	inv := invite{V: 1, Room: r.ID, FP: a.fp, LAN: localAddrs(a.port)}
	if !args.LANOnly {
		out, err := a.core.Doc(map[string]any{"op": "net_addr"})
		if err != nil {
			return nil, err
		}
		var na struct {
			Node json.RawMessage `json:"node"`
		}
		if err := json.Unmarshal(out, &na); err != nil {
			return nil, err
		}
		inv.Node = na.Node
	}
	b, _ := json.Marshal(inv)
	a.audit.Record("room_invite", map[string]any{"room": r.ID, "internet": inv.Node != nil})
	return map[string]any{"invite": invitePrefix + base64.RawURLEncoding.EncodeToString(b), "lan": inv.LAN, "internet": inv.Node != nil}, nil
}

func parseInvite(s string) (invite, error) {
	var inv invite
	s = strings.TrimSpace(s)
	s = strings.TrimPrefix(s, invitePrefix)
	b, err := base64.RawURLEncoding.DecodeString(strings.TrimRight(s, "="))
	if err != nil || json.Unmarshal(b, &inv) != nil || inv.V != 1 || inv.Room == "" || inv.FP == "" {
		return inv, errors.New("la invitación no es válida")
	}
	return inv, nil
}

// joinInvite prueba primero las direcciones de la LAN que respondan (rápido y sin relay) y, si
// ninguna sirve, entra por internet.
func (a *App) joinInvite(s string) (any, error) {
	inv, err := parseInvite(s)
	if err != nil {
		return nil, err
	}
	type probe struct {
		i  int
		ok bool
	}
	ch := make(chan probe, len(inv.LAN))
	for i, ad := range inv.LAN {
		go func() {
			c, err := net.DialTimeout("tcp", ad, 700*time.Millisecond)
			if err == nil {
				c.Close()
			}
			ch <- probe{i, err == nil}
		}()
	}
	ok := make([]bool, len(inv.LAN))
	for range inv.LAN {
		p := <-ch
		ok[p.i] = p.ok
	}
	var cands []string
	for i, ad := range inv.LAN {
		if ok[i] {
			cands = append(cands, ad)
		}
	}
	if len(inv.Node) > 0 {
		out, err := a.core.Doc(map[string]any{"op": "net_hint", "node": inv.Node})
		if err != nil {
			return nil, err
		}
		var h struct {
			Addr string `json:"addr"`
		}
		_ = json.Unmarshal(out, &h)
		if h.Addr != "" {
			cands = append(cands, h.Addr)
		}
	}
	if len(cands) == 0 {
		return nil, errors.New("el anfitrión no está en tu red y la invitación no trae dirección de internet")
	}
	var last error
	for _, ad := range cands {
		res, retry, err := a.joinAt(inv.Room, ad, inv.FP)
		if err == nil || !retry {
			return res, err
		}
		last = err
	}
	return nil, fmt.Errorf("no se pudo llegar al anfitrión: %w", last)
}

func (a *App) hostedRoom() (*session.Room, error) {
	if r := a.rooms.Hosted(); r != nil {
		return r, nil
	}
	return nil, errors.New("no tienes ninguna sala creada")
}

func (a *App) ipcRoomRequests(ctx context.Context, _ json.RawMessage) (any, error) {
	r, err := a.hostedRoom()
	if err != nil {
		return nil, err
	}
	return r.Pending(), nil
}

func (a *App) ipcRoomApprove(ctx context.Context, p json.RawMessage) (any, error) {
	args, err := ipc.Decode[struct {
		RequestID string   `json:"request_id"`
		Accept    bool     `json:"accept"`
		Perms     []string `json:"perms"`
	}](p)
	if err != nil {
		return nil, err
	}
	r, err := a.hostedRoom()
	if err != nil {
		return nil, err
	}
	j, ok := r.TakePending(args.RequestID)
	if !ok {
		return nil, errors.New("solicitud desconocida o caducada")
	}
	if !args.Accept {
		a.audit.Record("join_rejected", map[string]any{"fingerprint": j.Fingerprint, "alias": j.Alias, "reason": "rechazado por el anfitrión"})
		return map[string]bool{"accepted": false}, a.core.Respond(j.RequestID, false, "rechazado por el anfitrión", nil)
	}
	perms := session.DefaultGuest
	if len(args.Perms) > 0 {
		if perms, err = session.ParsePerms(args.Perms); err != nil {
			return nil, err
		}
	}
	if err := a.admit(r, j, perms); err != nil {
		return nil, err
	}
	return map[string]any{"accepted": true, "fingerprint": j.Fingerprint, "perms": perms.Names()}, nil
}

func (a *App) ipcRoomGuests(ctx context.Context, _ json.RawMessage) (any, error) {
	r, err := a.hostedRoom()
	if err != nil {
		return nil, err
	}
	return r.Guests(), nil
}

func (a *App) ipcRoomSetPerms(ctx context.Context, p json.RawMessage) (any, error) {
	args, err := ipc.Decode[struct {
		Fingerprint string   `json:"fingerprint"`
		Perms       []string `json:"perms"`
	}](p)
	if err != nil {
		return nil, err
	}
	perms, err := session.ParsePerms(args.Perms)
	if err != nil {
		return nil, err
	}
	r, err := a.hostedRoom()
	if err != nil {
		return nil, err
	}
	g, ok := r.SetPerms(args.Fingerprint, perms)
	if !ok {
		return nil, errors.New("ese invitado no está en la sala")
	}
	a.save()
	cancelled := 0
	if perms&session.PermFileSend == 0 {
		cancelled = a.core.CancelFrom(g.Fingerprint, "el anfitrión te ha retirado el permiso file.send")
	}
	closeGuestTermsKind(g.Fingerprint, perms&session.PermTerminal == 0, perms&session.PermExecute == 0)
	if perms&session.PermNet == 0 {
		apiCancelPrefix(g.Fingerprint + ":")
	}
	pushErr := a.pushPolicy(r, g)
	a.audit.Record("perms_changed", map[string]any{"fingerprint": g.Fingerprint, "perms": g.PermNames, "version": g.PolicyVersion, "pushed": pushErr == nil})
	a.notify("guests_changed", r.Guests())
	return map[string]any{"fingerprint": g.Fingerprint, "perms": g.PermNames, "version": g.PolicyVersion, "pushed": pushErr == nil, "push_error": errString(pushErr), "cancelled_transfers": cancelled}, nil
}

func (a *App) ipcRoomKick(ctx context.Context, p json.RawMessage) (any, error) {
	args, err := ipc.Decode[struct {
		Fingerprint string `json:"fingerprint"`
	}](p)
	if err != nil {
		return nil, err
	}
	r, err := a.hostedRoom()
	if err != nil {
		return nil, err
	}
	g, ok := r.Remove(args.Fingerprint)
	if !ok {
		return nil, errors.New("ese invitado no está en la sala")
	}
	// Vetado un día (huella y dirección): no puede volver a pedir entrada al momento.
	r.Ban(g.Fingerprint, g.Addr, session.BanTTL)
	a.save()
	a.core.CancelFrom(g.Fingerprint, "has sido expulsado de la sala")
	closeGuestTerms(g.Fingerprint)
	apiCancelPrefix(g.Fingerprint + ":")
	pushErr := a.pushPolicy(r, g) // política sin permisos = expulsado
	a.audit.Record("guest_kicked", map[string]any{"fingerprint": g.Fingerprint, "pushed": pushErr == nil})
	a.notify("guests_changed", r.Guests())
	return map[string]any{"kicked": g.Fingerprint, "pushed": pushErr == nil, "push_error": errString(pushErr)}, nil
}

// transfer.send: sin addr/fingerprint envía al anfitrión de la sala a la que se unió.
func (a *App) ipcTransferSend(ctx context.Context, p json.RawMessage) (any, error) {
	args, err := ipc.Decode[struct {
		Path        string `json:"path"`
		Addr        string `json:"addr"`
		Fingerprint string `json:"fingerprint"`
	}](p)
	if err != nil || args.Path == "" {
		return nil, errors.New("hace falta path")
	}
	if args.Addr == "" {
		j, err := a.rooms.Joined()
		if err != nil {
			return nil, err
		}
		// Comprobación local para avisar antes; el anfitrión la aplica igualmente.
		if j.Perms&session.PermFileSend == 0 {
			return nil, errors.New("el anfitrión no te ha dado permiso file.send")
		}
		args.Addr, args.Fingerprint = j.HostAddr, j.HostFingerprint
	}
	id, err := a.core.SendFile(args.Addr, args.Fingerprint, args.Path)
	if err != nil {
		return nil, err
	}
	a.audit.Record("transfer_sent", map[string]any{"transfer_id": id, "to": args.Fingerprint, "path": args.Path})
	return map[string]string{"transfer_id": id}, nil
}

func (a *App) quarantineAction(action string) ipc.Handler {
	return func(ctx context.Context, p json.RawMessage) (any, error) {
		args, err := ipc.Decode[struct {
			Name string `json:"name"`
		}](p)
		if err != nil {
			return nil, err
		}
		var res any
		switch action {
		case "release":
			var dst string
			dst, err = a.quarantine.Release(args.Name)
			res = map[string]string{"path": dst}
		case "delete":
			err = a.quarantine.Delete(args.Name)
			res = map[string]bool{"deleted": err == nil}
		case "scan":
			sctx, cancel := context.WithTimeout(ctx, 10*time.Minute)
			defer cancel()
			res, err = a.quarantine.DeepScan(sctx, args.Name)
		}
		a.audit.Record("quarantine_"+action, map[string]any{"name": args.Name, "ok": err == nil})
		return res, err
	}
}

func errString(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

// localAddrs lista host:puerto de las IPv4 de este equipo, para compartirlas.
func localAddrs(port int) []string {
	out := []string{}
	ifaces, _ := net.Interfaces()
	for _, ifc := range ifaces {
		if ifc.Flags&net.FlagUp == 0 || ifc.Flags&net.FlagLoopback != 0 {
			continue
		}
		addrs, _ := ifc.Addrs()
		for _, ad := range addrs {
			if ipn, ok := ad.(*net.IPNet); ok && ipn.IP.To4() != nil {
				out = append(out, net.JoinHostPort(ipn.IP.String(), strconv.Itoa(port)))
			}
		}
	}
	return out
}

// logRedact quita del registro valores que parecen secretos (tokens, claves, contraseñas).
var logSecretRe = regexp.MustCompile(`(?i)("(?:[a-z_]*(?:key|token|secret|password|passwd|authorization|cookie|signature|sig|psk)[a-z_]*)"\s*:\s*)"[^"]*"`)

func logRedact(b []byte) string {
	return logSecretRe.ReplaceAllString(string(b), `$1"«oculto»"`)
}

// roomFolderOK: no se comparte la raíz, el HOME entero ni una carpeta que lo contenga, ni
// carpetas de configuración o de claves: los invitados verían todo lo del usuario.
func roomFolderOK(folder string) error {
	if folder == "" {
		return errors.New("falta la carpeta del proyecto")
	}
	abs, err := filepath.Abs(folder)
	if err != nil {
		return err
	}
	if real, err := filepath.EvalSymlinks(abs); err == nil {
		abs = real
	}
	home, _ := os.UserHomeDir()
	if real, err := filepath.EvalSymlinks(home); err == nil {
		home = real
	}
	bad := errors.New("esa carpeta no se puede compartir: elige la del proyecto (no la raíz, tu carpeta personal ni una de configuración)")
	if abs == "/" || (home != "" && (abs == home || strings.HasPrefix(home+"/", abs+"/"))) {
		return bad
	}
	for _, sys := range []string{"/etc", "/root", "/var", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/proc", "/sys", "/dev", "/run"} {
		if abs == sys || strings.HasPrefix(abs, sys+"/") {
			return bad
		}
	}
	if home != "" {
		if rel, err := filepath.Rel(home, abs); err == nil && !strings.HasPrefix(rel, "..") {
			first := strings.Split(rel, string(filepath.Separator))[0]
			switch first {
			case ".ssh", ".gnupg", ".config", ".local", ".aws", ".kube", ".docker", ".colabide", ".mozilla", ".password-store", ".cache":
				return bad
			}
		}
	}
	return nil
}

// incoming: bytes aceptados y aún llegando, por emisor. Cada reserva caduca sola en lo que
// tardaría a 1 MiB/s más 10 minutos (no hace falta casar el fin de cada transferencia).
var incoming = &reservations{}

type reservation struct {
	fp    string
	size  uint64
	until time.Time
}

type reservations struct {
	mu   sync.Mutex
	list []reservation
}

func (r *reservations) reserve(fp string, size uint64) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.list = append(r.list, reservation{strings.ToUpper(fp), size, time.Now().Add(time.Duration(size>>20)*time.Second + 10*time.Minute)})
}

func (r *reservations) reserved(fp string) (total, mine uint64) {
	r.mu.Lock()
	defer r.mu.Unlock()
	now, keep := time.Now(), r.list[:0]
	for _, x := range r.list {
		if now.After(x.until) {
			continue
		}
		keep = append(keep, x)
		total += x.size
		if x.fp == strings.ToUpper(fp) {
			mine += x.size
		}
	}
	r.list = keep
	return
}
