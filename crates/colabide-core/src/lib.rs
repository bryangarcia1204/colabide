//! colabide-core: motor de ColabIDE con API C estable para el orquestador Go.
//!
//! Contrato completo en docs/ffi-contract.md. Reglas:
//! - Todas las entradas y salidas complejas viajan como JSON UTF-8 terminado en NUL.
//! - Las cadenas devueltas por el core se liberan con `core_free_string`.
//! - Los eventos llegan por un único callback desde hilos de tokio: Go debe copiar
//!   el JSON y volver enseguida (nunca bloquear dentro del callback).
//! - Las funciones que hablan con otro par (`core_request`) bloquean el hilo que
//!   llama: Go las llama desde una goroutine, nunca desde el callback.

pub mod ask;
pub mod crypto;
pub mod discovery;
pub mod docs;
pub mod ext;
pub mod git;
pub mod history;
pub mod lsp;
pub mod media;
pub mod net;
pub mod files;
pub mod protocol;
pub mod transport;
pub mod verify;
pub mod vsimport;

use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, OnceLock};

use protocol::{CoreConfig, CoreEvent, Decision, Emitter, PeerRequest, SendRequest, Status};
use serde_json::json;

/// Callback de eventos. `json` sólo es válido durante la llamada.
pub type EventCallback = extern "C" fn(user_data: *mut c_void, kind: u32, json: *const c_char);

struct Core {
    runtime: tokio::runtime::Runtime,
    config: CoreConfig,
    identity: Arc<crypto::Identity>,
    emit: Emitter,
    asker: Arc<ask::Asker>,
    server: Option<Arc<transport::ServerCtx>>,
    docs: Arc<docs::DocHub>,
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
}

static CORE: OnceLock<Mutex<Option<Core>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Core>> {
    CORE.get_or_init(|| Mutex::new(None))
}

/// Ejecuta `f` con el core bloqueado brevemente (nunca durante E/S de red).
fn with_core<T>(f: impl FnOnce(&Core) -> T) -> Result<T, Status> {
    let slot = slot().lock().map_err(|_| Status::RuntimeError)?;
    slot.as_ref().map(f).ok_or(Status::NotInitialized)
}

/// Envuelve cada función exportada: un pánico nunca cruza la frontera FFI.
fn guard(f: impl FnOnce() -> Result<Status, Status>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(s)) | Ok(Err(s)) => s as i32,
        Err(_) => Status::Panic as i32,
    }
}

/// Igual que guard pero para funciones que devuelven JSON.
fn guard_json(f: impl FnOnce() -> Result<serde_json::Value, String>) -> *mut c_char {
    let v = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => json!({ "error": e }),
        Err(_) => json!({ "error": "panic en el core" }),
    };
    to_c_string(v.to_string())
}

unsafe fn read_str<'a>(ptr: *const c_char) -> Result<&'a str, Status> {
    if ptr.is_null() {
        return Err(Status::InvalidArgument);
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().map_err(|_| Status::InvalidArgument)
}

unsafe fn read_json<T: serde::de::DeserializeOwned>(ptr: *const c_char) -> Result<T, Status> {
    serde_json::from_str(unsafe { read_str(ptr)? }).map_err(|_| Status::InvalidArgument)
}

fn to_c_string(s: String) -> *mut c_char {
    CString::new(s).map(CString::into_raw).unwrap_or(std::ptr::null_mut())
}

fn make_emitter(cb: EventCallback, user_data: *mut c_void) -> Emitter {
    // El puntero es un handle opaco de Go (cgo.Handle); se guarda como usize para ser Send.
    let ud = user_data as usize;
    Arc::new(move |ev: CoreEvent| {
        let Ok(json) = serde_json::to_string(&ev) else { return };
        let Ok(c) = CString::new(json) else { return };
        cb(ud as *mut c_void, ev.kind() as u32, c.as_ptr());
    })
}

/// Inicializa el core. `config_json`: ver protocol::CoreConfig.
#[unsafe(no_mangle)]
pub extern "C" fn core_init(config_json: *const c_char, cb: EventCallback, user_data: *mut c_void) -> i32 {
    guard(|| {
        let mut slot = slot().lock().map_err(|_| Status::RuntimeError)?;
        if slot.is_some() {
            return Err(Status::AlreadyInitialized);
        }
        let config: CoreConfig = unsafe { read_json(config_json)? };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(config.worker_threads.max(1))
            .thread_name("colabide-core")
            .enable_all()
            .build()
            .map_err(|_| Status::RuntimeError)?;
        let identity = crypto::Identity::load_or_create(&config.data_dir).map_err(|_| Status::CryptoError)?;
        let emit = make_emitter(cb, user_data);
        let identity = Arc::new(identity);
        let docs = docs::DocHub::new(emit.clone(), identity.clone());
        docs.lsp.set_cache_dir(config.data_dir.join("lsp-cache"));
        docs.ext.set_dir(config.data_dir.join("extensions"));
        docs.history.set_dir(config.data_dir.join("history"));
        net::init(&config.data_dir, emit.clone());
        media::init(&config.data_dir, docs.clone(), identity.clone());
        {
            // media.sock: la ventana se conecta aquí para las llamadas.
            let _rt = runtime.enter();
            if let Err(e) = media::listen() {
                emit(CoreEvent::Log { level: "warn".into(), message: format!("llamadas: no se pudo abrir media.sock: {e}") });
            }
        }
        docs.lsp.set_ext_servers(docs.ext.lsp_servers());
        *slot = Some(Core {
            runtime,
            config,
            docs,
            identity,
            asker: ask::Asker::new(emit.clone()),
            emit,
            server: None,
            shutdown: None,
        });
        Ok(Status::Ok)
    })
}

/// Arranca servidor mTLS y descubrimiento multicast.
#[unsafe(no_mangle)]
pub extern "C" fn core_start() -> i32 {
    guard(|| {
        let mut slot = slot().lock().map_err(|_| Status::RuntimeError)?;
        let core = slot.as_mut().ok_or(Status::NotInitialized)?;
        if core.shutdown.is_some() {
            return Ok(Status::Ok);
        }
        // Abrir el puerto aquí y no dentro de la tarea: si está ocupado, el
        // llamador lo sabe al momento (IoError) en vez de quedar medio arrancado.
        let listener = {
            let _rt = core.runtime.enter();
            transport::listen(core.config.port).map_err(|e| {
                (core.emit)(CoreEvent::Log {
                    level: "error".into(),
                    message: format!("no se pudo abrir el puerto {}: {e}", core.config.port),
                });
                Status::IoError
            })?
        };
        // Si ya se invitó por internet, el endpoint vuelve a escuchar (en segundo plano).
        if net::was_enabled(&core.config.data_dir) {
            core.runtime.spawn(async {
                let _ = net::endpoint().await;
            });
        }
        let (tx, rx) = tokio::sync::watch::channel(false);
        let blocklist = match core.config.verify.blocklist_path.as_ref() {
            Some(p) => match verify::HashBlocklist::load(p) {
                Ok(b) => Some(Arc::new(b)),
                Err(e) => {
                    (core.emit)(CoreEvent::Log { level: "warn".into(), message: format!("lista de bloqueo: {e}") });
                    None
                }
            },
            None => None,
        };
        let yara = match core.config.verify.yara_rules.as_ref() {
            Some(p) => match verify::YaraRules::load(p) {
                Ok((rules, errors)) => {
                    for e in errors {
                        (core.emit)(CoreEvent::Log { level: "warn".into(), message: format!("YARA: {e}") });
                    }
                    (core.emit)(CoreEvent::Log { level: "info".into(), message: format!("YARA: {} reglas cargadas", rules.len()) });
                    Some(Arc::new(rules))
                }
                Err(e) => {
                    (core.emit)(CoreEvent::Log { level: "warn".into(), message: format!("YARA: {e}") });
                    None
                }
            },
            None => None,
        };
        let ctx = Arc::new(transport::ServerCtx {
            config: core.config.clone(),
            identity: core.identity.clone(),
            emit: core.emit.clone(),
            asker: core.asker.clone(),
            blocklist,
            yara,
            incoming: Default::default(),
            docs: core.docs.clone(),
        });
        core.runtime.spawn(core.docs.clone().run_saver(rx.clone()));
        core.server = Some(ctx.clone());
        let emit = core.emit.clone();
        let rx_server = rx.clone();
        core.runtime.spawn(async move {
            if let Err(e) = transport::serve(ctx, listener, rx_server).await {
                emit(CoreEvent::Log { level: "error".into(), message: format!("servidor: {e}") });
            }
        });
        if core.config.multicast {
            let d = discovery::DiscoveryConfig::from_core(&core.config, &core.identity.fingerprint);
            core.runtime.spawn(discovery::run(d, core.emit.clone(), rx));
        }
        (core.emit)(CoreEvent::Started {
            fingerprint: core.identity.fingerprint.clone(),
            sign_public_key: core.identity.sign_public_hex.clone(),
            port: core.config.port,
        });
        core.shutdown = Some(tx);
        Ok(Status::Ok)
    })
}

/// Envía un archivo. `request_json`: {"addr","fingerprint","path"}.
/// Devuelve JSON {"transfer_id": "..."} o {"error": "..."}; liberar con core_free_string.
#[unsafe(no_mangle)]
pub extern "C" fn core_send_file(request_json: *const c_char) -> *mut c_char {
    guard_json(|| {
        let req: SendRequest = unsafe { read_json(request_json) }.map_err(|_| "petición inválida".to_string())?;
        let transfer_id = uuid::Uuid::new_v4().to_string();
        with_core(|core| {
            let (cfg, emit, identity, id) = (core.config.clone(), core.emit.clone(), core.identity.clone(), transfer_id.clone());
            core.runtime.spawn(async move {
                if let Err(e) = files::send_file(id.clone(), req, cfg, identity, emit.clone()).await {
                    emit(CoreEvent::TransferFailed { transfer_id: id, error: e.to_string() });
                }
            });
        })
        .map_err(|_| "core no inicializado".to_string())?;
        Ok(json!({ "transfer_id": transfer_id }))
    })
}

/// Responde a una pregunta del core (transfer_request, join_request).
/// `decision_json`: {"request_id","accept","reason"?,"payload"?}.
/// Devuelve 0 si se entregó, -7 si la pregunta ya no existe (caducó).
#[unsafe(no_mangle)]
pub extern "C" fn core_respond(decision_json: *const c_char) -> i32 {
    guard(|| {
        let d: Decision = unsafe { read_json(decision_json)? };
        let asker = with_core(|c| c.asker.clone())?;
        if asker.respond(d) { Ok(Status::Ok) } else { Err(Status::NotFound) }
    })
}

/// POST a otro par por mTLS con pinning. `request_json`: {"addr","fingerprint","path","body"}
/// (sólo rutas /room/*). Bloquea hasta la respuesta: {"status", "body"} o {"error"}.
#[unsafe(no_mangle)]
pub extern "C" fn core_request(request_json: *const c_char) -> *mut c_char {
    guard_json(|| {
        let req: PeerRequest = unsafe { read_json(request_json) }.map_err(|_| "petición inválida".to_string())?;
        // Se clona lo necesario y se suelta el candado antes de esperar a la red.
        let (handle, identity) =
            with_core(|c| (c.runtime.handle().clone(), c.identity.clone())).map_err(|_| "core no inicializado".to_string())?;
        let res = handle.block_on(transport::peer_request(&identity, req)).map_err(|e| e.to_string())?;
        serde_json::to_value(res).map_err(|e| e.to_string())
    })
}

/// Documentos colaborativos. `request_json`: {"op", ...}. Operaciones:
/// - room {room?: RoomConfig|null}: ACL y datos de la sala (Go la reenvía en cada cambio).
/// - files {}: listado del proyecto (en el invitado lo pide al anfitrión).
/// - open {path} → {path, epoch, text, cursors, write}
/// - close {path}
/// - edit {path, index, delete, insert} → {update, epoch, subscribers}  (offsets en bytes)
/// - cursor {path, offset|null} → {cursor, epoch, subscribers}
/// - text {path} → {epoch, text}
/// - sync {path}: el invitado se pone al día con el anfitrión.
/// Las que hablan con el anfitrión bloquean: llamar desde una goroutine.
#[unsafe(no_mangle)]
pub extern "C" fn core_doc(request_json: *const c_char) -> *mut c_char {
    guard_json(|| {
        let req: serde_json::Value = unsafe { read_json(request_json) }.map_err(|_| "petición inválida".to_string())?;
        let (handle, hub) = with_core(|c| (c.runtime.handle().clone(), c.docs.clone())).map_err(|_| "core no inicializado".to_string())?;
        let s = |k: &str| req[k].as_str().unwrap_or_default().to_string();
        let path = s("path");
        let r = match req["op"].as_str().unwrap_or_default() {
            "room" => {
                let room: Option<docs::RoomConfig> =
                    serde_json::from_value(req["room"].clone()).map_err(|e| format!("sala inválida: {e}"))?;
                hub.set_room(room);
                media::room_changed();
                Ok(json!({}))
            }
            // Clave de la llamada (cifrado de extremo a extremo): {epoch, key: 64 hex}.
            "build_alerts" => Ok(hub.build_alerts()),
            "build_alerts_clear" => Ok(hub.build_alerts_clear(&path)),
            "media_signers" => {
                let map: std::collections::HashMap<String, String> = serde_json::from_value(req["signers"].clone()).unwrap_or_default();
                media::set_signers(&map);
                Ok(json!({ "signers": map.len() }))
            }
            "media_key" => {
                let hex = s("key");
                let bytes: Vec<u8> = (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()).collect();
                let key: [u8; 32] = bytes.try_into().map_err(|_| "clave inválida".to_string())?;
                media::set_key(req["epoch"].as_u64().unwrap_or(0) as u8, key);
                Ok(json!({}))
            }
            "files" => handle.block_on(hub.files()),
            "open" => handle.block_on(hub.open(&path)),
            "close" => handle.block_on(hub.close(&path)),
            "sync" => handle.block_on(hub.sync(&path)),
            "edit" => hub.edit(
                &path,
                req["index"].as_u64().unwrap_or(0) as u32,
                req["delete"].as_u64().unwrap_or(0) as u32,
                req["insert"].as_str().unwrap_or_default(),
                req["seq"].as_u64(),
            ),
            "cursor" => hub.cursor(&path, req["offset"].as_u64().map(|o| o as u32)),
            "text" => hub.text(&path),
            "fs" => handle.block_on(hub.fs(&s("action"), &path, &s("to"))),
            "undo" | "redo" => hub.undo(&path, req["op"] == "redo", req["seq"].as_u64()),
            "save" => handle.block_on(hub.save_now(&path)),
            "save_all" => hub.save_all(),
            "autosave" => hub.set_autosave(req["mode"].as_str().unwrap_or("focus")),
            "search" => handle.block_on(hub.search(&s("query"), req["case"].as_bool().unwrap_or(false))),
            "lsp" => handle.block_on(hub.lsp(req.clone())),
            "git" => handle.block_on(hub.git(req.clone())),
            "lsp_config" => {
                hub.lsp.configure(&req["servers"]);
                Ok(json!({}))
            }
            "lsp_status" => Ok(hub.lsp.status()),
            // {mode: ligero|equilibrado|completo}: cuánto trabaja rust-analyzer.
            "lsp_rust_mode" => hub.lsp.set_rust_mode(&s("mode")).map(|_| json!({})).map_err(docs::DocError::Fs),
            // {root}: datos para avisar de lo que costará analizar ese proyecto Rust.
            "rust_info" => Ok(lsp::rust_info(std::path::Path::new(&s("root")))),
            "ext_list" => Ok(hub.ext.list()),
            // Antes de instalar una extensión descargada: {path} → {verdict, reasons}.
            "verify_file" => {
                let cfg = with_core(|c| c.config.verify.clone()).map_err(|_| "core no inicializado".to_string())?;
                verify::verify_path(std::path::Path::new(&path), &cfg).map(|o| match o.verdict {
                    verify::Verdict::Clean => json!({ "verdict": "clean", "reasons": [] }),
                    verify::Verdict::Suspicious { reasons } => json!({ "verdict": "suspicious", "reasons": reasons }),
                    verify::Verdict::Rejected { reason } => json!({ "verdict": "rejected", "reasons": [reason] }),
                }).map_err(docs::DocError::Fs)
            }
            "ext_install" | "ext_remove" => {
                let r = if req["op"] == "ext_install" {
                    hub.ext.install(std::path::Path::new(&s("dir")))
                } else {
                    hub.ext.remove(&s("id"))
                };
                hub.lsp.set_ext_servers(hub.ext.lsp_servers());
                r.map_err(docs::DocError::Fs)
            }
            // Traer lo declarativo de las extensiones de VS Code: {ids?: [publisher.name]} (sin ids, todas).
            "ext_import" => {
                let only: Vec<String> = req["ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase())).collect();
                let tmp = std::env::temp_dir().join(format!("colabide-vsimport-{}", std::process::id()));
                let mut report = Vec::new();
                for (editor, src) in vsimport::sources() {
                    let r = vsimport::convert(&src, &tmp);
                    match r {
                        Ok(o) if !only.is_empty() && !only.contains(&o.id.to_ascii_lowercase()) => continue,
                        Ok(mut o) => {
                            if let Some(dir) = o.dir.take()
                                && let Err(e) = hub.ext.install(&dir)
                            {
                                o.state = "no";
                                o.detail = format!("no se pudo instalar: {e}");
                            }
                            report.push(vsimport::outcome_json(&o, &editor));
                        }
                        Err(e) => report.push(json!({ "id": src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "name": "", "state": "no", "detail": e, "editor": editor })),
                    }
                }
                let _ = std::fs::remove_dir_all(&tmp);
                hub.lsp.set_ext_servers(hub.ext.lsp_servers());
                Ok(json!({ "report": report }))
            }
            "ext_run" => handle.block_on(hub.ext_run(&s("command"), &path, req["selection"].clone())),
            "history_config" => {
                let d = history::Limits::default();
                hub.history.set_limits(history::Limits {
                    max_entries: req["max_entries"].as_u64().map(|v| v as usize).unwrap_or(d.max_entries),
                    max_bytes: req["max_kb"].as_u64().map(|v| v as usize * 1024).unwrap_or(d.max_bytes),
                });
                Ok(json!({}))
            }
            "net_addr" => handle.block_on(net::addr()).map_err(docs::DocError::Net),
            "net_hint" => net::hint(&req["node"]).map_err(docs::DocError::Net),
            "net_status" => handle.block_on(net::status()).map_err(docs::DocError::Net),
            other => return Err(format!("operación desconocida: {other}")),
        };
        r.map_err(|e| e.to_string())
    })
}

/// Cancela las transferencias entrantes de un emisor (permiso revocado, expulsión).
/// `request_json`: {"sender_fingerprint","reason"}. Devuelve cuántas canceló (o <0).
#[unsafe(no_mangle)]
pub extern "C" fn core_cancel_from(request_json: *const c_char) -> i32 {
    #[derive(serde::Deserialize)]
    struct Req {
        sender_fingerprint: String,
        reason: String,
    }
    match catch_unwind(AssertUnwindSafe(|| -> Result<i32, Status> {
        let r: Req = unsafe { read_json(request_json)? };
        let (handle, server) = with_core(|c| (c.runtime.handle().clone(), c.server.clone()))?;
        let Some(server) = server else { return Ok(0) };
        Ok(handle.block_on(transport::cancel_from(&server, &r.sender_fingerprint.to_uppercase(), &r.reason)) as i32)
    })) {
        Ok(Ok(n)) => n,
        Ok(Err(s)) => s as i32,
        Err(_) => Status::Panic as i32,
    }
}

/// Firma `message` (UTF-8) con la clave Ed25519 propia.
/// Devuelve {"signature","public_key"} en hex. Liberar con core_free_string.
#[unsafe(no_mangle)]
pub extern "C" fn core_sign(message: *const c_char) -> *mut c_char {
    guard_json(|| {
        let msg = unsafe { read_str(message) }.map_err(|_| "mensaje inválido".to_string())?;
        with_core(|c| json!({ "signature": c.identity.sign_hex(msg.as_bytes()), "public_key": c.identity.sign_public_hex }))
            .map_err(|_| "core no inicializado".to_string())
    })
}

/// Verifica una firma. `request_json`: {"message","signature","public_key"}.
/// 1 = válida, 0 = inválida, <0 = error. No necesita core_init.
#[unsafe(no_mangle)]
pub extern "C" fn core_verify(request_json: *const c_char) -> i32 {
    #[derive(serde::Deserialize)]
    struct Req {
        message: String,
        signature: String,
        public_key: String,
    }
    match catch_unwind(|| unsafe { read_json::<Req>(request_json) }) {
        Ok(Ok(r)) => crypto::verify_signature(&r.public_key, r.message.as_bytes(), &r.signature) as i32,
        Ok(Err(s)) => s as i32,
        Err(_) => Status::Panic as i32,
    }
}

/// Huella SHA-256 (hex en mayúsculas) del certificado propio. Liberar con core_free_string.
#[unsafe(no_mangle)]
pub extern "C" fn core_fingerprint() -> *mut c_char {
    to_c_string(with_core(|c| c.identity.fingerprint.clone()).unwrap_or_default())
}

#[unsafe(no_mangle)]
pub extern "C" fn core_version() -> *mut c_char {
    to_c_string(format!("{} (protocolo {})", env!("CARGO_PKG_VERSION"), protocol::PROTOCOL_VERSION))
}

/// Libera una cadena devuelta por el core. Acepta NULL.
#[unsafe(no_mangle)]
pub extern "C" fn core_free_string(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

/// Para servidor y descubrimiento y libera el runtime. Idempotente.
#[unsafe(no_mangle)]
pub extern "C" fn core_shutdown() -> i32 {
    guard(|| {
        let core = slot().lock().map_err(|_| Status::RuntimeError)?.take();
        if let Some(core) = core {
            if let Some(tx) = core.shutdown {
                let _ = tx.send(true);
            }
            core.docs.flush_on_exit(); // no perder lo escrito (salvo en modo manual)
            core.docs.lsp.shutdown(); // para los servidores y guarda el caché
            core.runtime.shutdown_timeout(std::time::Duration::from_secs(2));
        }
        Ok(Status::Ok)
    })
}

// Huecos reservados para fases posteriores (ver docs/ffi-contract.md):
//   core_crdt_*   (Fase 4)   core_lsp_*  (Fase 5)   core_mcp_*  (Fase 6)
//   core_git_*    (Fase 7)   core_av_*   (Fase 8)   core_term_* (Fase 8)

/// Ganchos de pruebas (variables COLABIDE_*): sólo con `--features pruebas`. En la versión final
/// no se lee el entorno.
pub(crate) fn test_var(k: &str) -> Option<String> {
    #[cfg(feature = "pruebas")]
    {
        std::env::var(k).ok()
    }
    #[cfg(not(feature = "pruebas"))]
    {
        let _ = k;
        None
    }
}
