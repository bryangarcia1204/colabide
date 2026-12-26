package main

// Documentos colaborativos (Fase 4): puente IPC ⇄ core y difusión.
//
// Flujo de una tecla en un invitado:
//   UI → doc.edit → core (aplica y devuelve el update) → a.up (lote 15 ms)
//   → POST /room/doc/update al anfitrión → su core lo aplica y emite DocUpdate
//   → a.fan del anfitrión → resto de invitados con el archivo abierto.
// Los permisos los aplica el core del anfitrión en cada petición (ACL que Go
// le empuja en pushDocRoom); aquí sólo se filtra a quién se difunde.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"

	"colabide/go/fanout"
	"colabide/go/session"
)

// docRoomConfig describe al core la sala activa para documentos. Si se es
// anfitrión de una sala, manda esa; si no, la sala a la que se está unido.
func (a *App) docRoomConfig() (map[string]any, map[string]bool) {
	readers := map[string]bool{}
	if r := a.rooms.Hosted(); r != nil {
		members := map[string]any{}
		for _, g := range r.Guests() {
			has := func(p session.Permission) bool { return g.Perms&p != 0 }
			members[g.Fingerprint] = map[string]any{
				"read": has(session.PermRead), "write": has(session.PermWrite),
				"git_commit": has(session.PermGitCommit), "git_push": has(session.PermGitPush), "git_pull": has(session.PermGitPull),
				"audio": has(session.PermAudio), "video": has(session.PermVideo),
				"alias": g.Alias, "addr": g.Addr, "admin": has(session.PermAdmin), "containers": has(session.PermContainers),
			}
			if has(session.PermRead) {
				readers[g.Fingerprint] = true
			}
		}
		return map[string]any{
			"room_id": r.ID, "is_host": true, "folder": r.Folder, "host_fingerprint": a.fp,
			"members": members, "alias": a.alias,
		}, readers
	}
	if j, err := a.rooms.Joined(); err == nil {
		return map[string]any{
			"room_id": j.ID, "is_host": false, "host_fingerprint": j.HostFingerprint, "host_addr": j.HostAddr,
			"self_write": j.Perms&session.PermWrite != 0, "alias": a.alias,
		}, readers
	}
	return nil, readers
}

// pushDocRoom se llama tras cada cambio de salas o permisos (desde save).
func (a *App) pushDocRoom() {
	cfg, readers := a.docRoomConfig()
	if _, err := a.core.Doc(map[string]any{"op": "room", "room": cfg}); err != nil {
		log.Printf("doc room: %v", err)
	}
	a.callKeySync()
	a.docMu.Lock()
	for fp := range a.docReaders {
		if !readers[fp] {
			a.fan.Drop(fp) // expulsado o sin lectura: ni un cambio más
		}
	}
	a.docReaders = readers
	a.docMu.Unlock()
}

func (a *App) newFanouts() {
	send := func(t fanout.Target, b fanout.Batch) error {
		cfg, _ := a.docRoomConfig()
		if cfg == nil {
			return errors.New("sin sala")
		}
		body := map[string]any{
			"room_id": cfg["room_id"], "path": b.Path, "epoch": b.Epoch,
			"updates": b.Updates, "cursors": b.Cursors, "resync": b.Resync,
		}
		res, err := a.core.Request(t.Addr, t.Fingerprint, "/room/doc/update", body)
		if err != nil {
			return err
		}
		if res.Status < 200 || res.Status > 299 {
			return fmt.Errorf("HTTP %d", res.Status)
		}
		return nil
	}
	a.fan = fanout.New(send) // anfitrión → invitados (resync por bandera)
	a.up = fanout.New(send)  // invitado → anfitrión
	a.up.OnLost = func(_ fanout.Target, path string) {
		// Se perdió algo de camino al anfitrión: ponerse al día en los dos sentidos.
		if _, err := a.core.Doc(map[string]any{"op": "sync", "path": path}); err != nil {
			log.Printf("sync %s: %v", path, err)
		}
	}
}

type docOut struct {
	Path        string            `json:"path"`
	Epoch       string            `json:"epoch"`
	Update      string            `json:"update"`
	Cursor      json.RawMessage   `json:"cursor"`
	Cursors     []json.RawMessage `json:"cursors"`
	Origin      string            `json:"origin"`
	Subscribers []string          `json:"subscribers"`
}

// distribute manda un cambio local o reenviado a quien corresponda.
func (a *App) distribute(d docOut) {
	it := fanout.Item{Path: d.Path, Epoch: d.Epoch, Update: d.Update, Cursors: d.Cursors}
	if len(d.Cursor) > 0 && string(d.Cursor) != "null" {
		it.Cursors = append(it.Cursors, d.Cursor)
	}
	if it.Update == "" && len(it.Cursors) == 0 {
		return
	}
	if r := a.rooms.Hosted(); r != nil {
		for _, fp := range d.Subscribers {
			g, ok := r.Guest(fp)
			if ok && g.Perms&session.PermRead != 0 && g.Addr != "" {
				a.fan.Publish(fanout.Target{Fingerprint: g.Fingerprint, Addr: g.Addr}, it)
			}
		}
		return
	}
	if j, err := a.rooms.Joined(); err == nil {
		a.up.Publish(fanout.Target{Fingerprint: j.HostFingerprint, Addr: j.HostAddr}, it)
	}
}

// onFilesChanged: en el anfitrión, avisa a los invitados para que recarguen el árbol.
func (a *App) onFilesChanged() {
	r := a.rooms.Hosted()
	if r == nil {
		return
	}
	for _, g := range r.Guests() {
		if g.Perms&session.PermRead == 0 || g.Addr == "" {
			continue
		}
		go func(g session.Guest) {
			_, _ = a.core.Request(g.Addr, g.Fingerprint, "/room/files/changed", map[string]any{"room_id": r.ID})
		}(g)
	}
}

// onDocUpdate: el core del anfitrión aplicó un cambio de un invitado.
func (a *App) onDocUpdate(raw json.RawMessage) {
	var d docOut
	if json.Unmarshal(raw, &d) == nil {
		a.distribute(d)
	}
}

func (a *App) registerDocHandlers() {
	h := a.srv.Handle
	pass := func(op string) func(context.Context, json.RawMessage) (any, error) {
		return func(_ context.Context, params json.RawMessage) (any, error) {
			req := map[string]any{}
			if len(params) > 0 {
				if err := json.Unmarshal(params, &req); err != nil {
					return nil, err
				}
			}
			req["op"] = op
			return a.core.Doc(req)
		}
	}
	h("doc.files", pass("files"))
	// Abrir/cerrar/guardar también avisan al host real de extensiones (si lo hay).
	withVSX := func(op string) func(context.Context, json.RawMessage) (any, error) {
		f := pass(op)
		return func(ctx context.Context, params json.RawMessage) (any, error) {
			res, err := f(ctx, params)
			if err == nil {
				a.vsxDoc(op, params)
			}
			return res, err
		}
	}
	h("doc.open", withVSX("open"))
	h("doc.close", withVSX("close"))
	h("doc.text", pass("text"))
	h("doc.sync", pass("sync"))
	h("doc.fs", pass("fs"))                                 // {action: create_file|create_dir|rename|delete, path, to?}
	h("doc.save", withVSX("save"))                          // Ctrl+S
	h("doc.save_all", pass("save_all"))                     // al perder el foco el editor o la ventana
	h("doc.build_alerts", pass("build_alerts"))             // lo que tocaron invitados y se ejecuta al compilar
	h("doc.build_alerts_clear", pass("build_alerts_clear")) // {path?}: revisado
	h("doc.autosave", pass("autosave"))                     // {mode: focus|delay|manual}
	h("doc.search", pass("search"))                         // {query, case}
	// {method: tokens|hover|definition|completion, path, offset?}; con lo de las extensiones mezclado.
	h("doc.lsp", func(ctx context.Context, params json.RawMessage) (any, error) {
		var p struct{ Method string }
		_ = json.Unmarshal(params, &p)
		if p.Method == "apply" { // sólo lo usa el propio orquestador
			return nil, errors.New("método no permitido")
		}
		lsp := pass("lsp")
		return a.vsxLSP(ctx, params, func() (json.RawMessage, error) {
			r, err := lsp(ctx, params)
			if err != nil {
				return nil, err
			}
			raw, _ := r.(json.RawMessage)
			return raw, nil
		})
	})
	h("lsp.status", pass("lsp_status"))
	// Git (Fase 7): {method: status|gutter|diff|log|branches|stage|unstage|commit|checkout|pull|fetch|push|init, ...}
	h("doc.git", pass("git"))
	h("doc.history_config", pass("history_config")) // límites de la línea de tiempo (Ajustes)
	// Extensiones (Fase 5): instalar/quitar avisan a las UIs para que recarguen la lista.
	h("ext.list", pass("ext_list"))
	h("ext.run", pass("ext_run"))                 // {command: "ext.cmd", path, selection: [a, b]}
	h("doc.lsp_rust_mode", pass("lsp_rust_mode")) // {mode: ligero|equilibrado|completo}
	h("doc.rust_info", pass("rust_info"))         // {root} → deps, target, ram_gb, cpus, recommended…
	h("ext.import", pass("ext_import"))           // {ids?} → {report: [{id, name, state, detail, editor}]}
	for _, op := range []string{"install", "remove"} {
		op := op
		h("ext."+op, func(ctx context.Context, params json.RawMessage) (any, error) {
			if op == "install" {
				// {dir} también puede ser un .zip o una URL https.
				var p struct {
					Dir string `json:"dir"`
				}
				_ = json.Unmarshal(params, &p)
				if isExtArchive(p.Dir) {
					dir, cleanup, err := extSource(ctx, p.Dir, a.verifyExtZip)
					if err != nil {
						return nil, err
					}
					defer cleanup()
					params, _ = json.Marshal(map[string]string{"dir": dir})
				}
			}
			out, err := pass("ext_"+op)(ctx, params)
			if err == nil {
				a.notify("ext_changed", map[string]any{})
			}
			return out, err
		})
	}
	// undo/redo {path, seq}: como una edición más, se difunde.
	for _, op := range []string{"undo", "redo"} {
		op := op
		h("doc."+op, func(ctx context.Context, params json.RawMessage) (any, error) {
			raw, err := pass(op)(ctx, params)
			if err != nil {
				return nil, err
			}
			var d docOut
			_ = json.Unmarshal(raw.(json.RawMessage), &d)
			a.distribute(d)
			return raw, nil
		})
	}
	// edit {path, index, delete, insert} (offsets en bytes UTF-8)
	h("doc.edit", func(ctx context.Context, params json.RawMessage) (any, error) {
		raw, err := pass("edit")(ctx, params)
		if err != nil {
			return nil, err
		}
		var d docOut
		_ = json.Unmarshal(raw.(json.RawMessage), &d)
		a.distribute(d)
		return map[string]any{"epoch": d.Epoch}, nil
	})
	// cursor {path, offset|null}
	h("doc.cursor", func(ctx context.Context, params json.RawMessage) (any, error) {
		raw, err := pass("cursor")(ctx, params)
		if err != nil {
			return nil, err
		}
		var d docOut
		_ = json.Unmarshal(raw.(json.RawMessage), &d)
		a.distribute(d)
		return map[string]any{}, nil
	})
}
