//! Envío y recepción por chunks, con integridad por chunk y global (BLAKE3).
//!
//! Decisiones de rendimiento (ver docs/file-verification.md):
//! - Una sola lectura en el emisor: el hash global se calcula al leer y viaja en "finish".
//! - Varios chunks en vuelo (ventana) para no ir limitados por la latencia
//!   (150 ms de RTT entre Canadá y Brasil ⇒ con 1 chunk en vuelo, ~7 MB/s como mucho).
//! - El receptor reordena en memoria (como mucho MAX_AHEAD chunks) y escribe
//!   SIEMPRE en orden: escritura secuencial pura, la mejor para un HDD, y la
//!   verificación va en el mismo pase, sin releer.
//! - Espacio reservado de antemano (fallocate) y un único fsync al final.
//! - Parciales y cuarentena dentro de download_dir: aceptar o aislar es un rename.
//! - Reanudación: cada CHECKPOINT_BYTES se hace fdatasync y se guarda una ficha
//!   <id>.json junto al .part. Tras un reinicio (de cualquiera de los dos), un init
//!   del mismo emisor con el mismo archivo continúa desde el último punto seguro.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::fs::{self, File, OpenOptions};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::task::JoinSet;

use crate::crypto::{self, Identity};
use crate::protocol::*;
use crate::transport;
use crate::verify::{HashBlocklist, RiskClass, StreamVerifier, Verdict, YaraRules};

const PARTIAL_DIR: &str = ".colabide-partial";
pub const QUARANTINE_DIR: &str = ".colabide-quarantine";
/// Chunks que el receptor guarda en memoria esperando a uno anterior.
pub const MAX_AHEAD: u64 = 8;
const CHUNK_ATTEMPTS: u32 = 5;
/// Cada cuánto se fija en disco un punto de reanudación (un fdatasync).
const CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;
/// Parciales abandonados más viejos que esto se borran al arrancar.
const PARTIAL_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("E/S: {0}")]
    Io(#[from] std::io::Error),
    #[error("token inválido")]
    BadToken,
    #[error("el emisor no es el que inició la transferencia")]
    WrongSender,
    #[error("chunk {index} fuera de rango")]
    BadIndex { index: u64 },
    #[error("chunk {index}: tamaño {got}, esperado {expected}")]
    BadLength { index: u64, got: usize, expected: usize },
    #[error("chunk {index} demasiado adelantado (esperando el {next})")]
    TooFarAhead { index: u64, next: u64 },
    #[error("hash del chunk {index} no coincide")]
    ChunkHash { index: u64 },
    #[error("el receptor rechazó la transferencia: {0}")]
    Declined(String),
    #[error("TLS: {0}")]
    Tls(String),
    #[error("HTTP: {0}")]
    Http(String),
}

impl From<reqwest::Error> for TransferError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e.to_string())
    }
}

/// Limita los eventos de progreso: como mucho cada 250 ms o cada 2 %,
/// para no cargar el IPC ni redibujar la UI de más.
pub struct ProgressThrottle {
    last_at: Instant,
    last_pct: u64,
}

impl ProgressThrottle {
    pub fn new() -> Self {
        Self { last_at: Instant::now() - Duration::from_secs(1), last_pct: 0 }
    }
    pub fn due(&mut self, bytes: u64, total: u64) -> bool {
        let pct = if total == 0 { 100 } else { bytes * 100 / total };
        let due = bytes >= total || pct >= self.last_pct + 2 || self.last_at.elapsed() >= Duration::from_millis(250);
        if due {
            self.last_at = Instant::now();
            self.last_pct = pct;
        }
        due
    }
}

impl Default for ProgressThrottle {
    fn default() -> Self {
        Self::new()
    }
}

fn chunk_count(size: u64, chunk: u64) -> u64 {
    size.div_ceil(chunk)
}

// ---------------- recepción ----------------

/// Ficha de reanudación (<id>.json junto al .part).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartialMeta {
    init: TransferInit,
    sender: String,
    /// Bytes escritos y sincronizados en disco.
    received: u64,
}

pub struct IncomingTransfer {
    init: TransferInit,
    token: String,
    sender: String,
    part_path: PathBuf,
    meta_path: PathBuf,
    last_checkpoint: u64,
    resumed_from: u64,
    file: File,
    next_index: u64,
    received: u64,
    ahead: BTreeMap<u64, Bytes>,
    verifier: StreamVerifier,
    throttle: ProgressThrottle,
}

pub struct FinishOutcome {
    pub verdict: Verdict,
    pub class: RiskClass,
    /// Destino final (aceptado) o ruta en cuarentena; None si se borró.
    pub path: Option<PathBuf>,
}

impl IncomingTransfer {
    pub async fn create(
        init: TransferInit,
        cfg: &CoreConfig,
        token: String,
        sender: String,
        with_blocklist: bool,
    ) -> Result<Self, TransferError> {
        let dir = cfg.download_dir.join(PARTIAL_DIR);
        fs::create_dir_all(&dir).await?;
        // El id viene del emisor: se sanea antes de usarlo como nombre de archivo.
        let base = sanitize_file_name(&init.transfer_id);
        let part_path = dir.join(format!("{base}.part"));
        let meta_path = dir.join(format!("{base}.json"));
        let file = OpenOptions::new().create(true).write(true).truncate(true).open(&part_path).await?;
        preallocate(&file, init.size).await?;
        let verifier = StreamVerifier::new(&init.file_name, cfg.verify.clone(), with_blocklist);
        let t = Self {
            init,
            token,
            sender,
            part_path,
            meta_path,
            last_checkpoint: 0,
            resumed_from: 0,
            file,
            next_index: 0,
            received: 0,
            ahead: BTreeMap::new(),
            verifier,
            throttle: ProgressThrottle::new(),
        };
        t.write_meta().await?;
        Ok(t)
    }

    /// Busca un parcial en disco del mismo emisor y el mismo archivo.
    pub async fn find_on_disk(cfg: &CoreConfig, sender: &str, init: &TransferInit) -> Option<String> {
        let mut dir = fs::read_dir(cfg.download_dir.join(PARTIAL_DIR)).await.ok()?;
        while let Ok(Some(e)) = dir.next_entry().await {
            if e.path().extension().is_none_or(|x| x != "json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(e.path()).await else { continue };
            let Ok(m) = serde_json::from_str::<PartialMeta>(&text) else { continue };
            if crypto::ct_eq(&m.sender, sender)
                && m.init.file_name == init.file_name
                && m.init.size == init.size
                && m.init.chunk_size == init.chunk_size
                && m.received > 0
            {
                return Some(m.init.transfer_id);
            }
        }
        None
    }

    /// Reabre un parcial guardado. Relee sólo la parte ya recibida para rehacer
    /// el estado de verificación (una lectura secuencial, sólo al reanudar).
    pub async fn resume(
        transfer_id: &str,
        cfg: &CoreConfig,
        token: String,
        with_blocklist: bool,
    ) -> Result<Self, TransferError> {
        let dir = cfg.download_dir.join(PARTIAL_DIR);
        let base = sanitize_file_name(transfer_id);
        let (part_path, meta_path) = (dir.join(format!("{base}.part")), dir.join(format!("{base}.json")));
        let meta: PartialMeta =
            serde_json::from_str(&fs::read_to_string(&meta_path).await?).map_err(|e| TransferError::Http(e.to_string()))?;
        let chunk = meta.init.chunk_size as u64;
        let trusted = (meta.received / chunk * chunk).min(meta.init.size);
        let mut file = OpenOptions::new().read(true).write(true).open(&part_path).await?;
        let mut verifier = StreamVerifier::new(&meta.init.file_name, cfg.verify.clone(), with_blocklist);
        let mut buf = vec![0u8; chunk as usize];
        let mut left = trusted;
        while left > 0 {
            let n = left.min(chunk) as usize;
            file.read_exact(&mut buf[..n]).await?;
            verifier.update(&buf[..n]);
            left -= n as u64;
        }
        file.seek(std::io::SeekFrom::Start(trusted)).await?;
        Ok(Self {
            init: meta.init,
            token,
            sender: meta.sender,
            part_path,
            meta_path,
            last_checkpoint: trusted,
            resumed_from: trusted,
            file,
            next_index: trusted / chunk,
            received: trusted,
            ahead: BTreeMap::new(),
            verifier,
            throttle: ProgressThrottle::new(),
        })
    }

    async fn write_meta(&self) -> std::io::Result<()> {
        let meta = PartialMeta { init: self.init.clone(), sender: self.sender.clone(), received: self.received };
        let tmp = self.meta_path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&meta).map_err(std::io::Error::other)?).await?;
        fs::rename(tmp, &self.meta_path).await
    }

    /// Fija un punto de reanudación: primero los datos, luego la ficha.
    async fn checkpoint(&mut self) -> std::io::Result<()> {
        self.file.flush().await?;
        self.file.sync_data().await?;
        self.write_meta().await?;
        self.last_checkpoint = self.received;
        Ok(())
    }

    /// Cancela y borra el parcial (permiso revocado).
    pub async fn abort(self) {
        drop(self.file);
        let _ = fs::remove_file(&self.part_path).await;
        let _ = fs::remove_file(&self.meta_path).await;
    }

    pub fn transfer_id(&self) -> &str {
        &self.init.transfer_id
    }

    pub fn sender(&self) -> &str {
        &self.sender
    }

    pub fn resumed_from(&self) -> u64 {
        self.resumed_from
    }

    /// ¿Es el mismo archivo del mismo emisor? (el emisor se reinició y trae otro id)
    pub fn same_file(&self, sender: &str, init: &TransferInit) -> bool {
        crypto::ct_eq(&self.sender, sender)
            && self.init.file_name == init.file_name
            && self.init.size == init.size
            && self.init.chunk_size == init.chunk_size
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn next_index(&self) -> u64 {
        self.next_index
    }

    pub fn check_token(&self, token: &str) -> Result<(), TransferError> {
        if crypto::ct_eq(token, &self.token) { Ok(()) } else { Err(TransferError::BadToken) }
    }

    /// La huella mTLS de cada petición debe ser la de quien hizo init.
    pub fn check_sender(&self, fingerprint: &str) -> Result<(), TransferError> {
        if crypto::ct_eq(fingerprint, &self.sender) { Ok(()) } else { Err(TransferError::WrongSender) }
    }

    /// Acepta un chunk (ya con el hash comprobado). Idempotente: un duplicado
    /// (reintento del emisor) se ignora. Escribe en orden.
    pub async fn accept_chunk(&mut self, index: u64, data: Bytes) -> Result<(), TransferError> {
        let chunk = self.init.chunk_size as u64;
        let total = chunk_count(self.init.size, chunk);
        if index >= total {
            return Err(TransferError::BadIndex { index });
        }
        let expected = if index + 1 == total { (self.init.size - index * chunk) as usize } else { chunk as usize };
        if data.len() != expected {
            return Err(TransferError::BadLength { index, got: data.len(), expected });
        }
        if index < self.next_index || self.ahead.contains_key(&index) {
            return Ok(());
        }
        if index > self.next_index + MAX_AHEAD {
            return Err(TransferError::TooFarAhead { index, next: self.next_index });
        }
        self.ahead.insert(index, data);
        while let Some(d) = self.ahead.remove(&self.next_index) {
            self.file.write_all(&d).await?;
            self.verifier.update(&d);
            self.received += d.len() as u64;
            self.next_index += 1;
        }
        if self.received - self.last_checkpoint >= CHECKPOINT_BYTES && self.received < self.init.size {
            self.checkpoint().await?;
        }
        Ok(())
    }

    pub fn is_complete(&self) -> bool {
        self.received == self.init.size && self.ahead.is_empty()
    }

    pub fn progress_event(&mut self) -> Option<CoreEvent> {
        self.throttle.due(self.received, self.init.size).then(|| CoreEvent::TransferProgress {
            transfer_id: self.init.transfer_id.clone(),
            direction: Direction::Incoming,
            bytes: self.received,
            total: self.init.size,
        })
    }

    pub async fn finish(
        mut self,
        blake3_hex: &str,
        cfg: &CoreConfig,
        blocklist: Option<&HashBlocklist>,
        yara: Option<&YaraRules>,
    ) -> Result<FinishOutcome, TransferError> {
        self.file.flush().await?;
        self.file.sync_all().await?; // un único fsync por archivo
        drop(self.file);
        let _ = fs::remove_file(&self.meta_path).await;

        let out = if !(self.received == self.init.size && self.ahead.is_empty()) {
            crate::verify::VerifyOutcome::rejected("tamaño recibido distinto del anunciado")
        } else {
            self.verifier.finish(blake3_hex, blocklist, yara)
        };

        let path = match &out.verdict {
            Verdict::Clean => {
                let dest = unique_path(&cfg.download_dir, &sanitize_file_name(&self.init.file_name)).await;
                fs::rename(&self.part_path, &dest).await?;
                set_non_executable(&dest).await?;
                Some(dest)
            }
            Verdict::Suspicious { .. } => {
                let qdir = cfg.download_dir.join(QUARANTINE_DIR);
                fs::create_dir_all(&qdir).await?;
                let dest = unique_path(&qdir, &sanitize_file_name(&self.init.file_name)).await;
                fs::rename(&self.part_path, &dest).await?;
                set_non_executable(&dest).await?;
                Some(dest)
            }
            Verdict::Rejected { .. } => {
                let _ = fs::remove_file(&self.part_path).await;
                None
            }
        };
        Ok(FinishOutcome { verdict: out.verdict, class: out.class, path })
    }
}

/// Borra parciales abandonados (más de 7 días sin tocar).
pub async fn cleanup_partials(cfg: &CoreConfig) {
    let Ok(mut dir) = fs::read_dir(cfg.download_dir.join(PARTIAL_DIR)).await else { return };
    while let Ok(Some(e)) = dir.next_entry().await {
        let old = e
            .metadata()
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > PARTIAL_MAX_AGE);
        if old {
            let _ = fs::remove_file(e.path()).await;
        }
    }
}

/// Reserva el espacio real en disco (menos fragmentación en HDD y error claro
/// si no cabe). Si el sistema de archivos no lo soporta, basta con set_len.
async fn preallocate(file: &File, size: u64) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if size > 0 {
            let r = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, size as libc::off_t) };
            if r == 0 {
                return Ok(());
            }
            if r == libc::ENOSPC {
                return Err(std::io::Error::from_raw_os_error(r));
            }
        }
    }
    file.set_len(size).await
}

/// Los archivos recibidos nunca quedan ejecutables, sean lo que sean.
async fn set_non_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).await?;
    }
    Ok(())
}

/// Deja sólo el nombre (sin rutas), sin caracteres de control ni puntos iniciales.
pub fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    if cleaned.is_empty() { "archivo".into() } else { cleaned.chars().take(200).collect() }
}

async fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if fs::try_exists(&candidate).await.map(|e| !e).unwrap_or(true) {
        return candidate;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for i in 1.. {
        let c = dir.join(format!("{stem} ({i}){ext}"));
        if fs::try_exists(&c).await.map(|e| !e).unwrap_or(true) {
            return c;
        }
    }
    unreachable!()
}

// ---------------- envío ----------------

pub async fn send_file(
    transfer_id: String,
    req: SendRequest,
    cfg: CoreConfig,
    identity: Arc<Identity>,
    emit: Emitter,
) -> Result<Verdict, TransferError> {
    let client = transport::client_for(&identity, &req.fingerprint)?;
    let addr = crate::net::resolve(&req.addr).await.map_err(TransferError::Http)?;
    let base = format!("https://{}{}", addr, transport::API);
    let size = fs::metadata(&req.path).await?.len();
    let file_name = req.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "archivo".into());
    let chunk_size = cfg.chunk_size.clamp(64 * 1024, MAX_CHUNK_SIZE);

    let init = TransferInit {
        transfer_id: transfer_id.clone(),
        file_name,
        size,
        chunk_size: chunk_size as u32,
        sender_alias: cfg.alias.clone(),
        mime: None,
    };
    let resp: TransferInitResponse = client
        .post(format!("{base}/transfer/init"))
        .json(&init)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if !resp.accepted {
        return Err(TransferError::Declined(resp.reason.unwrap_or_default()));
    }
    // En una reanudación el receptor dice qué id usar y desde qué chunk seguir.
    let remote_id = resp.transfer_id.clone().unwrap_or_else(|| transfer_id.clone());

    let mut file = File::open(&req.path).await?;
    let mut total = blake3::Hasher::new();
    let window = cfg.send_window.max(1);
    let mut in_flight: JoinSet<Result<u64, TransferError>> = JoinSet::new();
    let (mut index, mut sent) = (0u64, 0u64);
    // Lo ya recibido no se reenvía, pero se lee para el hash global (lectura local).
    while index < resp.resume_from {
        let mut buf = vec![0u8; chunk_size];
        let n = read_full(&mut file, &mut buf).await?;
        if n == 0 {
            break;
        }
        total.update(&buf[..n]);
        sent += n as u64;
        index += 1;
    }
    let mut throttle = ProgressThrottle::new();
    let report = |sent: u64, throttle: &mut ProgressThrottle| {
        if throttle.due(sent, size) {
            emit(CoreEvent::TransferProgress {
                transfer_id: transfer_id.clone(),
                direction: Direction::Outgoing,
                bytes: sent,
                total: size,
            });
        }
    };
    loop {
        // Lectura secuencial, una sola vez; el envío va en paralelo.
        let mut buf = vec![0u8; chunk_size];
        let n = read_full(&mut file, &mut buf).await?;
        if n == 0 {
            break;
        }
        buf.truncate(n);
        total.update(&buf);
        while in_flight.len() >= window {
            sent += join_one(&mut in_flight).await?;
            report(sent, &mut throttle);
        }
        let url = format!("{base}/transfer/{remote_id}/chunk/{index}");
        in_flight.spawn(put_chunk(client.clone(), url, resp.token.clone(), Bytes::from(buf)));
        index += 1;
    }
    while !in_flight.is_empty() {
        sent += join_one(&mut in_flight).await?;
        report(sent, &mut throttle);
    }

    let fin: TransferFinishResponse = client
        .post(format!("{base}/transfer/{remote_id}/finish"))
        .json(&TransferFinish { token: resp.token, blake3: total.finalize().to_hex().to_string() })
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    emit(CoreEvent::TransferCompleted { transfer_id, direction: Direction::Outgoing, path: None });
    Ok(fin.verdict)
}

async fn join_one(set: &mut JoinSet<Result<u64, TransferError>>) -> Result<u64, TransferError> {
    match set.join_next().await {
        Some(Ok(r)) => r,
        Some(Err(e)) => Err(TransferError::Http(format!("tarea de envío: {e}"))),
        None => Ok(0),
    }
}

/// PUT de un chunk con reintentos (corte de red, 5xx o 429). El receptor
/// acepta duplicados, así que reintentar siempre es seguro.
async fn put_chunk(client: reqwest::Client, url: String, token: String, body: Bytes) -> Result<u64, TransferError> {
    let hash = blake3::hash(&body).to_hex().to_string();
    let mut delay = Duration::from_millis(250);
    let mut last = String::new();
    for attempt in 1..=CHUNK_ATTEMPTS {
        let res = client
            .put(&url)
            .header("x-transfer-token", &token)
            .header("x-chunk-blake3", &hash)
            .body(body.clone())
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => return Ok(body.len() as u64),
            Ok(r) if r.status().as_u16() == 429 || r.status().is_server_error() => last = r.status().to_string(),
            Ok(r) => return Err(TransferError::Http(format!("chunk rechazado: {}", r.status()))),
            Err(e) => last = e.to_string(),
        }
        if attempt < CHUNK_ATTEMPTS {
            tokio::time::sleep(delay).await;
            delay *= 2;
        }
    }
    Err(TransferError::Http(format!("chunk sin éxito tras {CHUNK_ATTEMPTS} intentos: {last}")))
}

async fn read_full(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanea_rutas_y_nombres_raros() {
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\x\\..\\informe.pdf"), "informe.pdf");
        assert_eq!(sanitize_file_name(".bashrc"), "bashrc");
        assert_eq!(sanitize_file_name(""), "archivo");
    }

    #[tokio::test]
    async fn reordena_chunks_y_acepta_duplicados() {
        let dir = std::env::temp_dir().join(format!("colabide-test-{}", crypto::random_token()));
        let cfg = CoreConfig { download_dir: dir.clone(), ..Default::default() };
        let data: Vec<u8> = (0..10u8).collect();
        let init = TransferInit {
            transfer_id: "t1".into(),
            file_name: "a.txt".into(),
            size: 10,
            chunk_size: 4,
            sender_alias: "x".into(),
            mime: None,
        };
        let mut t = IncomingTransfer::create(init, &cfg, "tok".into(), "FP".into(), false).await.unwrap();
        let c = |i: usize| Bytes::copy_from_slice(&data[i * 4..((i + 1) * 4).min(10)]);
        t.accept_chunk(2, c(2)).await.unwrap(); // llega antes de tiempo
        t.accept_chunk(0, c(0)).await.unwrap();
        t.accept_chunk(0, c(0)).await.unwrap(); // duplicado
        assert!(!t.is_complete());
        t.accept_chunk(1, c(1)).await.unwrap();
        assert!(t.is_complete());
        assert!(matches!(t.accept_chunk(3, c(2)).await, Err(TransferError::BadIndex { .. })));
        assert!(t.check_sender("OTRO").is_err());
        let hash = blake3::hash(&data).to_hex().to_string();
        let out = t.finish(&hash, &cfg, None, None).await.unwrap();
        assert_eq!(out.verdict, Verdict::Clean);
        assert_eq!(std::fs::read(out.path.unwrap()).unwrap(), data);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reanuda_tras_reinicio() {
        let dir = std::env::temp_dir().join(format!("colabide-test-{}", crypto::random_token()));
        let cfg = CoreConfig { download_dir: dir.clone(), ..Default::default() };
        let data: Vec<u8> = (0..100u8).collect();
        let init = TransferInit {
            transfer_id: "t3".into(),
            file_name: "c.bin".into(),
            size: 100,
            chunk_size: 10,
            sender_alias: "x".into(),
            mime: None,
        };
        let c = |i: usize| Bytes::copy_from_slice(&data[i * 10..(i + 1) * 10]);
        {
            let mut t = IncomingTransfer::create(init.clone(), &cfg, "tok".into(), "FP".into(), false).await.unwrap();
            for i in 0..4 {
                t.accept_chunk(i, c(i as usize)).await.unwrap();
            }
            t.checkpoint().await.unwrap(); // punto seguro en 40 bytes
            t.accept_chunk(4, c(4)).await.unwrap(); // escrito pero sin fijar
            // "se cae el programa": se suelta sin terminar
        }
        let other = TransferInit { transfer_id: "nuevo-id".into(), ..init.clone() };
        assert_eq!(IncomingTransfer::find_on_disk(&cfg, "FP", &other).await.as_deref(), Some("t3"));
        assert!(IncomingTransfer::find_on_disk(&cfg, "OTRO", &other).await.is_none());
        let mut t = IncomingTransfer::resume("t3", &cfg, "tok2".into(), false).await.unwrap();
        assert_eq!(t.next_index(), 4);
        assert_eq!(t.resumed_from(), 40);
        for i in 4..10 {
            t.accept_chunk(i, c(i as usize)).await.unwrap();
        }
        let out = t.finish(&blake3::hash(&data).to_hex(), &cfg, None, None).await.unwrap();
        assert_eq!(out.verdict, Verdict::Clean);
        assert_eq!(std::fs::read(out.path.unwrap()).unwrap(), data);
        assert!(IncomingTransfer::find_on_disk(&cfg, "FP", &other).await.is_none(), "la ficha se borra al terminar");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rechaza_chunk_demasiado_adelantado() {
        let dir = std::env::temp_dir().join(format!("colabide-test-{}", crypto::random_token()));
        let cfg = CoreConfig { download_dir: dir.clone(), ..Default::default() };
        let init = TransferInit {
            transfer_id: "t2".into(),
            file_name: "b.bin".into(),
            size: 100,
            chunk_size: 1,
            sender_alias: "x".into(),
            mime: None,
        };
        let mut t = IncomingTransfer::create(init, &cfg, "tok".into(), "FP".into(), false).await.unwrap();
        let r = t.accept_chunk(MAX_AHEAD + 1, Bytes::from_static(b"z")).await;
        assert!(matches!(r, Err(TransferError::TooFarAhead { .. })));
        let _ = std::fs::remove_dir_all(dir);
    }
}
