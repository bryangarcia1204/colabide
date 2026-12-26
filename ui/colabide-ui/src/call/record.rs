//! Grabación de la llamada. Sólo empieza cuando todos los demás han dicho que sí (lo decide el
//! SFU, ver `crates/colabide-core/src/media.rs`), se pausa si entra alguien que aún no ha aceptado
//! y se para si alguien retira su permiso. Todos ven "● Grabando".
//!
//! No se vuelve a codificar nada (casi no gasta CPU): la voz que se oye (la mezcla de los demás) y
//! el micro propio van a un WAV de 48 kHz, y cada pantalla compartida, tal como llega en VP8, a un
//! IVF (lo abren VLC, mpv y ffmpeg). Se guarda en la carpeta de vídeos, en ColabIDE/.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Copias del audio para grabar: lo que suena y el micro ya procesado. `None` = no se graba
/// (el hilo de audio ni lo copia).
pub mod tap {
    use std::sync::Mutex;

    pub static OUT: Mutex<Option<Vec<f32>>> = Mutex::new(None);
    pub static MIC: Mutex<Option<Vec<f32>>> = Mutex::new(None);
    const MAX: usize = 48_000 * 5;

    pub fn on(on: bool) {
        for t in [&OUT, &MIC] {
            if let Ok(mut g) = t.lock() {
                *g = if on { Some(Vec::new()) } else { None };
            }
        }
    }

    /// Desde el hilo de audio: nunca espera (si está ocupado, se pierde ese trozo).
    pub fn push(t: &Mutex<Option<Vec<f32>>>, s: impl Iterator<Item = f32>) {
        if let Ok(mut g) = t.try_lock()
            && let Some(v) = g.as_mut()
            && v.len() < MAX
        {
            v.extend(s);
        }
    }

    pub fn take(t: &Mutex<Option<Vec<f32>>>) -> Vec<f32> {
        t.lock().ok().and_then(|mut g| g.as_mut().map(std::mem::take)).unwrap_or_default()
    }
}

struct Ivf {
    f: BufWriter<File>,
    frames: u32,
    size: Option<(u16, u16)>,
}

pub struct Recorder {
    dir: PathBuf,
    stamp: String,
    wav: BufWriter<File>,
    wav_bytes: u32,
    ivf: HashMap<String, Ivf>,
    t0: Instant,
    files: Vec<PathBuf>,
}

/// Carpeta de vídeos del usuario (XDG) + ColabIDE.
pub fn dir() -> PathBuf {
    // Pruebas: a otra carpeta (nunca a los vídeos del usuario).
    if let Ok(d) = crate::pruebas::var("COLABIDE_REC_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let xdg = std::fs::read_to_string(format!("{home}/.config/user-dirs.dirs")).ok().and_then(|s| {
        s.lines().find_map(|l| l.strip_prefix("XDG_VIDEOS_DIR=").map(|v| v.trim_matches('"').replace("$HOME", &home)))
    });
    PathBuf::from(xdg.unwrap_or_else(|| format!("{home}/Videos"))).join("ColabIDE")
}

fn stamp() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as libc::time_t).unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn safe(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).take(40).collect();
    if s.is_empty() { "alguien".into() } else { s }
}

fn wav_header(w: &mut impl Write, data: u32) -> std::io::Result<()> {
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&1u16.to_le_bytes())?; // mono
    w.write_all(&48_000u32.to_le_bytes())?;
    w.write_all(&96_000u32.to_le_bytes())?;
    w.write_all(&2u16.to_le_bytes())?;
    w.write_all(&16u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data.to_le_bytes())
}

fn ivf_header(w: &mut impl Write, size: (u16, u16), frames: u32) -> std::io::Result<()> {
    w.write_all(b"DKIF")?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&32u16.to_le_bytes())?;
    w.write_all(b"VP80")?;
    w.write_all(&size.0.to_le_bytes())?;
    w.write_all(&size.1.to_le_bytes())?;
    w.write_all(&1000u32.to_le_bytes())?; // milisegundos
    w.write_all(&1u32.to_le_bytes())?;
    w.write_all(&frames.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())
}

/// Tamaño de un cuadro clave VP8 (cabecera: 3 bytes, 9d 01 2a, ancho y alto de 14 bits).
pub fn vp8_size(d: &[u8]) -> Option<(u16, u16)> {
    if d.len() < 10 || d[0] & 1 != 0 || d[3..6] != [0x9d, 0x01, 0x2a] {
        return None;
    }
    Some((u16::from_le_bytes([d[6], d[7]]) & 0x3fff, u16::from_le_bytes([d[8], d[9]]) & 0x3fff))
}

impl Recorder {
    pub fn start(dir: &Path, consent: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let stamp = stamp();
        let path = dir.join(format!("llamada-{stamp}.wav"));
        let mut wav = BufWriter::new(File::create(&path)?);
        wav_header(&mut wav, 0)?;
        // Constancia de quién dio permiso (junto a la grabación).
        let _ = std::fs::write(dir.join(format!("llamada-{stamp}-permiso.txt")), consent);
        Ok(Recorder { dir: dir.to_path_buf(), stamp, wav, wav_bytes: 0, ivf: HashMap::new(), t0: Instant::now(), files: vec![path] })
    }

    /// Lo que se oyó y lo que dije desde la última vez (mezclado).
    pub fn audio(&mut self) {
        let out = tap::take(&tap::OUT);
        let mic = tap::take(&tap::MIC);
        let n = out.len().max(mic.len());
        let mut buf = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = out.get(i).copied().unwrap_or(0.0) + mic.get(i).copied().unwrap_or(0.0);
            buf.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
        }
        if self.wav.write_all(&buf).is_ok() {
            self.wav_bytes = self.wav_bytes.saturating_add(buf.len() as u32);
        }
    }

    /// Un cuadro VP8 de la pantalla compartida de `who` (empieza en un cuadro clave).
    pub fn video(&mut self, who: &str, label: &str, data: &[u8]) {
        let key = vp8_size(data);
        if !self.ivf.contains_key(who) {
            if key.is_none() {
                return;
            }
            let path = self.dir.join(format!("pantalla-{}-{}.ivf", safe(label), self.stamp));
            let Ok(f) = File::create(&path) else { return };
            let mut f = BufWriter::new(f);
            if ivf_header(&mut f, (0, 0), 0).is_err() {
                return;
            }
            self.files.push(path);
            self.ivf.insert(who.to_string(), Ivf { f, frames: 0, size: None });
        }
        let pts = self.t0.elapsed().as_millis() as u64;
        let Some(v) = self.ivf.get_mut(who) else { return };
        if v.size.is_none() {
            v.size = key;
        }
        if v.f.write_all(&(data.len() as u32).to_le_bytes()).is_ok() && v.f.write_all(&pts.to_le_bytes()).is_ok() && v.f.write_all(data).is_ok() {
            v.frames += 1;
        }
    }

    /// Cierra los archivos (con sus tamaños) y dice cuáles quedaron.
    pub fn finish(mut self) -> Vec<PathBuf> {
        self.audio();
        if self.wav.flush().is_ok() && self.wav.get_mut().seek(SeekFrom::Start(0)).is_ok() {
            let _ = wav_header(self.wav.get_mut(), self.wav_bytes);
        }
        for v in self.ivf.values_mut() {
            if v.f.flush().is_ok() && v.f.get_mut().seek(SeekFrom::Start(0)).is_ok() {
                let _ = ivf_header(v.f.get_mut(), v.size.unwrap_or((0, 0)), v.frames);
            }
        }
        self.files
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graba_wav_e_ivf() {
        let dir = std::env::temp_dir().join(format!("colabide-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        tap::on(true);
        let mut r = Recorder::start(&dir, "todos dijeron que sí").unwrap();
        tap::push(&tap::OUT, [0.5f32; 480].into_iter());
        tap::push(&tap::MIC, [0.25f32; 960].into_iter());
        r.audio();
        // Un cuadro que no es clave antes del primero clave: no abre archivo.
        r.video("x", "Ana", &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let mut key = vec![0u8, 0, 0, 0x9d, 0x01, 0x2a];
        key.extend_from_slice(&1280u16.to_le_bytes());
        key.extend_from_slice(&720u16.to_le_bytes());
        key.extend_from_slice(&[7; 20]);
        r.video("x", "Ana", &key);
        r.video("x", "Ana", &[1, 2, 3, 4]);
        let files = r.finish();
        tap::on(false);
        assert_eq!(files.len(), 2);
        let wav = std::fs::read(&files[0]).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 960 * 2);
        // Mezcla: 0,5 + 0,25 al principio; sólo 0,25 después.
        assert_eq!(i16::from_le_bytes([wav[44], wav[45]]), (0.75f32 * 32767.0) as i16);
        let ivf = std::fs::read(&files[1]).unwrap();
        assert_eq!(&ivf[..4], b"DKIF");
        assert_eq!(u16::from_le_bytes([ivf[12], ivf[13]]), 1280);
        assert_eq!(u32::from_le_bytes(ivf[24..28].try_into().unwrap()), 2);
        assert!(std::fs::read_to_string(dir.read_dir().unwrap().flatten().find(|e| e.path().to_string_lossy().ends_with("permiso.txt")).unwrap().path()).unwrap().contains("sí"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
