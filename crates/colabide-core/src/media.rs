//! Llamadas (Fase 8): transporte de audio y vídeo.
//!
//! No se usa WebRTC: los paquetes van por el mismo canal que el resto de la sala (mTLS con la huella
//! fijada, directo en la LAN o por el túnel iroh por internet), así que no hace falta otra
//! perforación de NAT (ICE/STUN/TURN) y los permisos son los de la sala. Topología en estrella,
//! como el CRDT: cada invitado abre un canal con el anfitrión y éste reparte (sin decodificar).
//!
//!   UI ⇄ media.sock (unix, 0600) ⇄ core ⇄ POST /room/media (Upgrade) ⇄ core del anfitrión
//!
//! La UI captura, codifica (Opus / VP8), decodifica y reproduce; el core sólo transporta, pone el
//! remitente ("from", huella sacada del mTLS: nadie puede hacerse pasar por otro) y aplica los
//! permisos `audio` y `video` en cada paquete. Al perder el permiso o ser expulsado, se corta.
//!
//! Paquete: [u32 BE longitud][tipo u8][long. remitente u8][remitente][datos]. Tipos: 1 audio,
//! 2 vídeo, 9 control (JSON). Las colas son cortas y, si se llenan (red lenta), se tiran paquetes:
//! en una llamada vale más lo último que lo completo.
//!
//! Para muchos participantes, el anfitrión hace de SFU como los servicios grandes (Meet, Zoom…):
//! - Audio: [nivel u8 0-127][Opus]. Sólo se reenvían las 3 voces más fuertes del momento
//!   ("top-N speakers"); el resto, silencio que no gasta red.
//! - Vídeo: [capa u8 (0 baja, 1 alta, 2 pantalla)][flags u8 (1 = clave)][VP8] (simulcast; la
//!   pantalla compartida es una capa única que va a todos y no cuenta para el last-N). Cada receptor dice
//!   a quién quiere en alta (`subscribe`: quien habla o tiene fijado) y recibe la baja del resto,
//!   sólo de los LAST_N que hablaron más recientemente (last-N). Un vídeo vacío = cámara apagada.
//! - Control desde la UI: `subscribe` {high: [huellas]} y `keyframe` {to, layer}; el anfitrión
//!   reenvía la petición de clave al emisor (le llega como control `keyframe` {layer}).
//!
//! Cifrado de extremo a extremo (como SFrame en Meet/Webex): la voz y la imagen van cifradas con
//! ChaCha20-Poly1305 desde el core de quien habla hasta el de quien escucha; el SFU (anfitrión o
//! relevo) sólo ve el nivel de voz y la capa, que necesita para repartir. La clave de la llamada la
//! crea el anfitrión y se la da a cada invitado con permiso de audio o vídeo por su canal directo
//! (/room/app), nunca por el relevo; cambia cuando alguien sale o pierde el permiso. Cada emisor
//! cifra con su propia clave (derivada de la de la llamada y de su huella), y los paquetes que no
//! descifran, sin cifrar o repetidos se tiran. Cabecera añadida: [época][sal 4][contador 4] + 16
//! de etiqueta (bit 0x80 del nivel o de los flags = cifrado).
//!
//! Relevo: sólo puede serlo un participante con el permiso `admin` (y sólo un admin lo elige).
//! Mientras dure, informa al anfitrión cada RELAY_REPORT de a quién deja entrar y con qué permisos;
//! si deja entrar a alguien de fuera, no aplica los permisos de audio/vídeo o deja de informar, se
//! le quita el relevo, se avisa a todos y la llamada vuelve al anfitrión.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::crypto::Identity;
use crate::docs::DocHub;

pub const AUDIO: u8 = 1;
pub const VIDEO: u8 = 2;
pub const CONTROL: u8 = 9;
const MAX_PACKET: usize = 512 * 1024;
const QUEUE: usize = 96;
const RETRY: Duration = Duration::from_secs(2);
/// Voces que se reenvían a la vez y vídeos (miniaturas) como máximo por receptor.
const TOP_SPEAKERS: usize = 3;
const LAST_N: usize = 9;
/// Nivel (0-127, como el de RTP) a partir del cual se considera que alguien habla.
const VOICE_LEVEL: u8 = 20;
const SPEAK_WINDOW: Duration = Duration::from_millis(400);
/// Red saturada: con la cola de un receptor por encima de esto (de QUEUE) se deja de mandarle
/// vídeo para que la voz pase siempre. Cada nivel de saturación dura CONGESTION_HOLD.
const SHED_AT: usize = QUEUE * 3 / 4;
const CONGESTION_HOLD: Duration = Duration::from_secs(8);
/// Relevo automático: a partir de cuántos participantes, cuántas saturaciones recientes en el
/// anfitrión lo justifican y cada cuánto puede cambiar como mucho.
const AUTO_RELAY_FROM: usize = 4;
const STRAIN_EVENTS: usize = 3;
const STRAIN_WINDOW: Duration = Duration::from_secs(30);
const RELAY_MIN_SWITCH: Duration = Duration::from_secs(60);
const RELAY_FAILS: u32 = 3;
const LAYER_OFF_AFTER: Duration = Duration::from_secs(3);
/// Varios paquetes seguidos van en una sola escritura (un registro TLS y una llamada al sistema).
const BATCH: usize = 32 * 1024;
/// Relevo vigilado: cada cuánto informa y cuánto silencio basta para quitárselo.
const RELAY_REPORT: Duration = Duration::from_secs(5);
const RELAY_SILENT: Duration = Duration::from_secs(20);
/// Bit "cifrado" en el nivel de voz o en los flags del vídeo, y cabecera del cifrado.
const ENC: u8 = 0x80;
const E2E_HDR: usize = 9;
const E2E_TAG: usize = 16;
/// Firma Ed25519 de quien habla, al final de cada paquete cifrado. Con la clave de la llamada
/// cualquiera de dentro podría cifrar «como» otro; la firma no: sólo el dueño de esa identidad.
/// Así ni un relevo ni un SFU ni otro invitado pueden hacerse pasar por el anfitrión (ni por nadie).
const E2E_SIG: usize = 64;

type Frame = Arc<Vec<u8>>;

struct Conn {
    id: u64,
    tx: mpsc::Sender<Frame>,
    tasks: Vec<AbortHandle>,
}

impl Conn {
    fn close(&self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

#[derive(Default)]
struct Inner {
    next: u64,
    /// La ventana (sólo una a la vez: una nueva sustituye a la anterior).
    local: Option<Conn>,
    /// Anfitrión: invitados en la llamada, por huella.
    peers: HashMap<String, Conn>,
    /// Invitado: canal con el anfitrión.
    uplink: Option<Conn>,
    /// Avisos de permiso denegado ya enviados (huella, tipo).
    denied: HashSet<(String, u8)>,
    /// Anfitrión: a quién quiere en alta cada receptor (huella del receptor → emisores).
    high: HashMap<String, HashSet<String>>,
    /// Anfitrión: nivel reciente de voz por emisor y cuándo habló por última vez.
    voice: HashMap<String, (u8, std::time::Instant)>,
    spoke: HashMap<String, std::time::Instant>,
    /// Anfitrión: micrófono y cámara encendidos de cada uno (para los iconos de la UI).
    state: HashMap<String, (bool, bool)>,
    /// SFU: receptores que no miran el vídeo (pestaña LLAMADA cerrada): sólo voz.
    video_off: HashSet<String>,
    /// SFU: capas que se pidió a cada emisor (baja, alta, pantalla); se avisa sólo al cambiar.
    layers_told: HashMap<String, [bool; 3]>,
    /// SFU: receptores con la red saturada (1 = sin alta, 2 = sin vídeo) y desde cuándo.
    congested: HashMap<String, (u8, std::time::Instant)>,
    /// Saturaciones recientes (para decidir el relevo automático).
    strain: Vec<std::time::Instant>,
    /// Relevo: soy el participante elegido por el anfitrión para reenviar la llamada.
    relay: Option<Relay>,
    /// Me conecto al relevo (dirección, huella) en vez de al anfitrión (invitado y anfitrión).
    redirect: Option<(String, String)>,
    /// Anfitrión: equipo de cada uno (hilos, con batería) y cómo se elige el relevo.
    resources: HashMap<String, (u32, bool)>,
    relay_pick: RelayPick,
    relay_since: Option<std::time::Instant>,
    /// SFU: número corto de cada participante para el remitente de los paquetes (la huella son 64
    /// caracteres: más que un paquete de voz). La ventana lo traduce con la lista de miembros.
    sids: HashMap<String, u16>,
    /// SFU: desde cuándo nadie necesita una capa (se apaga a los LAYER_OFF_AFTER, no al instante:
    /// encender y apagar seguido obliga a cuadros clave, que pesan mucho).
    layer_off_at: HashMap<(String, usize), std::time::Instant>,
    layers_checked: Option<std::time::Instant>,
    /// Hay una revisión de capas programada (para apagar las retenidas aunque no pase nada).
    layers_timer: bool,
    stats: Stats,
    /// Cifrado: claves de la llamada por época (la actual y la anterior, para el cambio).
    keys: Vec<(u8, [u8; 32])>,
    salt: [u8; 4],
    ctr: u32,
    key_cache: HashMap<(u8, String), LessSafeKey>,
    /// Claves públicas de firma por huella, tal como las reparte el anfitrión por su canal
    /// directo (nunca por el relevo). Sin la de alguien, sus paquetes no se aceptan.
    signers: HashMap<String, Vec<u8>>,
    /// Último contador visto por emisor y sal (contra repeticiones).
    replay: HashMap<String, ([u8; 4], u32)>,
    /// Invitado: número corto → huella (de la lista de miembros del SFU).
    sid_fp: HashMap<String, String>,
    waiting_key: bool,
    /// Anfitrión, con relevo: último informe correcto, avisos seguidos de permisos distintos,
    /// relevos a los que se les quitó por saltarse las reglas y el último aviso para todos.
    relay_seen: Option<std::time::Instant>,
    relay_strikes: u8,
    relay_banned: HashSet<String>,
    alert: Option<(String, std::time::Instant)>,
    /// SFU: grabación pedida o en marcha (sólo con el permiso de todos) y grabadores externos
    /// detectados en el equipo de cada uno (huella → programa).
    rec: Option<Rec>,
    rec_next: u32,
    /// Invitado: controles de la ventana enviados mientras no había conexión con el SFU.
    queued_ctl: Vec<Vec<u8>>,
    suspects: HashMap<String, String>,
}

/// Una grabación: quién la pide, qué, quién falta por decir que sí y quién dijo que sí. Sólo
/// está activa si todos los demás dijeron que sí; si entra alguien, se pausa hasta que acepte.
#[derive(Clone, Debug)]
struct Rec {
    id: u32,
    by: String,
    what: String,
    pending: HashSet<String>,
    agreed: HashSet<String>,
    asked_at: std::time::Instant,
}

impl Rec {
    fn active(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Quién reenvía la llamada (lo decide el anfitrión).
#[derive(Default, Clone, PartialEq, Debug)]
enum RelayPick {
    /// El anfitrión, salvo que su red no dé abasto y haya alguien con mejor equipo.
    #[default]
    Auto,
    /// Siempre el anfitrión.
    Off,
    /// Ese participante (huella).
    Manual(String),
}

/// Lo que el anfitrión le pasa al relevo: quién puede estar y qué puede enviar.
#[derive(Clone)]
struct Relay {
    host: String,
    /// huella → (audio, vídeo, alias)
    /// huella → (audio, vídeo, alias, admin)
    members: HashMap<String, (bool, bool, String, bool)>,
}

/// Contadores para depurar la llamada (la ventana los pide con `{"type":"stats"}`).
#[derive(Default)]
struct Stats {
    /// Anfitrión, por emisor: paquetes y bytes de audio, paquetes y bytes de vídeo recibidos.
    recv: HashMap<String, [u64; 4]>,
    /// Anfitrión, por receptor: paquetes de audio y de vídeo puestos en su cola.
    sent: HashMap<String, [u64; 2]>,
    /// Descartes del SFU: fuera del top de voces, fuera del last-N, capa no pedida (normal con
    /// simulcast), cola llena (el receptor no da abasto) y sin permiso.
    drop_top: u64,
    drop_last_n: u64,
    drop_layer: u64,
    drop_full: u64,
    drop_perm: u64,
    /// Invitado: paquetes hacia el anfitrión (enviados / cola llena) y recibidos de él.
    up_sent: u64,
    up_full: u64,
    up_recv: u64,
    /// Paquetes para la ventana perdidos por cola llena.
    local_full: u64,
    /// SFU: bytes recibidos de cada emisor y enviados a cada receptor (para medir el ancho de banda).
    bytes_in: u64,
    bytes_out: u64,
    /// Vídeo no enviado a un receptor saturado (la voz sigue) y avisos de capas a los emisores.
    shed: u64,
    layer_msgs: u64,
    /// Invitado: vídeo descartado antes de subirlo porque la cola hacia el SFU iba llena.
    up_shed: u64,
    /// Cifrado: paquetes propios sin enviar por falta de clave y recibidos que no descifran.
    e2e_wait: u64,
    e2e_bad: u64,
    e2e_ok: u64,
}

fn short(k: &str) -> String {
    k.chars().take(8).collect()
}

fn stats_json(m: &Media) -> Value {
    let g = lock(m);
    let role = match m.docs.room_info() {
        Some((true, _)) if g.redirect.is_some() => "anfitrión (la llamada la reenvía otro)",
        Some((true, _)) => "anfitrión (reenvía la llamada)",
        Some((false, _)) if g.relay.is_some() => "invitado que reenvía la llamada (relevo)",
        Some((false, _)) => "invitado",
        None => "sin sala",
    };
    let s = &g.stats;
    let recv: serde_json::Map<String, Value> = s
        .recv
        .iter()
        .map(|(k, v)| (short(k), json!({ "audio_pkts": v[0], "audio_bytes": v[1], "video_pkts": v[2], "video_bytes": v[3] })))
        .collect();
    let sent: serde_json::Map<String, Value> = s.sent.iter().map(|(k, v)| (short(k), json!({ "audio_pkts": v[0], "video_pkts": v[1] }))).collect();
    let high: serde_json::Map<String, Value> = g.high.iter().map(|(k, v)| (short(k), json!(v.iter().map(|x| short(x)).collect::<Vec<_>>()))).collect();
    json!({
        "type": "stats",
        "role": role,
        "window_connected": g.local.is_some(),
        "peers": g.peers.keys().map(|k| short(k)).collect::<Vec<_>>(),
        "uplink": g.uplink.is_some(),
        "received_from": recv,
        "sent_to": sent,
        "high_quality_requests": high,
        "drops": { "not_top_speaker": s.drop_top, "not_last_n": s.drop_last_n, "layer_not_requested": s.drop_layer, "queue_full": s.drop_full, "no_permission": s.drop_perm },
        "uplink_sent": s.up_sent, "uplink_queue_full": s.up_full, "uplink_received": s.up_recv,
        "window_queue_full": s.local_full,
        "sfu_bytes_in": s.bytes_in,
        "sfu_bytes_out": s.bytes_out,
        "video_shed_congestion": s.shed,
        "uplink_video_shed": s.up_shed,
        "layer_messages": s.layer_msgs,
        "receivers_not_watching": g.video_off.iter().map(|k| short(k)).collect::<Vec<_>>(),
        "congested": g.congested.iter().map(|(k, (l, _))| (short(k), json!(l))).collect::<serde_json::Map<String, Value>>(),
        "layers_requested": g.layers_told.iter().map(|(k, l)| (short(k), json!({ "low": l[0], "high": l[1], "screen": l[2] }))).collect::<serde_json::Map<String, Value>>(),
        "e2e": {
            "epochs": g.keys.iter().map(|k| k.0).collect::<Vec<_>>(),
            "decrypted": s.e2e_ok,
            "rejected": s.e2e_bad,
            "unsent_no_key": s.e2e_wait,
        },
        "relay": {
            "alert": g.alert.as_ref().map(|a| a.0.clone()),
            "banned": g.relay_banned.iter().map(|k| short(k)).collect::<Vec<_>>(),
            "i_am_relay": g.relay.is_some(),
            "connected_to": g.redirect.as_ref().map(|(_, fp)| short(fp)),
            "pick": format!("{:?}", g.relay_pick),
            "resources": g.resources.iter().map(|(k, (t, b))| (short(k), json!({ "threads": t, "battery": b }))).collect::<serde_json::Map<String, Value>>(),
        },
    })
}

impl Inner {
    fn sid(&mut self, fp: &str) -> String {
        let n = self.sids.len() as u16 + 1;
        self.sids.entry(fp.to_string()).or_insert(n).to_string()
    }

    /// ¿Va el audio de `from` en este momento? (entre las TOP_SPEAKERS voces más fuertes)
    fn audio_passes(&mut self, from: &str, level: u8) -> bool {
        let now = std::time::Instant::now();
        self.voice.insert(from.to_string(), (level, now));
        if level >= VOICE_LEVEL {
            self.spoke.insert(from.to_string(), now);
        }
        self.voice.retain(|_, (_, t)| now.duration_since(*t) < SPEAK_WINDOW);
        let louder = self.voice.iter().filter(|(k, (l, _))| k.as_str() != from && *l > level).count();
        louder < TOP_SPEAKERS
    }

    /// Emisores cuyo vídeo se reenvía (los LAST_N que hablaron más recientemente).
    fn video_passes(&self, from: &str, n_senders: usize) -> bool {
        if n_senders <= LAST_N {
            return true;
        }
        let mine = self.spoke.get(from);
        let newer = self.spoke.values().filter(|t| mine.is_none_or(|m| *t > m)).count();
        mine.is_some() && newer < LAST_N
    }
}

/// ¿Debe `to` recibir este vídeo? Nada si no lo mira o su red va saturada; la pantalla
/// compartida, sí; de la cámara, la alta sólo si la pidió (y su red da para ella) y si no, la baja.
fn wants_layer(g: &Inner, to: &str, from: &str, layer: u8, empty: bool) -> bool {
    if empty {
        return true;
    }
    let cong = g.congested.get(to).map(|c| c.0).unwrap_or(0);
    if g.video_off.contains(to) || cong >= 2 {
        return false;
    }
    if layer == 2 {
        return true;
    }
    let high = cong == 0 && g.high.get(to).is_some_and(|s| s.contains(from));
    (layer == 1) == high
}

/// Capas de `from` que hacen falta ahora (baja, alta, pantalla), según quién recibe qué.
fn needed_layers(g: &Inner, from: &str, receivers: &[String]) -> [bool; 3] {
    let mut want = [false; 3];
    for to in receivers.iter().filter(|t| t.as_str() != from) {
        for (i, w) in want.iter_mut().enumerate() {
            *w |= wants_layer(g, to, from, i as u8, false);
        }
    }
    want
}

/// Quién hace de SFU ahora en este nodo (mi huella): el anfitrión si no delegó, o el relevo.
fn sfu_me(m: &Media, g: &Inner) -> Option<String> {
    match m.docs.room_info() {
        Some((true, me)) if g.redirect.is_none() => Some(me),
        Some((false, me)) if g.relay.is_some() => Some(me),
        _ => None,
    }
}

/// Permisos de llamada de un participante (audio, vídeo) para el SFU de este nodo.
fn perms(m: &Media, g: &Inner, fp: &str) -> Option<(bool, bool)> {
    match &g.relay {
        Some(r) => r.members.get(&fp.to_uppercase()).map(|p| (p.0, p.1)),
        None => m.docs.media_perms(fp),
    }
}

fn alias(m: &Media, g: &Inner, fp: &str) -> String {
    match &g.relay {
        Some(r) => r.members.get(fp).map(|p| p.2.clone()).unwrap_or_default(),
        None => m.docs.alias_of(fp),
    }
}

/// Mi equipo, para que el anfitrión elija el relevo: hilos y si va con batería.
fn my_resources() -> (u32, bool) {
    let threads = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
    let battery = std::fs::read_dir("/sys/class/power_supply").into_iter().flatten().flatten().any(|e| {
        std::fs::read_to_string(e.path().join("status")).is_ok_and(|s| s.trim() == "Discharging")
    });
    (threads, battery)
}

fn score((threads, battery): (u32, bool)) -> u32 {
    if battery { threads } else { threads * 2 }
}

struct Media {
    dir: PathBuf,
    docs: Arc<DocHub>,
    identity: Arc<Identity>,
    inner: Mutex<Inner>,
}

static MEDIA: OnceLock<Media> = OnceLock::new();

fn media() -> Option<&'static Media> {
    MEDIA.get()
}

fn lock(m: &Media) -> std::sync::MutexGuard<'_, Inner> {
    m.inner.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn init(dir: &Path, docs: Arc<DocHub>, identity: Arc<Identity>) {
    let _ = MEDIA.set(Media { dir: dir.to_path_buf(), docs, identity, inner: Mutex::default() });
}

pub fn socket_path(dir: &Path) -> PathBuf {
    dir.join("media.sock")
}

// ---------------- formato ----------------

pub fn encode(kind: u8, from: &str, payload: &[u8]) -> Vec<u8> {
    let from = &from.as_bytes()[..from.len().min(255)];
    let len = 2 + from.len() + payload.len();
    let mut v = Vec::with_capacity(4 + len);
    v.extend_from_slice(&(len as u32).to_be_bytes());
    v.push(kind);
    v.push(from.len() as u8);
    v.extend_from_slice(from);
    v.extend_from_slice(payload);
    v
}

pub async fn read_packet<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<(u8, String, Vec<u8>)> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if !(2..=MAX_PACKET).contains(&len) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "paquete de tamaño inválido"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    let fl = buf[1] as usize;
    if 2 + fl > len {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "remitente inválido"));
    }
    let from = String::from_utf8_lossy(&buf[2..2 + fl]).into_owned();
    Ok((buf[0], from, buf[2 + fl..].to_vec()))
}

fn control(v: Value) -> Frame {
    Arc::new(encode(CONTROL, "", v.to_string().as_bytes()))
}

/// Escribe lo que llegue por la cola; devuelve el emisor y la tarea.
fn writer<W: AsyncWrite + Unpin + Send + 'static>(mut w: W) -> (mpsc::Sender<Frame>, AbortHandle) {
    let (tx, mut rx) = mpsc::channel::<Frame>(QUEUE);
    let t = tokio::spawn(async move {
        let mut buf = Vec::with_capacity(BATCH);
        while let Some(f) = rx.recv().await {
            buf.clear();
            buf.extend_from_slice(&f);
            while buf.len() < BATCH {
                match rx.try_recv() {
                    Ok(f) => buf.extend_from_slice(&f),
                    Err(_) => break,
                }
            }
            if w.write_all(&buf).await.is_err() {
                break;
            }
        }
        let _ = w.shutdown().await;
    });
    (tx, t.abort_handle())
}

// ---------------- cifrado de extremo a extremo ----------------

/// Go: clave nueva de la llamada (anfitrión al crearla o cambiarla; invitado al recibirla).
pub fn set_key(epoch: u8, key: [u8; 32]) {
    let Some(m) = media() else { return };
    let mut g = lock(m);
    g.keys.retain(|k| k.0 != epoch);
    g.keys.push((epoch, key));
    while g.keys.len() > 2 {
        g.keys.remove(0);
    }
    let live: Vec<u8> = g.keys.iter().map(|k| k.0).collect();
    g.key_cache.retain(|(e, _), _| live.contains(e));
    g.ctr = 0;
    g.salt = new_salt();
    g.waiting_key = false;
}

/// La tabla huella → clave pública de firma (hex) de los participantes.
pub fn set_signers(map: &HashMap<String, String>) {
    let Some(m) = media() else { return };
    let mut g = lock(m);
    g.signers = map
        .iter()
        .filter_map(|(fp, hex)| {
            let b: Vec<u8> = (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()).collect();
            (b.len() == 32).then(|| (fp.to_uppercase(), b))
        })
        .collect();
}

fn sig_msg(from: &str, kind: u8, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(body.len() + 96);
    m.extend_from_slice(b"colabide-media-sig-v1");
    m.extend_from_slice(from.to_uppercase().as_bytes());
    m.push(0);
    m.push(kind);
    m.extend_from_slice(body);
    m
}

fn new_salt() -> [u8; 4] {
    let mut s = [0u8; 4];
    let _ = getrandom::fill(&mut s);
    s
}

/// Clave de un emisor: SHA-256("colabide-media-v1" ‖ clave ‖ huella).
fn sender_key<'a>(g: &'a mut Inner, epoch: u8, fp: &str) -> Option<&'a LessSafeKey> {
    let id = (epoch, fp.to_uppercase());
    if !g.key_cache.contains_key(&id) {
        let key = g.keys.iter().find(|k| k.0 == epoch)?.1;
        let mut c = ring::digest::Context::new(&ring::digest::SHA256);
        c.update(b"colabide-media-v1");
        c.update(&key);
        c.update(id.1.as_bytes());
        let k = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, c.finish().as_ref()).ok()?);
        g.key_cache.insert(id.clone(), k);
    }
    g.key_cache.get(&id)
}

fn nonce(salt: &[u8], ctr: &[u8]) -> Nonce {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(salt);
    n[8..].copy_from_slice(ctr);
    Nonce::assume_unique_for_key(n)
}

/// Lo que no se cifra: el nivel de voz (audio) o la capa y los flags (vídeo).
fn clear_len(kind: u8) -> usize {
    if kind == AUDIO { 1 } else { 2 }
}

/// Cifra un paquete mío. None = aún no tengo la clave de la llamada.
fn seal(g: &mut Inner, me: &str, kind: u8, p: &[u8], sign: &dyn Fn(&[u8]) -> Vec<u8>) -> Option<Vec<u8>> {
    let cl = clear_len(kind);
    if p.len() <= cl {
        // Vídeo vacío = cámara apagada: no lleva nada que proteger.
        return Some(p.to_vec());
    }
    let epoch = g.keys.last()?.0;
    if g.ctr == u32::MAX {
        g.ctr = 0;
        g.salt = new_salt();
    }
    g.ctr += 1;
    let (salt, ctr) = (g.salt, g.ctr.to_be_bytes());
    let mut out = Vec::with_capacity(p.len() + E2E_HDR + E2E_TAG);
    out.extend_from_slice(&p[..cl]);
    out[cl - 1] |= ENC;
    out.push(epoch);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&ctr);
    let mut body = p[cl..].to_vec();
    let aad = out.clone();
    sender_key(g, epoch, me)?.seal_in_place_append_tag(nonce(&salt, &ctr), Aad::from(&aad), &mut body).ok()?;
    out.extend_from_slice(&body);
    let sig = sign(&sig_msg(me, kind, &out));
    if sig.len() != E2E_SIG {
        return None;
    }
    out.extend_from_slice(&sig);
    Some(out)
}

/// Descifra un paquete de `from` (huella). None = sin cifrar, manipulado, de otra clave o repetido.
fn open(g: &mut Inner, from: &str, kind: u8, p: &[u8]) -> Option<Vec<u8>> {
    let cl = clear_len(kind);
    if kind == VIDEO && p.len() <= cl {
        return Some(p.to_vec());
    }
    if p.len() < cl + E2E_HDR + E2E_TAG + E2E_SIG || p[cl - 1] & ENC == 0 {
        return None;
    }
    let (p, sig) = p.split_at(p.len() - E2E_SIG);
    let epoch = p[cl];
    let salt: [u8; 4] = p[cl + 1..cl + 5].try_into().ok()?;
    let ctr = u32::from_be_bytes(p[cl + 5..cl + 9].try_into().ok()?);
    // Contra repeticiones: con la misma sal, el contador sólo sube (el canal es ordenado).
    let rk = format!("{}/{}/{}", from.to_uppercase(), kind, epoch);
    if g.replay.get(&rk).is_some_and(|(s, c)| *s == salt && ctr <= *c) {
        return None;
    }
    // Firma del emisor que dice ser `from` (antes de descifrar: lo falsificado ni se toca).
    let pk = g.signers.get(&from.to_uppercase())?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, pk).verify(&sig_msg(from, kind, p), sig).ok()?;
    let mut body = p[cl + E2E_HDR..].to_vec();
    let aad = p[..cl + E2E_HDR].to_vec();
    let n = nonce(&salt, &p[cl + 5..cl + 9]);
    let plain_len = sender_key(g, epoch, from)?.open_in_place(n, Aad::from(&aad), &mut body).ok()?.len();
    g.replay.insert(rk, (salt, ctr));
    let mut out = Vec::with_capacity(cl + plain_len);
    out.extend_from_slice(&p[..cl]);
    out[cl - 1] &= !ENC;
    out.extend_from_slice(&body[..plain_len]);
    Some(out)
}

/// Mi paquete, cifrado; si aún no hay clave se avisa (una vez) y no se manda.
fn seal_mine(m: &Media, g: &mut Inner, kind: u8, p: &[u8]) -> Option<Vec<u8>> {
    let me = m.identity.fingerprint.to_uppercase();
    let id = m.identity.clone();
    let out = seal(g, &me, kind, p, &move |msg| id.sign_raw(msg));
    if out.is_none() {
        g.stats.e2e_wait += 1;
        if !g.waiting_key {
            g.waiting_key = true;
            if let Some(c) = &g.local {
                let _ = c.tx.try_send(control(json!({ "type": "error", "error": "Esperando la clave de cifrado de la llamada…" })));
            }
        }
    }
    out
}

fn open_counted(g: &mut Inner, from: &str, kind: u8, p: &[u8]) -> Option<Vec<u8>> {
    let r = open(g, from, kind, p);
    if r.is_some() { g.stats.e2e_ok += 1 } else { g.stats.e2e_bad += 1 }
    r
}

// ---------------- la ventana (media.sock) ----------------

/// Abre media.sock. Se llama una vez, dentro del runtime del core.
pub fn listen() -> std::io::Result<()> {
    let Some(m) = media() else { return Ok(()) };
    let path = socket_path(&m.dir);
    let _ = std::fs::remove_file(&path);
    let l = tokio::net::UnixListener::bind(&path)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            tokio::spawn(local(s));
        }
    });
    Ok(())
}

async fn local(s: tokio::net::UnixStream) {
    let Some(m) = media() else { return };
    let (mut r, w) = s.into_split();
    let (tx, wt) = writer(w);
    let id = {
        let mut g = lock(m);
        g.next += 1;
        let id = g.next;
        if let Some(old) = g.local.replace(Conn { id, tx, tasks: vec![wt] }) {
            old.close();
        }
        id
    };
    let sfu = sfu_me(m, &lock(m)).is_some();
    if sfu {
        members_changed(m);
    } else {
        tokio::spawn(uplink(id));
    }
    while let Ok((kind, _, payload)) = read_packet(&mut r).await {
        if kind == CONTROL {
            let v = serde_json::from_slice::<Value>(&payload).unwrap_or_default();
            match v["type"].as_str() {
                Some("stats") => {
                    to_local(m, control(stats_json(m)));
                    continue;
                }
                // Anfitrión: quién reenvía ("auto", "off" o una huella).
                Some("relay_choose") if !matches!(m.docs.room_info(), Some((true, _))) => {
                    // Invitado: se lo pide al anfitrión (sólo lo atiende si soy admin).
                    if let Some(u) = &lock(m).uplink {
                        let _ = u.tx.try_send(Arc::new(encode(CONTROL, "", &payload)));
                    }
                    continue;
                }
                Some("relay_choose") => {
                    let pick = pick_of(m, v["pick"].as_str().unwrap_or("auto"));
                    lock(m).relay_pick = pick;
                    relay_check(m, true);
                    continue;
                }
                _ => {}
            }
        }
        let me = sfu_me(m, &lock(m));
        if kind == CONTROL && crate::test_var("COLABIDE_MEDIA_TRACE").is_some() {
            let g = lock(m);
            eprintln!("media ventana: {} (sfu: {}, uplink: {})", String::from_utf8_lossy(&payload).chars().take(60).collect::<String>(), me.is_some(), g.uplink.is_some());
        }
        match me {
            Some(me) => {
                if kind == CONTROL {
                    host_control(m, &me, &payload);
                } else if kind == AUDIO || kind == VIDEO {
                    let sealed = seal_mine(m, &mut lock(m), kind, &payload);
                    if let Some(p) = sealed {
                        route(m, &me, kind, &p);
                    }
                }
            }
            None => {
                let mut g = lock(m);
                if g.uplink.is_none() && kind == CONTROL && g.queued_ctl.len() < 32 {
                    g.queued_ctl.push(payload.clone());
                    continue;
                }
                if let Some(u) = &g.uplink {
                    // Cola casi llena: el vídeo se queda fuera para que la voz no se retrase.
                    if kind == VIDEO && payload.len() > 2 && u.tx.capacity() < QUEUE - SHED_AT {
                        g.stats.up_shed += 1;
                        continue;
                    }
                    let tx = u.tx.clone();
                    let frame = if kind == AUDIO || kind == VIDEO {
                        match seal_mine(m, &mut g, kind, &payload) {
                            Some(p) => encode(kind, "", &p),
                            None => continue,
                        }
                    } else {
                        encode(kind, "", &payload)
                    };
                    let ok = tx.try_send(Arc::new(frame)).is_ok();
                    if ok {
                        g.stats.up_sent += 1;
                    } else {
                        g.stats.up_full += 1;
                    }
                }
            }
        }
    }
    let mut g = lock(m);
    if g.local.as_ref().is_some_and(|c| c.id == id) {
        if let Some(c) = g.local.take() {
            c.close();
        }
        if let Some(u) = g.uplink.take() {
            u.close();
        }
        if let Some(me) = sfu_me(m, &g) {
            g.state.remove(&me);
        }
        let sfu = sfu_me(m, &g).is_some();
        drop(g);
        if sfu {
            members_changed(m);
        }
    }
}

fn to_local(m: &Media, f: Frame) {
    let mut g = lock(m);
    if g.local.as_ref().is_some_and(|c| c.tx.try_send(f).is_err()) {
        g.stats.local_full += 1;
    }
}

// ---------------- invitado → anfitrión ----------------

/// Mientras la ventana siga en la llamada, mantiene el canal con el SFU: el anfitrión o el relevo
/// que él eligió (si el relevo no contesta, se vuelve al anfitrión). Reintenta si cae.
async fn uplink(local_id: u64) {
    let Some(m) = media() else { return };
    let mut said = false;
    let mut fails = 0u32;
    loop {
        let (target, via_relay) = {
            let mut g = lock(m);
            if !g.local.as_ref().is_some_and(|c| c.id == local_id) || sfu_me(m, &g).is_some() {
                return; // fuera de la llamada, o ahora el SFU soy yo
            }
            if fails >= RELAY_FAILS && g.redirect.is_some() {
                g.redirect = None;
                fails = 0;
                if sfu_me(m, &g).is_some() {
                    // Soy el anfitrión: vuelvo a reenviar yo.
                    drop(g);
                    members_changed(m);
                    return;
                }
            }
            match &g.redirect {
                Some(r) => (Some(r.clone()), true),
                None => (m.docs.host_target(), false),
            }
        };
        let res = match &target {
            Some((addr, fp)) => dial(&m.identity, addr, fp).await,
            None => Err("no estás en ninguna sala".into()),
        };
        match res {
            Ok(s) => {
                said = false;
                fails = 0;
                let (mut r, w) = tokio::io::split(s);
                let (tx, wt) = writer(w);
                // Mi equipo, para que el anfitrión pueda elegir el relevo.
                let (threads, battery) = my_resources();
                let _ = tx.try_send(control(json!({ "type": "hello", "threads": threads, "battery": battery })));
                let id = {
                    let mut g = lock(m);
                    if !g.local.as_ref().is_some_and(|c| c.id == local_id) {
                        wt.abort();
                        return;
                    }
                    g.next += 1;
                    let id = g.next;
                    if let Some(old) = g.uplink.replace(Conn { id, tx, tasks: vec![wt] }) {
                        old.close();
                    }
                    id
                };
                // Lo que la ventana pidió mientras no había conexión (p. ej. grabar), ahora.
                let queued: Vec<Vec<u8>> = std::mem::take(&mut lock(m).queued_ctl);
                if let Some(u) = &lock(m).uplink {
                    for q in queued {
                        let _ = u.tx.try_send(Arc::new(encode(CONTROL, "", &q)));
                    }
                }
                to_local(m, control(json!({ "type": "connected" })));
                let host_fp = target.as_ref().map(|t| t.1.to_uppercase()).unwrap_or_default();
                let mut became_relay = false;
                while let Ok((kind, from, payload)) = read_packet(&mut r).await {
                    {
                        // Una conexión sustituida (otra ventana, otro SFU) no entrega nada más.
                        let mut g = lock(m);
                        if !g.uplink.as_ref().is_some_and(|c| c.id == id) {
                            break;
                        }
                        g.stats.up_recv += 1;
                    }
                    if kind == CONTROL
                        && let Ok(v) = serde_json::from_slice::<Value>(&payload)
                    {
                        match v["type"].as_str() {
                            // Del anfitrión: la llamada pasa por un relevo; conéctate a él.
                            Some("relay") if !via_relay => {
                                let addr = v["addr"].as_str().unwrap_or_default().to_string();
                                let fp = v["fp"].as_str().unwrap_or_default().to_uppercase();
                                if !addr.is_empty() && !fp.is_empty() {
                                    lock(m).redirect = Some((addr, fp));
                                    break;
                                }
                                continue;
                            }
                            // Del anfitrión: el relevo eres tú.
                            Some("relay_start") if !via_relay => {
                                let members = parse_relay_members(&v);
                                let mut g = lock(m);
                                g.relay = Some(Relay { host: host_fp.clone(), members });
                                g.layers_told.clear();
                                became_relay = true;
                                break;
                            }
                            // Del relevo (vigilado): a quién deja entrar y con qué permisos.
                            Some("relay_report") if via_relay => {
                                relay_verify(m, &host_fp, &v);
                                continue;
                            }
                            // Del relevo: un admin pide otro relevo (o ninguno).
                            Some("relay_choose") if via_relay => {
                                if matches!(m.docs.room_info(), Some((true, _))) {
                                    lock(m).relay_pick = pick_of(m, v["pick"].as_str().unwrap_or("auto"));
                                    relay_check(m, true);
                                }
                                continue;
                            }
                            // Del SFU: números cortos → huellas (para saber de quién es cada paquete).
                            Some("members") => {
                                let mut g = lock(m);
                                for it in v["members"].as_array().into_iter().flatten() {
                                    if let (Some(sid), Some(id)) = (it["sid"].as_str(), it["id"].as_str()) {
                                        g.sid_fp.insert(sid.to_string(), id.to_uppercase());
                                    }
                                }
                            }
                            // Del relevo: se acabó; de vuelta al anfitrión.
                            Some("relay_end") => {
                                lock(m).redirect = None;
                                break;
                            }
                            _ => {}
                        }
                    }
                    if kind == AUDIO || kind == VIDEO {
                        let plain = {
                            let mut g = lock(m);
                            let fp = g.sid_fp.get(&from).cloned().unwrap_or_default();
                            open_counted(&mut g, &fp, kind, &payload)
                        };
                        match plain {
                            Some(p) => to_local(m, Arc::new(encode(kind, &from, &p))),
                            None => continue,
                        }
                    } else {
                        to_local(m, Arc::new(encode(kind, &from, &payload)));
                    }
                }
                {
                    let mut g = lock(m);
                    if g.uplink.as_ref().is_some_and(|c| c.id == id)
                        && let Some(u) = g.uplink.take()
                    {
                        u.close();
                    }
                }
                if became_relay {
                    members_changed(m);
                    tokio::spawn(relay_reporter());
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            Err(e) => {
                fails += 1;
                if !said {
                    to_local(m, control(json!({ "type": "error", "error": e })));
                    said = true;
                }
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Canal con el anfitrión: TLS con su huella fijada y Upgrade de HTTP/1.1 a un flujo de paquetes.
async fn dial(identity: &Identity, addr: &str, fp: &str) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, String> {
    let addr = crate::net::resolve(addr).await?;
    let tcp = tokio::time::timeout(Duration::from_secs(10), tokio::net::TcpStream::connect(&addr))
        .await
        .map_err(|_| "el anfitrión no contesta".to_string())?
        .map_err(|e| format!("no se pudo conectar con el anfitrión: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let cfg = identity.client_config(fp).map_err(|e| e.to_string())?;
    let name = rustls::pki_types::ServerName::try_from("colabide.invalid").map_err(|e| e.to_string())?.to_owned();
    let mut s = tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, tcp).await.map_err(|e| format!("TLS: {e}"))?;
    let req = format!(
        "POST {}/room/media HTTP/1.1\r\nhost: colabide\r\nconnection: upgrade\r\nupgrade: colabide-media\r\ncontent-length: 0\r\n\r\n",
        crate::transport::API
    );
    s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    // Cabecera de la respuesta, byte a byte (es corta) para no comerse paquetes que vengan detrás.
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 || s.read_exact(&mut b).await.is_err() {
            return Err("respuesta inválida del anfitrión".into());
        }
        head.push(b[0]);
    }
    let line = String::from_utf8_lossy(&head);
    if !line.starts_with("HTTP/1.1 101") {
        return Err(match line.split_whitespace().nth(1) {
            Some("403") => "el anfitrión no te deja entrar en la llamada".into(),
            Some(c) => format!("el anfitrión rechazó la llamada (HTTP {c})"),
            None => "respuesta inválida del anfitrión".into(),
        });
    }
    Ok(s)
}

// ---------------- anfitrión ----------------

/// ¿Puede este invitado entrar? (es miembro de la sala que hospedo)
pub fn may_join(fp: &str) -> bool {
    media().is_some_and(|m| {
        let g = lock(m);
        // El anfitrión acepta siempre a sus miembros (aunque haya delegado: les dice adónde ir).
        (sfu_me(m, &g).is_some() && perms(m, &g, fp).is_some()) || m.docs.media_perms(fp).is_some()
    })
}

/// Un invitado entra en la llamada (el stream ya está tras el Upgrade).
pub async fn serve_peer<S>(s: S, fp: String)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let Some(m) = media() else { return };
    let fp = fp.to_uppercase();
    let (mut r, w) = tokio::io::split(s);
    let (tx, wt) = writer(w);
    let id = {
        let mut g = lock(m);
        g.next += 1;
        let id = g.next;
        if let Some(old) = g.peers.insert(fp.clone(), Conn { id, tx, tasks: vec![wt] }) {
            old.close();
        }
        g.denied.retain(|(f, _)| f != &fp);
        g.high.remove(&fp);
        g.video_off.remove(&fp);
        g.congested.remove(&fp);
        // Llega tarde y la llamada ya va por un relevo: se le manda allí.
        if let Some((addr, r)) = g.redirect.clone()
            && let Some(c) = g.peers.get(&fp)
        {
            let _ = c.tx.try_send(control(json!({ "type": "relay", "addr": addr, "fp": r })));
        }
        id
    };
    members_changed(m);
    let fp2 = fp.clone();
    let reader = tokio::spawn(async move {
        while let Ok((kind, _, payload)) = read_packet(&mut r).await {
            if kind == CONTROL {
                if perms(m, &lock(m), &fp2).is_none() {
                    break;
                }
                host_control(m, &fp2, &payload);
                continue;
            }
            if kind != AUDIO && kind != VIDEO {
                continue;
            }
            let Some((audio, video)) = perms(m, &lock(m), &fp2) else { break };
            if !(if kind == AUDIO { audio } else { video }) {
                let mut g = lock(m);
                g.stats.drop_perm += 1;
                if g.denied.insert((fp2.clone(), kind)) {
                    if let Some(c) = g.peers.get(&fp2) {
                        let what = if kind == AUDIO { "audio" } else { "video" };
                        let _ = c.tx.try_send(control(json!({ "type": "denied", "kind": what })));
                    }
                }
                continue;
            }
            route(m, &fp2, kind, &payload);
        }
    });
    if let Some(c) = lock(m).peers.get_mut(&fp)
        && c.id == id
    {
        c.tasks.push(reader.abort_handle());
    }
    let _ = reader.await;
    let removed = {
        let mut g = lock(m);
        if g.peers.get(&fp).is_some_and(|c| c.id == id) {
            if let Some(c) = g.peers.remove(&fp) {
                c.close();
            }
            g.high.remove(&fp);
            g.video_off.remove(&fp);
            g.congested.remove(&fp);
            g.layers_told.remove(&fp);
            g.voice.remove(&fp);
            g.spoke.remove(&fp);
            g.state.remove(&fp);
            true
        } else {
            false
        }
    };
    if removed {
        members_changed(m);
    }
}

/// SFU: reparte un paquete de `from` (huella; puede ser la mía) según las reglas.
fn route(m: &Media, from: &str, kind: u8, payload: &[u8]) {
    let mut g = lock(m);
    let Some(me) = sfu_me(m, &g) else { return };
    {
        let e = g.stats.recv.entry(from.to_string()).or_default();
        let i = if kind == AUDIO { 0 } else { 2 };
        e[i] += 1;
        e[i + 1] += payload.len() as u64;
    }
    g.stats.bytes_in += payload.len() as u64;
    let sid = g.sid(from);
    let f = Arc::new(encode(kind, &sid, payload));
    let now = std::time::Instant::now();
    let recheck = g.layers_checked.is_none_or(|t| now.duration_since(t) > Duration::from_secs(1));
    if recheck {
        g.layers_checked = Some(now);
    }
    let mut targets: Vec<(String, mpsc::Sender<Frame>)> = g
        .peers
        .iter()
        .filter(|(k, _)| k.as_str() != from)
        .map(|(k, c)| (k.clone(), c.tx.clone()))
        .collect();
    // Mi ventana recibe el paquete ya descifrado (los demás, cifrado: lo descifra su core).
    let mut local_frame: Option<Frame> = None;
    if from != me
        && g.local.is_some()
        && let Some(p) = open_counted(&mut g, from, kind, payload)
    {
        local_frame = Some(Arc::new(encode(kind, &sid, &p)));
        if let Some(c) = &g.local {
            targets.push((me.clone(), c.tx.clone()));
        }
    }
    let frame_for = |to: &str| if to == me { local_frame.clone().unwrap_or_else(|| f.clone()) } else { f.clone() };
    if kind == AUDIO {
        let level = payload.first().copied().unwrap_or(0) & 0x7f;
        if !g.audio_passes(from, level) {
            g.stats.drop_top += 1;
            return;
        }
        for (to, tx) in targets {
            let f = frame_for(&to);
            if tx.try_send(f.clone()).is_ok() {
                g.stats.sent.entry(to).or_default()[0] += 1;
                g.stats.bytes_out += f.len() as u64;
            } else {
                g.stats.drop_full += 1;
            }
        }
        drop(g);
        if recheck {
            update_layers(m);
        }
        return;
    }
    // Vídeo: [capa][flags][VP8]; vacío (o sólo cabecera) = cámara apagada, va a todos.
    let layer = payload.first().copied().unwrap_or(0);
    let empty = payload.len() <= 2;
    let senders = g.peers.len() + usize::from(g.local.is_some());
    if !empty && layer != 2 && !g.video_passes(from, senders) {
        g.stats.drop_last_n += 1;
        return;
    }
    // La saturación se va pasando sola si no se repite.
    let mut changed = recheck;
    g.congested.retain(|_, (l, t)| {
        if now.duration_since(*t) > CONGESTION_HOLD {
            *l -= 1;
            *t = now;
            changed = true;
        }
        *l > 0
    });
    for (to, tx) in targets {
        if !wants_layer(&g, &to, from, layer, empty) {
            g.stats.drop_layer += 1;
            continue;
        }
        // Su cola va casi llena: sin vídeo un rato (primero sin alta, luego sin nada); la voz sigue.
        if !empty && tx.capacity() < QUEUE - SHED_AT {
            g.stats.shed += 1;
            g.strain.push(now);
            let e = g.congested.entry(to).or_insert((0, now - Duration::from_secs(2)));
            if e.0 < 2 && now.duration_since(e.1) > Duration::from_secs(1) {
                e.0 += 1;
                changed = true;
            }
            e.1 = now;
            continue;
        }
        let f = frame_for(&to);
        if tx.try_send(f.clone()).is_ok() {
            g.stats.sent.entry(to).or_default()[1] += 1;
            g.stats.bytes_out += f.len() as u64;
        } else {
            g.stats.drop_full += 1;
        }
    }
    drop(g);
    if changed {
        update_layers(m);
        relay_check(m, false);
    }
}

/// SFU: dice a cada emisor qué capas hacen falta (las que nadie recibe no se codifican ni se
/// suben: menos CPU y menos red). Sólo manda algo cuando cambia.
fn update_layers(m: &Media) {
    let mut g = lock(m);
    let Some(me) = sfu_me(m, &g) else { return };
    let mut people: Vec<String> = g.peers.keys().cloned().collect();
    if g.local.is_some() {
        people.push(me.clone());
    }
    let now = std::time::Instant::now();
    let mut held = false;
    for s in &people {
        let need = needed_layers(&g, s, &people);
        let told = g.layers_told.get(s).copied();
        let mut want = need;
        for i in 0..3 {
            if need[i] {
                g.layer_off_at.remove(&(s.clone(), i));
            } else if told.is_some_and(|t| t[i]) {
                // Sigue encendida un poco por si vuelve a hacer falta enseguida.
                let since = *g.layer_off_at.entry((s.clone(), i)).or_insert(now);
                want[i] = now.duration_since(since) < LAYER_OFF_AFTER;
                held |= want[i];
            }
        }
        if told == Some(want) {
            continue;
        }
        g.layers_told.insert(s.clone(), want);
        let tx = if *s == me { g.local.as_ref().map(|c| c.tx.clone()) } else { g.peers.get(s).map(|c| c.tx.clone()) };
        if let Some(tx) = tx {
            let _ = tx.try_send(control(json!({ "type": "layers", "low": want[0], "high": want[1], "screen": want[2] })));
            g.stats.layer_msgs += 1;
        }
    }
    g.layers_told.retain(|k, _| people.contains(k));
    g.layer_off_at.retain(|(k, _), _| people.contains(k));
    if held && !g.layers_timer {
        g.layers_timer = true;
        tokio::spawn(async move {
            tokio::time::sleep(LAYER_OFF_AFTER + Duration::from_millis(100)).await;
            if let Some(m) = media() {
                lock(m).layers_timer = false;
                update_layers(m);
            }
        });
    }
}

/// Anfitrión: ¿quién reenvía? Por defecto él; si su red se satura (varias veces en poco tiempo),
/// hay bastantes personas y alguien tiene un equipo al menos igual de bueno (hilos, sin batería),
/// la llamada pasa por ese participante. También a mano (`colabide call relay`).
fn relay_check(m: &Media, forced: bool) {
    let Some((true, me)) = m.docs.room_info() else { return };
    let mut g = lock(m);
    let now = std::time::Instant::now();
    g.strain.retain(|t| now.duration_since(*t) < STRAIN_WINDOW);
    let current = g.redirect.as_ref().map(|r| r.1.clone());
    let manual = matches!(g.relay_pick, RelayPick::Manual(_));
    if !forced && !manual && g.relay_since.is_some_and(|t| now.duration_since(t) < RELAY_MIN_SWITCH) {
        return;
    }
    let desired = match g.relay_pick.clone() {
        RelayPick::Off => None,
        RelayPick::Manual(fp) if fp == me => None,
        // Sólo un admin puede hacer de relevo (y no uno al que ya se le quitó por saltarse las reglas).
        RelayPick::Manual(fp) if !m.docs.member_admin(&fp) || g.relay_banned.contains(&fp) => {
            if forced && let Some(c) = &g.local {
                let why = if g.relay_banned.contains(&fp) { "se le quitó el relevo por saltarse las reglas" } else { "no tiene el permiso admin" };
                let _ = c.tx.try_send(control(json!({ "type": "relay_alert", "reason": format!("{} no puede hacer de relevo: {why}.", alias(m, &g, &fp)) })));
            }
            None
        }
        RelayPick::Manual(fp) => Some(fp),
        RelayPick::Auto => {
            let n = g.peers.len() + usize::from(g.local.is_some());
            if current.is_some() {
                current.clone().filter(|c| m.docs.member_admin(c) && !g.relay_banned.contains(c))
            } else if n >= AUTO_RELAY_FROM && g.strain.len() >= STRAIN_EVENTS {
                let mine = score(my_resources());
                g.peers
                    .keys()
                    .filter(|k| m.docs.member_admin(k) && !g.relay_banned.contains(*k))
                    .filter(|k| !g.congested.contains_key(*k) && !m.docs.member_addr(k).is_empty())
                    .map(|k| (score(g.resources.get(k).copied().unwrap_or((1, true))), k.clone()))
                    .filter(|(s, _)| *s >= mine)
                    .max()
                    .map(|(_, k)| k)
            } else {
                None
            }
        }
    };
    if desired == current {
        return;
    }
    g.relay_since = Some(now);
    if current.is_some() {
        // Se acaba el relevo actual: el relevo avisa a todos y vuelven al anfitrión. Si había otro
        // elegido, se pasa a él cuando hayan vuelto (en su "hello").
        if let Some(u) = &g.uplink {
            let _ = u.tx.try_send(control(json!({ "type": "relay_stop" })));
        }
        g.redirect = None;
        g.layers_told.clear();
        drop(g);
        members_changed(m);
        return;
    }
    let Some(r) = desired else { return };
    let addr = m.docs.member_addr(&r);
    let Some(rc) = g.peers.get(&r).map(|c| c.tx.clone()) else { return };
    if addr.is_empty() {
        return;
    }
    let _ = rc.try_send(control(json!({ "type": "relay_start", "members": relay_members(m, &me) })));
    for (k, c) in &g.peers {
        if *k != r {
            let _ = c.tx.try_send(control(json!({ "type": "relay", "addr": addr, "fp": r })));
        }
    }
    g.redirect = Some((addr, r.clone()));
    g.layers_told.clear();
    g.strain.clear();
    g.relay_seen = Some(now);
    g.relay_strikes = 0;
    tokio::spawn(relay_watchdog(r));
    if let Some(id) = g.local.as_ref().map(|c| c.id) {
        tokio::spawn(uplink(id));
    }
}

/// Anfitrión: lo que necesita el relevo para dejar entrar (miembros con sus permisos y alias,
/// el anfitrión incluido).
fn relay_members(m: &Media, me: &str) -> Value {
    let mut out = serde_json::Map::new();
    for (fp, audio, video, alias) in m.docs.media_members() {
        let admin = m.docs.member_admin(&fp);
        out.insert(fp, json!({ "audio": audio, "video": video, "alias": alias, "admin": admin }));
    }
    out.insert(me.to_string(), json!({ "audio": true, "video": true, "alias": m.docs.alias_of(me), "admin": true }));
    Value::Object(out)
}

fn parse_relay_members(v: &Value) -> HashMap<String, (bool, bool, String, bool)> {
    v["members"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, p)| {
            let b = |x: &str| p[x].as_bool().unwrap_or(false);
            (k.to_uppercase(), (b("audio"), b("video"), p["alias"].as_str().unwrap_or_default().to_string(), b("admin")))
        })
        .collect()
}

/// "auto", "off" o una huella (o su principio, como en `colabide call stats`).
fn pick_of(m: &Media, s: &str) -> RelayPick {
    match s {
        "auto" => RelayPick::Auto,
        "off" => RelayPick::Off,
        fp => {
            let p = fp.to_uppercase();
            let full = lock(m).peers.keys().find(|k| k.starts_with(&p)).cloned();
            RelayPick::Manual(full.or_else(|| m.docs.media_members().into_iter().map(|x| x.0).find(|k| k.starts_with(&p))).unwrap_or(p))
        }
    }
}

/// Relevo: cada RELAY_REPORT le cuenta al anfitrión a quién deja entrar y con qué permisos.
async fn relay_reporter() {
    loop {
        tokio::time::sleep(RELAY_REPORT).await;
        let Some(m) = media() else { return };
        let g = lock(m);
        let Some(r) = &g.relay else { return };
        let connected: Vec<String> = g.peers.keys().cloned().collect();
        let perms: serde_json::Map<String, Value> =
            connected.iter().filter_map(|k| r.members.get(k).map(|p| (k.clone(), json!([p.0, p.1])))).collect();
        if let Some(c) = g.peers.get(&r.host) {
            let _ = c.tx.try_send(control(json!({ "type": "relay_report", "connected": connected, "perms": perms })));
        }
    }
}

/// Anfitrión: comprueba el informe del relevo con la sala y sus permisos.
fn relay_verify(m: &Media, relay_fp: &str, v: &Value) {
    let Some((true, me)) = m.docs.room_info() else { return };
    let mut allowed: HashMap<String, (bool, bool)> = m.docs.media_members().into_iter().map(|(k, a, vi, _)| (k, (a, vi))).collect();
    allowed.insert(me.to_uppercase(), (true, true));
    let mut outsider = None;
    let mut mismatch = None;
    for k in v["connected"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        let k = k.to_uppercase();
        if !allowed.contains_key(&k) {
            outsider = Some(k);
        }
    }
    for (k, p) in v["perms"].as_object().into_iter().flatten() {
        let got = (p[0].as_bool().unwrap_or(true), p[1].as_bool().unwrap_or(true));
        if allowed.get(&k.to_uppercase()).is_some_and(|w| *w != got) {
            mismatch = Some(k.to_uppercase());
        }
    }
    let mut g = lock(m);
    if !g.redirect.as_ref().is_some_and(|r| r.1.eq_ignore_ascii_case(relay_fp)) {
        return;
    }
    if let Some(k) = outsider {
        drop(g);
        relay_violation(m, relay_fp, format!("dejaba entrar en la llamada a {} que no es de la sala", short(&k)));
        return;
    }
    if let Some(k) = mismatch {
        // Puede ser un cambio de permisos aún en camino: se le reenvían y, si al siguiente informe
        // sigue igual, fuera.
        g.relay_strikes += 1;
        if g.relay_strikes >= 2 {
            let who = m.docs.alias_of(&k);
            drop(g);
            relay_violation(m, relay_fp, format!("no aplicaba los permisos de audio y vídeo de {}", if who.is_empty() { short(&k) } else { who }));
            return;
        }
        if let Some(u) = &g.uplink {
            let _ = u.tx.try_send(control(json!({ "type": "relay_members", "members": relay_members(m, &me) })));
        }
        return;
    }
    g.relay_strikes = 0;
    g.relay_seen = Some(std::time::Instant::now());
}

/// Anfitrión: el relevo se saltó las reglas: se le quita (y no se le vuelve a elegir) y se avisa.
fn relay_violation(m: &Media, relay_fp: &str, reason: String) {
    let fp = relay_fp.to_uppercase();
    let who = m.docs.alias_of(&fp);
    let msg = format!("Relevo de {} detenido: {reason}. La llamada vuelve al anfitrión.", if who.is_empty() { short(&fp) } else { who });
    eprintln!("colabide media: {msg}");
    {
        let mut g = lock(m);
        g.relay_banned.insert(fp.clone());
        if g.relay_pick == RelayPick::Manual(fp.clone()) {
            g.relay_pick = RelayPick::Auto;
        }
        g.alert = Some((msg.clone(), std::time::Instant::now()));
        g.relay_since = None;
    }
    to_local(m, control(json!({ "type": "relay_alert", "reason": msg })));
    relay_check(m, true);
}

/// Anfitrión: si el relevo deja de informar, se le quita.
async fn relay_watchdog(fp: String) {
    loop {
        tokio::time::sleep(RELAY_REPORT).await;
        let Some(m) = media() else { return };
        let silent = {
            let g = lock(m);
            if !g.redirect.as_ref().is_some_and(|r| r.1 == fp) {
                return;
            }
            g.relay_seen.is_some_and(|t| t.elapsed() > RELAY_SILENT)
        };
        if silent {
            relay_violation(m, &fp, "dejó de informar de a quién reenvía".into());
            return;
        }
    }
}

/// Relevo: el anfitrión lo da por terminado (o se fue): todos vuelven a él, yo también.
fn end_relay(m: &Media) {
    let mut g = lock(m);
    if g.relay.take().is_none() {
        return;
    }
    for c in g.peers.values() {
        let _ = c.tx.try_send(control(json!({ "type": "relay_end" })));
    }
    g.layers_told.clear();
    g.high.clear();
    g.video_off.clear();
    g.congested.clear();
    if let Some(id) = g.local.as_ref().map(|c| c.id) {
        tokio::spawn(uplink(id));
    }
}

/// Anfitrión: control de un participante (`from`): suscripciones y peticiones de clave.
fn host_control(m: &Media, from: &str, payload: &[u8]) {
    let Ok(v) = serde_json::from_slice::<Value>(payload) else { return };
    if crate::test_var("COLABIDE_MEDIA_TRACE").is_some() {
        eprintln!("media control de {}: {}", short(from), v["type"]);
    }
    match v["type"].as_str() {
        Some("subscribe") => {
            let set: HashSet<String> =
                v["high"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(|s| s.to_uppercase()).take(64).collect();
            {
                let mut g = lock(m);
                g.high.insert(from.to_uppercase(), set);
                // "video": false = no mira la llamada: sólo voz.
                if v["video"] == false {
                    g.video_off.insert(from.to_uppercase());
                } else {
                    g.video_off.remove(&from.to_uppercase());
                }
            }
            update_layers(m);
        }
        Some("relay_choose") => {
            let from = from.to_uppercase();
            let host = lock(m).relay.as_ref().map(|r| r.host.clone());
            match host {
                // Soy el relevo: se lo paso al anfitrión si quien lo pide es admin según él.
                Some(h) if from != h => {
                    let g = lock(m);
                    let admin = g.relay.as_ref().and_then(|r| r.members.get(&from)).is_some_and(|p| p.3);
                    if admin && let Some(c) = g.peers.get(&h) {
                        let _ = c.tx.try_send(control(v.clone()));
                    }
                }
                _ => {
                    if matches!(m.docs.room_info(), Some((true, _))) && m.docs.member_admin(&from) {
                        lock(m).relay_pick = pick_of(m, v["pick"].as_str().unwrap_or("auto"));
                        relay_check(m, true);
                    }
                }
            }
        }
        // Grabación: se pide, todos votan, cualquiera puede retirar su permiso.
        Some("rec_request") | Some("rec_vote") | Some("rec_stop") | Some("rec_suspect") => {
            rec_control(m, &from.to_uppercase(), &v);
        }
        Some("hello") => {
            let r = (v["threads"].as_u64().unwrap_or(1).min(1024) as u32, v["battery"].as_bool().unwrap_or(false));
            lock(m).resources.insert(from.to_uppercase(), r);
            relay_check(m, false);
        }
        // Del anfitrión al relevo: permisos nuevos (o fin del relevo).
        Some("relay_members") | Some("relay_stop") => {
            let mut g = lock(m);
            if !g.relay.as_ref().is_some_and(|r| r.host == from.to_uppercase()) {
                return;
            }
            if v["type"] == "relay_stop" {
                drop(g);
                end_relay(m);
                members_changed(m);
                return;
            }
            let members = parse_relay_members(&v);
            let gone: Vec<String> = g.peers.keys().filter(|k| !members.contains_key(*k)).cloned().collect();
            for k in gone {
                if let Some(c) = g.peers.remove(&k) {
                    c.close();
                }
            }
            if let Some(r) = g.relay.as_mut() {
                r.members = members;
            }
            g.denied.clear();
            drop(g);
            members_changed(m);
        }
        Some("state") => {
            let st = (v["mic"].as_bool().unwrap_or(false), v["cam"].as_bool().unwrap_or(false));
            let changed = lock(m).state.insert(from.to_uppercase(), st) != Some(st);
            if changed {
                members_changed(m);
            }
        }
        Some("keyframe") => {
            let to = v["to"].as_str().unwrap_or_default().to_uppercase();
            let layer = v["layer"].as_u64().unwrap_or(0).min(2);
            let msg = control(json!({ "type": "keyframe", "layer": layer, "from": from }));
            let g = lock(m);
            let Some(me) = sfu_me(m, &g) else { return };
            let tx = if to == me { g.local.as_ref().map(|c| c.tx.clone()) } else { g.peers.get(&to).map(|c| c.tx.clone()) };
            if let Some(tx) = tx {
                let _ = tx.try_send(msg);
            }
        }
        _ => {}
    }
}

const REC_ASK_TIMEOUT: Duration = Duration::from_secs(60);

/// SFU: a una persona de la llamada (yo incluido).
fn send_to(m: &Media, g: &Inner, fp: &str, msg: Frame) {
    let me = sfu_me(m, g);
    let tx = if me.as_deref() == Some(fp) { g.local.as_ref().map(|c| c.tx.clone()) } else { g.peers.get(fp).map(|c| c.tx.clone()) };
    if let Some(tx) = tx {
        let _ = tx.try_send(msg);
    }
}

fn note(text: String) -> Frame {
    control(json!({ "type": "error", "error": text }))
}

fn rec_control(m: &Media, from: &str, v: &Value) {
    let mut g = lock(m);
    let Some(me) = sfu_me(m, &g) else { return };
    let who = |g: &Inner, k: &str| {
        let a = alias(m, g, k);
        if a.is_empty() { short(k) } else { a }
    };
    match v["type"].as_str() {
        Some("rec_request") => {
            if g.rec.is_some() {
                send_to(m, &g, from, note("Ya hay una grabación pedida o en marcha.".into()));
                return;
            }
            let mut people: HashSet<String> = g.peers.keys().cloned().collect();
            if g.local.is_some() {
                people.insert(me.clone());
            }
            people.remove(from);
            g.rec_next += 1;
            let id = g.rec_next;
            let what = v["what"].as_str().unwrap_or("la llamada").chars().take(80).collect();
            g.rec = Some(Rec { id, by: from.to_string(), what, pending: people, agreed: HashSet::new(), asked_at: std::time::Instant::now() });
            // Sin respuesta de todos en un minuto: no se graba.
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let Some(m) = media() else { return };
                    let mut g = lock(m);
                    let Some(r) = g.rec.as_ref().filter(|r| r.id == id) else { return };
                    if r.active() || r.asked_at.elapsed() < REC_ASK_TIMEOUT {
                        continue;
                    }
                    let by = r.by.clone();
                    let missing: Vec<String> = r.pending.iter().map(|k| { let a = alias(m, &g, k); if a.is_empty() { short(k) } else { a } }).collect();
                    g.rec = None;
                    send_to(m, &g, &by, note(format!("Grabación parada: {} no respondió a tiempo.", missing.join(", "))));
                    drop(g);
                    members_list(m);
                    return;
                }
            });
        }
        Some("rec_vote") => {
            let id = v["id"].as_u64().unwrap_or(0) as u32;
            let Some(r) = g.rec.as_mut().filter(|r| r.id == id) else { return };
            if v["ok"] == true {
                if r.pending.remove(from) {
                    r.agreed.insert(from.to_string());
                }
            } else {
                // Un "no" (o retirar el permiso después) basta para que no se grabe.
                let by = r.by.clone();
                g.rec = None;
                let text = format!("{} no da permiso para grabar: la grabación no se hace.", who(&g, from));
                send_to(m, &g, &by, note(text));
            }
        }
        Some("rec_stop") => {
            if g.rec.as_ref().is_some_and(|r| r.by == from) {
                g.rec = None;
            }
        }
        Some("rec_suspect") => {
            let tool: String = v["tool"].as_str().unwrap_or_default().chars().take(60).collect();
            if tool.is_empty() {
                g.suspects.remove(from);
            } else {
                g.suspects.insert(from.to_string(), tool);
            }
        }
        _ => return,
    }
    drop(g);
    members_list(m);
}

/// Avisa a todos (ventana incluida) de quién está en la llamada.
fn members_changed(m: &Media) {
    members_list(m);
    update_layers(m);
}

fn members_list(m: &Media) {
    let mut g = lock(m);
    let Some(me) = sfu_me(m, &g) else { return };
    let ids: Vec<String> = g.peers.keys().cloned().chain(std::iter::once(me.clone())).collect();
    for k in &ids {
        g.sid(k);
    }
    // La grabación sigue a quien está: el que se va ya no cuenta; el que llega tiene que aceptar.
    if g.rec.as_ref().is_some_and(|r| !ids.contains(&r.by) || (r.by == me && g.local.is_none())) {
        g.rec = None;
    }
    // Quien vota es quien está en la llamada (el anfitrión sólo si tiene la ventana en ella).
    let present: Vec<String> = g.peers.keys().cloned().chain(g.local.as_ref().map(|_| me.clone())).collect();
    if let Some(r) = g.rec.as_mut() {
        r.pending.retain(|k| present.contains(k));
        r.agreed.retain(|k| present.contains(k));
        for k in &present {
            if *k != r.by && !r.agreed.contains(k) && !r.pending.contains(k) {
                r.pending.insert(k.clone());
                r.asked_at = std::time::Instant::now();
            }
        }
    }
    g.suspects.retain(|k, _| ids.contains(k));
    let mut list = Vec::new();
    let item = |k: &str| {
        let (mic, cam) = g.state.get(k).copied().unwrap_or((false, false));
        json!({ "id": k, "alias": alias(m, &g, k), "mic": mic, "cam": cam, "sid": g.sids.get(k).map(|n| n.to_string()) })
    };
    if g.local.is_some() {
        list.push(item(&me));
    }
    for k in g.peers.keys() {
        list.push(item(k));
    }
    // "sfu": quién reenvía la llamada (el anfitrión o el relevo).
    let host = g.relay.as_ref().map(|r| r.host.clone()).unwrap_or_else(|| me.clone());
    // Aviso reciente del anfitrión (p. ej. relevo detenido por saltarse las reglas), para todos.
    let alert = g.alert.as_ref().filter(|a| a.1.elapsed() < Duration::from_secs(120)).map(|a| a.0.clone());
    let rec = g.rec.as_ref().map(|r| {
        json!({ "id": r.id, "by": r.by, "by_alias": alias(m, &g, &r.by), "what": r.what, "active": r.active(),
                "pending": r.pending.iter().collect::<Vec<_>>(),
                "pending_alias": r.pending.iter().map(|k| alias(m, &g, k)).collect::<Vec<_>>() })
    });
    let suspects: Vec<Value> = g.suspects.iter().map(|(k, t)| json!({ "id": k, "alias": alias(m, &g, k), "tool": t })).collect();
    let msg = |you: &str| {
        control(json!({ "type": "members", "members": list, "you": you, "sfu": me, "host": host, "alert": alert, "rec": rec, "suspects": suspects }))
    };
    if let Some(c) = &g.local {
        let _ = c.tx.try_send(msg(&me));
    }
    for (k, c) in &g.peers {
        let _ = c.tx.try_send(msg(k));
    }
}

/// La sala cambió (permisos, expulsión, otra sala): fuera quien ya no es miembro. Si la llamada va
/// por un relevo, se le pasan los permisos nuevos.
pub fn room_changed() {
    let Some(m) = media() else { return };
    let info = m.docs.room_info();
    let mut changed = false;
    {
        let mut g = lock(m);
        if info.is_none() {
            g.relay = None;
            g.redirect = None;
        }
        let sfu = sfu_me(m, &g).is_some();
        let gone: Vec<String> = g.peers.keys().filter(|k| !sfu || perms(m, &g, k).is_none()).cloned().collect();
        for k in gone {
            if let Some(c) = g.peers.remove(&k) {
                c.close();
                changed = true;
            }
        }
        // Permisos nuevos: se puede volver a avisar si se vuelven a quitar.
        g.denied.clear();
        if let Some((true, me)) = &info
            && g.redirect.is_some()
            && let Some(u) = &g.uplink
        {
            let _ = u.tx.try_send(control(json!({ "type": "relay_members", "members": relay_members(m, me) })));
        } else if (info.is_none() || sfu)
            && let Some(u) = g.uplink.take()
        {
            u.close();
        }
    }
    if changed {
        members_changed(m);
    }
    // Permisos nuevos: si el relevo dejó de ser admin, la llamada vuelve al anfitrión.
    if matches!(info, Some((true, _))) && lock(m).redirect.is_some() {
        relay_check(m, true);
    }
}

/// Estado para Go/CLI: si la ventana está en la llamada y quién más.
pub fn status() -> Value {
    let Some(m) = media() else { return json!({ "active": false }) };
    let g = lock(m);
    json!({
        "active": g.local.is_some(),
        "connected": g.uplink.is_some(),
        "peers": g.peers.keys().collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cifrado_extremo_a_extremo() {
        let (sa, pa) = test_signer();
        let sign = move |m: &[u8]| sa.sign(m).as_ref().to_vec();
        let mut g = Inner { keys: vec![(1, [7u8; 32])], salt: [1, 2, 3, 4], ..Default::default() };
        let audio = [55u8, 10, 20, 30, 40];
        let c = seal(&mut g, "AAAA", AUDIO, &audio, &sign).expect("cifra");
        assert_eq!(c[0], 55 | ENC, "el nivel sigue a la vista (con la marca)");
        assert_eq!(c.len(), audio.len() + E2E_HDR + E2E_TAG + E2E_SIG);
        assert!(!c.windows(4).any(|w| w == [10, 20, 30, 40]), "el contenido no va en claro");
        let signers: HashMap<String, Vec<u8>> = [("AAAA".to_string(), pa.clone())].into();
        let mut r = Inner { keys: vec![(1, [7u8; 32])], signers: signers.clone(), ..Default::default() };
        assert_eq!(open(&mut r, "AAAA", AUDIO, &c).as_deref(), Some(&audio[..]));
        // Repetido, de otro emisor, manipulado, sin cifrar o con otra clave: fuera.
        assert!(open(&mut r, "AAAA", AUDIO, &c).is_none(), "repetición");
        let c2 = seal(&mut g, "AAAA", AUDIO, &audio, &sign).unwrap();
        assert!(open(&mut r, "BBBB", AUDIO, &c2).is_none(), "otro emisor");
        let mut bad = c2.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(open(&mut r, "AAAA", AUDIO, &bad).is_none(), "manipulado");
        let mut lvl = c2.clone();
        lvl[0] = 127 | ENC;
        assert!(open(&mut r, "AAAA", AUDIO, &lvl).is_none(), "el nivel también va autenticado");
        assert!(open(&mut r, "AAAA", AUDIO, &audio).is_none(), "sin cifrar");
        let mut otra = Inner { keys: vec![(1, [8u8; 32])], signers: signers.clone(), ..Default::default() };
        assert!(open(&mut otra, "AAAA", AUDIO, &c2).is_none(), "otra clave");
        assert!(open(&mut r, "AAAA", AUDIO, &c2).is_some());
        // Vídeo: capa y flags a la vista; vacío (cámara apagada) pasa tal cual.
        let v = [1u8, 1, 9, 9, 9];
        let cv = seal(&mut g, "AAAA", VIDEO, &v, &sign).unwrap();
        assert_eq!((cv[0], cv[1]), (1, 1 | ENC));
        assert_eq!(open(&mut r, "AAAA", VIDEO, &cv).as_deref(), Some(&v[..]));
        assert_eq!(seal(&mut g, "AAAA", VIDEO, &[0, 0], &sign).unwrap(), vec![0, 0]);
        assert_eq!(open(&mut r, "AAAA", VIDEO, &[0, 0]).unwrap(), vec![0, 0]);
        // Cambio de clave: la anterior sigue valiendo un rato; sin clave no se manda nada.
        let mut s = Inner::default();
        assert!(seal(&mut s, "AAAA", AUDIO, &audio, &sign).is_none());
    }

    fn test_signer() -> (Arc<ring::signature::Ed25519KeyPair>, Vec<u8>) {
        use ring::signature::KeyPair as _;
        let doc = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let k = ring::signature::Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
        let pk = k.public_key().as_ref().to_vec();
        (Arc::new(k), pk)
    }

    /// Con la clave de la llamada, un participante (o un relevo) podía cifrar como el anfitrión.
    /// Con la firma, no: sólo pasa lo firmado por quien dice ser.
    #[test]
    fn nadie_se_hace_pasar_por_otro_en_la_llamada() {
        let (host_k, host_pk) = test_signer();
        let (evil_k, evil_pk) = test_signer();
        let signers: HashMap<String, Vec<u8>> = [("HOST".to_string(), host_pk), ("MALO".to_string(), evil_pk)].into();
        let audio = [40u8, 1, 2, 3, 4, 5];
        // El malo conoce la clave de la llamada y cifra diciendo ser HOST, firmando con lo suyo.
        let mut evil = Inner { keys: vec![(1, [7u8; 32])], salt: [9, 9, 9, 9], ..Default::default() };
        let ek = evil_k.clone();
        let forged = seal(&mut evil, "HOST", AUDIO, &audio, &move |m| ek.sign(m).as_ref().to_vec()).unwrap();
        let mut rx = Inner { keys: vec![(1, [7u8; 32])], signers: signers.clone(), ..Default::default() };
        assert!(open(&mut rx, "HOST", AUDIO, &forged).is_none(), "suplantación del anfitrión");
        // Un relevo que cambia la etiqueta de un paquete legítimo del malo a HOST: tampoco.
        let mut evil2 = Inner { keys: vec![(1, [7u8; 32])], salt: [8, 8, 8, 8], ..Default::default() };
        let ek2 = evil_k.clone();
        let legit_evil = seal(&mut evil2, "MALO", AUDIO, &audio, &move |m| ek2.sign(m).as_ref().to_vec()).unwrap();
        assert!(open(&mut rx, "HOST", AUDIO, &legit_evil).is_none(), "reetiquetado");
        assert!(open(&mut rx, "MALO", AUDIO, &legit_evil).is_some(), "lo suyo, como suyo, sí");
        // El anfitrión de verdad pasa; alguien sin clave pública conocida, no.
        let mut host = Inner { keys: vec![(1, [7u8; 32])], salt: [1, 1, 1, 1], ..Default::default() };
        let hk = host_k.clone();
        let real = seal(&mut host, "HOST", AUDIO, &audio, &move |m| hk.sign(m).as_ref().to_vec()).unwrap();
        assert_eq!(open(&mut rx, "HOST", AUDIO, &real).as_deref(), Some(&audio[..]));
        let mut nobody = Inner { keys: vec![(1, [7u8; 32])], ..Default::default() };
        assert!(open(&mut nobody, "HOST", AUDIO, &real).is_none(), "sin tabla de firmas no se acepta");
    }

    #[test]
    fn sfu_top_speakers_y_last_n() {
        let mut g = Inner::default();
        // 5 personas hablan a la vez: sólo pasan las 3 más fuertes.
        for (who, l) in [("a", 90), ("b", 80), ("c", 70), ("d", 60)] {
            assert!(g.audio_passes(who, l) || who == "d");
        }
        assert!(!g.audio_passes("e", 30), "la quinta voz, más baja, no se reenvía");
        assert!(g.audio_passes("f", 100), "una voz más fuerte entra");
        // last-N: con pocos emisores pasa todo; con muchos, sólo los que hablaron hace poco.
        assert!(g.video_passes("zzz", 4));
        assert!(g.video_passes("a", 20));
        assert!(!g.video_passes("nunca-hablo", 20));
        // Capas: alta sólo a quien la pidió; baja al resto; "cámara apagada" a todos.
        g.high.insert("R".into(), ["A".to_string()].into());
        assert!(wants_layer(&g, "R", "A", 1, false) && !wants_layer(&g, "R", "A", 0, false));
        assert!(wants_layer(&g, "R", "B", 0, false) && !wants_layer(&g, "R", "B", 1, false));
        assert!(wants_layer(&g, "R", "B", 1, true));
        assert!(wants_layer(&g, "R", "B", 2, false), "la pantalla compartida va a todos");
        // Quien no mira la llamada no recibe vídeo (sí el aviso de cámara apagada).
        g.video_off.insert("R".into());
        assert!(!wants_layer(&g, "R", "A", 1, false) && !wants_layer(&g, "R", "B", 2, false) && wants_layer(&g, "R", "B", 0, true));
        g.video_off.clear();
        // Red saturada: nivel 1 sin alta (pasa a la baja), nivel 2 sin vídeo.
        g.congested.insert("R".into(), (1, std::time::Instant::now()));
        assert!(!wants_layer(&g, "R", "A", 1, false) && wants_layer(&g, "R", "A", 0, false));
        g.congested.insert("R".into(), (2, std::time::Instant::now()));
        assert!(!wants_layer(&g, "R", "A", 0, false));
        g.congested.clear();
        // Capas por emisor: A sólo hace falta en alta (R la pidió); con otro receptor, también baja;
        // sin receptores que miren, nada.
        let people = vec!["A".to_string(), "R".to_string()];
        assert_eq!(needed_layers(&g, "A", &people), [false, true, true]);
        let people3 = vec!["A".to_string(), "R".to_string(), "S".to_string()];
        assert_eq!(needed_layers(&g, "A", &people3), [true, true, true]);
        g.video_off.extend(["R".to_string(), "S".to_string()]);
        assert_eq!(needed_layers(&g, "A", &people3), [false, false, false]);
    }

    #[test]
    fn relevo_puntuacion() {
        assert!(score((8, false)) > score((4, false)) && score((4, false)) > score((4, true)));
    }

    #[tokio::test]
    async fn formato_ida_y_vuelta() {
        let f = encode(VIDEO, "ABC", &[1, 2, 3]);
        let mut r = std::io::Cursor::new(f);
        let (k, from, p) = read_packet(&mut r).await.unwrap();
        assert_eq!((k, from.as_str(), p.as_slice()), (VIDEO, "ABC", &[1u8, 2, 3][..]));
        // Tamaños absurdos: error, sin reservar memoria
        let mut bad = std::io::Cursor::new(vec![0xff, 0xff, 0xff, 0xff, 1, 0]);
        assert!(read_packet(&mut bad).await.is_err());
        let mut bad = std::io::Cursor::new(vec![0, 0, 0, 3, 1, 9, 0]);
        assert!(read_packet(&mut bad).await.is_err());
    }
}
