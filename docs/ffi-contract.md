# Contrato FFI (colabide-core ↔ Go)

Cabecera generada: `crates/colabide-core/include/colabide_core.h` (cbindgen, en cada `cargo build`).

## Funciones

| Función | Entrada | Salida |
|---|---|---|
| `int32_t core_init(const char *config_json, EventCallback cb, void *user_data)` | JSON de `CoreConfig` | `Status` |
| `int32_t core_start(void)` | — | `Status` |
| `char *core_send_file(const char *request_json)` | `{"addr","fingerprint","path"}` | `{"transfer_id"}` o `{"error"}` |
| `int32_t core_respond(const char *decision_json)` | `{"request_id","accept","reason"?,"payload"?}` | 0, o -7 si la pregunta caducó |
| `char *core_request(const char *request_json)` | `{"addr","fingerprint","path","body"}` (sólo `/room/*`; **bloquea**) | `{"status","body"}` o `{"error"}` |
| `char *core_sign(const char *message)` | texto a firmar | `{"signature","public_key"}` (Ed25519, hex) |
| `int32_t core_verify(const char *request_json)` | `{"message","signature","public_key"}` | 1 válida, 0 no, <0 error |
| `char *core_fingerprint(void)` | — | huella hex en mayúsculas |
| `char *core_version(void)` | — | versión y protocolo |
| `void core_free_string(char *)` | cadena devuelta por el core | — |
| `int32_t core_shutdown(void)` | — | `Status` (idempotente) |

`Status`: 0 ok, -1 argumento inválido, -2 no inicializado, -3 ya inicializado,
-4 runtime, -5 cripto, -6 E/S, -7 no encontrado, -99 panic, -100 no implementado.

## Reglas

- **Propiedad**: toda cadena `char *` devuelta por el core se libera con `core_free_string`.
  Las cadenas de entrada son de Go y el core las copia antes de volver.
- **Pánicos**: ninguno cruza la frontera; se convierten en `-99` o en `{"error"}`.
- **Callback**: `void (*EventCallback)(void *user_data, uint32_t kind, const char *json)`.
  Se invoca desde hilos de tokio; el JSON sólo vale durante la llamada. Go lo copia, lo
  mete en un canal con buffer y vuelve. Nunca bloquear dentro.
- **`user_data`**: un `cgo.Handle` convertido a puntero; el core no lo toca.
- **Singleton**: un core por proceso.
- `core_start` devuelve `-6` (IoError) si el puerto está ocupado.
- `core_cancel_from({"sender_fingerprint","reason"})`: corta las transferencias entrantes
  de ese emisor y borra sus parciales; devuelve cuántas cortó. Go la llama al revocar
  `file.send` y al expulsar.
- `transfer_incoming` lleva `resumed_from` (bytes ya recibidos si es una reanudación) y
  `TransferInitResponse` lleva `transfer_id` (el de la transferencia que continúa).
- **SIGPIPE**: el proceso anfitrión debe ignorarlo (`signal.Ignore(syscall.SIGPIPE)` en Go).
  El core escribe en sockets desde sus hilos; si el par se cae, sin esto el proceso entero muere.

## Eventos (`kind` y JSON con `"type"`)

| kind | type | campos |
|---|---|---|
| 1 | started | fingerprint, sign_public_key, port |
| 10 | peer_discovered | alias, fingerprint, addr |
| 11 | peer_lost | fingerprint |
| 20 | transfer_incoming | transfer_id, file_name, size, sender_alias, sender_fingerprint |
| 21 | transfer_progress | transfer_id, direction, bytes, total |
| 22 | transfer_verified | transfer_id, verdict, class |
| 23 | transfer_completed | transfer_id, direction, path |
| 24 | transfer_failed | transfer_id, error |
| 25 | transfer_quarantined | transfer_id, path, reasons |
| 26 | transfer_request (**pregunta**) | request_id, sender_fingerprint, sender_alias, file_name, size |
| 30 | join_request (**pregunta**) | request_id, room_id, fingerprint, alias, addr |
| 31 | policy_received | sender_fingerprint, policy, signature (Go verifica) |
| 90 | log | level, message |

Reservados: 100 CRDT, 200 LSP, 300 MCP, 400 git, 500 A/V, 600 terminal. Las funciones
de esas fases usarán los prefijos `core_crdt_`, `core_lsp_`, `core_mcp_`, `core_git_`,
`core_av_` y `core_term_`, con el mismo patrón de JSON de entrada y salida.

## IPC Go ↔ UI

JSON-RPC 2.0, un mensaje por línea, socket `~/.colabide/<instancia>/ui.sock` (0600).
Métodos: `status`, `peers`, `room.create {folder, auto_approve}`,
`room.join {id, addr, fingerprint}`, `room.requests`, `room.approve {request_id, accept, perms?}`,
`room.guests`, `room.set_perms {fingerprint, perms}`, `room.kick {fingerprint}`,
`transfer.send {path, addr?, fingerprint?}`, `quarantine.list`,
`quarantine.release|delete|scan {name}`.

Notificaciones: cada evento del core con `method` = su `type` (salvo `policy_received`)
más `guests_changed` y `policy_updated` (política ya verificada).

Las preguntas (`transfer_request`, `join_request`) **las responde Go, no la UI**: aplica
los permisos y, para las entradas sin aprobación automática, espera a `room.approve`.

## Documentos colaborativos (Fase 4)

`core_doc(json) → json`, con `"op"`:

| op | parámetros | devuelve |
|----|------------|----------|
| room | `room`: RoomConfig o null | `{}` |
| files | — | `{files:[{path,size}], truncated}` |
| open | `path` | `{path, epoch, text, cursors, write}` |
| close | `path` | `{}` |
| edit | `path, index, delete, insert, seq` (bytes UTF-8) | `{update, epoch, subscribers}` |
| cursor | `path, offset` (null = quitar) | `{cursor, epoch, subscribers}` |
| text | `path` | `{epoch, text, ui_seq}` |
| sync | `path` | `{}` (invitado: se pone al día en los dos sentidos) |

RoomConfig: `{room_id, is_host, folder?, host_fingerprint, host_addr?, members?: {huella: {read, write}}, self_write?, alias}`.
Go la reenvía tras cada cambio de sala o permisos.

Eventos: `doc_update` (40, sólo para Go: difundir a `subscribers`), `doc_changed` (41, delta
`[{retain}|{insert}|{delete}]` + `ui_seq`), `doc_cursors` (42, `[{fingerprint, alias, offset}]`),
`doc_reset` (43, reabrir).

HTTP entre pares (mTLS): `/room/files`, `/room/doc/open`, `/room/doc/close`, `/room/doc/sync`,
`/room/doc/update` (`{room_id, path, epoch, updates[], cursors[], resync}`, en los dos sentidos).

IPC para la UI: `doc.files`, `doc.open`, `doc.close`, `doc.text`, `doc.sync`, `doc.edit`, `doc.cursor`.
