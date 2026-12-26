//! HTTP/1.1-2 sobre mTLS: certificados autofirmados, pinning por huella en el
//! cliente y certificado de cliente obligatorio en el servidor.
//!
//! Rutas (protocolo colabide/0):
//!   GET  /colabide/v0/info
//!   POST /colabide/v0/transfer/init
//!   PUT  /colabide/v0/transfer/{id}/chunk/{index}   cabeceras x-transfer-token, x-chunk-blake3
//!   POST /colabide/v0/transfer/{id}/finish
//!   POST /colabide/v0/room/join                      invitado → anfitrión
//!   POST /colabide/v0/room/policy                    anfitrión → invitado
//!   POST /colabide/v0/room/lsp/diagnostics           anfitrión → invitado (errores en vivo)
//!   POST /colabide/v0/room/git                       invitado → anfitrión (Git, según permisos)

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use serde_json::Value;
use socket2::{Domain, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};
use tokio_rustls::TlsAcceptor;

use crate::ask::Asker;
use crate::crypto::{self, Identity};
use crate::files::{IncomingTransfer, TransferError};
use crate::protocol::*;
use crate::verify::{HashBlocklist, Verdict, YaraRules};

pub const API: &str = "/colabide/v0";
const TRANSFER_DECISION_TIMEOUT: Duration = Duration::from_secs(60);
const JOIN_DECISION_TIMEOUT: Duration = Duration::from_secs(120);

/// Identidad del otro extremo, sacada del certificado de cliente (mTLS).
#[derive(Debug, Clone)]
pub struct Peer {
    pub fingerprint: String,
    pub ip: IpAddr,
    /// Llegó por internet (iroh): el id del otro endpoint, que es por donde se le contesta.
    pub via: Option<String>,
}

/// Lo que hace falta para atender un stream que llega por el túnel de internet.
static TUNNEL: std::sync::Mutex<Option<(TlsAcceptor, Router)>> = std::sync::Mutex::new(None);

/// Atiende un stream del túnel iroh como una conexión TCP más (mismo mTLS y mismas rutas).
pub async fn serve_tunnel<S>(stream: S, via: String)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let Some((acceptor, app)) = TUNNEL.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return };
    serve_conn(acceptor, app, stream, IpAddr::from([127, 0, 0, 1]), Some(via)).await;
}

async fn serve_conn<S>(acceptor: TlsAcceptor, app: Router, stream: S, ip: IpAddr, via: Option<String>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let Ok(stream) = acceptor.accept(stream).await else { return };
    let fingerprint = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|c| crypto::fingerprint(c.as_ref()));
    // Sin certificado de cliente no hay identidad: se corta.
    let Some(fingerprint) = fingerprint else { return };
    let app = app.layer(Extension(Peer { fingerprint, ip, via }));
    let svc = TowerToHyperService::new(app);
    let _ = auto::Builder::new(TokioExecutor::new()).serve_connection_with_upgrades(TokioIo::new(stream), svc).await;
}

pub struct ServerCtx {
    pub config: CoreConfig,
    pub identity: Arc<Identity>,
    pub emit: Emitter,
    pub asker: Arc<Asker>,
    pub blocklist: Option<Arc<HashBlocklist>>,
    pub yara: Option<Arc<YaraRules>>,
    /// Un Mutex por transferencia: escribir en disco no bloquea a las demás.
    pub incoming: Mutex<HashMap<String, Arc<Mutex<IncomingTransfer>>>>,
    pub docs: Arc<crate::docs::DocHub>,
}

pub async fn serve(
    ctx: Arc<ServerCtx>,
    listener: TcpListener,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let tls = ctx.identity.server_config().map_err(std::io::Error::other)?;
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    crate::files::cleanup_partials(&ctx.config).await;
    let app = router(ctx.clone());
    *TUNNEL.lock().unwrap_or_else(|e| e.into_inner()) = Some((acceptor.clone(), app.clone()));
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            accepted = listener.accept() => {
                let Ok((tcp, remote)) = accepted else { continue };
                let _ = tcp.set_nodelay(true);
                tokio::spawn(serve_conn(acceptor.clone(), app.clone(), tcp, remote.ip().to_canonical(), None));
            }
        }
    }
}

/// Escucha en doble pila ([::] acepta también IPv4) y, si el sistema no tiene
/// IPv6, en 0.0.0.0. SO_REUSEADDR permite reiniciar sin esperar a TIME_WAIT.
pub fn listen(port: u16) -> std::io::Result<TcpListener> {
    let try_bind = |domain: Domain, addr: SocketAddr| -> std::io::Result<std::net::TcpListener> {
        let s = Socket::new(domain, Type::STREAM, None)?;
        if domain == Domain::IPV6 {
            s.set_only_v6(false)?;
        }
        s.set_reuse_address(true)?;
        s.set_nonblocking(true)?;
        s.bind(&addr.into())?;
        s.listen(1024)?;
        Ok(s.into())
    };
    let std = try_bind(Domain::IPV6, SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)))
        .or_else(|_| try_bind(Domain::IPV4, SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, port))))?;
    TcpListener::from_std(std)
}

/// Cancela las transferencias entrantes de un emisor (permiso revocado o expulsión).
pub async fn cancel_from(ctx: &ServerCtx, sender: &str, reason: &str) -> usize {
    let victims: Vec<(String, Arc<Mutex<IncomingTransfer>>)> = {
        let mut map = ctx.incoming.lock().await;
        let mut ids = Vec::new();
        for (id, t) in map.iter() {
            if crypto::ct_eq(t.lock().await.sender(), sender) {
                ids.push(id.clone());
            }
        }
        ids.into_iter().filter_map(|id| map.remove(&id).map(|t| (id, t))).collect()
    };
    let n = victims.len();
    for (id, t) in victims {
        // Si hay un chunk en curso, esperar a que suelte el candado y luego borrar.
        let mut t = t;
        let mut inner = None;
        for _ in 0..250 {
            match Arc::try_unwrap(t) {
                Ok(m) => {
                    inner = Some(m.into_inner());
                    break;
                }
                Err(back) => {
                    t = back;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
        let t = inner;
        if let Some(t) = t {
            t.abort().await;
        }
        (ctx.emit)(CoreEvent::TransferFailed { transfer_id: id, error: reason.into() });
    }
    n
}

fn router(ctx: Arc<ServerCtx>) -> Router {
    Router::new()
        .route(&format!("{API}/info"), get(info))
        .route(&format!("{API}/transfer/init"), post(init))
        .route(&format!("{API}/transfer/{{id}}/chunk/{{index}}"), put(chunk))
        .route(&format!("{API}/transfer/{{id}}/finish"), post(finish))
        .route(&format!("{API}/room/join"), post(room_join))
        .route(&format!("{API}/room/policy"), post(room_policy))
        .route(&format!("{API}/room/app"), post(room_app))
        .route(&format!("{API}/room/media"), post(room_media))
        .route(&format!("{API}/room/files"), post(room_files))
        .route(&format!("{API}/room/files/changed"), post(room_files_changed))
        .route(&format!("{API}/room/fs"), post(room_fs))
        .route(&format!("{API}/room/search"), post(room_search))
        .route(&format!("{API}/room/lsp"), post(room_lsp))
        .route(&format!("{API}/room/lsp/diagnostics"), post(room_lsp_diagnostics))
        .route(&format!("{API}/room/git"), post(room_git))
        .route(&format!("{API}/room/doc/open"), post(doc_open))
        .route(&format!("{API}/room/doc/close"), post(doc_close))
        .route(&format!("{API}/room/doc/sync"), post(doc_sync))
        .route(&format!("{API}/room/doc/update"), post(doc_update))
        .layer(DefaultBodyLimit::max(MAX_CHUNK_SIZE + 64 * 1024))
        .with_state(ctx)
}

async fn info(State(ctx): State<Arc<ServerCtx>>) -> Json<InfoDto> {
    Json(InfoDto {
        alias: ctx.config.alias.clone(),
        fingerprint: ctx.identity.fingerprint.clone(),
        version: PROTOCOL_VERSION.into(),
    })
}

async fn init(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<TransferInit>,
) -> Result<Json<TransferInitResponse>, ApiError> {
    if req.chunk_size == 0 || req.chunk_size as usize > MAX_CHUNK_SIZE {
        return Err(ApiError::BadRequest("chunk_size fuera de rango".into()));
    }
    // Reintento de init tras un corte: mismo emisor ⇒ mismo token y por dónde seguir.
    if let Some(t) = ctx.incoming.lock().await.get(&req.transfer_id).cloned() {
        let t = t.lock().await;
        t.check_sender(&peer.fingerprint)?;
        return Ok(Json(TransferInitResponse {
            accepted: true,
            transfer_id: Some(t.transfer_id().to_string()),
            token: t.token().to_string(),
            resume_from: t.next_index(),
            reason: None,
        }));
    }

    // Decide Go, con los permisos de la sala (file.send del invitado, etc.).
    // También al reanudar: el permiso pudo cambiar mientras tanto.
    let decision = ctx
        .asker
        .ask(
            &req.transfer_id,
            CoreEvent::TransferRequest {
                request_id: req.transfer_id.clone(),
                sender_fingerprint: peer.fingerprint.clone(),
                sender_alias: req.sender_alias.clone(),
                file_name: req.file_name.clone(),
                size: req.size,
            },
            TRANSFER_DECISION_TIMEOUT,
        )
        .await;
    match decision {
        Some(d) if d.accept => {}
        other => {
            let reason = other.and_then(|d| d.reason).unwrap_or_else(|| "sin respuesta del receptor".into());
            return Ok(Json(TransferInitResponse {
                accepted: false,
                transfer_id: None,
                token: String::new(),
                resume_from: 0,
                reason: Some(reason),
            }));
        }
    }

    // El emisor se reinició (id nuevo) pero el receptor sigue con la transferencia viva.
    let live = {
        let map = ctx.incoming.lock().await;
        let mut found = None;
        for t in map.values() {
            let g = t.lock().await;
            if g.same_file(&peer.fingerprint, &req) {
                found = Some((g.transfer_id().to_string(), g.token().to_string(), g.next_index()));
                break;
            }
        }
        found
    };
    if let Some((id, token, next)) = live {
        return Ok(Json(TransferInitResponse { accepted: true, transfer_id: Some(id), token, resume_from: next, reason: None }));
    }

    // El receptor se reinició: parcial en disco del mismo emisor y archivo.
    let token = crypto::random_token();
    let with_bl = ctx.blocklist.is_some();
    let t = match IncomingTransfer::find_on_disk(&ctx.config, &peer.fingerprint, &req).await {
        Some(old_id) => match IncomingTransfer::resume(&old_id, &ctx.config, token.clone(), with_bl).await {
            Ok(t) => t,
            Err(_) => IncomingTransfer::create(req.clone(), &ctx.config, token.clone(), peer.fingerprint.clone(), with_bl).await?,
        },
        None => IncomingTransfer::create(req.clone(), &ctx.config, token.clone(), peer.fingerprint.clone(), with_bl).await?,
    };
    let (id, next, resumed) = (t.transfer_id().to_string(), t.next_index(), t.resumed_from());
    (ctx.emit)(CoreEvent::TransferIncoming {
        transfer_id: id.clone(),
        file_name: req.file_name.clone(),
        size: req.size,
        sender_alias: req.sender_alias.clone(),
        sender_fingerprint: peer.fingerprint,
        resumed_from: resumed,
    });
    ctx.incoming.lock().await.insert(id.clone(), Arc::new(Mutex::new(t)));
    Ok(Json(TransferInitResponse { accepted: true, transfer_id: Some(id), token, resume_from: next, reason: None }))
}

async fn chunk(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Path((id, index)): Path<(String, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let token = header(&headers, "x-transfer-token")?;
    let hash = header(&headers, "x-chunk-blake3")?;
    // El hash se comprueba fuera del candado: es CPU y no bloquea a nadie.
    if !blake3::hash(&body).to_hex().eq_ignore_ascii_case(&hash) {
        return Err(TransferError::ChunkHash { index }.into());
    }
    let t = ctx.incoming.lock().await.get(&id).cloned().ok_or(ApiError::NotFound)?;
    let mut t = t.lock().await;
    t.check_sender(&peer.fingerprint)?;
    t.check_token(&token)?;
    t.accept_chunk(index, body).await?;
    if let Some(ev) = t.progress_event() {
        (ctx.emit)(ev);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn finish(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Path(id): Path<String>,
    Json(req): Json<TransferFinish>,
) -> Result<Json<TransferFinishResponse>, ApiError> {
    // Validación sin sacar la transferencia del mapa; la referencia temporal se
    // suelta al cerrar el bloque (si no, try_unwrap vería dos dueños).
    {
        let entry = ctx.incoming.lock().await.get(&id).cloned().ok_or(ApiError::NotFound)?;
        let t = entry.lock().await;
        t.check_sender(&peer.fingerprint)?;
        t.check_token(&req.token)?;
        if !t.is_complete() {
            return Err(ApiError::BadRequest("faltan chunks".into()));
        }
    }
    let entry = ctx.incoming.lock().await.remove(&id).ok_or(ApiError::NotFound)?;
    let t = match Arc::try_unwrap(entry) {
        Ok(m) => m.into_inner(),
        Err(entry) => {
            // Aún hay un chunk en curso: se devuelve al mapa para poder reintentar.
            ctx.incoming.lock().await.insert(id, entry);
            return Err(ApiError::Busy);
        }
    };
    let out = t.finish(&req.blake3, &ctx.config, ctx.blocklist.as_deref(), ctx.yara.as_deref()).await?;
    (ctx.emit)(CoreEvent::TransferVerified {
        transfer_id: id.clone(),
        verdict: out.verdict.clone(),
        class: format!("{:?}", out.class),
    });
    let ev = match &out.verdict {
        Verdict::Clean => CoreEvent::TransferCompleted {
            transfer_id: id,
            direction: Direction::Incoming,
            path: out.path.map(|p| p.display().to_string()),
        },
        Verdict::Suspicious { reasons } => CoreEvent::TransferQuarantined {
            transfer_id: id,
            path: out.path.map(|p| p.display().to_string()).unwrap_or_default(),
            reasons: reasons.clone(),
        },
        Verdict::Rejected { reason } => CoreEvent::TransferFailed { transfer_id: id, error: reason.clone() },
    };
    (ctx.emit)(ev);
    // Nunca se devuelve la ruta local del receptor al emisor.
    Ok(Json(TransferFinishResponse { verdict: out.verdict }))
}

async fn room_join(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<JoinRequestDto>,
) -> Json<JoinResponseDto> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let ev = CoreEvent::JoinRequest {
        request_id: request_id.clone(),
        room_id: req.room_id,
        fingerprint: peer.fingerprint,
        alias: req.alias,
        // Por internet se le contesta por el túnel; en la LAN, a su IP y su puerto.
        addr: match peer.via {
            Some(id) => format!("{}{id}", crate::net::PREFIX),
            None => SocketAddr::new(peer.ip, req.port).to_string(),
        },
    };
    match ctx.asker.ask(&request_id, ev, JOIN_DECISION_TIMEOUT).await {
        Some(d) if d.accept => Json(JoinResponseDto { accepted: true, reason: None, payload: d.payload }),
        Some(d) => Json(JoinResponseDto { accepted: false, reason: d.reason, payload: Value::Null }),
        None => Json(JoinResponseDto {
            accepted: false,
            reason: Some("el anfitrión no respondió a tiempo".into()),
            payload: Value::Null,
        }),
    }
}

/// Petición para Go (terminal compartida…): el core la transporta con la huella mTLS del
/// par y devuelve lo que Go conteste. Go comprueba los permisos.
async fn room_app(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<crate::protocol::AppRequestDto>,
) -> Json<Value> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let ev = CoreEvent::AppRequest {
        request_id: request_id.clone(),
        fingerprint: peer.fingerprint,
        method: req.method,
        params: req.params,
    };
    match ctx.asker.ask(&request_id, ev, std::time::Duration::from_secs(30)).await {
        Some(d) if d.accept => Json(serde_json::json!({ "ok": true, "result": d.payload })),
        Some(d) => Json(serde_json::json!({ "ok": false, "error": d.reason.unwrap_or_default() })),
        None => Json(serde_json::json!({ "ok": false, "error": "el par no respondió a tiempo" })),
    }
}

/// Llamadas: el invitado pide un Upgrade y el stream pasa a ser de paquetes (ver media.rs).
async fn room_media(Extension(peer): Extension<Peer>, mut req: axum::extract::Request) -> Response {
    if !crate::media::may_join(&peer.fingerprint) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let up = hyper::upgrade::on(&mut req);
    let fp = peer.fingerprint;
    tokio::spawn(async move {
        if let Ok(s) = up.await {
            crate::media::serve_peer(TokioIo::new(s), fp).await;
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "colabide-media")
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// El core sólo transporta la política: Go comprueba que viene del anfitrión
/// de la sala (huella mTLS) y que la firma Ed25519 es válida.
async fn room_policy(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<PolicyPushDto>,
) -> StatusCode {
    (ctx.emit)(CoreEvent::PolicyReceived {
        sender_fingerprint: peer.fingerprint,
        policy: req.policy,
        signature: req.signature,
    });
    StatusCode::ACCEPTED
}

// ---------------- documentos (Fase 4) ----------------
// yrs y el disco son síncronos y rápidos (KB por petición): se atienden en un
// hilo de bloqueo para no frenar al reactor si un archivo grande tarda.

impl From<crate::docs::DocError> for ApiError {
    fn from(e: crate::docs::DocError) -> Self {
        use crate::docs::DocError as D;
        match e {
            D::Forbidden(_) => Self::Forbidden,
            D::NoRoom | D::NotOpen => Self::NotFound,
            D::Epoch => Self::Busy,
            D::Io(_) | D::Net(_) => Self::Internal(e.to_string()),
            other => Self::BadRequest(other.to_string()),
        }
    }
}

async fn docs_call<T: Send + 'static>(
    ctx: &Arc<ServerCtx>,
    f: impl FnOnce(&Arc<crate::docs::DocHub>) -> Result<T, crate::docs::DocError> + Send + 'static,
) -> Result<T, ApiError> {
    let hub = ctx.docs.clone();
    // receive() usa tokio::spawn para el resync: el hilo de bloqueo conserva el runtime.
    let rt = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _g = rt.enter();
        f(&hub)
    })
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?
    .map_err(ApiError::from)
}

async fn room_files(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let room = req["room_id"].as_str().unwrap_or_default().to_string();
    docs_call(&ctx, move |h| h.serve_files(&peer.fingerprint, &room)).await.map(Json)
}

async fn room_search(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.serve_search(&peer.fingerprint, req)).await.map(Json)
}

async fn room_lsp(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let hub = ctx.docs.clone();
    hub.serve_lsp(&peer.fingerprint, req).await.map(Json).map_err(ApiError::from)
}

async fn room_git(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let hub = ctx.docs.clone();
    hub.serve_git(&peer.fingerprint, req).await.map(Json).map_err(ApiError::from)
}

async fn room_lsp_diagnostics(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.diagnostics_from(&peer.fingerprint, req)).await.map(Json)
}

async fn room_fs(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<crate::docs::FsDto>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.serve_fs(&peer.fingerprint, req)).await.map(Json)
}

async fn room_files_changed(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.files_changed_from(&peer.fingerprint)).await.map(Json)
}

async fn doc_open(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<crate::docs::DocOpenDto>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.serve_open(&peer.fingerprint, req)).await.map(Json)
}

async fn doc_close(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<crate::docs::DocOpenDto>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.serve_close(&peer.fingerprint, req)).await.map(Json)
}

async fn doc_sync(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<crate::docs::DocSyncDto>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.serve_sync(&peer.fingerprint, req)).await.map(Json)
}

async fn doc_update(
    State(ctx): State<Arc<ServerCtx>>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<crate::docs::DocUpdateDto>,
) -> Result<Json<Value>, ApiError> {
    docs_call(&ctx, move |h| h.receive(&peer.fingerprint, req)).await.map(Json)
}

fn header(h: &HeaderMap, name: &str) -> Result<String, ApiError> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or(ApiError::BadRequest(format!("falta la cabecera {name}")))
}

#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    Forbidden,
    NotFound,
    Busy,
    TooManyRequests,
    Internal(String),
}

impl From<TransferError> for ApiError {
    fn from(e: TransferError) -> Self {
        match e {
            TransferError::BadToken | TransferError::WrongSender => Self::Forbidden,
            TransferError::TooFarAhead { .. } => Self::TooManyRequests,
            TransferError::ChunkHash { .. } | TransferError::BadIndex { .. } | TransferError::BadLength { .. } => {
                Self::BadRequest(e.to_string())
            }
            other => Self::Internal(other.to_string()),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            // JSON para que el par pueda mostrar el motivo ("ya existe src/a.rs").
            Self::BadRequest(m) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": m }))).into_response(),
            Self::Forbidden => StatusCode::FORBIDDEN.into_response(),
            Self::NotFound => StatusCode::NOT_FOUND.into_response(),
            Self::Busy => StatusCode::CONFLICT.into_response(),
            Self::TooManyRequests => StatusCode::TOO_MANY_REQUESTS.into_response(),
            Self::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": m }))).into_response(),
        }
    }
}

// ---------------- cliente ----------------

/// Cliente HTTPS con mTLS que sólo habla con el par de huella `expected_fingerprint`.
/// Clientes por huella: reutilizan la conexión TLS (keep-alive). Sin esto, cada
/// tecla de un invitado costaría un handshake completo.
static CLIENTS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, reqwest::Client>>> = std::sync::OnceLock::new();

pub fn client_for(identity: &Identity, expected_fingerprint: &str) -> Result<reqwest::Client, TransferError> {
    let key = expected_fingerprint.to_uppercase();
    let cache = CLIENTS.get_or_init(Default::default);
    if let Some(c) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(c.clone());
    }
    let client = build_client(identity, expected_fingerprint)?;
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, client.clone());
    Ok(client)
}

fn build_client(identity: &Identity, expected_fingerprint: &str) -> Result<reqwest::Client, TransferError> {
    let tls = identity
        .client_config(expected_fingerprint)
        .map_err(|e| TransferError::Tls(e.to_string()))?;
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .connect_timeout(Duration::from_secs(10))
        // Unirse a una sala puede esperar a que el anfitrión pulse "aceptar".
        .timeout(JOIN_DECISION_TIMEOUT + Duration::from_secs(10))
        .build()
        .map_err(|e| TransferError::Http(e.to_string()))
}

/// POST genérico a otro par, limitado a /room/* (core_request).
pub async fn peer_request(identity: &Identity, req: PeerRequest) -> Result<PeerResponse, TransferError> {
    if !req.path.starts_with("/room/") || req.path.contains("..") {
        return Err(TransferError::Http("ruta no permitida".into()));
    }
    let client = client_for(identity, &req.fingerprint)?;
    let addr = crate::net::resolve(&req.addr).await.map_err(TransferError::Http)?;
    let res = client.post(format!("https://{}{}{}", addr, API, req.path)).json(&req.body).send().await?;
    let status = res.status().as_u16();
    let body = res.json::<Value>().await.unwrap_or(Value::Null);
    Ok(PeerResponse { status, body })
}
