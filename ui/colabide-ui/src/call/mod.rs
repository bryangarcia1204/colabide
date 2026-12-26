//! Llamadas (Fase 8) en la ventana: capturar, codificar, enviar, recibir, decodificar y mostrar.
//!
//! Hilos: audio (cpal, en audio.rs), micro (procesado + Opus), cámara (V4L2 + dos VP8: simulcast),
//! y lector (decodifica lo que llega por media.sock). La ventana sólo mira el estado compartido
//! cada 100 ms (tick) y pinta: nada pesado en el hilo de la UI.
//!
//! Como en Meet/Zoom: vista en cuadrícula (o uno fijado en grande), quien habla resaltado, alta
//! calidad sólo de quien se ve en grande (o de todos si son pocos) y miniaturas en baja; se piden
//! cuadros clave al cambiar de capa o si se pierde uno.

pub mod audio;
pub mod camera;
pub mod convert;
pub mod opus;
pub mod record;
pub mod screen;
pub mod watch;
pub mod vpx;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedPixelBuffer, VecModel};

use crate::{CallTile, MainWindow};

const AUDIO: u8 = 1;
const VIDEO: u8 = 2;
const CONTROL: u8 = 9;
/// Clave de mi propio vídeo (vista previa).
const ME: &str = "";
/// Sufijo de la pantalla compartida de alguien (su propia ficha).
const SCREEN: &str = "#pantalla";
const CAM_W: u32 = 640;
const CAM_H: u32 = 480;
const FPS: u32 = 15;
/// Tasas para equipos de desarrollo (antes 600/120/32): una cara a 640×480 se ve bien a ~380 kb/s,
/// la miniatura (160×120 a 7,5 fps) a ~50 kb/s y la voz en Opus a 24 kb/s.
const HIGH_KBPS: u32 = 380;
const LOW_KBPS: u32 = 50;
const AUDIO_BPS: i32 = 24_000;
/// La capa baja es 1/4 (160×120): suficiente para miniaturas.
const LOW_FACTOR: usize = 4;
const VOICE_LEVEL: u8 = 20;
const SPEAKING: Duration = Duration::from_millis(500);
/// Si somos pocos, todos en alta (las miniaturas son grandes).
const ALL_HIGH_UNTIL: usize = 3;

#[derive(Clone, Default, PartialEq)]
struct Member {
    id: String,
    alias: String,
    mic: bool,
    cam: bool,
}

#[derive(Default)]
struct Shared {
    me: String,
    members: Vec<Member>,
    /// RGB del último cuadro de cada uno (ME = el mío).
    frames: HashMap<String, (u32, u32, Vec<u8>)>,
    spoke: HashMap<String, Instant>,
    status: String,
    /// Quién reenvía la llamada y quién es el anfitrión (si difieren, va por un relevo).
    sfu: String,
    host: String,
    ended: bool,
    dirty: bool,
    /// Grabación según el SFU (null = ninguna) y grabadores externos detectados en la llamada.
    rec: Value,
    suspects: Value,
    /// Aviso del anfitrión (p. ej. relevo detenido por saltarse las reglas).
    alert: String,
}

/// Lo que recibo de alguien. Vídeo por capa (baja, alta, pantalla): paquetes, bytes, cuadros
/// decodificados y paquetes que no se pudieron decodificar por falta de un cuadro clave.
#[derive(Default)]
struct PeerStats {
    audio: u64,
    audio_bytes: u64,
    level: u8,
    peak: u8,
    video: [[u64; 4]; 3],
    keyframes_asked: u64,
}

/// Contadores para el socket de depuración (`call-debug.sock`, `colabide call stats`).
#[derive(Default)]
struct Stats {
    started: Option<Instant>,
    mic_frames: u64,
    mic_voice_frames: u64,
    mic_muted_frames: u64,
    mic_level: u8,
    mic_peak: u8,
    audio_sent: u64,
    audio_bytes: u64,
    audio_silent: u64,
    bytes_sent: u64,
    send_errors: u64,
    cam_size: (usize, usize),
    cam_error: String,
    cam_frames: u64,
    cam_skipped: u64,
    cam_alone: u64,
    cam_not_needed: u64,
    screen_unchanged: u64,
    screen_not_needed: u64,
    screen_frames: u64,
    /// Por capa: paquetes, cuadros clave, bytes.
    enc: [[u64; 3]; 3],
    keyframes_requested: [u64; 3],
    recv: HashMap<String, PeerStats>,
    control: HashMap<String, u64>,
    sfu: Value,
}

struct Engine {
    stats: Mutex<Stats>,
    shared: Mutex<Shared>,
    writer: Mutex<UnixStream>,
    stop: AtomicBool,
    mic: AtomicBool,
    cam: AtomicBool,
    screen: AtomicBool,
    /// Petición de cuadro clave por capa (0 baja, 1 alta, 2 pantalla).
    kf: [AtomicBool; 3],
    /// ¿Se está mirando la pestaña LLAMADA? (si no, sólo voz)
    viewing: AtomicBool,
    /// Conexión nueva con el SFU (al entrar, al reconectar o al pasar a un relevo): hay que volver
    /// a decirle qué se quiere ver, porque lo que se mandó antes pudo perderse o lo tenía otro.
    resub: AtomicBool,
    /// Capas que alguien recibe ahora (lo dice el SFU); las demás ni se codifican ni se suben.
    want: [AtomicBool; 3],
    mixer: Arc<Mutex<audio::Mixer>>,
    /// Grabación en curso (sólo si la pedí yo y todos dijeron que sí) y si ahora se escribe.
    rec: Mutex<Option<record::Recorder>>,
    rec_on: AtomicBool,
}

fn dbg(msg: impl FnOnce() -> String) {
    if crate::pruebas::var("COLABIDE_CALL_DEBUG").is_ok() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        eprintln!("llamada {}.{:03}: {}", t.as_secs() % 100, t.subsec_millis(), msg());
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Engine {
    fn send(&self, kind: u8, payload: &[u8]) -> bool {
        let mut v = Vec::with_capacity(6 + payload.len());
        v.extend_from_slice(&((2 + payload.len()) as u32).to_be_bytes());
        v.push(kind);
        v.push(0);
        v.extend_from_slice(payload);
        // Mi pantalla compartida, a la grabación (tal cual, sin volver a codificar).
        if kind == VIDEO && payload.len() > 2 && payload[0] == 2 && self.rec_on.load(Ordering::Relaxed)
            && let Some(r) = lock(&self.rec).as_mut()
        {
            r.video(ME, "mi-pantalla", &payload[2..]);
        }
        let ok = lock(&self.writer).write_all(&v).is_ok();
        let mut s = lock(&self.stats);
        if ok {
            s.bytes_sent += v.len() as u64;
        } else {
            s.send_errors += 1;
        }
        ok
    }

    fn control(&self, v: Value) {
        self.send(CONTROL, v.to_string().as_bytes());
    }

    fn state(&self) {
        self.control(json!({ "type": "state", "mic": self.mic.load(Ordering::Relaxed), "cam": self.cam.load(Ordering::Relaxed) }));
    }

    fn status(&self, s: impl Into<String>) {
        let mut sh = lock(&self.shared);
        sh.status = s.into();
        sh.dirty = true;
    }
}

fn read_packet(r: &mut impl Read) -> std::io::Result<(u8, String, Vec<u8>)> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if !(2..=512 * 1024).contains(&len) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "paquete inválido"));
    }
    let mut b = vec![0u8; len];
    r.read_exact(&mut b)?;
    let fl = (b[1] as usize).min(len - 2);
    Ok((b[0], String::from_utf8_lossy(&b[2..2 + fl]).into_owned(), b[2 + fl..].to_vec()))
}

// ---------------- hilos ----------------

fn reader_loop(eng: Arc<Engine>, mut s: UnixStream) {
    let mut adec: HashMap<String, opus::Decoder> = HashMap::new();
    let mut vdec: HashMap<(String, u8), vpx::Decoder> = HashMap::new();
    let mut asked: HashMap<(String, u8), Instant> = HashMap::new();
    let mut rgb = Vec::new();
    // Número corto del remitente (lo pone el SFU) → huella; viene en la lista de miembros.
    let mut sids: HashMap<String, String> = HashMap::new();
    while let Ok((kind, from, p)) = read_packet(&mut s) {
        let from = if kind == CONTROL { from } else { sids.get(&from).cloned().unwrap_or(from) };
        match kind {
            AUDIO if p.len() > 1 => {
                if !adec.contains_key(&from) {
                    match opus::Decoder::new() {
                        Ok(d) => {
                            adec.insert(from.clone(), d);
                        }
                        Err(_) => continue,
                    }
                }
                {
                    let mut s = lock(&eng.stats);
                    let r = s.recv.entry(from.clone()).or_default();
                    r.audio += 1;
                    r.audio_bytes += p.len() as u64;
                    r.level = p[0];
                    r.peak = r.peak.max(p[0]);
                }
                let pcm = adec.get_mut(&from).map(|d| d.decode(&p[1..])).unwrap_or_default();
                lock(&eng.mixer).push(&from, &pcm);
                if p[0] >= VOICE_LEVEL {
                    lock(&eng.shared).spoke.insert(from, Instant::now());
                }
            }
            VIDEO if p.len() <= 2 => {
                // Cámara apagada (o dejó de compartir pantalla: capa 2).
                let screen = p.first() == Some(&2);
                vdec.retain(|(f, l), _| *f != from || (*l == 2) != screen);
                let mut sh = lock(&eng.shared);
                sh.frames.remove(&if screen { format!("{from}{SCREEN}") } else { from });
                sh.dirty = true;
            }
            VIDEO => {
                let layer = p[0].min(2);
                if layer == 2 && eng.rec_on.load(Ordering::Relaxed) {
                    let label = lock(&eng.shared).members.iter().find(|m| m.id == from).map(|m| m.alias.clone()).unwrap_or_default();
                    if let Some(r) = lock(&eng.rec).as_mut() {
                        r.video(&from, &label, &p[2..]);
                    }
                }
                {
                    let mut s = lock(&eng.stats);
                    let v = &mut s.recv.entry(from.clone()).or_default().video[layer as usize];
                    v[0] += 1;
                    v[1] += p.len() as u64;
                }
                let k = (from.clone(), layer);
                if !vdec.contains_key(&k) {
                    // La otra capa de cámara ya no sirve (el anfitrión cambió cuál nos manda).
                    if layer < 2 {
                        vdec.retain(|(f, l), _| *f != from || *l == 2);
                    }
                    match vpx::Decoder::new() {
                        Ok(d) => {
                            vdec.insert(k.clone(), d);
                        }
                        Err(_) => continue,
                    }
                }
                let Some(dec) = vdec.get_mut(&k) else { continue };
                match dec.decode(&p[2..]) {
                    vpx::Decoded::Frame(i420, w, h) => {
                        lock(&eng.stats).recv.entry(from.clone()).or_default().video[layer as usize][2] += 1;
                        convert::i420_to_rgb(i420, w as usize, h as usize, &mut rgb);
                        let key = if layer == 2 { format!("{from}{SCREEN}") } else { from };
                        let mut sh = lock(&eng.shared);
                        sh.frames.insert(key, (w, h, rgb.clone()));
                        sh.dirty = true;
                    }
                    vpx::Decoded::NeedKey => {
                        let now = Instant::now();
                        let ask = asked.get(&k).is_none_or(|t| now.duration_since(*t) > Duration::from_secs(1));
                        {
                            let mut s = lock(&eng.stats);
                            let r = s.recv.entry(from.clone()).or_default();
                            r.video[layer as usize][3] += 1;
                            r.keyframes_asked += ask as u64;
                        }
                        if ask {
                            asked.insert(k, now);
                            eng.control(json!({ "type": "keyframe", "to": from, "layer": layer }));
                        }
                    }
                    vpx::Decoded::Nothing => {}
                }
            }
            CONTROL => {
                let Ok(v) = serde_json::from_slice::<Value>(&p) else { continue };
                *lock(&eng.stats).control.entry(v["type"].as_str().unwrap_or("?").to_string()).or_default() += 1;
                match v["type"].as_str() {
                    Some("stats") => lock(&eng.stats).sfu = v,
                    Some("members") => {
                        let list: Vec<Member> = v["members"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|m| Member {
                                id: m["id"].as_str().unwrap_or_default().to_string(),
                                alias: m["alias"].as_str().unwrap_or_default().to_string(),
                                mic: m["mic"].as_bool().unwrap_or(false),
                                cam: m["cam"].as_bool().unwrap_or(false),
                            })
                            .collect();
                        sids = v["members"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|m| Some((m["sid"].as_str()?.to_string(), m["id"].as_str()?.to_string())))
                            .collect();
                        let ids: HashSet<&str> = list.iter().map(|m| m.id.as_str()).collect();
                        let mut sh = lock(&eng.shared);
                        let new_people = list.iter().any(|m| !sh.members.iter().any(|o| o.id == m.id));
                        sh.frames.retain(|k, _| k == ME || k == SCREEN || ids.contains(k.trim_end_matches(SCREEN)));
                        let gone: Vec<String> = sh.members.iter().filter(|m| !ids.contains(m.id.as_str())).map(|m| m.id.clone()).collect();
                        for g in &gone {
                            lock(&eng.mixer).remove(g);
                            adec.remove(g);
                            vdec.retain(|(f, _), _| f != g);
                        }
                        sh.rec = v["rec"].clone();
                        sh.suspects = v["suspects"].clone();
                        sh.alert = v["alert"].as_str().unwrap_or_default().to_string();
                        sh.me = v["you"].as_str().unwrap_or_default().to_string();
                        sh.sfu = v["sfu"].as_str().unwrap_or_default().to_string();
                        sh.host = v["host"].as_str().unwrap_or_default().to_string();
                        dbg(|| format!("yo={} miembros={:?}", &sh.me[..8.min(sh.me.len())], list.iter().map(|m| &m.id[..8.min(m.id.len())]).collect::<Vec<_>>()));
                        sh.members = list;
                        sh.dirty = true;
                        if sh.status.starts_with("Conectando") {
                            sh.status.clear();
                        }
                        drop(sh);
                        if new_people {
                            // Quien llega necesita un cuadro clave para empezar a ver.
                            for k in &eng.kf {
                                k.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    Some("layers") => {
                        let w = [v["low"] == true, v["high"] == true, v["screen"] == true];
                        dbg(|| format!("capas pedidas: {w:?}"));
                        for (i, on) in w.into_iter().enumerate() {
                            // Una capa que vuelve a hacer falta empieza con un cuadro clave.
                            if on && !eng.want[i].swap(on, Ordering::Relaxed) {
                                eng.kf[i].store(true, Ordering::Relaxed);
                            }
                            eng.want[i].store(on, Ordering::Relaxed);
                        }
                    }
                    Some("keyframe") => {
                        let l = v["layer"].as_u64().unwrap_or(0).min(2) as usize;
                        lock(&eng.stats).keyframes_requested[l] += 1;
                        eng.kf[l].store(true, Ordering::Relaxed);
                    }
                    Some("denied") => {
                        if v["kind"] == "audio" {
                            eng.mic.store(false, Ordering::Relaxed);
                            eng.status("El anfitrión no te ha dado permiso para hablar.");
                        } else {
                            eng.cam.store(false, Ordering::Relaxed);
                            eng.status("El anfitrión no te ha dado permiso de vídeo.");
                        }
                        eng.state();
                    }
                    Some("error") => eng.status(v["error"].as_str().unwrap_or("error en la llamada").to_string()),
                    Some("relay_alert") => eng.status(v["reason"].as_str().unwrap_or_default().to_string()),
                    Some("connected") => {
                        eng.status("");
                        eng.state();
                        eng.resub.store(true, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if !eng.stop.load(Ordering::Relaxed) {
        let mut sh = lock(&eng.shared);
        sh.status = "Se cortó la llamada (¿se cerró el servicio?).".into();
        sh.ended = true;
        sh.dirty = true;
    }
}

/// La cámara real o, para pruebas y demos sin cámara, barras de color que se mueven
/// (COLABIDE_CALL_FAKE_CAM=1). Las dos dan YUYV y pasan por el mismo camino.
enum Source {
    Real(camera::Camera),
    Fake { n: usize, buf: Vec<u8> },
}

impl Source {
    fn dims(&self) -> (usize, usize, usize) {
        match self {
            Source::Real(c) => (c.w, c.h, c.stride),
            Source::Fake { .. } => (CAM_W as usize, CAM_H as usize, CAM_W as usize * 2),
        }
    }

    fn next(&mut self) -> Result<&[u8], String> {
        match self {
            Source::Real(c) => c.next(),
            Source::Fake { n, buf } => {
                std::thread::sleep(Duration::from_millis(1000 / FPS as u64));
                *n += 1;
                let (w, h) = (CAM_W as usize, CAM_H as usize);
                // Barras (Y, U, V) desplazándose; una franja blanca baja por la imagen.
                const BARS: [(u8, u8, u8); 6] = [(180, 128, 128), (162, 44, 142), (131, 156, 44), (112, 72, 58), (84, 184, 198), (65, 100, 212)];
                buf.resize(w * h * 2, 0);
                let band = (*n * 8) % h;
                for y in 0..h {
                    for x in (0..w).step_by(2) {
                        let (yy, u, v) = if y.abs_diff(band) < 12 { (235, 128, 128) } else { BARS[((x + *n * 6) / (w / 6)) % 6] };
                        let o = y * w * 2 + x * 2;
                        buf[o..o + 4].copy_from_slice(&[yy, u, yy, v]);
                    }
                }
                Ok(buf)
            }
        }
    }
}

/// ¿Toca un cuadro clave en esta capa? Lo piden los demás, pero como mucho uno por segundo (cada
/// uno pesa como 10-20 cuadros normales; con mucha gente entrando y saliendo se dispararían).
fn take_keyframe(eng: &Engine, layer: usize, last: &mut [Instant; 3]) -> bool {
    if eng.kf[layer].load(Ordering::Relaxed) && last[layer].elapsed() >= Duration::from_secs(1) {
        eng.kf[layer].store(false, Ordering::Relaxed);
        last[layer] = Instant::now();
        return true;
    }
    false
}

fn camera_loop(eng: Arc<Engine>) {
    let src = if crate::pruebas::var("COLABIDE_CALL_FAKE_CAM").is_ok() {
        Ok(Source::Fake { n: 0, buf: Vec::new() })
    } else {
        camera::Camera::open(0, CAM_W, CAM_H, FPS).map(Source::Real)
    };
    let mut cam = match src {
        Ok(c) => c,
        Err(e) => {
            lock(&eng.stats).cam_error = e.clone();
            eng.cam.store(false, Ordering::Relaxed);
            eng.status(e);
            eng.state();
            return;
        }
    };
    let (w, h, stride) = cam.dims();
    lock(&eng.stats).cam_size = (w, h);
    let encs = vpx::Encoder::new(w as u32, h as u32, FPS, HIGH_KBPS).and_then(|hi| {
        vpx::Encoder::new((w / LOW_FACTOR / 2 * 2) as u32, (h / LOW_FACTOR / 2 * 2) as u32, FPS / 2, LOW_KBPS).map(|lo| (hi, lo))
    });
    let (mut hi, mut lo) = match encs {
        Ok(e) => e,
        Err(e) => {
            eng.cam.store(false, Ordering::Relaxed);
            eng.status(e);
            eng.state();
            return;
        }
    };
    let gap = Duration::from_millis(1000 / FPS as u64 * 9 / 10);
    let mut last = Instant::now() - gap * 2;
    let (mut i420, mut small, mut rgb) = (Vec::new(), Vec::new(), Vec::new());
    let mut n_frame = 0u64;
    let mut last_kf = [Instant::now() - Duration::from_secs(2); 3];
    while eng.cam.load(Ordering::Relaxed) && !eng.stop.load(Ordering::Relaxed) {
        let buf = match cam.next() {
            Ok(b) => b,
            Err(e) => {
                lock(&eng.stats).cam_error = e.clone();
                eng.status(e);
                break;
            }
        };
        // La cámara puede ir a 30 fps aunque se le pidan 15: se saltan cuadros.
        if last.elapsed() < gap {
            lock(&eng.stats).cam_skipped += 1;
            continue;
        }
        lock(&eng.stats).cam_frames += 1;
        last = Instant::now();
        convert::yuyv_to_i420(buf, w, h, stride, &mut i420);
        // Mi vista previa sólo si se está mirando la llamada (convertir a RGB cuesta CPU).
        let viewing = eng.viewing.load(Ordering::Relaxed);
        if viewing {
            convert::i420_to_rgb(&i420, w, h, &mut rgb);
        }
        let alone = {
            let mut sh = lock(&eng.shared);
            if viewing {
                sh.frames.insert(ME.into(), (w as u32, h as u32, rgb.clone()));
                sh.dirty = true;
            }
            sh.members.len() <= 1
        };
        if alone {
            lock(&eng.stats).cam_alone += 1;
            continue; // nadie que lo vea: no se gasta CPU en codificar
        }
        // Sólo las capas que alguien recibe; la miniatura, a la mitad de cuadros por segundo.
        n_frame += 1;
        let want_hi = eng.want[1].load(Ordering::Relaxed);
        let want_lo = eng.want[0].load(Ordering::Relaxed) && n_frame % 2 == 0;
        if !want_hi && !want_lo {
            lock(&eng.stats).cam_not_needed += 1;
            continue;
        }
        if want_lo {
            convert::i420_shrink(&i420, w, h, LOW_FACTOR, &mut small);
        }
        for (layer, enc, img) in [(1u8, &mut hi, &mut i420), (0u8, &mut lo, &mut small)] {
            if (layer == 1 && !want_hi) || (layer == 0 && !want_lo) {
                continue;
            }
            for (data, key) in enc.encode(img, take_keyframe(&eng, layer as usize, &mut last_kf)) {
                {
                    let mut s = lock(&eng.stats);
                    let e = &mut s.enc[layer as usize];
                    e[0] += 1;
                    e[1] += key as u64;
                    e[2] += data.len() as u64;
                }
                let mut p = Vec::with_capacity(2 + data.len());
                p.push(layer);
                p.push(key as u8);
                p.extend_from_slice(&data);
                eng.send(VIDEO, &p);
            }
        }
    }
    eng.send(VIDEO, &[0, 0]);
    let mut sh = lock(&eng.shared);
    sh.frames.remove(ME);
    sh.dirty = true;
}

/// Pantalla de prueba (COLABIDE_CALL_FAKE_SCREEN=1): "líneas de código" que se desplazan.
fn fake_screen(n: usize, buf: &mut Vec<u8>) {
    let (w, h) = (screen::W, screen::H);
    buf.resize(w * h * 3 / 2, 128);
    for y in 0..h {
        let line = (y + n * 4) / 18;
        let len = 200 + (line * 37 % 700);
        for x in 0..w {
            let text = y % 18 > 4 && y % 18 < 13 && x > 60 && x < 60 + len && (x / 7) % 6 != 0;
            buf[y * w + x] = if text { 200 } else if x < 48 { 40 } else { 30 };
        }
    }
}

fn screen_loop(eng: Arc<Engine>) {
    let fake = crate::pruebas::var("COLABIDE_CALL_FAKE_SCREEN").is_ok();
    // "quieta": como un editor de código, sólo cambia cada 5 s.
    let still = crate::pruebas::var("COLABIDE_CALL_FAKE_SCREEN").is_ok_and(|v| v == "quieta");
    let mut src = if fake {
        None
    } else {
        match screen::open() {
            Ok(s) => Some(s),
            Err(e) => {
                eng.screen.store(false, Ordering::Relaxed);
                eng.status(if e == "cancelado" { String::new() } else { format!("No se pudo compartir la pantalla: {e}") });
                return;
            }
        }
    };
    let mut enc = match vpx::Encoder::screen(screen::W as u32, screen::H as u32, screen::FPS, screen::KBPS) {
        Ok(e) => e,
        Err(e) => {
            eng.screen.store(false, Ordering::Relaxed);
            eng.status(e);
            return;
        }
    };
    let (mut fake_buf, mut small, mut rgb, mut n) = (Vec::new(), Vec::new(), Vec::new(), 0usize);
    let mut prev: Vec<u8> = Vec::new();
    let mut last_kf = [Instant::now() - Duration::from_secs(2); 3];
    eng.kf[2].store(true, Ordering::Relaxed);
    while eng.screen.load(Ordering::Relaxed) && !eng.stop.load(Ordering::Relaxed) {
        let frame: &mut [u8] = match src.as_mut() {
            Some(s) => match s.next() {
                Ok(f) => f,
                Err(e) => {
                    eng.status(e);
                    break;
                }
            },
            None => {
                std::thread::sleep(Duration::from_millis(1000 / screen::FPS as u64));
                n += 1;
                fake_screen(if still { n / (screen::FPS as usize * 5) } else { n }, &mut fake_buf);
                &mut fake_buf
            }
        };
        lock(&eng.stats).screen_frames += 1;
        // Código en pantalla: casi siempre igual. Sin cambios (y sin pedir clave), no se codifica ni
        // se envía nada; quien recibe sigue viendo el último cuadro.
        let key = eng.kf[2].load(Ordering::Relaxed) && last_kf[2].elapsed() >= Duration::from_secs(1);
        if !key && *frame == prev[..] {
            lock(&eng.stats).screen_unchanged += 1;
            continue;
        }
        if !eng.want[2].load(Ordering::Relaxed) {
            lock(&eng.stats).screen_not_needed += 1;
            prev.clear();
            continue;
        }
        prev.clear();
        prev.extend_from_slice(frame);
        // Mi vista previa, a la mitad (basta para saber qué se ve).
        if eng.viewing.load(Ordering::Relaxed) {
            let (pw, ph) = convert::i420_shrink(frame, screen::W, screen::H, 2, &mut small);
            convert::i420_to_rgb(&small, pw, ph, &mut rgb);
            let mut sh = lock(&eng.shared);
            sh.frames.insert(SCREEN.into(), (pw as u32, ph as u32, rgb.clone()));
            sh.dirty = true;
        }
        for (data, key) in enc.encode(frame, take_keyframe(&eng, 2, &mut last_kf)) {
            {
                let mut s = lock(&eng.stats);
                s.enc[2][0] += 1;
                s.enc[2][1] += key as u64;
                s.enc[2][2] += data.len() as u64;
            }
            let mut p = Vec::with_capacity(2 + data.len());
            p.push(2);
            p.push(key as u8);
            p.extend_from_slice(&data);
            eng.send(VIDEO, &p);
        }
    }
    eng.screen.store(false, Ordering::Relaxed);
    eng.send(VIDEO, &[2, 0]);
    let mut sh = lock(&eng.shared);
    sh.frames.remove(SCREEN);
    sh.dirty = true;
}

// ---------------- depuración ----------------

/// La llamada en curso, para el socket de depuración.
static DEBUG_ENGINE: Mutex<Option<std::sync::Weak<Engine>>> = Mutex::new(None);
static DEBUG_SERVER: std::sync::Once = std::sync::Once::new();

/// `~/.colabide/<instancia>/call-debug.sock` (sólo para mi usuario): cada conexión recibe un JSON
/// con lo que pasa en la llamada (micro, altavoz, mezclador, cámara, red y el SFU). Sin imágenes.
/// Lo lee `colabide call stats`.
fn debug_server(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("call-debug.sock");
    let _ = std::fs::remove_file(&path);
    let Ok(l) = std::os::unix::net::UnixListener::bind(&path) else { return };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let _ = std::thread::Builder::new().name("llamada-depurar".into()).spawn(move || {
        for mut c in l.incoming().flatten() {
            // Una línea opcional: "stats" (por defecto) o "relay auto|off|<huella>".
            let _ = c.set_read_timeout(Some(Duration::from_millis(300)));
            let mut line = String::new();
            let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(&mut c), &mut line);
            let eng = lock(&DEBUG_ENGINE).as_ref().and_then(|w| w.upgrade());
            let out = match eng {
                Some(e) if !e.stop.load(Ordering::Relaxed) && line.trim().starts_with("relay ") => {
                    let pick = line.trim()["relay ".len()..].trim().to_string();
                    e.control(json!({ "type": "relay_choose", "pick": pick }));
                    json!({ "ok": true, "relay": pick })
                }
                Some(e) if !e.stop.load(Ordering::Relaxed) => {
                    // Lo del SFU llega por el canal de la llamada; se espera un momento.
                    e.control(json!({ "type": "stats" }));
                    std::thread::sleep(Duration::from_millis(300));
                    stats_json(&e)
                }
                _ => json!({ "active": false, "note": "no hay ninguna llamada en curso en esta ventana" }),
            };
            let _ = c.write_all(serde_json::to_string_pretty(&out).unwrap_or_default().as_bytes());
            let _ = c.write_all(b"\n");
        }
    });
}

fn stats_json(e: &Engine) -> Value {
    let short = |k: &str| -> String { if k.is_empty() { "yo".into() } else { k.chars().take(8).collect() } };
    let mixer = lock(&e.mixer).report();
    let (me, members, status) = {
        let sh = lock(&e.shared);
        let m: Vec<Value> = sh.members.iter().map(|m| json!({ "id": short(&m.id), "alias": m.alias, "mic": m.mic, "cam": m.cam })).collect();
        (short(&sh.me), m, sh.status.clone())
    };
    let (mut mic, speaker) = audio::stats::report();
    let mut s = lock(&e.stats);
    let layer = |v: &[u64; 3]| json!({ "packets": v[0], "keyframes": v[1], "bytes": v[2] });
    if let Some(o) = mic.as_object_mut() {
        o.insert("on".into(), json!(e.mic.load(Ordering::Relaxed)));
        o.insert("voice_processing".into(), json!(audio::VOICE_PROCESSING));
        o.insert("frames_20ms".into(), json!(s.mic_frames));
        o.insert("frames_with_voice".into(), json!(s.mic_voice_frames));
        o.insert("frames_while_muted".into(), json!(s.mic_muted_frames));
        o.insert("level_after_processing".into(), json!(s.mic_level));
        o.insert("peak_after_processing".into(), json!(s.mic_peak));
        o.insert("packets_sent".into(), json!(s.audio_sent));
        o.insert("bytes_sent".into(), json!(s.audio_bytes));
        o.insert("silent_packets".into(), json!(s.audio_silent));
    }
    s.mic_peak = 0;
    let names = ["low", "high", "screen"];
    let recv: serde_json::Map<String, Value> = s
        .recv
        .iter_mut()
        .map(|(k, r)| {
            let peak = std::mem::take(&mut r.peak);
            let video: serde_json::Map<String, Value> = (0..3)
                .filter(|&i| r.video[i][0] > 0)
                .map(|i| {
                    let v = r.video[i];
                    (names[i].to_string(), json!({ "packets": v[0], "bytes": v[1], "frames_decoded": v[2], "waiting_keyframe": v[3] }))
                })
                .collect();
            (short(k), json!({ "audio_packets": r.audio, "audio_bytes": r.audio_bytes, "level": r.level, "peak": peak, "video": video, "keyframes_asked": r.keyframes_asked }))
        })
        .collect();
    json!({
        "active": true,
        "seconds": s.started.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
        "me": me,
        "status": status,
        "members": members,
        "mic": mic,
        "speaker": speaker,
        "mixer": mixer,
        "camera": {
            "on": e.cam.load(Ordering::Relaxed),
            "size": [s.cam_size.0, s.cam_size.1],
            "error": s.cam_error,
            "frames_captured": s.cam_frames,
            "frames_skipped_over_fps": s.cam_skipped,
            "frames_not_encoded_alone": s.cam_alone,
            "frames_not_encoded_nobody_needs": s.cam_not_needed,
            "layers_wanted_by_sfu": { "low": e.want[0].load(Ordering::Relaxed), "high": e.want[1].load(Ordering::Relaxed), "screen": e.want[2].load(Ordering::Relaxed) },
            "high": layer(&s.enc[1]),
            "low": layer(&s.enc[0]),
            "keyframes_requested_by_others": { "low": s.keyframes_requested[0], "high": s.keyframes_requested[1], "screen": s.keyframes_requested[2] },
        },
        "screen": { "on": e.screen.load(Ordering::Relaxed), "frames": s.screen_frames, "unchanged_not_sent": s.screen_unchanged, "nobody_watching": s.screen_not_needed, "encoded": layer(&s.enc[2]) },
        "watching_call": e.viewing.load(Ordering::Relaxed),
        "sfu_is": short(&lock(&e.shared).sfu.clone()),
        "network": { "bytes_sent": s.bytes_sent, "send_errors": s.send_errors, "control_received": s.control },
        "received": recv,
        "sfu": s.sfu,
    })
}

// ---------------- la ventana ----------------

struct Call {
    eng: Arc<Engine>,
    _audio: Option<audio::Audio>,
    camera: Option<JoinHandle<()>>,
    screen: Option<JoinHandle<()>>,
    /// Pantallas compartidas ya vistas (para fijar en grande la nueva, como Meet).
    screens_seen: HashSet<String>,
    /// Quien habla según la suscripción (con margen para no cambiar a cada momento).
    speaker: (Option<String>, Instant),
    _timer: slint::Timer,
    tiles: Rc<VecModel<CallTile>>,
    rest: Rc<VecModel<CallTile>>,
    pinned: Option<String>,
    subscribed: Vec<String>,
    sig: String,
}

thread_local! {
    static CALL: RefCell<Option<Call>> = const { RefCell::new(None) };
}

pub fn active() -> bool {
    CALL.with(|c| c.borrow().is_some())
}

/// Entra en la llamada de la sala actual (el core sabe si soy anfitrión o invitado).
pub fn join(ui: &MainWindow, data_dir: &Path) {
    dbg(|| format!("entrar (activa: {}, sala: {:?})", active(), ui.get_room_id()));
    if active() {
        return;
    }
    let sock = match UnixStream::connect(data_dir.join("media.sock")) {
        Ok(s) => s,
        Err(e) => {
            ui.set_call_status(format!("No se pudo conectar con el servicio de llamadas: {e}").into());
            return;
        }
    };
    let Ok(reader) = sock.try_clone() else { return };
    audio::stats::reset();
    let eng = Arc::new(Engine {
        stats: Mutex::new(Stats { started: Some(Instant::now()), ..Default::default() }),
        shared: Mutex::new(Shared { status: "Conectando…".into(), dirty: true, ..Default::default() }),
        writer: Mutex::new(sock),
        stop: AtomicBool::new(false),
        mic: AtomicBool::new(true),
        cam: AtomicBool::new(false),
        screen: AtomicBool::new(false),
        kf: [AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false)],
        want: [AtomicBool::new(true), AtomicBool::new(true), AtomicBool::new(true)],
        viewing: AtomicBool::new(true),
        resub: AtomicBool::new(false),
        mixer: Arc::new(Mutex::new(audio::Mixer::default())),
        rec: Mutex::new(None),
        rec_on: AtomicBool::new(false),
    });
    let e2 = eng.clone();
    let audio = match opus::Encoder::new(AUDIO_BPS) {
        Ok(mut enc) => audio::start(eng.mixer.clone(), move |frame| {
            let lvl = audio::level(&frame);
            let on = e2.mic.load(Ordering::Relaxed);
            {
                let mut s = lock(&e2.stats);
                s.mic_frames += 1;
                s.mic_level = lvl;
                s.mic_peak = s.mic_peak.max(lvl);
                s.mic_voice_frames += (lvl >= VOICE_LEVEL) as u64;
                s.mic_muted_frames += (!on) as u64;
            }
            // A la grabación, lo que digo (silencio si tengo el micro cerrado).
            if e2.rec_on.load(Ordering::Relaxed) {
                record::tap::push(&record::tap::MIC, frame.iter().map(|s| if on { *s as f32 / 32768.0 } else { 0.0 }));
            }
            if !on {
                return;
            }
            if lvl >= VOICE_LEVEL {
                lock(&e2.shared).spoke.insert(ME.into(), Instant::now());
            }
            let p = enc.encode(&frame);
            {
                let mut s = lock(&e2.stats);
                match &p {
                    Some(p) if p.len() > 2 => {
                        s.audio_sent += 1;
                        s.audio_bytes += p.len() as u64;
                    }
                    // DTX: en silencio Opus apenas manda nada.
                    _ => s.audio_silent += 1,
                }
            }
            if let Some(p) = p {
                let mut pl = Vec::with_capacity(1 + p.len());
                pl.push(lvl);
                pl.extend_from_slice(&p);
                e2.send(AUDIO, &pl);
            }
        }),
        Err(e) => Err(e),
    };
    let audio = match audio {
        Ok((a, warn)) => {
            if let Some(w) = warn {
                eng.mic.store(false, Ordering::Relaxed);
                eng.status(w);
            } else if !audio::VOICE_PROCESSING {
                eng.status("Sin cancelación de eco en esta compilación: mejor con auriculares.");
            }
            Some(a)
        }
        Err(e) => {
            eng.mic.store(false, Ordering::Relaxed);
            eng.status(format!("Sin audio: {e}"));
            None
        }
    };
    *lock(&DEBUG_ENGINE) = Some(Arc::downgrade(&eng));
    let dir = data_dir.to_path_buf();
    DEBUG_SERVER.call_once(move || debug_server(&dir));
    let e3 = eng.clone();
    let _ = std::thread::Builder::new().name("llamada-red".into()).spawn(move || reader_loop(e3, reader));
    // Vigilante: si en este equipo se abre un grabador de pantalla, todos lo ven.
    let e4 = eng.clone();
    let _ = std::thread::Builder::new().name("llamada-vigia".into()).spawn(move || {
        let mut last: Option<String> = None;
        let mut n = 0u32;
        while !e4.stop.load(Ordering::Relaxed) {
            if n % 10 == 0 {
                let now = watch::scan();
                // También cada 30 s: si cambió el SFU (relevo), el nuevo lo sabe.
                // Mientras siga abierto, cada 5 s (el primero puede salir antes de estar conectado).
                if now != last || now.is_some() || n % 60 == 0 {
                    e4.control(json!({ "type": "rec_suspect", "tool": now.clone().unwrap_or_default() }));
                    last = now;
                }
            }
            n += 1;
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    eng.state();

    let weak = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        if let Some(ui) = weak.upgrade() {
            tick(&ui);
        }
    });
    let tiles = Rc::new(VecModel::<CallTile>::default());
    let rest = Rc::new(VecModel::<CallTile>::default());
    ui.set_call_tiles(ModelRc::from(tiles.clone()));
    ui.set_call_rest(ModelRc::from(rest.clone()));
    ui.set_call_active(true);
    ui.set_call_mic(eng.mic.load(Ordering::Relaxed));
    ui.set_call_cam(false);
    CALL.with(|c| {
        *c.borrow_mut() = Some(Call { eng, _audio: audio, camera: None, screen: None, screens_seen: HashSet::new(), speaker: (None, Instant::now()), _timer: timer, tiles, rest, pinned: None, subscribed: Vec::new(), sig: String::new() })
    });
    tick(ui);
}

pub fn leave(ui: &MainWindow) {
    dbg(|| format!("salir (sala: {:?})", ui.get_room_id()));
    let call = CALL.with(|c| c.borrow_mut().take());
    if let Some(mut call) = call {
        call.eng.stop.store(true, Ordering::Relaxed);
        call.eng.cam.store(false, Ordering::Relaxed);
        call.eng.screen.store(false, Ordering::Relaxed);
        let _ = lock(&call.eng.writer).shutdown(std::net::Shutdown::Both);
        if let Some(t) = call.camera.take() {
            let _ = t.join();
        }
        // El hilo de la pantalla puede estar esperando al diálogo del escritorio: no se espera.
        call.screen.take();
        // El audio se cierra al soltar Call (Drop de audio::Audio).
        if let Some(msg) = rec_finish(&call.eng) {
            ui.set_call_status(msg.into());
        }
    }
    ui.set_call_rec_text("".into());
    ui.set_call_rec_ask("".into());
    ui.set_call_rec_alert("".into());
    ui.set_call_rec_mine(false);
    ui.set_call_rec_live(false);
    ui.set_call_active(false);
    ui.set_call_cam(false);
    ui.set_call_screen(false);
    ui.set_call_tiles(ModelRc::default());
    ui.set_call_rest(ModelRc::default());
    ui.set_call_has_stage(false);
}

pub fn toggle_mic(ui: &MainWindow) {
    CALL.with(|c| {
        if let Some(call) = c.borrow().as_ref() {
            let on = !call.eng.mic.load(Ordering::Relaxed);
            call.eng.mic.store(on, Ordering::Relaxed);
            call.eng.state();
            ui.set_call_mic(on);
            lock(&call.eng.shared).dirty = true;
        }
    });
}

pub fn toggle_cam(ui: &MainWindow) {
    CALL.with(|c| {
        let mut c = c.borrow_mut();
        let Some(call) = c.as_mut() else { return };
        let on = !call.eng.cam.load(Ordering::Relaxed);
        call.eng.cam.store(on, Ordering::Relaxed);
        if on {
            if let Some(t) = call.camera.take() {
                let _ = t.join();
            }
            let e = call.eng.clone();
            call.camera = std::thread::Builder::new().name("llamada-camara".into()).spawn(move || camera_loop(e)).ok();
        } else if let Some(t) = call.camera.take() {
            let _ = t.join();
        }
        call.eng.state();
        ui.set_call_cam(on);
    });
}

pub fn toggle_screen(ui: &MainWindow) {
    CALL.with(|c| {
        let mut c = c.borrow_mut();
        let Some(call) = c.as_mut() else { return };
        let on = !call.eng.screen.load(Ordering::Relaxed);
        call.eng.screen.store(on, Ordering::Relaxed);
        if on {
            let e = call.eng.clone();
            call.screen = std::thread::Builder::new().name("llamada-pantalla".into()).spawn(move || screen_loop(e)).ok();
        } else {
            call.screen.take();
        }
        ui.set_call_screen(on);
    });
}

/// Fijar (o soltar) a alguien: se ve en grande y en alta calidad.
pub fn pin(ui: &MainWindow, id: &str) {
    CALL.with(|c| {
        if let Some(call) = c.borrow_mut().as_mut() {
            call.pinned = if call.pinned.as_deref() == Some(id) { None } else { Some(id.to_string()) };
            call.sig.clear();
            lock(&call.eng.shared).dirty = true;
        }
    });
    tick(ui);
}

fn alias_in(sh: &Shared, id: &str) -> String {
    sh.members.iter().find(|m| m.id == id).map(|m| m.alias.clone()).filter(|a| !a.is_empty()).unwrap_or_else(|| id.chars().take(8).collect())
}

/// Grabación (permiso de todos) y avisos de grabadores externos: textos de la ventana y, si la
/// pedí yo y todos aceptaron, escribir; si falta alguien (p. ej. acaba de entrar), en pausa.
fn rec_tick(ui: &MainWindow, eng: &Engine, sh: &Shared) {
    let me = sh.me.as_str();
    let r = &sh.rec;
    let (mut text, mut ask, mut mine, mut go) = (String::new(), String::new(), false, false);
    if r.is_object() {
        let by = r["by"].as_str().unwrap_or_default();
        let by_alias = r["by_alias"].as_str().filter(|a| !a.is_empty()).map(String::from).unwrap_or_else(|| by.chars().take(8).collect());
        let what = r["what"].as_str().unwrap_or("la llamada");
        let active = r["active"] == true;
        let pending: Vec<&str> = r["pending"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
        let pending_alias: Vec<String> = pending.iter().map(|k| alias_in(sh, k)).collect();
        if by == me {
            mine = true;
            go = active;
            text = if active { format!("● Grabando {what} (todos dieron permiso).") } else { format!("Grabación en espera: falta el permiso de {}.", pending_alias.join(", ")) };
        } else if active {
            text = format!("● {by_alias} está grabando {what} (con el permiso de todos).");
        } else if pending.contains(&me) {
            ask = format!("{by_alias} quiere grabar {what}. ¿Das tu permiso?");
        } else {
            text = format!("{by_alias} pide grabar {what}; falta la respuesta de {}.", pending_alias.join(", "));
        }
    }
    let mut alerts: Vec<String> = sh
        .suspects
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let tool = s["tool"].as_str().unwrap_or("un grabador");
            if s["id"].as_str() == Some(me) {
                format!("Se detectó {tool} abierto en tu equipo: los demás ven este aviso.")
            } else {
                format!("⚠ Posible grabación sin permiso: {} tiene abierto {tool}.", s["alias"].as_str().filter(|a| !a.is_empty()).unwrap_or("alguien"))
            }
        })
        .collect();
    if !sh.alert.is_empty() {
        alerts.insert(0, sh.alert.clone());
    }
    ui.set_call_rec_text(text.into());
    ui.set_call_rec_ask(ask.into());
    ui.set_call_rec_alert(alerts.join("  ").into());
    ui.set_call_rec_mine(mine);
    ui.set_call_rec_live(r["active"] == true);

    let mut rec = lock(&eng.rec);
    if mine && go && rec.is_none() {
        let others: Vec<String> = sh.members.iter().filter(|m| m.id != me).map(|m| alias_in(sh, &m.id)).collect();
        let consent = format!(
            "Grabación de {} en ColabIDE.\nLa pidió: tú.\nDieron su permiso (todos los que estaban en la llamada): {}.\nSi entra alguien, la grabación se pausa hasta que acepte; si alguien retira el permiso, se para.\n",
            r["what"].as_str().unwrap_or("la llamada"),
            if others.is_empty() { "nadie más estaba en la llamada".to_string() } else { others.join(", ") }
        );
        match record::Recorder::start(&record::dir(), &consent) {
            Ok(x) => {
                *rec = Some(x);
                record::tap::on(true);
                // Para que las pantallas empiecen en un cuadro clave.
                eng.kf[2].store(true, Ordering::Relaxed);
                for m in sh.members.iter().filter(|m| m.id != me) {
                    eng.control(json!({ "type": "keyframe", "to": m.id, "layer": 2 }));
                }
            }
            Err(e) => {
                drop(rec);
                eng.control(json!({ "type": "rec_stop" }));
                ui.set_call_status(format!("No se pudo grabar: {e}").into());
                return;
            }
        }
    }
    eng.rec_on.store(mine && go && rec.is_some(), Ordering::Relaxed);
    match rec.as_mut() {
        Some(x) if go => x.audio(),
        Some(_) if mine => {
            // En pausa: lo que suena mientras tanto no se guarda.
            record::tap::take(&record::tap::OUT);
            record::tap::take(&record::tap::MIC);
        }
        Some(_) => {
            drop(rec);
            if let Some(msg) = rec_finish(eng) {
                ui.set_call_status(msg.into());
            }
        }
        None => {}
    }
}

/// Cierra la grabación propia (si la hay) y dice dónde quedó.
fn rec_finish(eng: &Engine) -> Option<String> {
    eng.rec_on.store(false, Ordering::Relaxed);
    let r = lock(&eng.rec).take()?;
    record::tap::on(false);
    let files = r.finish();
    let dir = files.first().and_then(|f| f.parent()).map(|d| d.display().to_string()).unwrap_or_default();
    Some(format!("Grabación guardada en {dir} ({} archivo(s)).", files.len()))
}

/// Botón Grabar / Parar grabación.
pub fn rec_toggle(ui: &MainWindow) {
    CALL.with(|c| {
        let Some(call) = c.borrow().as_ref().map(|c| c.eng.clone()) else { return };
        let sh = lock(&call.shared);
        let mine = sh.rec["by"].as_str() == Some(sh.me.as_str());
        drop(sh);
        if mine {
            call.control(json!({ "type": "rec_stop" }));
        } else {
            call.control(json!({ "type": "rec_request", "what": "la llamada (voz y pantallas compartidas)" }));
            ui.set_call_status("Pidiendo permiso a todos para grabar…".into());
        }
    });
}

/// Mi respuesta a una grabación (también sirve para retirar el permiso: false).
pub fn rec_vote(ok: bool) {
    CALL.with(|c| {
        let Some(eng) = c.borrow().as_ref().map(|c| c.eng.clone()) else { return };
        let id = lock(&eng.shared).rec["id"].as_u64();
        if let Some(id) = id {
            eng.control(json!({ "type": "rec_vote", "id": id, "ok": ok }));
        }
    });
}

fn initial(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into())
}

fn tick(ui: &MainWindow) {
    if ui.get_room_id().is_empty() && active() {
        leave(ui);
        return;
    }
    let ended = CALL.with(|c| {
        let mut c = c.borrow_mut();
        let Some(call) = c.as_mut() else { return false };
        let now = Instant::now();
        let mut sh = lock(&call.eng.shared);
        rec_tick(ui, &call.eng, &sh);
        let me = sh.me.clone();
        let talking = |sh: &Shared, id: &str| sh.spoke.get(id).is_some_and(|t| now.duration_since(*t) < SPEAKING);
        let others: Vec<Member> = sh.members.iter().filter(|m| m.id != me).cloned().collect();
        // Pantallas compartidas de los demás (cada una, su ficha).
        let screens: Vec<String> = others.iter().map(|m| format!("{}{SCREEN}", m.id)).filter(|k| sh.frames.contains_key(k)).collect();
        for s in &screens {
            if call.screens_seen.insert(s.clone()) {
                // Alguien empieza a compartir: se fija en grande (si no había nada fijado).
                if call.pinned.is_none() {
                    call.pinned = Some(s.clone());
                }
                call.eng.control(json!({ "type": "keyframe", "to": s.trim_end_matches(SCREEN), "layer": 2 }));
            }
        }
        call.screens_seen.retain(|s| screens.contains(s));
        if sh.dirty {
            dbg(|| format!("tick yo={} otros={}", &me[..8.min(me.len())], others.len()));
        }
        if call.pinned.as_ref().is_some_and(|p| !p.is_empty() && !others.iter().any(|m| &m.id == p) && !screens.contains(p) && p != SCREEN) {
            call.pinned = None;
        }
        // Quien habla (el último en hablar de los demás, en los últimos 3 s).
        let candidate = others
            .iter()
            .filter_map(|m| sh.spoke.get(&m.id).map(|t| (t, &m.id)))
            .filter(|(t, _)| now.duration_since(**t) < Duration::from_secs(3))
            .max_by_key(|(t, _)| **t)
            .map(|(_, id)| id.clone());
        // Quien se ve en alta no cambia a cada sílaba: como mucho cada 2 s (cada cambio cuesta un
        // cuadro clave y encender otra capa).
        if candidate != call.speaker.0 && call.speaker.1.elapsed() >= Duration::from_secs(2) {
            call.speaker = (candidate, now);
        }
        let speaker = call.speaker.0.clone();

        // Suscripciones al SFU: alta para el fijado y quien habla (o todos si somos pocos).
        let mut high: Vec<String> = if others.len() <= ALL_HIGH_UNTIL {
            others.iter().map(|m| m.id.clone()).collect()
        } else {
            call.pinned.iter().chain(speaker.iter()).filter(|s| !s.is_empty()).cloned().collect()
        };
        high.sort();
        high.dedup();
        // ¿Se ve la llamada? Si la pestaña está cerrada (se está programando), sólo voz.
        let viewing = ui.get_show_terminal() && ui.get_bottom_view() == "call";
        let was = call.eng.viewing.swap(viewing, Ordering::Relaxed);
        if !viewing && was {
            sh.frames.retain(|k, _| k == ME || k == SCREEN);
            sh.dirty = true;
        }
        let resub = call.eng.resub.swap(false, Ordering::Relaxed);
        if high != call.subscribed || viewing != was || resub {
            call.eng.control(json!({ "type": "subscribe", "high": high, "video": viewing }));
            if viewing {
                // Para ver enseguida: cuadro clave de quien empiezo a ver.
                for m in &others {
                    let hi = high.contains(&m.id);
                    if !was || (hi && !call.subscribed.contains(&m.id)) {
                        call.eng.control(json!({ "type": "keyframe", "to": m.id, "layer": if hi { 1 } else { 0 } }));
                    }
                }
            }
            call.subscribed = high;
        }

        // ¿Hay que repintar? (cuadros nuevos, alguien empieza o deja de hablar, cambios de estado)
        let mic = call.eng.mic.load(Ordering::Relaxed);
        let cam = call.eng.cam.load(Ordering::Relaxed);
        let sharing = call.eng.screen.load(Ordering::Relaxed);
        let mut sig = format!("{mic}{cam}{sharing}{:?}{}{screens:?}{}", call.pinned, sh.status, sh.sfu);
        sig.push_str(&talking(&sh, ME).to_string());
        for m in &others {
            sig.push_str(&format!("{}{}{}{}|", m.id, m.mic, m.cam, talking(&sh, &m.id)));
        }
        if !sh.dirty && sig == call.sig {
            return false;
        }
        sh.dirty = false;
        call.sig = sig;
        let tile = |id: &str, name: String, me_tile: bool, muted: bool| {
            let key = if me_tile && id == SCREEN { SCREEN } else if me_tile { ME } else { id };
            let frame = sh.frames.get(key).map(|(w, h, rgb)| slint::Image::from_rgb8(SharedPixelBuffer::clone_from_slice(rgb, *w, *h)));
            CallTile {
                id: id.into(),
                initial: initial(&name).into(),
                name: name.into(),
                video: frame.is_some(),
                frame: frame.unwrap_or_default(),
                speaking: talking(&sh, key),
                me: me_tile,
                muted,
                pinned: call.pinned.as_deref() == Some(id),
            }
        };
        let mut all = vec![tile(&me, "Tú".into(), true, !mic)];
        if sh.frames.contains_key(SCREEN) {
            all.push(tile(SCREEN, "Tu pantalla".into(), true, false));
        }
        for m in &others {
            let name = if m.alias.is_empty() { m.id.chars().take(8).collect() } else { m.alias.clone() };
            all.push(tile(&m.id, name.clone(), false, !m.mic));
            let sid = format!("{}{SCREEN}", m.id);
            if screens.contains(&sid) {
                all.push(tile(&sid, format!("{name} (pantalla)"), false, false));
            }
        }
        // Las fichas de pantalla no tienen inicial ni micro.
        for t in all.iter_mut().filter(|t| t.id.ends_with(SCREEN)) {
            t.muted = false;
            t.speaking = false;
        }
        let stage = call.pinned.as_ref().and_then(|p| all.iter().position(|t| t.id.as_str() == p));
        match stage {
            Some(i) => {
                let big = all.remove(i);
                ui.set_call_stage(big);
                ui.set_call_has_stage(true);
                call.tiles.set_vec(Vec::new());
                call.rest.set_vec(all);
            }
            None => {
                ui.set_call_has_stage(false);
                call.rest.set_vec(Vec::new());
                call.tiles.set_vec(all);
            }
        }
        // Si la llamada va por un relevo (otro participante reenvía para aliviar al anfitrión), se dice.
        let status = if sh.status.is_empty() && !sh.sfu.is_empty() && !sh.host.is_empty() && sh.sfu != sh.host {
            let who = if sh.sfu == me { "ti".to_string() } else { sh.members.iter().find(|m| m.id == sh.sfu).map(|m| if m.alias.is_empty() { m.id.chars().take(8).collect() } else { m.alias.clone() }).unwrap_or_default() };
            format!("La llamada se reenvía por {who} para aliviar al anfitrión.")
        } else {
            sh.status.clone()
        };
        ui.set_call_status(status.into());
        ui.set_call_mic(mic);
        ui.set_call_cam(cam);
        ui.set_call_screen(sharing);
        ui.set_call_count(others.len() as i32 + 1);
        sh.ended
    });
    if ended {
        let status = ui.get_call_status();
        leave(ui);
        ui.set_call_status(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codecs_ida_y_vuelta() {
        // Opus: 20 ms de un tono → paquete pequeño → 960 muestras con energía parecida.
        let tone: Vec<i16> = (0..opus::FRAME).map(|i| ((i as f32 * 0.06).sin() * 8000.0) as i16).collect();
        let mut enc = opus::Encoder::new(32_000).unwrap();
        let mut dec = opus::Decoder::new().unwrap();
        let mut out = Vec::new();
        for _ in 0..5 {
            let p = enc.encode(&tone).unwrap();
            assert!(p.len() < 200);
            out = dec.decode(&p);
        }
        assert_eq!(out.len(), opus::FRAME);
        assert!(audio::level(&out) > 60, "nivel {}", audio::level(&out));

        // VP8: dos capas de un degradado; el primer paquete es clave y se decodifica a su tamaño.
        let (w, h) = (64usize, 48usize);
        let mut img: Vec<u8> = (0..w * h * 3 / 2).map(|i| if i < w * h { (i % w * 4) as u8 } else { 128 }).collect();
        let mut e = vpx::Encoder::new(w as u32, h as u32, 15, 200).unwrap();
        let mut d = vpx::Decoder::new().unwrap();
        let pk = e.encode(&mut img, false);
        assert!(pk[0].1, "el primero es clave");
        match d.decode(&pk[0].0) {
            vpx::Decoded::Frame(f, fw, fh) => {
                assert_eq!((fw, fh), (w as u32, h as u32));
                assert!((f[w * 10 + 40] as i32 - 160).abs() < 24, "la imagen se parece: {}", f[w * 10 + 40]);
            }
            _ => panic!("no decodificó"),
        }
        // Un delta sin su clave: el decodificador pide clave.
        let delta = e.encode(&mut img, false);
        let mut fresh = vpx::Decoder::new().unwrap();
        if let Some((p, false)) = delta.first() {
            assert!(matches!(fresh.decode(p), vpx::Decoded::NeedKey | vpx::Decoded::Nothing));
        }
    }

    /// Prueba manual con la cámara real: `cargo test -p colabide-ui -- --ignored camara`.
    #[test]
    #[ignore]
    fn camara_real() {
        let mut c = camera::Camera::open(0, CAM_W, CAM_H, FPS).unwrap();
        let (w, h, s) = (c.w, c.h, c.stride);
        let f = c.next().unwrap().to_vec();
        let mut i420 = Vec::new();
        convert::yuyv_to_i420(&f, w, h, s, &mut i420);
        let mut e = vpx::Encoder::new(w as u32, h as u32, FPS, HIGH_KBPS).unwrap();
        let p = e.encode(&mut i420, true);
        eprintln!("cámara {w}x{h} (stride {s}); clave VP8 de {} bytes", p[0].0.len());
        assert!(!p.is_empty());
    }
}
