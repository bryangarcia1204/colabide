//! Tipos compartidos: códigos FFI, configuración, eventos y DTOs del protocolo v0.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::verify::{Verdict, VerifyConfig};

pub const PROTOCOL_VERSION: &str = "colabide/0";
/// Puerto por defecto. Distinto del 53317 de LocalSend para poder convivir con él.
pub const DEFAULT_PORT: u16 = 53328;
pub const DEFAULT_CHUNK_SIZE: usize = 1024 * 1024;
/// Tamaño máximo de chunk que acepta un receptor.
pub const MAX_CHUNK_SIZE: usize = 8 * 1024 * 1024;

/// Códigos de retorno de las funciones FFI (se devuelven como i32).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok = 0,
    InvalidArgument = -1,
    NotInitialized = -2,
    AlreadyInitialized = -3,
    RuntimeError = -4,
    CryptoError = -5,
    IoError = -6,
    NotFound = -7,
    NotImplemented = -100,
    Panic = -99,
}

/// Tipo de evento que acompaña al JSON en el callback.
/// Los rangos altos están reservados para las fases siguientes.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Started = 1,
    PeerDiscovered = 10,
    PeerLost = 11,
    TransferIncoming = 20,
    TransferProgress = 21,
    TransferVerified = 22,
    TransferCompleted = 23,
    TransferFailed = 24,
    TransferQuarantined = 25,
    /// Pregunta: ¿acepto este archivo? Responder con core_respond.
    TransferRequest = 26,
    /// Pregunta: ¿admito a este invitado en la sala? Responder con core_respond.
    JoinRequest = 30,
    /// Política firmada recibida del anfitrión (sin verificar: lo hace Go).
    PolicyReceived = 31,
    /// Cambio CRDT que Go debe difundir (fanout) a otros pares.
    DocUpdate = 40,
    /// Cambio remoto ya aplicado, en forma de delta para la UI.
    DocChanged = 41,
    /// Posiciones de los cursores remotos (en bytes) para la UI.
    DocCursors = 42,
    /// El anfitrión recargó el documento: la UI debe volver a abrirlo.
    DocReset = 43,
    /// Cambió el árbol de archivos del proyecto: la UI vuelve a pedir la lista.
    FilesChanged = 44,
    /// El anfitrión escribió el documento en disco.
    DocSaved = 45,
    /// Diagnósticos del servidor de lenguaje para un archivo.
    LspDiagnostics = 46,
    /// Progreso / estado de un servidor de lenguaje.
    LspStatus = 47,
    /// Una conexión por internet pasa a directa, a relay o se cierra.
    NetPath = 48,
    /// Petición de un par para Go (terminal compartida…). Responder con core_respond.
    AppRequest = 49,
    /// Un invitado tocó un archivo que se ejecuta al compilar o instalar (build.rs, package.json…).
    GuestBuildFile = 50,
    Log = 90,
    // Reservados
    CrdtUpdate = 100,
    LspMessage = 200,
    McpMessage = 300,
    GitEvent = 400,
    AvEvent = 500,
    TerminalOutput = 600,
}

pub type Emitter = Arc<dyn Fn(CoreEvent) + Send + Sync>;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CoreConfig {
    pub alias: String,
    /// ~/.colabide/<instancia>: identidad, estado.
    pub data_dir: PathBuf,
    /// Destino de los archivos aceptados. Parciales y cuarentena viven dentro
    /// (mismo sistema de archivos ⇒ mover es un rename, sin copiar en HDD).
    pub download_dir: PathBuf,
    pub port: u16,
    pub discovery_port: u16,
    pub multicast: bool,
    /// 2 por defecto: pensado para PCs modestos.
    pub worker_threads: usize,
    pub chunk_size: usize,
    /// Chunks en vuelo por transferencia saliente.
    pub send_window: usize,
    pub verify: VerifyConfig,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            alias: "colabide".into(),
            data_dir: PathBuf::from(".colabide"),
            download_dir: PathBuf::from("."),
            port: DEFAULT_PORT,
            discovery_port: DEFAULT_PORT,
            multicast: true,
            worker_threads: 2,
            chunk_size: DEFAULT_CHUNK_SIZE,
            send_window: 4,
            verify: VerifyConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Incoming,
    Outgoing,
}

/// Eventos core → Go. Se serializan con "type" en snake_case, que Go reenvía
/// tal cual como nombre de notificación IPC (p. ej. "transfer_progress").
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoreEvent {
    Started { fingerprint: String, sign_public_key: String, port: u16 },
    PeerDiscovered { alias: String, fingerprint: String, addr: String },
    PeerLost { fingerprint: String },
    TransferRequest { request_id: String, sender_fingerprint: String, sender_alias: String, file_name: String, size: u64 },
    TransferIncoming {
        transfer_id: String,
        file_name: String,
        size: u64,
        sender_alias: String,
        sender_fingerprint: String,
        /// Bytes que ya estaban recibidos (reanudación); 0 si empieza de cero.
        resumed_from: u64,
    },
    TransferProgress { transfer_id: String, direction: Direction, bytes: u64, total: u64 },
    TransferVerified { transfer_id: String, verdict: Verdict, class: String },
    TransferCompleted { transfer_id: String, direction: Direction, path: Option<String> },
    TransferFailed { transfer_id: String, error: String },
    TransferQuarantined { transfer_id: String, path: String, reasons: Vec<String> },
    JoinRequest { request_id: String, room_id: String, fingerprint: String, alias: String, addr: String },
    PolicyReceived { sender_fingerprint: String, policy: String, signature: String },
    /// `fingerprint` viene de mTLS; Go decide con ella qué permite.
    AppRequest { request_id: String, fingerprint: String, method: String, params: Value },
    DocUpdate {
        path: String,
        epoch: String,
        /// Update yrs v1 en base64 (vacío si sólo cambian cursores).
        update: String,
        cursors: Vec<crate::docs::CursorWire>,
        /// "local" o la huella del par que lo originó.
        origin: String,
        /// Huellas de los invitados con el documento abierto (sólo en el anfitrión).
        subscribers: Vec<String>,
    },
    /// `ui_seq`: última edición local (número de la UI) ya incluida en el documento.
    /// Si la UI ha enviado más, el delta no casa con su texto: debe pedir doc.text.
    DocChanged { path: String, ops: Vec<crate::docs::DeltaOp>, ui_seq: u64 },
    DocCursors { path: String, cursors: Vec<crate::docs::CursorPos> },
    DocReset { path: String, reason: String },
    FilesChanged {},
    DocSaved { path: String },
    LspDiagnostics { path: String, items: serde_json::Value },
    LspStatus { server: String, message: String, done: bool },
    /// Conexión por internet con un par: path = direct | relay | connecting | closed.
    NetPath { id: String, path: String, rtt_ms: u64 },
    /// Anfitrión: `alias` (`fingerprint`) cambió `path`, que se ejecuta al compilar/instalar.
    GuestBuildFile { path: String, alias: String, fingerprint: String },
    Log { level: String, message: String },
}

impl CoreEvent {
    pub fn kind(&self) -> EventKind {
        match self {
            Self::Started { .. } => EventKind::Started,
            Self::PeerDiscovered { .. } => EventKind::PeerDiscovered,
            Self::PeerLost { .. } => EventKind::PeerLost,
            Self::TransferRequest { .. } => EventKind::TransferRequest,
            Self::TransferIncoming { .. } => EventKind::TransferIncoming,
            Self::TransferProgress { .. } => EventKind::TransferProgress,
            Self::TransferVerified { .. } => EventKind::TransferVerified,
            Self::TransferCompleted { .. } => EventKind::TransferCompleted,
            Self::TransferFailed { .. } => EventKind::TransferFailed,
            Self::TransferQuarantined { .. } => EventKind::TransferQuarantined,
            Self::JoinRequest { .. } => EventKind::JoinRequest,
            Self::PolicyReceived { .. } => EventKind::PolicyReceived,
            Self::AppRequest { .. } => EventKind::AppRequest,
            Self::DocUpdate { .. } => EventKind::DocUpdate,
            Self::DocChanged { .. } => EventKind::DocChanged,
            Self::DocCursors { .. } => EventKind::DocCursors,
            Self::DocReset { .. } => EventKind::DocReset,
            Self::FilesChanged { .. } => EventKind::FilesChanged,
            Self::DocSaved { .. } => EventKind::DocSaved,
            Self::LspDiagnostics { .. } => EventKind::LspDiagnostics,
            Self::LspStatus { .. } => EventKind::LspStatus,
            Self::NetPath { .. } => EventKind::NetPath,
            Self::GuestBuildFile { .. } => EventKind::GuestBuildFile,
            Self::Log { .. } => EventKind::Log,
        }
    }
}

/// Respuesta de Go a una pregunta del core (core_respond).
#[derive(Debug, Clone, Deserialize)]
pub struct Decision {
    pub request_id: String,
    pub accept: bool,
    #[serde(default)]
    pub reason: Option<String>,
    /// Datos para el otro extremo (p. ej. la política firmada al admitir a un invitado).
    #[serde(default)]
    pub payload: Value,
}

/// Petición de envío que llega por FFI.
#[derive(Debug, Clone, Deserialize)]
pub struct SendRequest {
    /// host:puerto del receptor.
    pub addr: String,
    /// Huella SHA-256 esperada del certificado del receptor (pinning).
    pub fingerprint: String,
    pub path: PathBuf,
}

/// Petición genérica a otro par (core_request). Sólo rutas /room/*.
#[derive(Debug, Clone, Deserialize)]
pub struct PeerRequest {
    pub addr: String,
    pub fingerprint: String,
    pub path: String,
    #[serde(default)]
    pub body: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerResponse {
    pub status: u16,
    pub body: Value,
}

// ---- DTOs HTTP (protocolo colabide/0) ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InfoDto {
    pub alias: String,
    pub fingerprint: String,
    pub version: String,
}

/// POST /colabide/v0/transfer/init. No lleva el hash global: el emisor lo
/// calcula mientras lee y lo manda en "finish" (una sola lectura del disco).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferInit {
    pub transfer_id: String,
    pub file_name: String,
    pub size: u64,
    pub chunk_size: u32,
    pub sender_alias: String,
    pub mime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferInitResponse {
    pub accepted: bool,
    /// Id que hay que usar en las rutas: el de la transferencia reanudada si la hay.
    #[serde(default)]
    pub transfer_id: Option<String>,
    pub token: String,
    /// Primer chunk que falta (reanudación tras un corte o un reinicio).
    pub resume_from: u64,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferFinish {
    pub token: String,
    /// BLAKE3 del archivo completo, hex.
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferFinishResponse {
    pub verdict: Verdict,
}

/// POST /colabide/v0/room/join (invitado → anfitrión).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRequestDto {
    pub room_id: String,
    pub alias: String,
    /// Puerto en el que escucha el invitado (para que el anfitrión le empuje políticas).
    pub port: u16,
}

/// POST /colabide/v0/room/app: petición entre pares que atiende Go.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppRequestDto {
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinResponseDto {
    pub accepted: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

/// POST /colabide/v0/room/policy (anfitrión → invitado).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyPushDto {
    pub policy: String,
    pub signature: String,
}
