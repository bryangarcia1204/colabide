//! Documentos colaborativos (Fase 4) sobre yrs.
//!
//! Topología en estrella: el anfitrión tiene la copia de referencia de cada
//! archivo (la carga del disco y la guarda con un retardo de 1 s); los
//! invitados abren una réplica y se sincronizan sólo con él. Como un CRDT es
//! conmutativo e idempotente, el orden y los duplicados no importan, y un
//! invitado que se pierde updates se pone al día con un intercambio de vectores
//! de estado (\`sync\`).
//!
//! - Offsets en bytes UTF-8 (OffsetKind::Bytes), los mismos que usa Slint.
//! - "epoch": id aleatorio de cada carga en el anfitrión. Si el anfitrión se
//!   reinicia, el historial CRDT es otro y mezclarlo duplicaría texto: el
//!   invitado lo detecta por el epoch y reabre desde cero.
//! - Permisos: Go empuja la ACL de la sala (\`room\`) y el core la aplica en
//!   cada petición, así que revocar es inmediato.
//! - Cursores: StickyIndex de yrs (anclados a un carácter, no a un número), y
//!   el core los traduce a bytes para la UI tras cada cambio.
//! - La difusión a los demás (batching, backpressure) la hace Go: el core sólo
//!   emite DocUpdate con la lista de suscriptores.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use yrs::types::Delta;
use yrs::undo::Options as UndoOptions;
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{
    Assoc, Doc, GetString, IndexedSequence, Observable, Out, ReadTxn, StateVector, StickyIndex, Text, TextRef,
    Transact, UndoManager, Update,
};

/// Deshacer propio de cada usuario: sólo sigue las transacciones con origen
/// "local", así que nunca deshace lo que escribió otro.
struct Undo(UndoManager);
// SAFETY: sólo se usa con el candado de DocInner tomado (igual que el Doc).
unsafe impl Send for Undo {}

use crate::crypto::{self, Identity};
use crate::protocol::{CoreEvent, Emitter, PeerRequest};
use crate::transport;

/// Archivos más grandes no se abren en el editor colaborativo.
pub const MAX_DOC_BYTES: u64 = 4 * 1024 * 1024;

/// Texto de un trozo inicial de archivo: si está cortado, hasta el último salto de línea (y si
/// no hay ninguno, hasta el último carácter entero). Binario → error, como al abrir.
fn peek_text(mut bytes: Vec<u8>, cut: bool) -> Result<String, DocError> {
    if cut {
        if let Some(i) = bytes.iter().rposition(|&b| b == b'\n') {
            bytes.truncate(i + 1);
        }
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(s),
        // Carácter partido al final del trozo: se quita; cualquier otro fallo es binario.
        Err(e) if cut && e.utf8_error().error_len().is_none() => {
            let n = e.utf8_error().valid_up_to();
            let mut b = e.into_bytes();
            b.truncate(n);
            Ok(String::from_utf8(b).unwrap_or_default())
        }
        Err(_) => Err(DocError::Binary),
    }
}
/// Máximo de entradas que devuelve el listado de archivos.
/// Tope de archivos del listado (las carpetas no cuentan). Se recorre por niveles: aunque una
/// carpeta tenga miles de archivos, las de arriba (public/, src/…) salen siempre.
const MAX_FILES: usize = 40_000;

/// Listado del proyecto por niveles (anchura primero). `guest`: sin lo que un invitado no puede abrir.
fn walk_project(root: &std::path::Path, guest: bool, max_files: usize) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    let mut files = 0usize;
    let mut truncated = false;
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0usize)]);
    // Carpetas ya recorridas (ruta real): un enlace que apunta a sí mismo o a un padre no da vueltas.
    let mut seen: std::collections::HashSet<PathBuf> = root.canonicalize().into_iter().collect();
    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            // Los ocultos se ven (.env, .gitignore…) salvo .git, lo interno de ColabIDE y sus
            // temporales; a un invitado, guest_path_ok le quita además claves y credenciales.
            if name == ".git" || name.starts_with(".colabide") || name.ends_with(".colabide-tmp") {
                continue;
            }
            let Ok(rel) = e.path().strip_prefix(root).map(|r| r.to_string_lossy().into_owned()) else { continue };
            if guest && !guest_path_ok(&rel) {
                continue;
            }
            // Enlaces: al invitado nunca; al anfitrión, si host_link_target los acepta (comun -> ../comun).
            let mut link: Option<String> = None;
            let ft = if ft.is_symlink() {
                if guest {
                    continue;
                }
                let Some(real) = host_link_target(&e.path()) else { continue };
                let Ok(m) = std::fs::metadata(&real) else { continue };
                link = Some(std::fs::read_link(e.path()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
                if m.is_dir() && !seen.insert(real) {
                    continue;
                }
                m.file_type()
            } else {
                ft
            };
            if ft.is_dir() {
                if depth < 16 && !SKIP_DIRS.contains(&name.as_str()) {
                    let mut v = json!({ "path": rel, "size": 0, "dir": true });
                    if let Some(l) = &link {
                        v["link"] = json!(l);
                    }
                    out.push(v);
                    if !truncated {
                        queue.push_back((e.path(), depth + 1));
                    }
                }
            } else if ft.is_file() {
                if files >= max_files {
                    truncated = true;
                    continue;
                }
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(json!({ "path": rel, "size": size }));
                files += 1;
            }
        }
    }
    out.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    (out, truncated)
}
const SAVE_EVERY: Duration = Duration::from_secs(1);
const TEXT: &str = "content";
/// Directorios que no se listan (pesados o internos).
const SKIP_DIRS: &[&str] = &[
    "target", "node_modules", "dist", "build", "__pycache__", "vendor",
    // Cachés y entornos ocultos: pesan mucho y no se editan a mano.
    ".venv", ".cache", ".next", ".nuxt", ".mypy_cache", ".pytest_cache", ".ruff_cache", ".tox", ".gradle", ".direnv",
    ".parcel-cache", ".turbo", ".svelte-kit",
];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MemberPerms {
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub write: bool,
    #[serde(default)]
    pub git_commit: bool,
    #[serde(default)]
    pub git_push: bool,
    #[serde(default)]
    pub git_pull: bool,
    /// Llamadas (Fase 8): hablar y enviar vídeo.
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub video: bool,
    #[serde(default)]
    pub alias: String,
    /// Cómo llegar a él ("ip:puerto" o "iroh:<id>"); para usarlo de relevo en las llamadas.
    #[serde(default)]
    pub addr: String,
    /// Puede elegir el relevo de la llamada y hacer de relevo.
    #[serde(default)]
    pub admin: bool,
}

/// ACL y datos de la sala, enviados por Go (\`op: room\`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RoomConfig {
    pub room_id: String,
    pub is_host: bool,
    /// Carpeta del proyecto (sólo anfitrión).
    #[serde(default)]
    pub folder: Option<PathBuf>,
    #[serde(default)]
    pub host_fingerprint: String,
    /// host:puerto del anfitrión (sólo invitado).
    #[serde(default)]
    pub host_addr: String,
    /// Invitados y sus permisos (sólo anfitrión). Clave: huella en mayúsculas.
    #[serde(default)]
    pub members: HashMap<String, MemberPerms>,
    /// ¿Puedo editar yo? (invitado; el anfitrión siempre puede).
    #[serde(default)]
    pub self_write: bool,
    #[serde(default)]
    pub alias: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaOp {
    Retain(u32),
    Insert(String),
    Delete(u32),
}

/// Cursor tal como viaja entre pares.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorWire {
    pub fingerprint: String,
    pub alias: String,
    /// StickyIndex v1 en base64; vacío = el cursor se ha ido (cerró el archivo).
    pub sticky: String,
}

/// Cursor resuelto para la UI.
#[derive(Debug, Clone, Serialize)]
pub struct CursorPos {
    pub fingerprint: String,
    pub alias: String,
    pub offset: u32,
}

/// Cuerpo de POST /room/doc/update (en ambos sentidos).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocUpdateDto {
    pub room_id: String,
    pub path: String,
    pub epoch: String,
    #[serde(default)]
    pub updates: Vec<String>,
    #[serde(default)]
    pub cursors: Vec<CursorWire>,
    /// El anfitrión pide al invitado que se resincronice (se perdió updates).
    #[serde(default)]
    pub resync: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocOpenDto {
    pub room_id: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocSyncDto {
    pub room_id: String,
    pub path: String,
    pub epoch: String,
    /// Vector de estado del invitado (v1, base64).
    pub sv: String,
}

/// POST /room/fs: operación de archivos del invitado en el proyecto del anfitrión.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsDto {
    pub room_id: String,
    /// create_file | create_dir | rename | delete
    pub action: String,
    pub path: String,
    #[serde(default)]
    pub to: String,
}

#[derive(Debug, thiserror::Error)]
pub enum DocError {
    #[error("no hay sala configurada")]
    NoRoom,
    #[error("sin permiso para {0}")]
    Forbidden(&'static str),
    #[error("ruta no válida")]
    BadPath,
    #[error("el documento no está abierto")]
    NotOpen,
    #[error("el documento cambió de versión en el anfitrión")]
    Epoch,
    #[error("archivo demasiado grande para el editor (máx. 4 MiB)")]
    TooBig,
    #[error("no es un archivo de texto UTF-8")]
    Binary,
    #[error("posición fuera del texto")]
    Range,
    #[error("update inválido: {0}")]
    BadUpdate(String),
    #[error("ya existe {0}")]
    Exists(String),
    #[error("{0}")]
    Fs(String),
    #[error("E/S: {0}")]
    Io(#[from] std::io::Error),
    #[error("red: {0}")]
    Net(String),
}

struct SharedDoc {
    epoch: String,
    /// yrs no es reentrante: todo acceso al documento pasa por este candado.
    inner: Mutex<DocInner>,
    dirty: AtomicBool,
    /// Ruta en disco (sólo anfitrión).
    disk: Option<PathBuf>,
    /// Fecha de modificación conocida del archivo (lo último leído o escrito por nosotros):
    /// si cambia, alguien lo tocó fuera del IDE.
    mtime: Mutex<Option<std::time::SystemTime>>,
}

fn mtime_of(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

struct DocInner {
    doc: Doc,
    text: TextRef,
    /// Deltas recogidos por el observador del texto durante la última transacción.
    deltas: Arc<Mutex<Vec<DeltaOp>>>,
    /// Cursores remotos: huella → (alias, posición anclada).
    cursors: HashMap<String, (String, StickyIndex)>,
    /// Invitados con el documento abierto (sólo anfitrión).
    subscribers: HashSet<String>,
    /// Número de la última edición de la UI local aplicada (ver DocChanged).
    ui_seq: u64,
    undo: Undo,
}

impl DocInner {
    fn new() -> Self {
        let doc = Doc::new(); // OffsetKind::Bytes por defecto
        let text = doc.get_or_insert_text(TEXT);
        let deltas: Arc<Mutex<Vec<DeltaOp>>> = Arc::default();
        let sink = deltas.clone();
        text.observe("ui", move |txn, ev| {
            let mut out = sink.lock().unwrap_or_else(|e| e.into_inner());
            for d in ev.delta(txn) {
                out.push(match d {
                    Delta::Inserted(v, _) => DeltaOp::Insert(match v {
                        Out::Any(yrs::Any::String(s)) => s.to_string(),
                        other => other.clone().to_string(txn),
                    }),
                    Delta::Deleted(n) => DeltaOp::Delete(*n),
                    Delta::Retain(n, _) => DeltaOp::Retain(*n),
                });
            }
        });
        let mut mgr = UndoManager::with_options(UndoOptions { capture_timeout_millis: 400, ..Default::default() });
        mgr.include_origin("local");
        mgr.expand_scope(&doc, &text);
        Self { doc, text, deltas, cursors: HashMap::new(), subscribers: HashSet::new(), ui_seq: 0, undo: Undo(mgr) }
    }

    fn take_deltas(&self) -> Vec<DeltaOp> {
        std::mem::take(&mut *self.deltas.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn string(&self) -> String {
        self.text.get_string(&self.doc.transact())
    }

    fn apply(&self, b64: &str) -> Result<(), DocError> {
        let bytes = B64.decode(b64).map_err(|e| DocError::BadUpdate(e.to_string()))?;
        let u = Update::decode_v1(&bytes).map_err(|e| DocError::BadUpdate(e.to_string()))?;
        self.doc.transact_mut_with("remote").apply_update(u).map_err(|e| DocError::BadUpdate(e.to_string()))
    }

    fn resolved_cursors(&self) -> Vec<CursorPos> {
        let txn = self.doc.transact();
        let mut v: Vec<CursorPos> = self
            .cursors
            .iter()
            .filter_map(|(fp, (alias, s))| {
                s.get_offset(&txn).map(|o| CursorPos { fingerprint: fp.clone(), alias: alias.clone(), offset: o.index })
            })
            .collect();
        v.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        v
    }
}

pub struct DocHub {
    room: RwLock<Option<RoomConfig>>,
    docs: Mutex<HashMap<String, Arc<SharedDoc>>>,
    emit: Emitter,
    identity: Arc<Identity>,
    /// Servidores de lenguaje (sólo trabajan en el anfitrión).
    pub lsp: Arc<crate::lsp::LspHub>,
    /// Extensiones (locales de cada usuario; editan como él, con sus permisos).
    pub ext: Arc<crate::ext::ExtHub>,
    git: crate::git::GitState,
    /// Invitados que editaron cada archivo desde el último commit: ruta → huella → alias.
    editors: Mutex<HashMap<String, HashMap<String, String>>>,
    /// Anfitrión: archivos que se ejecutan al compilar/instalar y que un invitado tocó, sin revisar
    /// todavía (ruta → (alias, huella)).
    build_alerts: Mutex<std::collections::BTreeMap<String, (String, String)>>,
    /// Línea de tiempo local por archivo (sólo anfitrión).
    pub history: Arc<crate::history::History>,
    /// Nombre y email de Git que compartió cada invitado (para `Co-authored-by`).
    identities: Mutex<HashMap<String, (String, String)>>,
    /// Autoguardado: AUTOSAVE_FOCUS (por defecto), AUTOSAVE_DELAY o AUTOSAVE_MANUAL.
    autosave: std::sync::atomic::AtomicU8,
    /// Operaciones de git en curso: mientras tanto no se miran los cambios hechos fuera
    /// (los de git los recarga reload_from_disk al terminar).
    git_busy: std::sync::atomic::AtomicU32,
}

/// Se guarda cuando la UI lo pide (al salir del editor, de la ventana o de la pestaña) y con Ctrl+S.
pub const AUTOSAVE_FOCUS: u8 = 0;
/// Cada segundo, tras cualquier cambio.
pub const AUTOSAVE_DELAY: u8 = 1;
/// Sólo con Ctrl+S (ni al cerrar).
pub const AUTOSAVE_MANUAL: u8 = 2;

impl DocHub {
    pub fn new(emit: Emitter, identity: Arc<Identity>) -> Arc<Self> {
        let lsp = crate::lsp::LspHub::new(emit.clone());
        Arc::new(Self { room: RwLock::new(None), docs: Mutex::default(), emit, identity, lsp, ext: Arc::new(crate::ext::ExtHub::new()), git: Default::default(), editors: Default::default(), build_alerts: Default::default(), history: Default::default(), identities: Default::default(), autosave: std::sync::atomic::AtomicU8::new(AUTOSAVE_FOCUS), git_busy: std::sync::atomic::AtomicU32::new(0) })
    }

    /// Petición LSP de la UI ({method, path, offset?}). En un invitado va al anfitrión.
    pub async fn lsp(&self, mut req: Value) -> Result<Value, DocError> {
        let room = self.room()?;
        // Todos los diagnósticos del proyecto (al entrar en la sala o abrir el panel).
        if req["method"] == "all_diagnostics" {
            if room.is_host {
                return Ok(json!({ "diagnostics": self.lsp.all_diagnostics() }));
            }
            let body = json!({ "room_id": room.room_id, "method": "all_diagnostics" });
            return self.host_request(&room, "/room/lsp", body).await;
        }
        let path = normalize(req["path"].as_str().unwrap_or_default())?;
        if !room.is_host {
            req["room_id"] = json!(room.room_id);
            req["path"] = json!(path);
            req.as_object_mut().map(|o| o.remove("op"));
            return self.host_request(&room, "/room/lsp", req).await;
        }
        self.lsp_local(&room, &path, &req, true).await
    }

    pub async fn serve_lsp(&self, from: &str, req: Value) -> Result<Value, DocError> {
        let room = self.host_room(req["room_id"].as_str().unwrap_or_default())?;
        if !self.member(&room, from).read {
            return Err(DocError::Forbidden("read"));
        }
        // Renombrar y formatear cambian archivos: hace falta permiso de escritura.
        if matches!(req["method"].as_str(), Some("rename" | "format")) && !self.member(&room, from).write {
            return Err(DocError::Forbidden("write"));
        }
        if req["method"] == "all_diagnostics" {
            return Ok(json!({ "diagnostics": self.lsp.all_diagnostics() }));
        }
        let path = normalize(req["path"].as_str().unwrap_or_default())?;
        guest_check(&room, &path)?;
        self.lsp_local(&room, &path, &req, false).await
    }

    fn text_of(&self, room: &RoomConfig, rel: &str) -> Option<String> {
        if let Some(d) = self.docs.lock().unwrap_or_else(|e| e.into_inner()).get(rel).cloned() {
            return Some(d.inner.lock().unwrap_or_else(|e| e.into_inner()).string());
        }
        let root = room.folder.as_ref()?;
        // Nunca fuera del proyecto (un enlace a ~/.ssh/id_ed25519 no se lee) ni algo que no sea
        // un archivo normal.
        let p = safe_join(root, &normalize(rel).ok()?).ok()?;
        let meta = std::fs::metadata(&p).ok()?;
        if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
            return None;
        }
        std::fs::read_to_string(p).ok()
    }

    async fn lsp_local(&self, room: &RoomConfig, path: &str, req: &Value, mine: bool) -> Result<Value, DocError> {
        let text = self.text_of(room, path).ok_or_else(|| DocError::Fs(format!("no se pudo leer {path}")))?;
        let text_of = |rel: &str| self.text_of(room, rel);
        // «apply»: ediciones ya calculadas (formato o cambios de una extensión de VS Code). Sólo
        // las pide el orquestador del anfitrión, nunca un invitado.
        let res = if req["method"] == "apply" {
            if !mine {
                return Err(DocError::Fs("no permitido".into()));
            }
            json!({ "edits": req["edits"].clone() })
        } else {
            self.lsp.call(path, &text, req, &text_of).await.map_err(DocError::Fs)?
        };
        let Some(per) = res["edits"].as_object() else { return Ok(res) };
        let mut plan = Vec::new();
        for (rel, list) in per {
            let rel = normalize(rel)?;
            let edits: Vec<(usize, usize, String)> = list
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| Some((e[0].as_u64()? as usize, e[1].as_u64()? as usize, e[2].as_str()?.to_string())))
                .collect();
            if !edits.is_empty() {
                plan.push((rel, edits));
            }
        }
        let mut total = 0;
        for (rel, edits) in &plan {
            total += self.apply_edits(room, rel, edits, mine)?;
        }
        Ok(json!({ "files": plan.len(), "edits": total }))
    }

    /// Aplica cambios del LSP (renombrar, formatear) como una edición más: llega a la
    /// UI (doc_changed) y a los invitados (doc_update). `mine`: lo pidió la UI del
    /// anfitrión, así que entra en su deshacer.
    fn apply_edits(&self, room: &RoomConfig, rel: &str, edits: &[(usize, usize, String)], mine: bool) -> Result<usize, DocError> {
        let d = self.load_host(room, rel, false)?;
        let inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = inner.string();
        let mut es = edits.to_vec();
        es.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let mut limit = current.len();
        for (a, b, _) in &es {
            if a > b || *b > limit || !current.is_char_boundary(*a) || !current.is_char_boundary(*b) {
                return Err(DocError::Fs(format!("{rel} cambió mientras tanto; vuelve a intentarlo")));
            }
            limit = *a;
        }
        let update = {
            let mut txn = inner.doc.transact_mut_with(if mine { "local" } else { "lsp" });
            for (a, b, t) in &es {
                if b > a {
                    inner.text.remove_range(&mut txn, *a as u32, (b - a) as u32);
                }
                if !t.is_empty() {
                    inner.text.insert(&mut txn, *a as u32, t);
                }
            }
            txn.encode_update_v1()
        };
        let ops = inner.take_deltas();
        if ops.is_empty() {
            return Ok(0);
        }
        d.dirty.store(true, Ordering::Relaxed);
        (self.emit)(CoreEvent::DocChanged { path: rel.to_string(), ops, ui_seq: inner.ui_seq });
        if !inner.cursors.is_empty() {
            self.emit_cursors(rel, &inner);
        }
        (self.emit)(CoreEvent::DocUpdate {
            path: rel.to_string(),
            epoch: d.epoch.clone(),
            update: B64.encode(update),
            cursors: Vec::new(),
            origin: "local".into(),
            subscribers: inner.subscribers.iter().cloned().collect(),
        });
        Ok(es.len())
    }

    // ---- para las llamadas (media.rs), sin copiar la sala ----

    /// (¿soy anfitrión?, mi huella) de la sala activa.
    pub fn room_info(&self) -> Option<(bool, String)> {
        let r = self.room.read().unwrap_or_else(|e| e.into_inner());
        r.as_ref().map(|c| (c.is_host, self.identity.fingerprint.to_uppercase()))
    }

    /// Invitado: (dirección, huella) del anfitrión.
    pub fn host_target(&self) -> Option<(String, String)> {
        let r = self.room.read().unwrap_or_else(|e| e.into_inner());
        r.as_ref().filter(|c| !c.is_host).map(|c| (c.host_addr.clone(), c.host_fingerprint.clone()))
    }

    /// Anfitrión: permisos (audio, vídeo) de un miembro; None si no es miembro de mi sala.
    pub fn media_perms(&self, fp: &str) -> Option<(bool, bool)> {
        let r = self.room.read().unwrap_or_else(|e| e.into_inner());
        let c = r.as_ref().filter(|c| c.is_host)?;
        c.members.get(&fp.to_uppercase()).map(|m| (m.audio, m.video))
    }

    /// Anfitrión: dirección de un miembro (vacía si no se sabe).
    pub fn member_addr(&self, fp: &str) -> String {
        let r = self.room.read().unwrap_or_else(|e| e.into_inner());
        r.as_ref().filter(|c| c.is_host).and_then(|c| c.members.get(&fp.to_uppercase())).map(|m| m.addr.clone()).unwrap_or_default()
    }

    /// Anfitrión: ¿tiene este miembro el permiso admin?
    pub fn member_admin(&self, fp: &str) -> bool {
        let r = self.room.read().unwrap_or_else(|e| e.into_inner());
        r.as_ref().filter(|c| c.is_host).and_then(|c| c.members.get(&fp.to_uppercase())).is_some_and(|m| m.admin)
    }

    /// Anfitrión: miembros con sus permisos de llamada (huella, audio, vídeo, alias).
    pub fn media_members(&self) -> Vec<(String, bool, bool, String)> {
        let r = self.room.read().unwrap_or_else(|e| e.into_inner());
        r.as_ref()
            .filter(|c| c.is_host)
            .map(|c| c.members.iter().map(|(k, m)| (k.to_uppercase(), m.audio, m.video, m.alias.clone())).collect())
            .unwrap_or_default()
    }

    pub fn alias_of(&self, fp: &str) -> String {
        let r = self.room.read().unwrap_or_else(|e| e.into_inner());
        let Some(c) = r.as_ref() else { return String::new() };
        if fp.eq_ignore_ascii_case(&self.identity.fingerprint) {
            return c.alias.clone();
        }
        c.members.get(&fp.to_uppercase()).map(|m| m.alias.clone()).unwrap_or_default()
    }

    fn room(&self) -> Result<RoomConfig, DocError> {
        self.room.read().unwrap_or_else(|e| e.into_inner()).clone().ok_or(DocError::NoRoom)
    }

    fn doc(&self, path: &str) -> Result<Arc<SharedDoc>, DocError> {
        self.docs.lock().unwrap_or_else(|e| e.into_inner()).get(path).cloned().ok_or(DocError::NotOpen)
    }

    /// Go configura (o reconfigura) la sala. Cambiar de sala guarda y descarta los documentos.
    pub fn set_room(&self, mut cfg: Option<RoomConfig>) {
        if let Some(c) = cfg.as_mut() {
            c.host_fingerprint = c.host_fingerprint.to_uppercase();
            c.members = std::mem::take(&mut c.members).into_iter().map(|(k, v)| (k.to_uppercase(), v)).collect();
        }
        let same_room = {
            let cur = self.room.read().unwrap_or_else(|e| e.into_inner());
            match (cur.as_ref(), cfg.as_ref()) {
                (Some(a), Some(b)) => a.room_id == b.room_id && a.is_host == b.is_host,
                _ => false,
            }
        };
        let writers = cfg.as_ref().is_some_and(|c| c.is_host && c.members.values().any(|m| m.write));
        self.lsp.set_root_guarded(cfg.as_ref().filter(|c| c.is_host).and_then(|c| c.folder.clone()), writers);
        if !same_room {
            self.flush();
            self.docs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        } else if let Some(c) = cfg.as_ref().filter(|c| c.is_host) {
            // Quien pierde el permiso de lectura deja de recibir cambios y cursores.
            for d in self.docs.lock().unwrap_or_else(|e| e.into_inner()).values() {
                let mut inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.subscribers.retain(|fp| c.members.get(fp).is_some_and(|m| m.read));
                inner.cursors.retain(|fp, _| c.members.get(fp).is_some_and(|m| m.read));
            }
        }
        *self.room.write().unwrap_or_else(|e| e.into_inner()) = cfg;
    }

    fn member(&self, room: &RoomConfig, fp: &str) -> MemberPerms {
        room.members.get(&fp.to_uppercase()).cloned().unwrap_or_default()
    }

    // ---------------- anfitrión ----------------

    /// Carga (o reutiliza) un documento desde la carpeta del proyecto.
    /// `guest`: lo pide un invitado. Se comprueba la ruta REAL (ya resuelta) y se abre sin
    /// seguir enlaces: cambiar un enlace entre la comprobación y la apertura no sirve de nada.
    fn load_host(&self, room: &RoomConfig, rel: &str, guest: bool) -> Result<Arc<SharedDoc>, DocError> {
        let rel = normalize(rel)?;
        let folder = room.folder.as_ref().ok_or(DocError::NoRoom)?;
        let guest_ok = |full: &Path| -> Result<(), DocError> {
            if !guest {
                return Ok(());
            }
            let root = folder.canonicalize()?;
            match full.strip_prefix(&root) {
                Ok(r) if guest_path_ok(&r.to_string_lossy()) => Ok(()),
                Ok(_) => Err(DocError::Forbidden("tocar la configuración interna o los secretos del proyecto")),
                Err(_) => Err(DocError::BadPath),
            }
        };
        if let Ok(d) = self.doc(&rel) {
            if let Some(disk) = d.disk.as_ref() {
                guest_ok(disk)?;
            }
            return Ok(d);
        }
        let full = if guest { safe_join(folder, &rel)? } else { host_join(folder, &rel)? };
        guest_ok(&full)?;
        let file = open_no_symlinks(&full, libc::O_RDONLY, 0)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(DocError::BadPath);
        }
        if meta.len() > MAX_DOC_BYTES {
            return Err(DocError::TooBig);
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        std::io::Read::read_to_end(&mut std::io::Read::take(&file, MAX_DOC_BYTES + 1), &mut bytes)?;
        if bytes.len() as u64 > MAX_DOC_BYTES {
            return Err(DocError::TooBig);
        }
        let content = String::from_utf8(bytes).map_err(|_| DocError::Binary)?;
        // Cambiado fuera del IDE desde la última versión apuntada: entra en la línea de tiempo.
        if room.is_host
            && self.history.last_hash(folder, &rel).is_some_and(|h| h != blake3::hash(content.as_bytes()).to_hex()[..16])
        {
            self.history.record(folder, &rel, content.clone(), "external", Vec::new());
        }
        let inner = DocInner::new();
        {
            let mut txn = inner.doc.transact_mut_with("load");
            inner.text.insert(&mut txn, 0, &content);
        }
        inner.take_deltas();
        let d = Arc::new(SharedDoc {
            epoch: crypto::random_token(),
            inner: Mutex::new(inner),
            dirty: AtomicBool::new(false),
            mtime: Mutex::new(mtime_of(&full)),
            disk: Some(full),
        });
        let mut docs = self.docs.lock().unwrap_or_else(|e| e.into_inner());
        // Otro hilo pudo cargarlo a la vez: gana el primero.
        Ok(docs.entry(rel).or_insert(d).clone())
    }

    /// POST /room/doc/open (anfitrión): estado completo para un invitado.
    pub fn serve_open(&self, from: &str, req: DocOpenDto) -> Result<Value, DocError> {
        let room = self.host_room(&req.room_id)?;
        if !self.member(&room, from).read {
            return Err(DocError::Forbidden("read"));
        }
        guest_check(&room, &normalize(&req.path)?)?;
        let d = self.load_host(&room, &req.path, true)?;
        let mut inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.subscribers.insert(from.to_uppercase());
        let state = inner.doc.transact().encode_state_as_update_v1(&StateVector::default());
        let cursors = self.wire_cursors(&inner);
        Ok(json!({ "epoch": d.epoch, "state": B64.encode(state), "cursors": cursors, "write": self.member(&room, from).write }))
    }

    /// POST /room/doc/close (anfitrión).
    pub fn serve_close(&self, from: &str, req: DocOpenDto) -> Result<Value, DocError> {
        self.host_room(&req.room_id)?;
        let fp = from.to_uppercase();
        if let Ok(d) = self.doc(&normalize(&req.path)?) {
            let mut inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.subscribers.remove(&fp);
            let had_cursor = inner.cursors.remove(&fp).is_some();
            if had_cursor {
                self.emit_cursors(&req.path, &inner);
                let subs = inner.subscribers.iter().cloned().collect();
                let gone = CursorWire { fingerprint: fp.clone(), alias: String::new(), sticky: String::new() };
                (self.emit)(CoreEvent::DocUpdate {
                    path: req.path.clone(),
                    epoch: d.epoch.clone(),
                    update: String::new(),
                    cursors: vec![gone],
                    origin: fp,
                    subscribers: subs,
                });
            }
        }
        Ok(json!({}))
    }

    /// POST /room/doc/sync (anfitrión): lo que le falta al invitado + mi vector de estado.
    pub fn serve_sync(&self, from: &str, req: DocSyncDto) -> Result<Value, DocError> {
        let room = self.host_room(&req.room_id)?;
        if !self.member(&room, from).read {
            return Err(DocError::Forbidden("read"));
        }
        let path = normalize(&req.path)?;
        // Igual que al abrir: nada de .git, .env, claves… aunque el anfitrión lo tenga abierto.
        guest_check(&room, &path)?;
        let d = self.doc(&path)?;
        if d.epoch != req.epoch {
            return Err(DocError::Epoch);
        }
        if !d.inner.lock().unwrap_or_else(|e| e.into_inner()).subscribers.contains(&from.to_uppercase()) {
            return Err(DocError::Forbidden("read"));
        }
        let sv = StateVector::decode_v1(&B64.decode(&req.sv).map_err(|e| DocError::BadUpdate(e.to_string()))?)
            .map_err(|e| DocError::BadUpdate(e.to_string()))?;
        let inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        let txn = inner.doc.transact();
        Ok(json!({
            "epoch": d.epoch,
            "update": B64.encode(txn.encode_state_as_update_v1(&sv)),
            "sv": B64.encode(txn.state_vector().encode_v1()),
        }))
    }

    /// POST /room/files (anfitrión): listado del proyecto.
    pub fn serve_files(&self, from: &str, room_id: &str) -> Result<Value, DocError> {
        let room = self.host_room(room_id)?;
        if !self.member(&room, from).read {
            return Err(DocError::Forbidden("read"));
        }
        self.list_local(&room, true)
    }

    fn host_room(&self, room_id: &str) -> Result<RoomConfig, DocError> {
        let room = self.room()?;
        if !room.is_host || room.room_id != room_id {
            return Err(DocError::NoRoom);
        }
        Ok(room)
    }

    /// `guest`: para un invitado se omite lo que no puede abrir (claves, credenciales…).
    fn list_local(&self, room: &RoomConfig, guest: bool) -> Result<Value, DocError> {
        let root = room.folder.as_ref().ok_or(DocError::NoRoom)?;
        let (out, truncated) = walk_project(root, guest, MAX_FILES);
        Ok(json!({ "files": out, "truncated": truncated }))
    }

    // ---------------- operaciones de archivos ----------------

    /// POST /room/fs (anfitrión): un invitado con permiso write crea, renombra o borra.
    pub fn serve_fs(&self, from: &str, req: FsDto) -> Result<Value, DocError> {
        let room = self.host_room(&req.room_id)?;
        // Ver las propiedades sólo pide lectura; lo demás, escritura.
        let perms = self.member(&room, from);
        if req.action == "stat" && !perms.read {
            return Err(DocError::Forbidden("read"));
        }
        if req.action != "stat" && !perms.write {
            return Err(DocError::Forbidden("write"));
        }
        guest_check(&room, &normalize(&req.path)?)?;
        if !req.to.is_empty() {
            guest_check(&room, &normalize(&req.to)?)?;
        }
        let res = self.fs_local_as(&room, &req.action, &req.path, &req.to, false)?;
        let alias = self.member(&room, from).alias;
        match req.action.as_str() {
            "create_file" => self.note_build_file(&normalize(&req.path)?, &alias, from),
            "rename" => self.note_build_file(&normalize(&req.to)?, &alias, from),
            "copy" => {
                if let Some(p) = res["path"].as_str() {
                    self.note_build_file(p, &alias, from);
                }
            }
            _ => {}
        }
        Ok(res)
    }

    /// Operación de archivos local (anfitrión) o pedida al anfitrión (invitado).
    pub async fn fs(&self, action: &str, path: &str, to: &str) -> Result<Value, DocError> {
        let room = self.room()?;
        if room.is_host {
            return self.fs_local(&room, action, path, to);
        }
        if !room.self_write {
            return Err(DocError::Forbidden("write"));
        }
        let dto = FsDto { room_id: room.room_id.clone(), action: action.into(), path: path.into(), to: to.into() };
        self.host_request(&room, "/room/fs", json!(dto)).await
    }

    /// Operación de archivos del propio anfitrión (puede pasar por enlaces aceptados).
    fn fs_local(&self, room: &RoomConfig, action: &str, path: &str, to: &str) -> Result<Value, DocError> {
        self.fs_local_as(room, action, path, to, true)
    }

    /// `host`: la pide el anfitrión. Lo que pide un invitado nunca sale del proyecto.
    fn fs_local_as(&self, room: &RoomConfig, action: &str, path: &str, to: &str, host: bool) -> Result<Value, DocError> {
        let root = room.folder.as_ref().ok_or(DocError::NoRoom)?.canonicalize()?;
        let rel = normalize(path)?;
        // Ruta nueva: la carpeta padre resuelta (por enlaces sólo si es el anfitrión).
        let new_path = |root: &Path, rel: &str| -> Result<PathBuf, DocError> {
            match (host, Path::new(rel).parent().map(|p| p.to_string_lossy().into_owned())) {
                (true, Some(parent)) if !parent.is_empty() && safe_join(root, &parent).is_err() => {
                    let dir = host_join(root, &parent).map_err(|_| DocError::Fs(format!("no existe la carpeta de {rel}")))?;
                    let name = Path::new(rel).file_name().ok_or(DocError::BadPath)?;
                    if name.to_string_lossy().starts_with(".colabide") {
                        return Err(DocError::BadPath);
                    }
                    Ok(dir.join(name))
                }
                _ => new_path(root, rel),
            }
        };
        // Ruta existente: si es un enlace del anfitrión, se actúa sobre el ENLACE (borrar
        // comun -> ../comun quita el enlace, nunca manda ../comun entero a la papelera).
        let existing = |root: &Path, rel: &str| -> Result<PathBuf, DocError> {
            if host {
                let link = new_path(root, rel)?;
                if link.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                    return Ok(link);
                }
                return host_join(root, rel);
            }
            safe_join(root, rel)
        };
        match action {
            "create_file" => {
                let p = new_path(&root, &rel)?;
                std::fs::OpenOptions::new().write(true).create_new(true).open(&p).map_err(|e| exists_or(e, &rel))?;
            }
            "create_dir" => {
                let p = new_path(&root, &rel)?;
                std::fs::create_dir(&p).map_err(|e| exists_or(e, &rel))?;
            }
            // «+ Script» de Bases de datos: consultas/<nombre>.sql con un nombre libre; la carpeta
            // se crea si falta y, si el proyecto tiene .gitignore, se excluye.
            "create_script" => {
                let made = create_script(&root, &rel)?;
                (self.emit)(CoreEvent::FilesChanged {});
                return Ok(json!({ "path": made }));
            }
            "rename" => {
                let src = existing(&root, &rel)?;
                let to_rel = normalize(to)?;
                let dst = new_path(&root, &to_rel)?;
                if dst.symlink_metadata().is_ok() {
                    return Err(DocError::Exists(to_rel));
                }
                self.release_docs(&rel);
                std::fs::rename(&src, &dst)?;
                self.history.moved(&root, &rel, &to_rel);
            }
            // Copiar (archivo o carpeta entera). Si el destino existe: «nombre (copia)», «(copia 2)»…
            "copy" => {
                let src = existing(&root, &rel)?;
                let to_rel = normalize(to)?;
                let mut dst_rel = to_rel.clone();
                let mut n = 1;
                while new_path(&root, &dst_rel)?.symlink_metadata().is_ok() {
                    dst_rel = copy_name(&to_rel, n);
                    n += 1;
                    if n > 999 {
                        return Err(DocError::Exists(to_rel));
                    }
                }
                let dst = new_path(&root, &dst_rel)?;
                if src.is_dir() && dst.starts_with(&src) {
                    return Err(DocError::Fs("no se puede copiar una carpeta dentro de sí misma".into()));
                }
                copy_tree(&src, &dst, &mut 0)?;
                (self.emit)(CoreEvent::FilesChanged {});
                return Ok(json!({ "path": dst_rel }));
            }
            // Archivo de más de MAX_DOC_BYTES: sus primeros MAX_DOC_BYTES (hasta el último salto
            // de línea) para verlos en solo lectura. NO se registra como documento: nada puede
            // guardarse encima del archivo real con la copia recortada. Sólo el anfitrión.
            "peek" => {
                if !host {
                    return Err(DocError::Forbidden("read"));
                }
                let p = existing(&root, &rel)?;
                let file = std::fs::File::open(&p)?;
                let meta = file.metadata()?;
                if !meta.is_file() {
                    return Err(DocError::BadPath);
                }
                let mut bytes = Vec::with_capacity(MAX_DOC_BYTES.min(meta.len()) as usize);
                std::io::Read::read_to_end(&mut std::io::Read::take(&file, MAX_DOC_BYTES), &mut bytes)?;
                let text = peek_text(bytes, meta.len() > MAX_DOC_BYTES)?;
                return Ok(json!({ "path": rel, "text": text, "size": meta.len(), "shown": text.len() as u64 }));
            }
            // Propiedades: tipo, tamaño (las carpetas, sumado), fechas, permisos y enlace.
            "stat" => {
                let p = existing(&root, &rel)?;
                return Ok(stat_of(&p));
            }
            "delete" => {
                let p = existing(&root, &rel)?;
                if p == root {
                    return Err(DocError::BadPath);
                }
                self.release_docs(&rel);
                move_to_trash(&p)?;
            }
            _ => return Err(DocError::Fs(format!("operación desconocida: {action}"))),
        }
        (self.emit)(CoreEvent::FilesChanged {});
        Ok(json!({ "path": rel }))
    }

    /// Si `rel` se ejecuta al compilar o instalar, lo apunta y avisa al anfitrión (una vez hasta
    /// que lo marque como revisado).
    fn note_build_file(&self, rel: &str, alias: &str, fp: &str) {
        if !runs_on_build(rel) {
            return;
        }
        let mut a = self.build_alerts.lock().unwrap_or_else(|e| e.into_inner());
        if a.contains_key(rel) {
            return;
        }
        a.insert(rel.to_string(), (alias.to_string(), fp.to_string()));
        drop(a);
        (self.emit)(CoreEvent::GuestBuildFile { path: rel.to_string(), alias: alias.to_string(), fingerprint: fp.to_string() });
    }

    /// Lo que los invitados tocaron y se ejecuta al compilar, sin revisar.
    pub fn build_alerts(&self) -> Value {
        let a = self.build_alerts.lock().unwrap_or_else(|e| e.into_inner());
        json!({ "alerts": a.iter().map(|(p, (al, fp))| json!({ "path": p, "alias": al, "fingerprint": fp })).collect::<Vec<_>>() })
    }

    /// El anfitrión lo revisó (`path` vacío = todo).
    pub fn build_alerts_clear(&self, path: &str) -> Value {
        let mut a = self.build_alerts.lock().unwrap_or_else(|e| e.into_inner());
        if path.is_empty() {
            a.clear();
        } else {
            a.remove(path);
        }
        drop(a);
        self.build_alerts()
    }

    /// Guarda y suelta los documentos abiertos en `rel` o dentro de él (antes de
    /// renombrar o borrar). Los invitados que lo tuvieran abierto lo verán desaparecer.
    fn release_docs(&self, rel: &str) {
        let prefix = format!("{rel}/");
        let gone: Vec<(String, Arc<SharedDoc>)> = {
            let mut docs = self.docs.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = docs.keys().filter(|k| *k == rel || k.starts_with(&prefix)).cloned().collect();
            keys.into_iter().filter_map(|k| docs.remove(&k).map(|d| (k, d))).collect()
        };
        for (path, d) in gone {
            self.save_doc(&path, &d, "rename");
            (self.emit)(CoreEvent::DocReset { path, reason: "el archivo se movió o se borró".into() });
        }
    }

    /// POST /room/files/changed (invitado): el anfitrión avisa de que cambió el árbol.
/// POST /room/lsp/diagnostics (invitado): el anfitrión manda {room_id, diagnostics: {ruta: [..]}}
    /// en cuanto su servidor de lenguaje los publica.
    pub fn diagnostics_from(&self, from: &str, req: Value) -> Result<Value, DocError> {
        let room = self.room()?;
        if room.is_host || !crypto::ct_eq(&from.to_uppercase(), &room.host_fingerprint) {
            return Err(DocError::Forbidden("avisar en nombre del anfitrión"));
        }
        if req["room_id"].as_str() != Some(room.room_id.as_str()) {
            return Err(DocError::NoRoom);
        }
        for (path, items) in req["diagnostics"].as_object().into_iter().flatten() {
            let Ok(path) = normalize(path) else { continue };
            let items = if items.is_array() { items.clone() } else { json!([]) };
            (self.emit)(CoreEvent::LspDiagnostics { path, items });
        }
        Ok(json!({}))
    }

    pub fn files_changed_from(&self, from: &str) -> Result<Value, DocError> {
        let room = self.room()?;
        if room.is_host || !crypto::ct_eq(&from.to_uppercase(), &room.host_fingerprint) {
            return Err(DocError::Forbidden("avisar en nombre del anfitrión"));
        }
        (self.emit)(CoreEvent::FilesChanged {});
        Ok(json!({}))
    }

    // ---------------- recepción de cambios (ambos lados) ----------------

    /// POST /room/doc/update. En el anfitrión llega de un invitado; en el invitado, del anfitrión.
    pub fn receive(self: &Arc<Self>, from: &str, req: DocUpdateDto) -> Result<Value, DocError> {
        let room = self.room()?;
        if room.room_id != req.room_id {
            return Err(DocError::NoRoom);
        }
        let from = from.to_uppercase();
        let path = normalize(&req.path)?;
        if room.is_host {
            let perms = self.member(&room, &from);
            if !perms.read {
                return Err(DocError::Forbidden("read"));
            }
            if !req.updates.is_empty() && !perms.write {
                return Err(DocError::Forbidden("write"));
            }
            guest_check(&room, &path)?;
            guest_update_budget(&from, &req.updates)?;
        } else if !crypto::ct_eq(&from, &room.host_fingerprint) {
            return Err(DocError::Forbidden("hablar en nombre del anfitrión"));
        }
        let d = self.doc(&path)?;
        if d.epoch != req.epoch {
            if !room.is_host {
                self.docs.lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
                (self.emit)(CoreEvent::DocReset { path, reason: "el anfitrión recargó el archivo".into() });
            }
            return Err(DocError::Epoch);
        }
        let mut inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Un invitado no hace crecer un documento sin fin (memoria del anfitrión).
        if room.is_host && !req.updates.is_empty() && inner.string().len() as u64 > 2 * MAX_DOC_BYTES {
            return Err(DocError::TooBig);
        }
        for u in &req.updates {
            inner.apply(u)?;
        }
        let ops = inner.take_deltas();
        let changed = !ops.is_empty();
        if changed && room.is_host {
            let alias = self.member(&room, &from).alias;
            self.note_build_file(&path, &alias, &from);
            let mut ed = self.editors.lock().unwrap_or_else(|e| e.into_inner());
            ed.entry(path.clone()).or_default().insert(from.clone(), alias);
        }
        if changed {
            d.dirty.store(true, Ordering::Relaxed);
            (self.emit)(CoreEvent::DocChanged { path: path.clone(), ops, ui_seq: inner.ui_seq });
        }
        let mut cursors_changed = false;
        for c in &req.cursors {
            let fp = c.fingerprint.to_uppercase();
            // En el anfitrión cada invitado sólo puede mover su propio cursor.
            if room.is_host && fp != from {
                continue;
            }
            cursors_changed = true;
            if c.sticky.is_empty() {
                inner.cursors.remove(&fp);
            } else if let Some(s) = B64.decode(&c.sticky).ok().and_then(|b| StickyIndex::decode_v1(&b).ok()) {
                // El anfitrión pone el nombre que él registró, no el que diga el invitado:
                // nadie puede presentarse en pantalla como otro (ni como el anfitrión).
                let alias = if room.is_host { self.member(&room, &fp).alias } else { c.alias.clone() };
                inner.cursors.insert(fp, (alias, s));
            }
        }
        if changed || cursors_changed {
            self.emit_cursors(&path, &inner);
        }
        if room.is_host && (!req.updates.is_empty() || cursors_changed) {
            // Reenviar a los demás invitados: Go hace el fanout con batching.
            let update = if req.updates.is_empty() {
                String::new()
            } else {
                let raw: Vec<Vec<u8>> = req.updates.iter().filter_map(|u| B64.decode(u).ok()).collect();
                yrs::merge_updates_v1(&raw).map(|m| B64.encode(m)).unwrap_or_else(|_| req.updates[0].clone())
            };
            let cursors = req
                .cursors
                .iter()
                .filter(|c| c.fingerprint.eq_ignore_ascii_case(&from))
                .map(|c| CursorWire { fingerprint: from.clone(), ..c.clone() })
                .collect();
            let subscribers = inner.subscribers.iter().filter(|s| **s != from).cloned().collect();
            (self.emit)(CoreEvent::DocUpdate {
                path: path.clone(),
                epoch: d.epoch.clone(),
                update,
                cursors,
                origin: from,
                subscribers,
            });
        }
        drop(inner);
        if req.resync && !room.is_host {
            let hub = self.clone();
            tokio::spawn(async move {
                if let Err(e) = hub.sync(&path).await {
                    (hub.emit)(CoreEvent::Log { level: "warn".into(), message: format!("resync {path}: {e}") });
                }
            });
        }
        Ok(json!({}))
    }

    fn emit_cursors(&self, path: &str, inner: &DocInner) {
        (self.emit)(CoreEvent::DocCursors { path: path.to_string(), cursors: inner.resolved_cursors() });
    }

    fn wire_cursors(&self, inner: &DocInner) -> Vec<CursorWire> {
        inner
            .cursors
            .iter()
            .map(|(fp, (alias, s))| CursorWire { fingerprint: fp.clone(), alias: alias.clone(), sticky: B64.encode(s.encode_v1()) })
            .collect()
    }

    // ---------------- operaciones locales (FFI) ----------------

    async fn host_request(&self, room: &RoomConfig, path: &str, body: Value) -> Result<Value, DocError> {
        let res = transport::peer_request(
            &self.identity,
            PeerRequest { addr: room.host_addr.clone(), fingerprint: room.host_fingerprint.clone(), path: path.into(), body },
        )
        .await
        .map_err(|e| DocError::Net(e.to_string()))?;
        match res.status {
            200..=299 => Ok(res.body),
            403 => Err(DocError::Forbidden("esa operación")),
            409 => Err(DocError::Epoch),
            s => Err(match res.body.get("error").and_then(Value::as_str) {
                Some(m) => DocError::Fs(m.to_string()),
                None => DocError::Net(format!("HTTP {s}")),
            }),
        }
    }

    /// Abre un documento y devuelve su texto, epoch, cursores y si puedo editar.
    pub async fn open(&self, path: &str) -> Result<Value, DocError> {
        let room = self.room()?;
        let path = normalize(path)?;
        if room.is_host {
            let d = self.load_host(&room, &path, false)?;
            let inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(json!({ "path": path, "epoch": d.epoch, "text": inner.string(), "cursors": inner.resolved_cursors(), "write": true }));
        }
        let body = self.host_request(&room, "/room/doc/open", json!(DocOpenDto { room_id: room.room_id.clone(), path: path.clone() })).await?;
        let epoch = body["epoch"].as_str().unwrap_or_default().to_string();
        let inner = DocInner::new();
        inner.apply(body["state"].as_str().unwrap_or_default())?;
        inner.take_deltas();
        let mut inner = inner;
        if let Ok(cs) = serde_json::from_value::<Vec<CursorWire>>(body["cursors"].clone()) {
            for c in cs {
                if let Some(s) = B64.decode(&c.sticky).ok().and_then(|b| StickyIndex::decode_v1(&b).ok()) {
                    inner.cursors.insert(c.fingerprint.to_uppercase(), (c.alias, s));
                }
            }
        }
        let out = json!({
            "path": path, "epoch": epoch, "text": inner.string(),
            "cursors": inner.resolved_cursors(), "write": body["write"].as_bool().unwrap_or(false),
        });
        let d = Arc::new(SharedDoc { epoch, inner: Mutex::new(inner), dirty: AtomicBool::new(false), disk: None, mtime: Mutex::new(None) });
        self.docs.lock().unwrap_or_else(|e| e.into_inner()).insert(path, d);
        Ok(out)
    }

    pub async fn close(&self, path: &str) -> Result<Value, DocError> {
        let room = self.room()?;
        let path = normalize(path)?;
        if room.is_host {
            self.flush_one(&path);
            self.lsp.close(&path);
            return Ok(json!({}));
        }
        self.docs.lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
        let _ = self.host_request(&room, "/room/doc/close", json!(DocOpenDto { room_id: room.room_id.clone(), path })).await;
        Ok(json!({}))
    }

    pub async fn files(&self) -> Result<Value, DocError> {
        let room = self.room()?;
        if room.is_host {
            return self.list_local(&room, false);
        }
        self.host_request(&room, "/room/files", json!({ "room_id": room.room_id })).await
    }

    /// Edición local: borra \`delete\` bytes en \`index\` e inserta \`insert\`.
    /// Devuelve el update para que Go lo difunda (al anfitrión o a los invitados).
    pub fn edit(&self, path: &str, index: u32, delete: u32, insert: &str, seq: Option<u64>) -> Result<Value, DocError> {
        let room = self.room()?;
        if !room.is_host && !room.self_write {
            return Err(DocError::Forbidden("write"));
        }
        let path = normalize(path)?;
        let d = self.doc(&path)?;
        let mut inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Se anota aunque la edición falle: la UI sabrá que ya se procesó.
        if let Some(s) = seq {
            inner.ui_seq = inner.ui_seq.max(s);
        }
        let update = {
            let current = inner.string();
            let (i, end) = (index as usize, index as usize + delete as usize);
            if end > current.len() || !current.is_char_boundary(i) || !current.is_char_boundary(end) {
                return Err(DocError::Range);
            }
            let mut txn = inner.doc.transact_mut_with("local");
            if delete > 0 {
                inner.text.remove_range(&mut txn, index, delete);
            }
            if !insert.is_empty() {
                inner.text.insert(&mut txn, index, insert);
            }
            txn.encode_update_v1()
        };
        let ops = inner.take_deltas();
        // Lo tecleado en la UI (con seq) ya lo muestra ella. Lo que llega sin seq (herramientas:
        // chat, MCP, extensiones de VS Code) también tiene que verse en la ventana del anfitrión.
        if seq.is_none() && !ops.is_empty() {
            (self.emit)(CoreEvent::DocChanged { path: path.clone(), ops, ui_seq: inner.ui_seq });
        }
        d.dirty.store(true, Ordering::Relaxed);
        // Los cursores remotos se mueven con el texto.
        if !inner.cursors.is_empty() {
            self.emit_cursors(&path, &inner);
        }
        Ok(json!({
            "path": path,
            "epoch": d.epoch,
            "update": B64.encode(update),
            "subscribers": inner.subscribers.iter().collect::<Vec<_>>(),
        }))
    }

    /// Deshace (o rehace) mi última edición. Devuelve el texto nuevo y el update
    /// para difundir, como una edición más.
    pub fn undo(&self, path: &str, redo: bool, seq: Option<u64>) -> Result<Value, DocError> {
        let room = self.room()?;
        if !room.is_host && !room.self_write {
            return Err(DocError::Forbidden("write"));
        }
        let path = normalize(path)?;
        let d = self.doc(&path)?;
        let mut inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = seq {
            inner.ui_seq = inner.ui_seq.max(s);
        }
        let before = inner.doc.transact().state_vector();
        let done = if redo { inner.undo.0.redo_blocking() } else { inner.undo.0.undo_blocking() };
        inner.take_deltas();
        let update = if done { B64.encode(inner.doc.transact().encode_state_as_update_v1(&before)) } else { String::new() };
        if done {
            d.dirty.store(true, Ordering::Relaxed);
            if !inner.cursors.is_empty() {
                self.emit_cursors(&path, &inner);
            }
        }
        Ok(json!({
            "path": path,
            "epoch": d.epoch,
            "done": done,
            "text": inner.string(),
            "ui_seq": inner.ui_seq,
            "update": update,
            "subscribers": inner.subscribers.iter().collect::<Vec<_>>(),
        }))
    }

    /// Ctrl+S: guarda ya (además del guardado automático).
    pub async fn save_now(&self, path: &str) -> Result<Value, DocError> {
        let room = self.room()?;
        if !room.is_host {
            // En un invitado el archivo vive en el anfitrión, que guarda solo.
            return Ok(json!({ "saved": false, "remote": true }));
        }
        let path = normalize(path)?;
        let d = self.doc(&path)?;
        d.dirty.store(true, Ordering::Relaxed);
        let ok = self.save_doc(&path, &d, "save");
        Ok(json!({ "saved": ok }))
    }

    /// Busca `query` en todos los archivos de texto del proyecto (usa el texto en
    /// memoria de los que están abiertos). Máximo 1000 coincidencias.
    pub async fn search(&self, query: &str, case: bool) -> Result<Value, DocError> {
        let room = self.room()?;
        if !room.is_host {
            return self.host_request(&room, "/room/search", json!({ "room_id": room.room_id, "query": query, "case": case })).await;
        }
        self.search_local(&room, query, case, false)
    }

    pub fn serve_search(&self, from: &str, req: Value) -> Result<Value, DocError> {
        let room = self.host_room(req["room_id"].as_str().unwrap_or_default())?;
        if !self.member(&room, from).read {
            return Err(DocError::Forbidden("read"));
        }
        self.search_local(&room, req["query"].as_str().unwrap_or_default(), req["case"].as_bool().unwrap_or(false), true)
    }

    fn search_local(&self, room: &RoomConfig, query: &str, case: bool, guest: bool) -> Result<Value, DocError> {
        const MAX_HITS: usize = 1000;
        if query.is_empty() {
            return Ok(json!({ "results": [], "truncated": false }));
        }
        let root = room.folder.as_ref().ok_or(DocError::NoRoom)?;
        let needle = if case { query.to_string() } else { query.to_lowercase() };
        let listing = self.list_local(room, guest)?;
        let mut hits = Vec::new();
        for f in listing["files"].as_array().into_iter().flatten() {
            if f["dir"].as_bool().unwrap_or(false) || f["size"].as_u64().unwrap_or(0) > MAX_DOC_BYTES {
                continue;
            }
            let rel = f["path"].as_str().unwrap_or_default();
            let text = match self.doc(rel) {
                Ok(d) => d.inner.lock().unwrap_or_else(|e| e.into_inner()).string(),
                Err(_) => match std::fs::read(root.join(rel)).ok().and_then(|b| String::from_utf8(b).ok()) {
                    Some(t) => t,
                    None => continue, // binario
                },
            };
            let mut offset = 0usize;
            for (n, line) in text.split('\n').enumerate() {
                let hay = if case { line.to_string() } else { line.to_lowercase() };
                // Con mayúsculas/minúsculas distintas la longitud puede cambiar: sólo
                // se usa la posición si la línea no cambió de tamaño al pasarla a minúsculas.
                if let Some(col) = hay.find(&needle) {
                    let col = if hay.len() == line.len() { col } else { 0 };
                    let preview: String = line.trim_start().chars().take(160).collect();
                    hits.push(json!({ "path": rel, "line": n + 1, "offset": offset + col, "len": query.len(), "text": preview }));
                    if hits.len() >= MAX_HITS {
                        return Ok(json!({ "results": hits, "truncated": true }));
                    }
                }
                offset += line.len() + 1;
            }
        }
        Ok(json!({ "results": hits, "truncated": false }))
    }

    /// Mi cursor: lo ancla al texto y devuelve el CursorWire para difundir.
    pub fn cursor(&self, path: &str, offset: Option<u32>) -> Result<Value, DocError> {
        let room = self.room()?;
        let path = normalize(path)?;
        let d = self.doc(&path)?;
        let inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        let sticky = match offset {
            Some(o) => {
                let txn = inner.doc.transact();
                let len = inner.text.len(&txn);
                inner
                    .text
                    .sticky_index(&txn, o.min(len), Assoc::After)
                    .map(|s| B64.encode(s.encode_v1()))
                    .unwrap_or_default()
            }
            None => String::new(),
        };
        let wire = CursorWire { fingerprint: self.identity.fingerprint.clone(), alias: room.alias.clone(), sticky };
        Ok(json!({
            "path": path,
            "epoch": d.epoch,
            "cursor": wire,
            "subscribers": inner.subscribers.iter().collect::<Vec<_>>(),
        }))
    }

    pub fn text(&self, path: &str) -> Result<Value, DocError> {
        let d = self.doc(&normalize(path)?)?;
        let inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(json!({ "path": normalize(path)?, "epoch": d.epoch, "text": inner.string(), "ui_seq": inner.ui_seq }))
    }

    /// Invitado: se pone al día con el anfitrión en los dos sentidos.
    pub async fn sync(&self, path: &str) -> Result<Value, DocError> {
        let room = self.room()?;
        if room.is_host {
            return Ok(json!({}));
        }
        let path = normalize(path)?;
        let d = self.doc(&path)?;
        let sv = {
            let inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
            B64.encode(inner.doc.transact().state_vector().encode_v1())
        };
        let req = DocSyncDto { room_id: room.room_id.clone(), path: path.clone(), epoch: d.epoch.clone(), sv };
        let body = match self.host_request(&room, "/room/doc/sync", json!(req)).await {
            Err(DocError::Epoch) => {
                self.docs.lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
                (self.emit)(CoreEvent::DocReset { path, reason: "el anfitrión recargó el archivo".into() });
                return Err(DocError::Epoch);
            }
            r => r?,
        };
        let mine = {
            let inner = d.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.apply(body["update"].as_str().unwrap_or_default())?;
            let ops = inner.take_deltas();
            if !ops.is_empty() {
                (self.emit)(CoreEvent::DocChanged { path: path.clone(), ops, ui_seq: inner.ui_seq });
                self.emit_cursors(&path, &inner);
            }
            let host_sv = B64
                .decode(body["sv"].as_str().unwrap_or_default())
                .ok()
                .and_then(|b| StateVector::decode_v1(&b).ok())
                .unwrap_or_default();
            let diff = inner.doc.transact().encode_state_as_update_v1(&host_sv);
            let is_empty = Update::decode_v1(&diff).map(|u| u.is_empty()).unwrap_or(true);
            (!is_empty).then(|| B64.encode(diff))
        };
        if let Some(u) = mine {
            if room.self_write {
                let dto = DocUpdateDto { room_id: room.room_id.clone(), path, epoch: d.epoch.clone(), updates: vec![u], ..Default::default() };
                self.host_request(&room, "/room/doc/update", json!(dto)).await?;
            }
        }
        Ok(json!({}))
    }

    // ---------------- guardado (anfitrión) ----------------

    fn flush_one(&self, path: &str) {
        if let Ok(d) = self.doc(path) {
            self.save_doc(path, &d, "git");
        }
    }

    /// Guarda si hace falta y avisa a la UI (quita el punto de "sin guardar").
    fn save_doc(&self, path: &str, d: &SharedDoc, source: &'static str) -> bool {
        let Some(text) = save(d) else { return false };
        self.lsp.did_save(path);
        (self.emit)(CoreEvent::DocSaved { path: path.to_string() });
        self.remember(path, text, source);
        true
    }

    /// Apunta una versión en la línea de tiempo (en otro hilo), con quién editó el archivo.
    fn remember(&self, rel: &str, text: String, source: &'static str) {
        let Ok(room) = self.room() else { return };
        let (true, Some(folder)) = (room.is_host, room.folder.as_ref()) else { return };
        let authors: Vec<String> = {
            let ed = self.editors.lock().unwrap_or_else(|e| e.into_inner());
            let mut v: Vec<String> = ed.get(rel).map(|m| m.values().filter(|a| !a.is_empty()).cloned().collect()).unwrap_or_default();
            v.sort();
            v.dedup();
            v
        };
        self.history.record(folder, rel, text, source, authors);
    }

    /// Guarda los documentos modificados (según el modo de autoguardado, ver run_saver).
    pub fn flush(&self) {
        self.flush_as("auto");
    }

    fn flush_as(&self, source: &'static str) {
        let docs: Vec<(String, Arc<SharedDoc>)> =
            self.docs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (path, d) in docs {
            self.save_doc(&path, &d, source);
        }
    }

    /// Ejecuta un comando de extensión sobre el documento abierto `path` (en un hilo aparte:
    /// el intérprete puede tardar hasta su límite de instrucciones).
    pub async fn ext_run(self: &Arc<Self>, command: &str, path: &str, sel: Value) -> Result<Value, DocError> {
        let text = if path.is_empty() { String::new() } else { self.text(path)?["text"].as_str().unwrap_or_default().to_string() };
        let sel = (sel[0].as_u64().unwrap_or(0) as usize, sel[1].as_u64().unwrap_or(0) as usize);
        let sel = (sel.0.min(sel.1).min(text.len()), sel.0.max(sel.1).min(text.len()));
        let (ext, command, path) = (self.ext.clone(), command.to_string(), path.to_string());
        // Otros archivos del proyecto, con los permisos de sala de este usuario.
        let (hub, rt) = (self.clone(), tokio::runtime::Handle::current());
        let files: crate::ext::FileAccess = Box::new(move |op, p| {
            let r = match op {
                "list" => rt.block_on(hub.files()).map(|v| {
                    let paths: Vec<&str> = v["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|f| !f["dir"].as_bool().unwrap_or(false))
                        .filter_map(|f| f["path"].as_str())
                        .collect();
                    json!(paths).to_string()
                }),
                _ => rt.block_on(hub.read_for_ext(p)),
            };
            r.map_err(|e| e.to_string())
        });
        tokio::task::spawn_blocking(move || ext.run(&command, &path, &text, sel, Some(files)))
            .await
            .map_err(|e| DocError::Fs(e.to_string()))?
            .map_err(DocError::Fs)
    }

    /// Texto de un archivo del proyecto para una extensión, sin abrirlo en el editor: el
    /// documento compartido si ya está abierto; si no, el disco (anfitrión) o el anfitrión
    /// (invitado, que comprueba su permiso `read`).
    pub async fn read_for_ext(&self, path: &str) -> Result<String, DocError> {
        let room = self.room()?;
        let path = normalize(path)?;
        if let Ok(d) = self.doc(&path) {
            return Ok(d.inner.lock().unwrap_or_else(|e| e.into_inner()).string());
        }
        if room.is_host {
            let folder = room.folder.as_ref().ok_or(DocError::NoRoom)?;
            let full = host_join(folder, &path)?;
            let meta = std::fs::metadata(&full)?;
            if !meta.is_file() {
                return Err(DocError::BadPath);
            }
            if meta.len() > MAX_DOC_BYTES {
                return Err(DocError::TooBig);
            }
            return String::from_utf8(std::fs::read(&full)?).map_err(|_| DocError::Binary);
        }
        let dto = DocOpenDto { room_id: room.room_id.clone(), path };
        let body = self.host_request(&room, "/room/doc/open", json!(dto)).await?;
        let inner = DocInner::new();
        inner.apply(body["state"].as_str().unwrap_or_default())?;
        let text = inner.string();
        let _ = self.host_request(&room, "/room/doc/close", json!(dto)).await;
        Ok(text)
    }

    // ---------------- Git (Fase 7) ----------------

    /// Petición de Git de la UI: el anfitrión la hace; un invitado la pasa al anfitrión.
    pub async fn git(self: &Arc<Self>, mut req: Value) -> Result<Value, DocError> {
        let room = self.room()?;
        if !room.is_host {
            if req["method"] == "identity" {
                // Lo que el invitado acepta compartir: su user.name y user.email de Git.
                let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
                let get = |k: &str| crate::git::run_in(&home, &["config", "--get", k], None).map(|s| s.trim().to_string()).unwrap_or_default();
                req["name"] = json!(get("user.name"));
                req["email"] = json!(get("user.email"));
                if req["email"].as_str().unwrap_or_default().is_empty() {
                    return Ok(json!({ "shared": false }));
                }
            }
            req["room_id"] = json!(room.room_id);
            req.as_object_mut().map(|o| o.remove("op"));
            return self.host_request(&room, "/room/git", req).await;
        }
        if req["method"] == "identity" {
            return Ok(json!({ "shared": false }));
        }
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.git_local(&room, &req)).await.map_err(|e| DocError::Fs(e.to_string()))?
    }

    /// POST /room/git (anfitrión): lo mismo para un invitado, según sus permisos.
    pub async fn serve_git(self: &Arc<Self>, from: &str, req: Value) -> Result<Value, DocError> {
        let room = self.host_room(req["room_id"].as_str().unwrap_or_default())?;
        let m = self.member(&room, from);
        let need: &[(&'static str, bool)] = match req["method"].as_str().unwrap_or_default() {
            "status" | "gutter" | "diff" | "show" | "log" | "branches" | "blame" | "stash_list" | "gh_status" | "gh_prs"
            | "gh_issues" | "gh_checks" | "identity" | "tl_list" | "tl_show" | "remote" => &[("read", m.read)],
            // Restaurar cambia el documento de todos; renombrar/borrar, el historial del anfitrión.
            "tl_restore" | "tl_delete" | "tl_rename" => &[("write", m.write)],
            "stage" | "unstage" | "commit" | "stage_hunk" | "unstage_hunk" | "stash_drop" => {
                &[("read", m.read), ("git.commit", m.git_commit)]
            }
            // Cambian los archivos de todos: además hace falta poder escribir.
            "checkout" | "init" | "merge" | "merge_abort" | "stash" | "stash_apply" | "stash_pop" | "branch_delete"
            | "gh_pr_checkout" => &[("write", m.write), ("git.commit", m.git_commit)],
            "discard" | "discard_hunk" => &[("write", m.write)],
            "pull" => &[("write", m.write), ("git.pull", m.git_pull)],
            "fetch" => &[("read", m.read), ("git.pull", m.git_pull)],
            "push" | "gh_pr_create" | "gh_issue_create" | "gh_pr_review" => &[("read", m.read), ("git.push", m.git_push)],
            _ => return Err(DocError::Fs("operación de git desconocida".into())),
        };
        if let Some((p, _)) = need.iter().find(|(_, ok)| !ok) {
            return Err(DocError::Forbidden(p));
        }
        for k in ["path", "file", "to"] {
            if let Some(p) = req[k].as_str().filter(|p| !p.is_empty()) {
                guest_check(&room, &normalize(p)?)?;
            }
        }
        if let Some(list) = req["paths"].as_array() {
            for p in list.iter().filter_map(|p| p.as_str()) {
                guest_check(&room, &normalize(p)?)?;
            }
        }
        if req["method"] == "identity" {
            let (name, email) = (req["name"].as_str().unwrap_or_default().trim(), req["email"].as_str().unwrap_or_default().trim());
            // Una línea "Nombre <email>" válida y corta: nada de saltos de línea ni ángulos.
            let bad = |s: &str| s.len() > 200 || s.contains(['\n', '\r', '<', '>']);
            if email.is_empty() || !email.contains('@') || bad(name) || bad(email) {
                return Err(DocError::Fs("identidad de Git no válida".into()));
            }
            let name = if name.is_empty() { m.alias.clone() } else { name.to_string() };
            self.identities.lock().unwrap_or_else(|e| e.into_inner()).insert(from.to_uppercase(), (name, email.to_string()));
            return Ok(json!({ "shared": true }));
        }
        // Quién lo pide (para la línea de tiempo: "Restaurado · Ana").
        let mut req = req;
        req["by"] = json!(m.alias);
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.git_local(&room, &req)).await.map_err(|e| DocError::Fs(e.to_string()))?
    }

    fn git_local(&self, room: &RoomConfig, req: &Value) -> Result<Value, DocError> {
        use crate::git;
        struct Busy<'a>(&'a std::sync::atomic::AtomicU32);
        impl Drop for Busy<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.git_busy.fetch_add(1, Ordering::SeqCst);
        let _busy = Busy(&self.git_busy);
        let folder = room.folder.clone().ok_or(DocError::NoRoom)?;
        let fs = DocError::Fs;
        let run = |args: &[&str], stdin: Option<&str>| git::run_in(&folder, args, stdin).map_err(DocError::Fs);
        let path = || normalize(req["path"].as_str().unwrap_or_default());
        let paths = || -> Result<Vec<String>, DocError> {
            let v: Vec<String> =
                req["paths"].as_array().into_iter().flatten().filter_map(Value::as_str).map(normalize).collect::<Result<_, _>>()?;
            if v.is_empty() { Err(DocError::BadPath) } else { Ok(v) }
        };
        let method = req["method"].as_str().unwrap_or_default();
        let out = match method {
            "status" => {
                let mut s = git::status(&self.git, &folder).map_err(fs)?;
                if s["repo"] == true {
                    let merging = git::merging(&folder);
                    s["merging"] = json!(merging);
                    // Como VS Code: el mensaje del merge rellena el del commit.
                    if merging {
                        s["merge_msg"] = json!(git::merge_message(&folder).unwrap_or_default());
                    }
                    s["remotes"] = json!(git::remotes(&folder).len());
                }
                return Ok(s);
            }
            "branches" => return git::branches(&folder).map_err(fs),
            "log" => {
                let p = req["path"].as_str().filter(|p| !p.is_empty()).map(normalize).transpose()?;
                return git::log(&folder, p.as_deref(), req["limit"].as_u64().unwrap_or(50) as usize).map_err(fs);
            }
            "gutter" => {
                let p = path()?;
                let text = self.text_of(room, &p).unwrap_or_default();
                let mut v = self.git.gutter(&folder, &p, &text);
                v["path"] = json!(p);
                return Ok(v);
            }
            // Línea de tiempo: versiones locales + commits del archivo, lo más nuevo arriba.
            "tl_list" => {
                let p = path()?;
                // Lo más nuevo primero también dentro del mismo segundo (la ordenación de abajo es estable).
                let mut items: Vec<Value> = self.history.list(&folder, &p).iter().rev().map(crate::history::History::to_json).collect();
                if let Ok(log) = git::log(&folder, Some(&p), 50) {
                    for c in log["commits"].as_array().into_iter().flatten() {
                        items.push(json!({ "kind": "git", "hash": c["hash"], "time": c["time"], "source": "commit",
                                           "label": c["subject"], "authors": [c["author"]] }));
                    }
                }
                items.sort_by_key(|v| std::cmp::Reverse(v["time"].as_i64().unwrap_or(0)));
                let l = self.history.limits();
                return Ok(json!({ "path": p, "items": items, "max_entries": l.max_entries, "max_bytes": l.max_bytes }));
            }
            "tl_show" => {
                let p = path()?;
                let orig = match (req["id"].as_str(), req["hash"].as_str()) {
                    (Some(id), _) => self.history.content(&folder, &p, id).map_err(fs)?,
                    (_, Some(h)) if !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                        git::show_file(&folder, h, &p).ok_or_else(|| fs("el archivo no estaba en ese commit".into()))?
                    }
                    _ => return Err(fs("versión no válida".into())),
                };
                let cur = self.text_of(room, &p).unwrap_or_default();
                let hunks = git::hunks_json(&orig, &cur);
                return Ok(json!({ "path": p, "id": req["id"], "hash": req["hash"], "original": orig, "current": cur, "hunks": hunks }));
            }
            "tl_restore" => {
                // Un cambio más del documento compartido: todos lo ven y entra en el Ctrl+Z.
                let p = path()?;
                let id = req["id"].as_str().unwrap_or_default();
                let old = match req["hash"].as_str().filter(|h| !h.is_empty()) {
                    Some(h) if h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                        git::show_file(&folder, h, &p).ok_or_else(|| fs("el archivo no estaba en ese commit".into()))?
                    }
                    Some(_) => return Err(fs("versión no válida".into())),
                    None => self.history.content(&folder, &p, id).map_err(fs)?,
                };
                let cur = self.text_of(room, &p).unwrap_or_default();
                let (a, b, t) = min_edit(&cur, &old);
                self.apply_edits(room, &p, &[(a, b, t)], true)?;
                let by: Vec<String> = req["by"].as_str().filter(|s| !s.is_empty()).map(|s| vec![s.to_string()]).unwrap_or_default();
                self.history.record(&folder, &p, old, "restore", by);
                return Ok(json!({ "path": p, "restored": true }));
            }
            "tl_delete" => {
                let p = path()?;
                self.history.delete(&folder, &p, req["id"].as_str().unwrap_or_default()).map_err(fs)?;
                return Ok(json!({ "path": p }));
            }
            "tl_rename" => {
                let p = path()?;
                self.history.rename(&folder, &p, req["id"].as_str().unwrap_or_default(), req["label"].as_str().unwrap_or_default()).map_err(fs)?;
                return Ok(json!({ "path": p }));
            }
            // Para que un invitado clone el proyecto (sin credenciales en la URL).
            "remote" => {
                return match git::shareable_remote(&folder) {
                    Some((url, branch)) => Ok(json!({ "url": url, "branch": branch })),
                    None => Err(fs("el proyecto no tiene un remoto de red (https/ssh) que se pueda clonar".into())),
                };
            }
            "tl_dir" => {
                let p = path()?;
                let dir = self.history.file_dir(&folder, &p).ok_or_else(|| fs("sin historial".into()))?;
                return Ok(json!({ "path": p, "dir": dir }));
            }
            "diff" => {
                let p = path()?;
                let (orig, cur) = if req["staged"].as_bool().unwrap_or(false) {
                    (git::show_file(&folder, "HEAD", &p), git::index_file(&folder, &p))
                } else {
                    (git::index_file(&folder, &p), self.text_of(room, &p))
                };
                let hunks = git::hunks_json(orig.as_deref().unwrap_or(""), cur.as_deref().unwrap_or(""));
                return Ok(json!({ "path": p, "staged": req["staged"], "original": orig, "current": cur, "hunks": hunks }));
            }
            "show" => {
                let p = path()?;
                let hash = req["hash"].as_str().unwrap_or_default();
                if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(fs("commit no válido".into()));
                }
                let orig = git::show_file(&folder, &format!("{hash}^"), &p);
                let cur = git::show_file(&folder, hash, &p);
                let hunks = git::hunks_json(orig.as_deref().unwrap_or(""), cur.as_deref().unwrap_or(""));
                return Ok(json!({ "path": p, "hash": hash, "original": orig, "current": cur, "hunks": hunks }));
            }
            "blame" => {
                let p = path()?;
                let text = self.text_of(room, &p).unwrap_or_default();
                let mut v = git::blame(&folder, &p, &text).map_err(fs)?;
                v["path"] = json!(p);
                return Ok(v);
            }
            "stash_list" => return git::stash_list(&folder).map_err(fs),
            "gh_status" => {
                let v = git::gh_json(&folder, &["repo", "view", "--json", "nameWithOwner,url,defaultBranchRef"]);
                return Ok(match v {
                    Ok(v) => json!({ "available": true, "repo": v["nameWithOwner"], "url": v["url"], "default_branch": v["defaultBranchRef"]["name"] }),
                    Err(e) => json!({ "available": false, "reason": e }),
                });
            }
            "gh_prs" => {
                return git::gh_json(&folder, &["pr", "list", "--limit", "30", "--json", "number,title,author,headRefName,baseRefName,url,isDraft,reviewDecision"])
                    .map(|v| json!({ "prs": v }))
                    .map_err(fs);
            }
            "gh_issues" => {
                return git::gh_json(&folder, &["issue", "list", "--limit", "30", "--json", "number,title,author,url,labels"])
                    .map(|v| json!({ "issues": v }))
                    .map_err(fs);
            }
            "gh_checks" => {
                let b = run(&["branch", "--show-current"], None)?;
                let b = b.trim();
                if b.is_empty() {
                    return Ok(json!({ "runs": [] }));
                }
                return git::gh_json(&folder, &["run", "list", "--branch", b, "--limit", "5", "--json", "name,workflowName,status,conclusion,url,headSha"])
                    .map(|v| json!({ "branch": b, "runs": v }))
                    .map_err(fs);
            }
            "stage_hunk" | "unstage_hunk" | "discard_hunk" => {
                let p = path()?;
                let h = git::Hunk::from_json(&req["hunk"]).ok_or_else(|| fs("tramo no válido".into()))?;
                let index = git::index_file(&folder, &p);
                let (old, new) = match method {
                    "unstage_hunk" => (git::show_file(&folder, "HEAD", &p), index.clone()),
                    _ => (index.clone(), self.text_of(room, &p)),
                };
                let (old, new) = (old.unwrap_or_default(), new.unwrap_or_default());
                // El tramo tiene que seguir existiendo tal cual (si no, el texto cambió entretanto).
                if !git::diff_lines(&old, &new).contains(&h) {
                    return Err(fs("el archivo cambió; vuelve a abrir la comparación".into()));
                }
                match method {
                    "stage_hunk" => git::write_index(&folder, &p, &git::apply_hunk(&old, &new, h)).map_err(fs)?,
                    "unstage_hunk" => {
                        let back = git::Hunk { a: h.b, a_len: h.b_len, b: h.a, b_len: h.a_len };
                        git::write_index(&folder, &p, &git::apply_hunk(&new, &old, back)).map_err(fs)?
                    }
                    _ => {
                        // Descartar: el documento compartido vuelve a lo preparado en ese tramo.
                        let a = git::line_offset(&new, h.b);
                        let b = git::line_offset(&new, h.b + h.b_len);
                        let (oa, ob) = (git::line_offset(&old, h.a), git::line_offset(&old, h.a + h.a_len));
                        let mut t = old[oa..ob].to_string();
                        if b == new.len() && !new.ends_with('\n') && t.ends_with('\n') && ob == old.len() {
                            // sin cambio en el salto final
                        } else if b == new.len() && !new.ends_with('\n') && t.ends_with('\n') {
                            t.pop();
                        }
                        self.apply_edits(room, &p, &[(a, b, t)], true)?;
                    }
                }
                json!({})
            }
            "discard" => {
                let ps = paths()?;
                let st = git::status(&self.git, &folder).map_err(fs)?;
                let untracked: Vec<String> = st["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|f| f["code"] == "U")
                    .filter_map(|f| f["path"].as_str().map(String::from))
                    .collect();
                let (new, tracked): (Vec<&String>, Vec<&String>) = ps.iter().partition(|p| untracked.contains(p));
                if !tracked.is_empty() {
                    let mut args = vec!["restore", "--"];
                    args.extend(tracked.iter().map(|s| s.as_str()));
                    run(&args, None)?;
                }
                for p in new {
                    let full = safe_join(&folder, p)?;
                    if full.is_dir() {
                        std::fs::remove_dir_all(&full)?;
                    } else {
                        std::fs::remove_file(&full)?;
                    }
                }
                json!({ "reloaded": self.reload_from_disk(room) })
            }
            "stash" => {
                self.save_all_as("git")?;
                let msg = req["message"].as_str().unwrap_or_default().trim().to_string();
                if msg.is_empty() {
                    run(&["stash", "push", "-u", "-q"], None)?;
                } else {
                    run(&["stash", "push", "-u", "-q", "-m", &msg], None)?;
                }
                json!({ "reloaded": self.reload_from_disk(room) })
            }
            "stash_apply" | "stash_pop" | "stash_drop" => {
                let r = req["ref"].as_str().unwrap_or_default();
                if !git::stash_ref_ok(r) {
                    return Err(fs("stash no válido".into()));
                }
                if method != "stash_drop" {
                    self.save_all_as("git")?;
                }
                let sub = &method["stash_".len()..];
                let res = run(&["stash", sub, "-q", r], None);
                let reloaded = if method != "stash_drop" { self.reload_from_disk(room) } else { 0 };
                res?;
                json!({ "reloaded": reloaded })
            }
            "merge" => {
                let b = req["branch"].as_str().unwrap_or_default();
                if !git::branch_ok(&folder, b) {
                    return Err(fs("rama no válida".into()));
                }
                self.save_all_as("git")?;
                let r = run(&["merge", "--no-edit", b, "--"], None);
                let conflicts = git::merging(&folder);
                let reloaded = self.reload_from_disk(room);
                (self.emit)(CoreEvent::FilesChanged {});
                if let Err(e) = r {
                    if !conflicts {
                        return Err(e);
                    }
                }
                return Ok(json!({ "conflicts": conflicts, "reloaded": reloaded }));
            }
            "merge_abort" => {
                run(&["merge", "--abort"], None)?;
                json!({ "reloaded": self.reload_from_disk(room) })
            }
            "branch_delete" => {
                let b = req["branch"].as_str().unwrap_or_default();
                if !git::branch_ok(&folder, b) {
                    return Err(fs("rama no válida".into()));
                }
                run(&["branch", "-d", b], None)?;
                json!({})
            }
            "gh_pr_create" => {
                let title = req["title"].as_str().unwrap_or_default().trim();
                if title.is_empty() {
                    return Err(fs("el PR necesita un título".into()));
                }
                let body = req["body"].as_str().unwrap_or_default();
                // gh no puede preguntar si subir la rama: se sube antes.
                run(&["push", "-q", "-u", "origin", "HEAD"], None)?;
                let head = run(&["branch", "--show-current"], None)?;
                let mut args = vec!["pr", "create", "--title", title, "--body-file", "-", "--head", head.trim()];
                let base = req["base"].as_str().unwrap_or_default();
                if !base.is_empty() {
                    if !git::branch_ok(&folder, base) {
                        return Err(fs("rama base no válida".into()));
                    }
                    args.extend(["--base", base]);
                }
                if req["draft"].as_bool().unwrap_or(false) {
                    args.push("--draft");
                }
                let url = git::gh(&folder, &args, Some(body)).map_err(fs)?;
                return Ok(json!({ "url": url.trim() }));
            }
            "gh_issue_create" => {
                let title = req["title"].as_str().unwrap_or_default().trim();
                if title.is_empty() {
                    return Err(fs("el issue necesita un título".into()));
                }
                let url = git::gh(&folder, &["issue", "create", "--title", title, "--body-file", "-"], Some(req["body"].as_str().unwrap_or_default()))
                    .map_err(fs)?;
                return Ok(json!({ "url": url.trim() }));
            }
            "gh_pr_review" => {
                let n = req["number"].as_u64().ok_or_else(|| fs("falta el número del PR".into()))?.to_string();
                let flag = match req["action"].as_str().unwrap_or_default() {
                    "approve" => "--approve",
                    "request_changes" => "--request-changes",
                    _ => "--comment",
                };
                let body = req["body"].as_str().unwrap_or_default();
                if flag != "--approve" && body.trim().is_empty() {
                    return Err(fs("escribe el comentario de la revisión".into()));
                }
                git::gh(&folder, &["pr", "review", &n, flag, "--body-file", "-"], Some(body)).map_err(fs)?;
                return Ok(json!({}));
            }
            "gh_pr_checkout" => {
                let n = req["number"].as_u64().ok_or_else(|| fs("falta el número del PR".into()))?.to_string();
                self.save_all_as("git")?;
                git::gh(&folder, &["pr", "checkout", &n], None).map_err(fs)?;
                json!({ "reloaded": self.reload_from_disk(room) })
            }
            "init" => {
                run(&["init", "-q"], None)?;
                self.git.forget(&folder);
                json!({})
            }
            "stage" => {
                let ps = paths()?;
                for p in &ps {
                    self.flush_one(p);
                }
                let mut args = vec!["add", "-A", "--"];
                args.extend(ps.iter().map(String::as_str));
                run(&args, None)?;
                json!({})
            }
            "unstage" => {
                let ps = paths()?;
                let mut args = vec!["restore", "--staged", "--"];
                args.extend(ps.iter().map(String::as_str));
                if run(&args, None).is_err() {
                    // Sin commits todavía no hay HEAD al que volver.
                    let mut args = vec!["rm", "--cached", "-r", "-q", "--"];
                    args.extend(ps.iter().map(String::as_str));
                    run(&args, None)?;
                }
                json!({})
            }
            "commit" => {
                let msg = req["message"].as_str().unwrap_or_default().trim();
                if msg.is_empty() {
                    return Err(fs("escribe un mensaje para el commit".into()));
                }
                if req["all"].as_bool().unwrap_or(false) {
                    self.save_all_as("git")?;
                    run(&["add", "-A", "--", "."], None)?;
                }
                let staged = run(&["diff", "--cached", "--name-only", "--relative", "-z"], None)?;
                let staged: Vec<String> = staged.split('\0').filter(|s| !s.is_empty()).map(String::from).collect();
                if staged.is_empty() {
                    return Err(fs("no hay cambios preparados".into()));
                }
                let coauthors = self.coauthors(&staged);
                run(&["commit", "-q", "-F", "-"], Some(&git::with_coauthors(msg, &coauthors)))?;
                {
                    let mut ed = self.editors.lock().unwrap_or_else(|e| e.into_inner());
                    for p in &staged {
                        ed.remove(p);
                    }
                }
                let head = run(&["rev-parse", "--short", "HEAD"], None)?;
                json!({ "commit": head.trim(), "files": staged.len(), "coauthors": coauthors.len() })
            }
            "checkout" => {
                let b = req["branch"].as_str().unwrap_or_default();
                if b.is_empty() || b.starts_with('-') {
                    return Err(fs("rama no válida".into()));
                }
                self.save_all_as("git")?;
                if req["create"].as_bool().unwrap_or(false) {
                    run(&["checkout", "-q", "-b", b], None)?;
                } else {
                    run(&["checkout", "-q", b, "--"], None)?;
                }
                json!({ "reloaded": self.reload_from_disk(room) })
            }
            "pull" => {
                self.save_all_as("git")?;
                // Primero sin crear merge; si las ramas divergieron, se fusiona (puede dar conflictos).
                let r = match run(&["pull", "--ff-only", "-q"], None) {
                    Err(DocError::Fs(e)) if e.contains("fast-forward") || e.contains("diverg") => {
                        run(&["pull", "--no-rebase", "--no-edit", "-q"], None)
                    }
                    r => r,
                };
                let conflicts = git::merging(&folder);
                let reloaded = self.reload_from_disk(room);
                if let Err(e) = r {
                    if !conflicts {
                        return Err(e);
                    }
                }
                json!({ "reloaded": reloaded, "conflicts": conflicts })
            }
            "fetch" => json!({ "output": run(&["fetch", "-q"], None)? }),
            "push" => {
                if git::merging(&folder) {
                    return Err(fs("hay un merge a medias: haz commit (o abórtalo) antes de hacer push".into()));
                }
                // Rama sin upstream: push -u al remoto (origin o el único que haya). Sin remotos,
                // git push dice "No configured push destination" y la UI ofrece publicar/añadir.
                let o = if git::upstream(&folder).is_some() {
                    run(&["push", "-q"], None)?
                } else {
                    let rs = git::remotes(&folder);
                    match rs.iter().find(|r| *r == "origin").or(rs.first()).cloned() {
                        Some(r) => run(&["push", "-q", "-u", &r, "HEAD"], None)?,
                        None => run(&["push", "-q"], None)?,
                    }
                };
                json!({ "output": o })
            }
            // Identidad de Git que faltaba para el commit: sólo el anfitrión (no está en serve_git).
            "config_identity" => {
                let (name, email) = (req["name"].as_str().unwrap_or_default().trim(), req["email"].as_str().unwrap_or_default().trim());
                if !git::identity_ok(name, email) {
                    return Err(fs("escribe un nombre y un correo válidos".into()));
                }
                let global = req["global"].as_bool().unwrap_or(false);
                let scope: &[&str] = if global { &["config", "--global"] } else { &["config"] };
                run(&[scope, &["user.name", name][..]].concat(), None)?;
                run(&[scope, &["user.email", email][..]].concat(), None)?;
                return Ok(json!({ "global": global }));
            }
            "remote_add" => {
                let url = req["url"].as_str().unwrap_or_default().trim();
                let name = req["name"].as_str().map(str::trim).filter(|n| !n.is_empty()).unwrap_or("origin");
                if !git::remote_url_ok(url) {
                    return Err(fs("URL de remoto no válida (https://…, git@host:ruta o una ruta absoluta)".into()));
                }
                if !git::branch_ok(&folder, name) {
                    return Err(fs("nombre de remoto no válido".into()));
                }
                if git::remotes(&folder).iter().any(|r| r == name) {
                    run(&["remote", "set-url", name, url], None)?;
                } else {
                    run(&["remote", "add", name, url], None)?;
                }
                json!({ "name": name })
            }
            // ¿Se puede publicar en GitHub? (gh instalado y con sesión iniciada)
            "gh_auth" => {
                return Ok(match git::gh(&folder, &["auth", "status"], None) {
                    Ok(_) => json!({ "installed": true, "authed": true }),
                    Err(e) => json!({ "installed": !e.contains("no está instalado gh"), "authed": false, "reason": e }),
                });
            }
            "gh_publish" => {
                if git::remotes(&folder).iter().any(|r| r == "origin") {
                    return Err(fs("este repositorio ya tiene un remoto origin".into()));
                }
                let root = self.git.repo(&folder).map(|r| r.0).ok_or_else(|| fs("esta carpeta no es un repositorio Git".into()))?;
                let name = match req["name"].as_str().map(str::trim).filter(|n| !n.is_empty()) {
                    Some(n) => git::repo_name_from(n).ok_or_else(|| fs("nombre de repositorio no válido".into()))?,
                    None => git::repo_name_for(&root),
                };
                let vis = if req["private"].as_bool().unwrap_or(true) { "--private" } else { "--public" };
                git::gh(&root, &["repo", "create", &name, vis, "--source", ".", "--remote", "origin"], None).map_err(fs)?;
                // Sin commits no hay nada que subir todavía (el primer Push hará push -u).
                let pushed = git::has_commits(&folder);
                if pushed {
                    run(&["push", "-q", "-u", "origin", "HEAD"], None)?;
                }
                let url = git::run_in(&folder, &["remote", "get-url", "origin"], None).ok().and_then(|u| git::sanitize_remote(&u));
                json!({ "name": name, "url": url, "pushed": pushed })
            }
            // Clonar: en la carpeta del proyecto si está vacía; si no, en una subcarpeta.
            "clone" => {
                let url = req["url"].as_str().unwrap_or_default().trim();
                if !git::remote_url_ok(url) {
                    return Err(fs("URL no válida (https://…, git@host:ruta o una ruta absoluta)".into()));
                }
                let empty = std::fs::read_dir(&folder).map(|mut d| d.next().is_none()).unwrap_or(false);
                let target = if empty {
                    ".".to_string()
                } else {
                    git::clone_dir_name(url).ok_or_else(|| fs("no se pudo sacar el nombre de la carpeta de la URL".into()))?
                };
                if !empty && folder.join(&target).exists() {
                    return Err(fs(format!("ya existe la carpeta {target}")));
                }
                run(&["clone", "-q", "--", url, &target], None)?;
                self.git.forget(&folder);
                json!({ "into": if empty { String::new() } else { target.clone() }, "dir": folder.join(&target).to_string_lossy() })
            }
            // «Recargar» del aviso "el archivo cambió en disco": se pierde lo de aquí, gana el disco.
            "reload_file" => {
                let p = path()?;
                let d = self.doc(&p)?;
                let full = host_join(&folder, &p)?;
                let disk = std::fs::read(&full).map_err(DocError::Io)?;
                let disk = String::from_utf8(disk).map_err(|_| DocError::Binary)?;
                *d.mtime.lock().unwrap_or_else(|e| e.into_inner()) = mtime_of(&full);
                self.reload_one(room, &p, &d, disk, "external");
                return Ok(json!({ "path": p }));
            }
            _ => return Err(fs(format!("operación de git desconocida: {method}"))),
        };
        // Todos (anfitrión e invitados) vuelven a pedir el árbol y el estado.
        (self.emit)(CoreEvent::FilesChanged {});
        Ok(out)
    }

    /// Coautores de la sesión para los archivos de un commit (sin email real: el de la huella).
    fn coauthors(&self, files: &[String]) -> Vec<(String, String)> {
        let ed = self.editors.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<(String, String)> = Vec::new();
        for f in files {
            for (fp, alias) in ed.get(f).into_iter().flatten() {
                let ids = self.identities.lock().unwrap_or_else(|e| e.into_inner());
                // Con su identidad de Git si la compartió (GitHub lo enlaza a su cuenta); si no, la huella.
                let (name, email) = match ids.get(fp) {
                    Some((n, e)) => (n.clone(), e.clone()),
                    None => (
                        if alias.is_empty() { fp.get(..8).unwrap_or(fp).to_string() } else { alias.clone() },
                        format!("{}@colabide.invalid", fp.get(..16).unwrap_or(fp).to_lowercase()),
                    ),
                };
                if !out.iter().any(|(_, e)| *e == email) {
                    out.push((name, email));
                }
            }
        }
        out.sort();
        out
    }

    /// Tras checkout/pull: los documentos abiertos toman lo que hay en disco, como un cambio más
    /// (todos lo ven y entra en el Ctrl+Z). Devuelve cuántos cambiaron.
    fn reload_from_disk(&self, room: &RoomConfig) -> usize {
        let Some(folder) = room.folder.as_ref() else { return 0 };
        let open: Vec<(String, Arc<SharedDoc>)> =
            self.docs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut n = 0;
        for (rel, d) in open {
            let Ok(full) = host_join(folder, &rel) else { continue };
            let Ok(disk) = std::fs::read(&full).map(String::from_utf8) else { continue };
            let Ok(disk) = disk else { continue };
            *d.mtime.lock().unwrap_or_else(|e| e.into_inner()) = mtime_of(&full);
            if self.reload_one(room, &rel, &d, disk, "git") {
                n += 1;
            }
        }
        n
    }

    /// Pone en un documento abierto el texto del disco (un cambio más: todos lo ven y entra en el
    /// Ctrl+Z) y lo deja limpio. Si el texto ya coincidía pero estaba marcado como sin guardar,
    /// también se limpia. Avisa con DocSaved para que la pestaña pierda el punto (●): la UI
    /// marca "sin guardar" al recibir el doc_changed. Devuelve true si cambió el texto.
    fn reload_one(&self, room: &RoomConfig, rel: &str, d: &SharedDoc, disk: String, source: &'static str) -> bool {
        let cur = d.inner.lock().unwrap_or_else(|e| e.into_inner()).string();
        let changed = cur != disk;
        if changed {
            let (a, b, t) = min_edit(&cur, &disk);
            if self.apply_edits(room, rel, &[(a, b, t)], true).is_err() {
                return false;
            }
            self.remember(rel, disk, source);
        }
        let was_dirty = d.dirty.swap(false, Ordering::Relaxed);
        if changed || was_dirty {
            (self.emit)(CoreEvent::DocSaved { path: rel.to_string() });
        }
        changed
    }

    /// "focus" | "delay" | "manual".
    pub fn set_autosave(&self, mode: &str) -> Result<Value, DocError> {
        let m = match mode {
            "delay" => AUTOSAVE_DELAY,
            "manual" => AUTOSAVE_MANUAL,
            _ => AUTOSAVE_FOCUS,
        };
        self.autosave.store(m, Ordering::Relaxed);
        Ok(json!({ "mode": mode }))
    }

    /// Guarda todos los documentos con cambios (la UI lo pide al perder el foco).
    pub fn save_all(&self) -> Result<Value, DocError> {
        self.save_all_as("focus")
    }

    fn save_all_as(&self, source: &'static str) -> Result<Value, DocError> {
        let room = self.room()?;
        if !room.is_host {
            return Ok(json!({ "saved": false, "remote": true }));
        }
        self.flush_as(source);
        Ok(json!({ "saved": true }))
    }

    /// Al cerrar: se guarda salvo en modo manual.
    pub fn flush_on_exit(&self) {
        if self.autosave.load(Ordering::Relaxed) != AUTOSAVE_MANUAL {
            self.flush_as("exit");
        }
    }

    /// Archivos abiertos cambiados fuera del IDE (otro editor, un script, git por consola). Sólo
    /// mira la fecha (un stat por archivo abierto); si cambió y aquí no hay nada sin guardar, se
    /// recarga para todos y queda en la línea de tiempo. Con cambios sin guardar gana lo de aquí
    /// (no se pierde nada) y se avisa.
    fn check_external(&self) {
        let Ok(room) = self.room() else { return };
        if !room.is_host || self.git_busy.load(Ordering::SeqCst) > 0 {
            return;
        }
        let open: Vec<(String, Arc<SharedDoc>)> =
            self.docs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (rel, d) in open {
            let Some(disk) = d.disk.as_ref() else { continue };
            let now = mtime_of(disk);
            {
                let mut known = d.mtime.lock().unwrap_or_else(|e| e.into_inner());
                if now.is_none() || *known == now {
                    continue;
                }
                *known = now;
            }
            if self.git_busy.load(Ordering::SeqCst) > 0 {
                return;
            }
            let Ok(Ok(text)) = std::fs::read(disk).map(String::from_utf8) else { continue };
            let cur = d.inner.lock().unwrap_or_else(|e| e.into_inner()).string();
            if cur != text && d.dirty.load(Ordering::Relaxed) {
                // Como VS Code: con cambios sin guardar no se pisa nada; la UI pregunta
                // «Recargar / Mantener el mío» (level "disk_changed", message = ruta).
                (self.emit)(CoreEvent::Log { level: "disk_changed".into(), message: rel.clone() });
                continue;
            }
            // Sin cambios aquí (o el disco ya dice lo mismo): se recarga en silencio y la
            // pestaña queda limpia.
            self.reload_one(&room, &rel, &d, text, "external");
        }
    }

    pub async fn run_saver(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(SAVE_EVERY);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let hub = self.clone();
                    let delay = self.autosave.load(Ordering::Relaxed) == AUTOSAVE_DELAY;
                    let _ = tokio::task::spawn_blocking(move || {
                        hub.check_external();
                        if delay {
                            hub.flush();
                        }
                    })
                    .await;
                }
                _ = shutdown.changed() => {
                    self.flush_on_exit();
                    return;
                }
            }
        }
    }
}

/// Escritura atómica (temporal + rename) conservando los permisos del archivo.
/// Devuelve true si escribió algo.
fn save(d: &SharedDoc) -> Option<String> {
    let disk = d.disk.as_ref()?;
    if !d.dirty.swap(false, Ordering::Relaxed) {
        return None;
    }
    let text = d.inner.lock().unwrap_or_else(|e| e.into_inner()).string();
    if write_no_symlinks(disk, text.as_bytes()).is_err() {
        d.dirty.store(true, Ordering::Relaxed); // se reintenta en el siguiente tick
        return None;
    }
    *d.mtime.lock().unwrap_or_else(|e| e.into_inner()) = mtime_of(disk);
    Some(text)
}

/// Ruta relativa limpia con "/" (sin "..", sin absoluta, sin componentes vacíos).
/// El cambio mínimo (un tramo) que lleva de `a` a `b`: (inicio, fin en a, texto nuevo).
fn min_edit(a: &str, b: &str) -> (usize, usize, String) {
    let mut p = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(p) || !b.is_char_boundary(p) {
        p -= 1;
    }
    let max_s = a.len().min(b.len()) - p;
    let mut s = a.bytes().rev().zip(b.bytes().rev()).take(max_s).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(a.len() - s) || !b.is_char_boundary(b.len() - s) {
        s -= 1;
    }
    (p, a.len() - s, b[p..b.len() - s].to_string())
}

pub fn normalize(rel: &str) -> Result<String, DocError> {
    let p = Path::new(rel);
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str().ok_or(DocError::BadPath)?),
            Component::CurDir => {}
            _ => return Err(DocError::BadPath),
        }
    }
    if parts.is_empty() {
        return Err(DocError::BadPath);
    }
    Ok(parts.join("/"))
}

/// Rutas que un invitado nunca abre, escribe, renombra ni pasa a git/LSP: configuración que
/// ejecuta código en el anfitrión (.git, .vscode, .claude, .mcp.json, .envrc, .cargo, .idea…)
/// y secretos (.colabide con env.local.json, .env*, credenciales). .gitignore y .github sí.
pub fn guest_path_ok(rel: &str) -> bool {
    rel.split(['/', '\\']).all(|c| {
        let l = c.to_ascii_lowercase();
        let l = l.trim_end_matches(['.', ' ']);
        !(l == ".git"
            || l.starts_with(".colabide")
            || l == ".vscode"
            || l == ".claude"
            || l == ".idea"
            || l == ".mcp.json"
            || l == ".envrc"
            || l == ".env"
            || l.starts_with(".env.")
            || l == ".cargo"
            || l == ".devcontainer"
            || l == ".ssh"
            || l == ".gnupg"
            || l == ".netrc"
            || l == ".npmrc"
            || l == ".yarnrc"
            || l == ".yarnrc.yml"
            || l == ".pypirc"
            || l == ".git-credentials"
            || l == ".direnv"
            || l == "node_modules"
            || l == ".venv"
            || l == "venv"
            || l == "__pycache__"
            || l == ".aws"
            || l == ".kube"
            || l == ".docker"
            || l == ".husky"
            || l == ".pre-commit-config.yaml"
            || l == ".pgpass"
            || l == ".my.cnf"
            || l == "credentials.json"
            || l.starts_with("id_rsa")
            || l.starts_with("id_ed25519")
            || l.starts_with("id_ecdsa")
            || l.ends_with(".pem")
            || l.ends_with(".p12")
            || l.ends_with(".pfx")
            || l.ends_with(".kdbx"))
    })
}

/// Comprueba una ruta pedida por un invitado: la escrita y, si existe, la real (un enlace
/// dentro del proyecto que apunte a .git/config tampoco vale).
fn guest_check(room: &RoomConfig, rel: &str) -> Result<(), DocError> {
    if !guest_path_ok(rel) {
        return Err(DocError::Forbidden("tocar la configuración interna o los secretos del proyecto"));
    }
    if let Some(folder) = room.folder.as_ref()
        && let (Ok(root), Ok(real)) = (folder.canonicalize(), folder.join(rel).canonicalize())
    {
        match real.strip_prefix(&root) {
            Ok(r) if guest_path_ok(&r.to_string_lossy()) => {}
            Ok(_) => return Err(DocError::Forbidden("tocar la configuración interna o los secretos del proyecto")),
            Err(_) => return Err(DocError::BadPath),
        }
    }
    Ok(())
}

/// Abre `path` (absoluta y ya canónica) sin seguir NINGÚN enlace simbólico en ningún tramo
/// (openat2 + RESOLVE_NO_SYMLINKS). Si alguien cambió un tramo por un enlace después de
/// comprobar la ruta, falla en vez de abrir otra cosa.
#[cfg(target_os = "linux")]
pub(crate) fn open_no_symlinks(path: &Path, flags: i32, mode: u32) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: open_how es POD; se rellena con ceros y luego los campos que usamos.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.mode = if flags & libc::O_CREAT != 0 { u64::from(mode) } else { 0 };
    how.resolve = libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: puntero a CString válida y a `how` vivo durante la llamada.
    let fd = unsafe {
        libc::syscall(libc::SYS_openat2, libc::AT_FDCWD, c.as_ptr(), &how as *const libc::open_how, std::mem::size_of::<libc::open_how>())
    };
    if fd >= 0 {
        // SAFETY: fd recién abierto y sólo nuestro.
        return Ok(unsafe { std::fs::File::from_raw_fd(fd as i32) });
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::ENOSYS) {
        return Err(e);
    }
    // Núcleo sin openat2 (< 5.6): O_NOFOLLOW en el último tramo y, ya abierto, se comprueba
    // que lo abierto es exactamente esa ruta.
    use std::os::unix::fs::OpenOptionsExt;
    let mut o = std::fs::OpenOptions::new();
    let acc = flags & libc::O_ACCMODE;
    o.read(acc == libc::O_RDONLY || acc == libc::O_RDWR).write(acc != libc::O_RDONLY);
    o.custom_flags((flags & !libc::O_ACCMODE) | libc::O_NOFOLLOW).mode(mode);
    let f = o.open(path)?;
    use std::os::fd::AsRawFd;
    let real = std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd()))?;
    if real != path {
        return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
    }
    Ok(f)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn open_no_symlinks(path: &Path, _flags: i32, _mode: u32) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Escritura atómica (temporal + rename) dentro de la carpeta de `disk`, abierta sin seguir
/// enlaces: ni la carpeta ni el temporal pueden redirigirse a otro sitio (.git/config…).
#[cfg(target_os = "linux")]
fn write_no_symlinks(disk: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let parent = disk.parent().ok_or_else(bad)?;
    let name = disk.file_name().ok_or_else(bad)?;
    let dir = open_no_symlinks(parent, libc::O_PATH | libc::O_DIRECTORY, 0)?;
    let cname = std::ffi::CString::new(name.as_bytes()).map_err(|_| bad())?;
    let ctmp = std::ffi::CString::new(format!(".{}.colabide-tmp", name.to_string_lossy())).map_err(|_| bad())?;
    let dfd = dir.as_raw_fd();
    // Permisos del original (sin seguir un posible enlace con ese nombre).
    // SAFETY: stat es POD; punteros válidos durante la llamada.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let mode = if unsafe { libc::fstatat(dfd, cname.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
        st.st_mode & 0o7777
    } else {
        0o644
    };
    // SAFETY: llamadas *at con un directorio abierto y nombres C válidos.
    unsafe { libc::unlinkat(dfd, ctmp.as_ptr(), 0) };
    let fd = unsafe { libc::openat(dfd, ctmp.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd recién creado y sólo nuestro.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    let res = f.write_all(bytes).and_then(|_| {
        // SAFETY: fd válido.
        if unsafe { libc::fchmod(f.as_raw_fd(), mode) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: mismos dirfd y nombres válidos.
        if unsafe { libc::renameat(dfd, ctmp.as_ptr(), dfd, cname.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    });
    if res.is_err() {
        // SAFETY: igual que arriba.
        unsafe { libc::unlinkat(dfd, ctmp.as_ptr(), 0) };
    }
    res
}

#[cfg(not(target_os = "linux"))]
fn write_no_symlinks(disk: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = disk.with_file_name(format!(".{}.colabide-tmp", disk.file_name().unwrap_or_default().to_string_lossy()));
    std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, disk))
}

/// Lo que un invitado puede mandar: 1 MiB por petición y 8 MiB cada 10 s. Más es un abuso
/// (llenar la memoria del anfitrión) y se rechaza sin aplicar nada.
const GUEST_UPDATE_MAX: usize = 1 << 20;
const GUEST_UPDATE_WINDOW: (std::time::Duration, usize) = (std::time::Duration::from_secs(10), 8 << 20);

fn guest_update_budget(from: &str, updates: &[String]) -> Result<(), DocError> {
    static SPENT: std::sync::OnceLock<Mutex<HashMap<String, (std::time::Instant, usize)>>> = std::sync::OnceLock::new();
    let n: usize = updates.iter().map(String::len).sum();
    if n > GUEST_UPDATE_MAX {
        return Err(DocError::TooBig);
    }
    let mut m = SPENT.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    m.retain(|_, (t, _)| now.duration_since(*t) < GUEST_UPDATE_WINDOW.0);
    let e = m.entry(from.to_uppercase()).or_insert((now, 0));
    if e.1 + n > GUEST_UPDATE_WINDOW.1 {
        return Err(DocError::Fs("demasiados cambios seguidos: espera unos segundos".into()));
    }
    e.1 += n;
    Ok(())
}

/// ¿Se puede seguir este enlace simbólico del proyecto? Sólo para el ANFITRIÓN (a un invitado
/// nunca se le enseña nada fuera del proyecto). Vale si apunta a algo suyo (mismo usuario), fuera
/// de .git y de las carpetas de claves (~/.ssh, ~/.gnupg…) y de los datos de ColabIDE.
/// Devuelve la ruta real del destino.
pub(crate) fn host_link_target(link: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let real = link.canonicalize().ok()?;
    let meta = std::fs::metadata(&real).ok()?;
    // SAFETY: getuid no falla ni toca memoria.
    if meta.uid() != unsafe { libc::getuid() } {
        return None;
    }
    if real.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == ".git" || s == ".ssh" || s == ".gnupg" || s == ".colabide" || s == ".password-store" || s == ".aws" || s == ".kube"
    }) {
        return None;
    }
    if real == Path::new("/") || std::env::var_os("HOME").is_some_and(|h| real == Path::new(&h)) {
        return None;
    }
    Some(real)
}

/// Como safe_join, pero el ANFITRIÓN puede pasar por enlaces del proyecto que host_link_target
/// acepte (p. ej. comun -> ../comun). Nunca para lo que pida un invitado.
fn host_join(folder: &Path, rel: &str) -> Result<PathBuf, DocError> {
    if let Ok(p) = safe_join(folder, rel) {
        return Ok(p);
    }
    let root = folder.canonicalize()?;
    let full = root.join(rel).canonicalize()?;
    // El primer tramo que es un enlace (dentro del proyecto) manda: el destino real tiene que
    // quedar debajo de lo que ese enlace apunta, y ese enlace tiene que ser aceptable.
    let mut cur = root.clone();
    for comp in Path::new(rel).components() {
        cur.push(comp);
        if cur.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            let target = host_link_target(&cur).ok_or(DocError::BadPath)?;
            if full.starts_with(&target) && host_link_target(&full).is_some() {
                return Ok(full);
            }
            return Err(DocError::BadPath);
        }
    }
    Err(DocError::BadPath)
}

/// Une y comprueba que, resolviendo enlaces, el archivo sigue dentro del proyecto.
fn safe_join(folder: &Path, rel: &str) -> Result<PathBuf, DocError> {
    let root = folder.canonicalize()?;
    let full = root.join(rel).canonicalize()?;
    if !full.starts_with(&root) {
        return Err(DocError::BadPath);
    }
    Ok(full)
}

fn exists_or(e: std::io::Error, rel: &str) -> DocError {
    if e.kind() == std::io::ErrorKind::AlreadyExists { DocError::Exists(rel.to_string()) } else { DocError::Io(e) }
}

/// Ruta para algo que aún no existe: el padre debe existir y estar dentro del
/// proyecto aun resolviendo enlaces. No se pueden crear nombres ocultos internos.
const SCRIPTS_DIR: &str = "consultas";

/// Crea consultas/<base>[-n].<ext> (rel es «nombre.ext»; sin carpetas).
fn create_script(root: &Path, rel: &str) -> Result<String, DocError> {
    let file = Path::new(rel).file_name().and_then(|f| f.to_str()).ok_or(DocError::BadPath)?;
    let (base, ext) = file.rsplit_once('.').unwrap_or((file, "sql"));
    let (base, ext) = (if base.is_empty() { "script" } else { base }, if ext.is_empty() { "sql" } else { ext });
    let dir = root.join(SCRIPTS_DIR);
    if dir.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        return Err(DocError::BadPath);
    }
    if !dir.is_dir() {
        std::fs::create_dir(&dir).map_err(|e| exists_or(e, SCRIPTS_DIR))?;
    }
    ignore_scripts(root)?;
    for n in 1..1000 {
        let name = if n == 1 { format!("{base}.{ext}") } else { format!("{base}-{n}.{ext}") };
        let rel = format!("{SCRIPTS_DIR}/{name}");
        let p = new_path(root, &rel)?;
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => return Ok(rel),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(DocError::Exists(format!("{SCRIPTS_DIR}/{base}.{ext}")))
}

/// Añade «consultas/» al .gitignore del proyecto si existe y no lo excluye ya. No crea uno.
fn ignore_scripts(root: &Path) -> Result<(), DocError> {
    let gi = root.join(".gitignore");
    let Ok(text) = std::fs::read_to_string(&gi) else { return Ok(()) };
    let already = text.lines().map(|l| l.trim()).any(|l| matches!(l, "consultas" | "consultas/" | "/consultas" | "/consultas/" | "consultas/*" | "/consultas/*" | "consultas/**"));
    if already {
        return Ok(());
    }
    let mut add = String::new();
    if !text.is_empty() && !text.ends_with('\n') {
        add.push('\n');
    }
    add.push_str("# Scripts de Bases de datos de ColabIDE\n/consultas/\n");
    use std::io::Write as _;
    std::fs::OpenOptions::new().append(true).open(&gi)?.write_all(add.as_bytes())?;
    Ok(())
}

fn new_path(root: &Path, rel: &str) -> Result<PathBuf, DocError> {
    let full = root.join(rel);
    let parent = full.parent().ok_or(DocError::BadPath)?;
    let parent = parent.canonicalize().map_err(|_| DocError::Fs(format!("no existe la carpeta de {rel}")))?;
    if !parent.starts_with(root) {
        return Err(DocError::BadPath);
    }
    let name = full.file_name().ok_or(DocError::BadPath)?;
    if name.to_string_lossy().starts_with(".colabide") {
        return Err(DocError::BadPath);
    }
    Ok(parent.join(name))
}

/// «a/b.txt» -> «a/b (copia).txt», «a/b (copia 2).txt»…
fn copy_name(rel: &str, n: usize) -> String {
    let p = Path::new(rel);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let tag = if n == 1 { " (copia)".to_string() } else { format!(" (copia {n})") };
    let name = format!("{stem}{tag}{ext}");
    match p.parent().map(|d| d.to_string_lossy().into_owned()) {
        Some(d) if !d.is_empty() => format!("{d}/{name}"),
        _ => name,
    }
}

/// Copia recursiva; los enlaces se copian como enlaces (no se sigue nada). Tope de 100 000 entradas.
fn copy_tree(src: &Path, dst: &Path, count: &mut usize) -> Result<(), DocError> {
    *count += 1;
    if *count > 100_000 {
        return Err(DocError::Fs("demasiados archivos para copiar de una vez".into()));
    }
    let meta = src.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)?;
    } else if meta.is_dir() {
        std::fs::create_dir(dst).map_err(|e| exists_or(e, &dst.to_string_lossy()))?;
        for e in std::fs::read_dir(src)?.flatten() {
            copy_tree(&e.path(), &dst.join(e.file_name()), count)?;
        }
    } else {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

fn stat_of(p: &Path) -> Value {
    use std::os::unix::fs::MetadataExt;
    let lmeta = p.symlink_metadata().ok();
    let link = lmeta.as_ref().filter(|m| m.file_type().is_symlink()).and_then(|_| std::fs::read_link(p).ok());
    let Ok(meta) = std::fs::metadata(p) else { return json!({ "error": "no se puede leer" }) };
    let (mut size, mut files, mut dirs, mut capped) = (meta.len(), 0u64, 0u64, false);
    if meta.is_dir() {
        size = 0;
        let mut stack = vec![p.to_path_buf()];
        let mut seen = 0usize;
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                seen += 1;
                if seen > 200_000 {
                    capped = true;
                    break;
                }
                let Ok(m) = e.path().symlink_metadata() else { continue };
                if m.is_dir() {
                    dirs += 1;
                    stack.push(e.path());
                } else {
                    files += 1;
                    size += m.len();
                }
            }
            if capped {
                break;
            }
        }
    }
    json!({
        "kind": if meta.is_dir() { "dir" } else { "file" },
        "size": size, "files": files, "dirs": dirs, "capped": capped,
        "modified": meta.mtime(), "accessed": meta.atime(), "changed": meta.ctime(),
        "mode": format!("{:o}", meta.mode() & 0o7777), "uid": meta.uid(),
        "real": p.to_string_lossy(),
        "link": link.map(|l| l.to_string_lossy().into_owned()),
    })
}

/// Los tests que cambian variables de entorno (XDG_DATA_HOME…) las comparten con todo el proceso:
/// se turnan con este candado para no pisarse la papelera al correr en paralelo.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Mueve a la papelera del escritorio (especificación XDG Trash) para que se pueda recuperar.
/// Si el archivo está en otro disco que la papelera de casa, usa la del propio disco
/// (`$topdir/.Trash-$uid`, como Nautilus o Dolphin): nunca copia ni borra sin papelera.
fn move_to_trash(p: &Path) -> Result<(), DocError> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .ok_or_else(|| DocError::Fs("no encuentro la papelera".into()))?
        .join("Trash");
    match trash_into(&home, p, false) {
        Err(DocError::Fs(m)) if m == "EXDEV" => {
            let top = mount_top(p).ok_or_else(|| DocError::Fs("no se puede mover a la papelera: está en otro disco".into()))?;
            let uid = unsafe { libc::getuid() };
            trash_into(&top.join(format!(".Trash-{uid}")), p, true)
                .map_err(|e| match e {
                    DocError::Fs(m) if m == "EXDEV" => DocError::Fs("no se puede mover a la papelera de ese disco".into()),
                    e => e,
                })
        }
        r => r,
    }
}

/// La carpeta más alta del mismo sistema de archivos que `p` (su punto de montaje).
fn mount_top(p: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dev = p.symlink_metadata().ok()?.dev();
    let mut top = p.parent()?.to_path_buf();
    while let Some(up) = top.parent() {
        if up.metadata().ok()?.dev() != dev {
            break;
        }
        top = up.to_path_buf();
    }
    Some(top)
}

/// En la papelera del disco, Path= va relativo a su raíz (especificación).
fn trash_into(base: &Path, p: &Path, relative: bool) -> Result<(), DocError> {
    let (files, info) = (base.join("files"), base.join("info"));
    if relative {
        // Sólo el dueño: la papelera de un disco compartido no debe ser legible por otros.
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(&files)?;
        b.create(&info)?;
    } else {
        std::fs::create_dir_all(&files)?;
        std::fs::create_dir_all(&info)?;
    }
    let name = p.file_name().ok_or(DocError::BadPath)?.to_string_lossy().into_owned();
    let mut candidate = name.clone();
    let mut n = 1;
    while files.join(&candidate).symlink_metadata().is_ok() || info.join(format!("{candidate}.trashinfo")).exists() {
        n += 1;
        candidate = format!("{name}.{n}");
    }
    let info_path = info.join(format!("{candidate}.trashinfo"));
    let shown = match (relative, base.parent()) {
        (true, Some(top)) => p.strip_prefix(top).unwrap_or(p).to_path_buf(),
        _ => p.to_path_buf(),
    };
    let abs = shown.to_string_lossy();
    let encoded: String = abs
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    std::fs::write(&info_path, format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", local_timestamp()))?;
    if let Err(e) = std::fs::rename(p, files.join(&candidate)) {
        let _ = std::fs::remove_file(&info_path);
        return Err(if e.raw_os_error() == Some(libc::EXDEV) { DocError::Fs("EXDEV".into()) } else { DocError::Io(e) });
    }
    Ok(())
}

fn local_timestamp() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn enlaces_solo_para_el_anfitrion() {
        let base = std::env::temp_dir().join(format!("colabide-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (proj, comun) = (base.join("dealer"), base.join("comun"));
        std::fs::create_dir_all(comun.join("lib")).unwrap();
        std::fs::write(comun.join("lib/util.php"), "<?php").unwrap();
        std::fs::create_dir_all(base.join("repo/.git")).unwrap();
        std::fs::write(base.join("repo/.git/config"), "x").unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        std::os::unix::fs::symlink("../comun", proj.join("comun")).unwrap();
        std::os::unix::fs::symlink("../repo/.git", proj.join("g")).unwrap();
        std::os::unix::fs::symlink(".", proj.join("bucle")).unwrap();
        let (host, _) = super::walk_project(&proj, false, 100);
        let hp: Vec<&str> = host.iter().map(|v| v["path"].as_str().unwrap()).collect();
        assert!(hp.contains(&"comun/lib/util.php"), "{hp:?}");
        assert!(!hp.iter().any(|p| p.starts_with("g")), "nunca .git: {hp:?}");
        assert!(!hp.iter().any(|p| p.starts_with("bucle/")), "sin vueltas: {hp:?}");
        assert_eq!(host.iter().find(|v| v["path"] == "comun").unwrap()["link"], "../comun");
        let (guest, _) = super::walk_project(&proj, true, 100);
        assert!(!guest.iter().any(|v| v["path"].as_str().unwrap().starts_with("comun")), "el invitado no ve enlaces");
        assert!(super::host_join(&proj, "comun/lib/util.php").is_ok());
        assert!(super::safe_join(&proj, "comun/lib/util.php").is_err(), "la ruta estricta (invitados) sigue cerrada");
        assert!(super::host_join(&proj, "g/config").is_err());
        // crear / renombrar / borrar dentro del enlace (anfitrión) y borrar el enlace mismo
        // La papelera de la prueba no debe ser la real del usuario.
        let _env = super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("XDG_DATA_HOME", base.join("papelera")) };
        let (hub, _) = hub();
        let room = RoomConfig { room_id: "r".into(), is_host: true, folder: Some(proj.clone()), ..Default::default() };
        hub.set_room(Some(room.clone()));
        hub.fs_local(&room, "create_file", "comun/lib/nuevo.php", "").unwrap();
        assert!(comun.join("lib/nuevo.php").exists());
        hub.fs_local(&room, "rename", "comun/lib/nuevo.php", "comun/lib/otro.php").unwrap();
        assert!(comun.join("lib/otro.php").exists());
        assert!(hub.fs_local_as(&room, "create_file", "comun/lib/x.php", "", false).is_err(), "el invitado no");
        let c = hub.fs_local(&room, "copy", "comun/lib/otro.php", "comun/lib/otro.php").unwrap();
        assert_eq!(c["path"], "comun/lib/otro (copia).php");
        let c = hub.fs_local(&room, "copy", "comun/lib", "comun/lib").unwrap();
        assert_eq!(c["path"], "comun/lib (copia)");
        assert!(comun.join("lib (copia)/util.php").exists());
        assert!(hub.fs_local(&room, "copy", "comun/lib", "comun/lib/dentro").is_err(), "no dentro de sí misma");
        let st = hub.fs_local(&room, "stat", "comun/lib", "").unwrap();
        assert_eq!(st["kind"], "dir");
        assert_eq!(st["files"], 3);
        let st = hub.fs_local(&room, "stat", "comun", "").unwrap();
        assert_eq!(st["link"], "../comun");
        hub.fs_local(&room, "delete", "comun", "").unwrap();
        assert!(proj.join("comun").symlink_metadata().is_err(), "se quita el enlace");
        assert!(comun.join("lib/util.php").exists(), "../comun sigue intacto");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn listado_por_niveles_no_pierde_carpetas() {
        let d = std::env::temp_dir().join(format!("colabide-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("comun/a/b")).unwrap();
        for i in 0..50 {
            std::fs::write(d.join(format!("comun/a/b/f{i}.php")), "x").unwrap();
        }
        std::fs::create_dir_all(d.join("public/js")).unwrap();
        std::fs::write(d.join("public/index.php"), "x").unwrap();
        std::fs::write(d.join("readme.md"), "x").unwrap();
        let (out, truncated) = super::walk_project(&d, false, 10);
        let paths: Vec<&str> = out.iter().map(|v| v["path"].as_str().unwrap()).collect();
        assert!(truncated);
        for p in ["public", "public/js", "public/index.php", "readme.md", "comun", "comun/a"] {
            assert!(paths.contains(&p), "falta {p}: {paths:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn invitado_no_toca_lo_interno() {
        for bad in [".git/config", ".git/hooks/pre-commit", "a/.GIT/config", ".colabide/http/env.local.json", ".env", ".env.local",
            ".vscode/tasks.json", ".claude/settings.json", ".mcp.json", ".cargo/config.toml", "sub/.envrc", ".git./config", ".git /x"] {
            assert!(!guest_path_ok(bad), "{bad}");
        }
        for ok in ["src/main.rs", ".gitignore", ".github/workflows/ci.yml", "docs/.gitkeep", "environment.ts", "a/b.env.example"] {
            assert!(guest_path_ok(ok), "{ok}");
        }
    }

    use super::*;

    #[test]
    fn invitado_no_inunda_con_cambios() {
        let big = vec!["x".repeat(GUEST_UPDATE_MAX + 1)];
        assert!(matches!(guest_update_budget("INUNDA", &big), Err(DocError::TooBig)));
        let chunk = vec!["x".repeat(GUEST_UPDATE_MAX)];
        let mut ok = 0;
        for _ in 0..20 {
            if guest_update_budget("INUNDA", &chunk).is_ok() {
                ok += 1;
            }
        }
        assert_eq!(ok, 8);
        assert!(guest_update_budget("OTRO", &chunk).is_ok());
    }

    /// Un enlace que cambia entre la comprobación y la apertura/guardado no lleva a .git/config.
    #[cfg(target_os = "linux")]
    #[test]
    fn enlaces_cambiados_no_llevan_fuera() {
        let dir = std::env::temp_dir().join(format!("colabide-enlace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("sub/d")).unwrap();
        std::fs::write(dir.join(".git/config"), "secreto").unwrap();
        std::fs::write(dir.join("sub/d/config"), "normal").unwrap();
        let root = dir.canonicalize().unwrap();
        let disk = root.join("sub/d/config");
        // Ruta comprobada y canónica: se abre y se guarda bien.
        assert!(open_no_symlinks(&disk, libc::O_RDONLY, 0).is_ok());
        write_no_symlinks(&disk, b"editado").unwrap();
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "editado");
        // El atacante cambia la carpeta por un enlace a .git: abrir y guardar fallan.
        std::fs::rename(root.join("sub/d"), root.join("sub/viejo")).unwrap();
        std::os::unix::fs::symlink("../.git", root.join("sub/d")).unwrap();
        assert!(open_no_symlinks(&disk, libc::O_RDONLY, 0).is_err());
        assert!(write_no_symlinks(&disk, b"core.fsmonitor=sh").is_err());
        assert_eq!(std::fs::read_to_string(root.join(".git/config")).unwrap(), "secreto");
        // El archivo cambiado por un enlace: el guardado sustituye el enlace, no escribe a través.
        std::fs::remove_file(root.join("sub/d")).unwrap();
        std::fs::rename(root.join("sub/viejo"), root.join("sub/d")).unwrap();
        std::fs::remove_file(&disk).unwrap();
        std::os::unix::fs::symlink(root.join(".git/config"), &disk).unwrap();
        assert!(open_no_symlinks(&disk, libc::O_RDONLY, 0).is_err());
        write_no_symlinks(&disk, b"nuevo").unwrap();
        assert_eq!(std::fs::read_to_string(root.join(".git/config")).unwrap(), "secreto");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hub() -> (Arc<DocHub>, Arc<Mutex<Vec<CoreEvent>>>) {
        let events: Arc<Mutex<Vec<CoreEvent>>> = Arc::default();
        let sink = events.clone();
        let emit: Emitter = Arc::new(move |e| sink.lock().unwrap().push(e));
        let dir = std::env::temp_dir().join(format!("colabide-id-{}", crypto::random_token()));
        let id = Arc::new(Identity::load_or_create(&dir).unwrap());
        (DocHub::new(emit, id), events)
    }

    /// Archivo abierto que cambia en disco: sin cambios aquí se recarga y queda limpio (DocSaved);
    /// con cambios sin guardar se avisa (Log "disk_changed") y «Recargar» (reload_file) gana el disco.
    #[tokio::test]
    async fn cambio_en_disco_recarga_limpio_o_pregunta() {
        let folder = std::env::temp_dir().join(format!("colabide-disco-{}", crypto::random_token()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("uno.txt"), "uno\n").unwrap();
        let (host, events) = hub();
        host.set_room(Some(RoomConfig { room_id: "r".into(), is_host: true, folder: Some(folder.clone()), ..Default::default() }));
        host.open("uno.txt").await.unwrap();
        let saved = |evs: &Mutex<Vec<CoreEvent>>| evs.lock().unwrap().iter().filter(|e| matches!(e, CoreEvent::DocSaved { path } if path == "uno.txt")).count();
        // Otro programa lo reescribe (fecha distinta aunque el sistema de archivos sea de segundos).
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(folder.join("uno.txt"), "uno cambiado fuera\n").unwrap();
        let f = std::fs::File::options().write(true).open(folder.join("uno.txt")).unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
        drop(f);
        host.check_external();
        assert_eq!(host.text("uno.txt").unwrap()["text"], "uno cambiado fuera\n");
        assert_eq!(saved(&events), 1, "la pestaña tiene que quedar limpia");
        assert!(!host.doc("uno.txt").unwrap().dirty.load(Ordering::Relaxed));
        // Ahora con cambios sin guardar aquí: no se pisa nada y se pregunta.
        host.edit("uno.txt", 0, 0, "MIO ", Some(1)).unwrap();
        std::fs::write(folder.join("uno.txt"), "otra vez fuera\n").unwrap();
        let f = std::fs::File::options().write(true).open(folder.join("uno.txt")).unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10)).unwrap();
        drop(f);
        host.check_external();
        assert_eq!(host.text("uno.txt").unwrap()["text"], "MIO uno cambiado fuera\n", "gana lo de aquí hasta que se elija");
        assert!(events.lock().unwrap().iter().any(|e| matches!(e, CoreEvent::Log { level, message } if level == "disk_changed" && message == "uno.txt")));
        // «Recargar»: gana el disco y queda limpio.
        host.git(json!({ "method": "reload_file", "path": "uno.txt" })).await.unwrap();
        assert_eq!(host.text("uno.txt").unwrap()["text"], "otra vez fuera\n");
        assert_eq!(saved(&events), 2);
        assert!(!host.doc("uno.txt").unwrap().dirty.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(folder);
    }

    fn apply_ops(s: &str, ops: &[DeltaOp]) -> String {
        let (mut out, mut i) = (String::new(), 0usize);
        for op in ops {
            match op {
                DeltaOp::Retain(n) => {
                    out.push_str(&s[i..i + *n as usize]);
                    i += *n as usize;
                }
                DeltaOp::Insert(t) => out.push_str(t),
                DeltaOp::Delete(n) => i += *n as usize,
            }
        }
        out.push_str(&s[i..]);
        out
    }

    #[test]
    fn ocultos_se_ven_salvo_internos_y_secretos_para_invitados() {
        let folder = std::env::temp_dir().join(format!("colabide-ocultos-{}", crypto::random_token()));
        std::fs::create_dir_all(folder.join(".git")).unwrap();
        std::fs::create_dir_all(folder.join(".venv/lib")).unwrap();
        for f in [".env", ".gitignore", ".git/config", ".colabide-x", ".venv/lib/a.py"] {
            std::fs::write(folder.join(f), "x").unwrap();
        }
        let (host, _) = hub();
        let room = RoomConfig { room_id: "r".into(), is_host: true, folder: Some(folder.clone()), ..Default::default() };
        host.set_room(Some(room.clone()));
        let names = |guest: bool| -> Vec<String> {
            let v = host.list_local(&room, guest).unwrap();
            let mut n: Vec<String> = v["files"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap().to_string()).collect();
            n.sort();
            n
        };
        assert_eq!(names(false), vec![".env".to_string(), ".gitignore".to_string()]);
        assert_eq!(names(true), vec![".gitignore".to_string()], "un invitado no ve .env");
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn vistazo_de_archivo_grande_sin_documento() {
        assert_eq!(super::peek_text(b"uno\ndos\ntr".to_vec(), true).unwrap(), "uno\ndos\n", "hasta el último salto");
        assert_eq!(super::peek_text(b"entero".to_vec(), false).unwrap(), "entero");
        let mut e = "a".repeat(5).into_bytes();
        e.extend_from_slice(&"ñ".as_bytes()[..1]);
        assert_eq!(super::peek_text(e, true).unwrap(), "aaaaa", "carácter partido al final");
        assert!(matches!(super::peek_text(vec![0xff, 0xfe, b'a', b'\n', b'b'], true), Err(DocError::Binary)));

        let folder = std::env::temp_dir().join(format!("colabide-peek-{}", crypto::random_token()));
        std::fs::create_dir_all(&folder).unwrap();
        let line = "x".repeat(99) + "\n";
        let big = line.repeat((MAX_DOC_BYTES as usize / 100) + 50);
        std::fs::write(folder.join("grande.log"), &big).unwrap();
        let (host, _) = hub();
        let room = RoomConfig { room_id: "r".into(), is_host: true, folder: Some(folder.clone()), ..Default::default() };
        host.set_room(Some(room.clone()));
        let r = host.fs_local(&room, "peek", "grande.log", "").unwrap();
        let t = r["text"].as_str().unwrap();
        assert!(t.len() as u64 <= MAX_DOC_BYTES && t.ends_with('\n') && t.len() % 100 == 0, "líneas enteras");
        assert_eq!(r["size"].as_u64().unwrap(), big.len() as u64);
        assert!(host.doc("grande.log").is_err(), "no se registra como documento (nada que guardar encima)");
        assert!(host.fs_local_as(&room, "peek", "grande.log", "", false).is_err(), "sólo el anfitrión");
        assert!(host.fs_local(&room, "peek", "../fuera", "").is_err());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn crear_renombrar_y_borrar() {
        let folder = std::env::temp_dir().join(format!("colabide-fs-{}", crypto::random_token()));
        let trash = std::env::temp_dir().join(format!("colabide-trash-{}", crypto::random_token()));
        std::fs::create_dir_all(&folder).unwrap();
        // La papelera de la prueba no debe ser la real del usuario.
        let _env = super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("XDG_DATA_HOME", &trash) };
        let (host, _) = hub();
        let mut members = HashMap::new();
        members.insert("LECTOR".to_string(), MemberPerms { read: true, write: false, ..Default::default() });
        let room = RoomConfig { room_id: "r".into(), is_host: true, folder: Some(folder.clone()), members, ..Default::default() };
        host.set_room(Some(room.clone()));
        host.fs_local(&room, "create_dir", "src", "").unwrap();
        // «+ Script»: carpeta, nombre libre y .gitignore (sólo si existe).
        let made = host.fs_local(&room, "create_script", "local.sql", "").unwrap();
        assert_eq!(made["path"], "consultas/local.sql");
        assert!(!room.folder.as_ref().unwrap().join(".gitignore").exists(), "no crea .gitignore");
        std::fs::write(room.folder.as_ref().unwrap().join(".gitignore"), "target").unwrap();
        let made = host.fs_local(&room, "create_script", "local.sql", "").unwrap();
        assert_eq!(made["path"], "consultas/local-2.sql");
        let gi = std::fs::read_to_string(room.folder.as_ref().unwrap().join(".gitignore")).unwrap();
        assert!(gi.starts_with("target\n") && gi.contains("/consultas/"), "{gi}");
        host.fs_local(&room, "create_script", "local.sql", "").unwrap();
        let gi2 = std::fs::read_to_string(room.folder.as_ref().unwrap().join(".gitignore")).unwrap();
        assert_eq!(gi, gi2, "no lo repite");
        assert!(host.fs_local(&room, "create_script", "../x.sql", "").is_err(), "nada fuera del proyecto");
        std::fs::remove_dir_all(room.folder.as_ref().unwrap().join("consultas")).unwrap();
        std::fs::remove_file(room.folder.as_ref().unwrap().join(".gitignore")).unwrap();
        host.fs_local(&room, "create_file", "src/a.rs", "").unwrap();
        assert!(matches!(host.fs_local(&room, "create_file", "src/a.rs", ""), Err(DocError::Exists(_))));
        assert!(matches!(host.fs_local(&room, "create_file", "../fuera.txt", ""), Err(DocError::BadPath)));
        assert!(matches!(host.fs_local(&room, "create_file", "no/existe/b.rs", ""), Err(DocError::Fs(_))));
        let list = host.list_local(&room, false).unwrap();
        // Un invitado no ve ni encuentra claves o credenciales del proyecto.
        std::fs::write(folder.join("id_rsa"), "CLAVE-PRIVADA Hola").unwrap();
        std::fs::write(folder.join("cert.pem"), "PEM Hola").unwrap();
        let gl = host.list_local(&room, true).unwrap().to_string();
        assert!(!gl.contains("id_rsa") && !gl.contains("cert.pem"), "{gl}");
        let gs = host.search_local(&room, "hola", false, true).unwrap().to_string();
        assert!(!gs.contains("id_rsa") && !gs.contains("CLAVE"), "{gs}");
        assert!(host.search_local(&room, "hola", false, false).unwrap().to_string().contains("id_rsa"));
        let _ = std::fs::remove_file(folder.join("id_rsa"));
        let _ = std::fs::remove_file(folder.join("cert.pem"));
        let entries: Vec<(String, bool)> = list["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["path"].as_str().unwrap().to_string(), e["dir"].as_bool().unwrap_or(false)))
            .collect();
        assert_eq!(entries, vec![("src".into(), true), ("src/a.rs".into(), false)]);
        host.fs_local(&room, "rename", "src/a.rs", "src/b.rs").unwrap();
        assert!(folder.join("src/b.rs").exists() && !folder.join("src/a.rs").exists());
        // Un invitado sin write no puede tocar nada
        let dto = FsDto { room_id: "r".into(), action: "delete".into(), path: "src".into(), to: String::new() };
        assert!(matches!(host.serve_fs("lector", dto), Err(DocError::Forbidden(_))));
        host.fs_local(&room, "delete", "src", "").unwrap();
        assert!(!folder.join("src").exists());
        assert!(trash.join("Trash/files/src/b.rs").exists(), "va a la papelera, no se pierde");
        let info = std::fs::read_to_string(trash.join("Trash/info/src.trashinfo")).unwrap();
        assert!(info.contains("Path=/") && info.contains("DeletionDate="));
        let _ = std::fs::remove_dir_all(folder);
        let _ = std::fs::remove_dir_all(trash);
    }

    #[tokio::test]
    async fn deshacer_solo_lo_mio_y_buscar() {
        let folder = std::env::temp_dir().join(format!("colabide-undo-{}", crypto::random_token()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "uno\ndos Hola\n").unwrap();
        std::fs::write(folder.join("b.txt"), "HOLA mundo\n").unwrap();
        let (host, _) = hub();
        host.set_room(Some(RoomConfig { room_id: "r".into(), is_host: true, folder: Some(folder.clone()), ..Default::default() }));
        host.open("a.txt").await.unwrap();
        host.edit("a.txt", 0, 0, "MIO ", Some(1)).unwrap();
        // Un cambio remoto (otro usuario) en medio
        let other = DocInner::new();
        {
            let d = host.doc("a.txt").unwrap();
            let inner = d.inner.lock().unwrap();
            let state = inner.doc.transact().encode_state_as_update_v1(&StateVector::default());
            other.apply(&B64.encode(state)).unwrap();
        }
        let u = {
            let mut t = other.doc.transact_mut();
            other.text.insert(&mut t, 0, "SUYO ");
            t.encode_update_v1()
        };
        let d = host.doc("a.txt").unwrap();
        d.inner.lock().unwrap().apply(&B64.encode(u)).unwrap();
        drop(d);
        assert_eq!(host.text("a.txt").unwrap()["text"], "SUYO MIO uno\ndos Hola\n");
        let r = host.undo("a.txt", false, Some(2)).unwrap();
        assert_eq!(r["text"], "SUYO uno\ndos Hola\n", "deshace lo mío, no lo suyo");
        assert!(!r["update"].as_str().unwrap().is_empty());
        let r = host.undo("a.txt", true, Some(3)).unwrap();
        assert_eq!(r["text"], "SUYO MIO uno\ndos Hola\n");
        // Búsqueda: sin distinguir mayúsculas encuentra 2; distinguiendo, 1
        let s = host.search("hola", false).await.unwrap();
        assert_eq!(s["results"].as_array().unwrap().len(), 2);
        let s = host.search("Hola", true).await.unwrap();
        let hits = s["results"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0]["path"].as_str().unwrap(), hits[0]["line"].as_u64().unwrap()), ("a.txt", 2));
        // Ctrl+S escribe ya
        assert_eq!(host.save_now("a.txt").await.unwrap()["saved"], true);
        assert_eq!(std::fs::read_to_string(folder.join("a.txt")).unwrap(), "SUYO MIO uno\ndos Hola\n");
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn rutas() {
        assert_eq!(normalize("./src//main.rs").unwrap(), "src/main.rs");
        assert!(normalize("../x").is_err());
        assert!(normalize("/etc/passwd").is_err());
        assert!(normalize("a/../../b").is_err());
        assert!(normalize("").is_err());
    }

    /// Anfitrión e invitado editan a la vez, con updates cruzados y repetidos:
    /// convergen, el archivo se guarda, los permisos se aplican y los cursores siguen al texto.
    #[tokio::test]
    async fn convergen_y_aplican_permisos() {
        let folder = std::env::temp_dir().join(format!("colabide-docs-{}", crypto::random_token()));
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(folder.join("bin.dat"), [0xff, 0xfe, 0x00]).unwrap();

        let (host, host_ev) = hub();
        let (guest, guest_ev) = hub();
        let gfp = guest.identity.fingerprint.clone();
        let hfp = host.identity.fingerprint.clone();
        let mut members = HashMap::new();
        members.insert(gfp.clone(), MemberPerms { read: true, write: true, ..Default::default() });
        host.set_room(Some(RoomConfig { room_id: "r".into(), is_host: true, folder: Some(folder.clone()), members, alias: "h".into(), ..Default::default() }));
        guest.set_room(Some(RoomConfig { room_id: "r".into(), is_host: false, host_fingerprint: hfp.clone(), self_write: true, alias: "g".into(), ..Default::default() }));

        // Listado y protecciones
        let files = host.serve_files(&gfp, "r").unwrap();
        assert_eq!(files["files"].as_array().unwrap().len(), 3, "src/, src/main.rs y bin.dat");
        assert!(matches!(host.serve_files("EXTRAÑO", "r"), Err(DocError::Forbidden(_))));
        assert!(matches!(host.serve_open(&gfp, DocOpenDto { room_id: "r".into(), path: "bin.dat".into() }), Err(DocError::Binary)));
        assert!(matches!(host.serve_open(&gfp, DocOpenDto { room_id: "r".into(), path: "../x".into() }), Err(DocError::BadPath)));

        // El invitado abre (simulando la red: le damos el estado que serviría el anfitrión)
        let opened = host.serve_open(&gfp, DocOpenDto { room_id: "r".into(), path: "src/main.rs".into() }).unwrap();
        let epoch = opened["epoch"].as_str().unwrap().to_string();
        let ginner = DocInner::new();
        ginner.apply(opened["state"].as_str().unwrap()).unwrap();
        ginner.take_deltas();
        guest.docs.lock().unwrap().insert(
            "src/main.rs".into(),
            Arc::new(SharedDoc { epoch: epoch.clone(), inner: Mutex::new(ginner), dirty: AtomicBool::new(false), disk: None, mtime: Mutex::new(None) }),
        );
        host.open("src/main.rs").await.unwrap();

        // Ediciones concurrentes
        let hu = host.edit("src/main.rs", 11, 0, " println!(\"hola\"); ", None).unwrap();
        let gu = guest.edit("src/main.rs", 0, 0, "// ñandú\n", None).unwrap();
        // Fuera de rango o en mitad de un carácter UTF-8: error, sin corromper
        assert!(matches!(guest.edit("src/main.rs", 4, 0, "x", None), Err(DocError::Range)));
        assert!(matches!(guest.edit("src/main.rs", 999, 0, "x", None), Err(DocError::Range)));

        let dto = |u: &Value| DocUpdateDto {
            room_id: "r".into(),
            path: "src/main.rs".into(),
            epoch: epoch.clone(),
            updates: vec![u["update"].as_str().unwrap().into()],
            ..Default::default()
        };
        host.receive(&gfp, dto(&gu)).unwrap();
        guest.receive(&hfp, dto(&hu)).unwrap();
        guest.receive(&hfp, dto(&hu)).unwrap(); // duplicado: idempotente
        let ht = host.text("src/main.rs").unwrap()["text"].as_str().unwrap().to_string();
        let gt = guest.text("src/main.rs").unwrap()["text"].as_str().unwrap().to_string();
        assert_eq!(ht, gt);
        assert_eq!(ht, "// ñandú\nfn main() { println!(\"hola\"); }\n");

        // El delta que recibe la UI del invitado reproduce el texto
        // (el último: las ediciones sin seq, como las de este test, también avisan a la UI)
        let ops = guest_ev.lock().unwrap().iter().rev().find_map(|e| match e {
            CoreEvent::DocChanged { ops, .. } => Some(ops.clone()),
            _ => None,
        });
        assert_eq!(apply_ops("// ñandú\nfn main() {}\n", &ops.unwrap()), gt);
        // El anfitrión reenvía el cambio del invitado (fanout) sin devolvérselo a él
        assert!(host_ev.lock().unwrap().iter().any(|e| matches!(e, CoreEvent::DocUpdate { origin, subscribers, .. } if *origin == gfp.to_uppercase() && subscribers.is_empty())));

        // Cursor del invitado: anclado, se desplaza cuando el anfitrión escribe antes
        let c = guest.cursor("src/main.rs", Some(14)).unwrap(); // justo antes de "main" (ñ y ú ocupan 2 bytes)
        let wire: CursorWire = serde_json::from_value(c["cursor"].clone()).unwrap();
        host.receive(&gfp, DocUpdateDto { room_id: "r".into(), path: "src/main.rs".into(), epoch: epoch.clone(), cursors: vec![wire], ..Default::default() }).unwrap();
        host.edit("src/main.rs", 0, 0, "#![allow(x)]\n", None).unwrap();
        let last = host_ev.lock().unwrap().iter().rev().find_map(|e| match e {
            CoreEvent::DocCursors { cursors, .. } => Some(cursors.clone()),
            _ => None,
        });
        let pos = last.unwrap()[0].offset as usize;
        assert_eq!(&host.text("src/main.rs").unwrap()["text"].as_str().unwrap()[pos..pos + 4], "main");

        // Guardado en disco
        host.flush();
        assert_eq!(std::fs::read_to_string(folder.join("src/main.rs")).unwrap(), host.text("src/main.rs").unwrap()["text"].as_str().unwrap());

        // Revocar escritura: los updates del invitado se rechazan, la lectura sigue
        let mut members = HashMap::new();
        members.insert(gfp.clone(), MemberPerms { read: true, write: false, ..Default::default() });
        host.set_room(Some(RoomConfig { room_id: "r".into(), is_host: true, folder: Some(folder.clone()), members, ..Default::default() }));
        let gu2 = guest.edit("src/main.rs", 0, 0, "x", None).unwrap();
        assert!(matches!(host.receive(&gfp, dto(&gu2)), Err(DocError::Forbidden("write"))));
        // Epoch distinto (anfitrión reiniciado): el invitado recibe DocReset
        let mut stale = dto(&hu);
        stale.epoch = "otro".into();
        assert!(matches!(guest.receive(&hfp, stale), Err(DocError::Epoch)));
        assert!(guest_ev.lock().unwrap().iter().any(|e| matches!(e, CoreEvent::DocReset { .. })));
        // Un extraño no puede hacerse pasar por el anfitrión
        assert!(guest.receive("EXTRAÑO", dto(&hu)).is_err());
        let _ = std::fs::remove_dir_all(folder);
    }
}

/// Archivos que se ejecutan (o deciden qué se ejecuta) al compilar, probar o instalar: si los
/// cambia un invitado, el anfitrión ejecutaría su código al compilar en su equipo.
pub fn runs_on_build(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_lowercase();
    const EXACT: &[&str] = &[
        "build.rs", "cargo.toml", "cargo.lock", "rust-toolchain", "rust-toolchain.toml",
        "package.json", "package-lock.json", "yarn.lock", "pnpm-lock.yaml", "bun.lockb", "bunfig.toml", ".yarnrc", ".yarnrc.yml", "deno.json", "deno.jsonc",
        "makefile", "gnumakefile", "cmakelists.txt", "meson.build", "build.ninja", "configure", "configure.ac", "build.zig", "build.zig.zon",
        "setup.py", "setup.cfg", "pyproject.toml", "conftest.py", "noxfile.py", "tox.ini", "pytest.ini", "manage.py", "pipfile", "pipfile.lock", "poetry.lock",
        "go.mod", "go.sum", "build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts", "gradlew", "gradle.properties", "pom.xml", "mvnw",
        "justfile", "taskfile.yml", "taskfile.yaml", "rakefile", "gemfile", "gemfile.lock", "composer.json", "composer.lock",
        "dockerfile", "containerfile", "docker-compose.yml", "docker-compose.yaml", "compose.yml", "compose.yaml",
        "flake.nix", "shell.nix", "default.nix", "directory.build.props", "directory.build.targets", "global.json", "nuget.config",
        ".babelrc", ".eslintrc.js", ".eslintrc.cjs", ".prettierrc.js", ".gitattributes", ".gitmodules",
    ];
    if EXACT.contains(&name.as_str()) || name.starts_with("requirements") && name.ends_with(".txt") {
        return true;
    }
    // vite.config.ts, webpack.config.js, jest.config.mjs, eslint.config.js…
    let js = [".js", ".cjs", ".mjs", ".ts", ".cts", ".mts"].iter().any(|e| name.ends_with(e));
    if js && (name.contains(".config.") || name.ends_with("rc.js") || name.ends_with("rc.cjs")) {
        return true;
    }
    [".mk", ".cmake", ".csproj", ".fsproj", ".vbproj", ".props", ".targets", ".gemspec", ".podspec"].iter().any(|e| name.ends_with(e))
        || name.starts_with("dockerfile.")
}

#[cfg(test)]
mod avisos_de_compilacion {
    use super::runs_on_build;

    #[test]
    fn reconoce_lo_que_se_ejecuta_al_compilar() {
        for p in ["build.rs", "crates/x/build.rs", "package.json", "web/vite.config.ts", "Makefile", "tests/conftest.py", "app.csproj", "requirements-dev.txt", "Dockerfile.prod", "eslint.config.js"] {
            assert!(runs_on_build(p), "{p}");
        }
        for p in ["src/main.rs", "README.md", "src/app.ts", "docs/build.md", "config.json"] {
            assert!(!runs_on_build(p), "{p}");
        }
    }
}
