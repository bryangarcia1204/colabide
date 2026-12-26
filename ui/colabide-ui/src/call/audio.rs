//! Audio de la llamada: micrófono y altavoz (cpal), mezclador con búfer de fluctuación y el
//! procesado de voz de WebRTC (cancelación de eco AEC3, supresión de ruido y ganancia automática;
//! el mismo que usan Chrome, Meet y PipeWire), si se compiló con él (cfg apm, ver build.rs).

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};

use super::opus::{FRAME, RATE};

/// Lo que se acumula antes de empezar a sonar una voz (absorbe la fluctuación de la red) y
/// lo máximo que puede ir por detrás (si se pasa, se recorta: mejor saltar que llevar retraso).
const PREBUFFER: usize = RATE as usize * 60 / 1000;
const MAX_BUFFER: usize = RATE as usize * 240 / 1000;
const TRIM_TO: usize = RATE as usize * 80 / 1000;
/// 10 ms: la unidad del procesado de WebRTC.
const SUB: usize = RATE as usize / 100;

// ---------------- contadores (depuración) ----------------

/// Lo que pasa por micrófono y altavoz (una llamada a la vez). Los picos se reinician al leerlos.
pub mod stats {
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

    pub static MIC_RATE: AtomicU64 = AtomicU64::new(0);
    pub static MIC_CHUNKS: AtomicU64 = AtomicU64::new(0);
    pub static MIC_SAMPLES: AtomicU64 = AtomicU64::new(0);
    pub static MIC_DROPPED: AtomicU64 = AtomicU64::new(0);
    pub static RAW_LEVEL: AtomicU8 = AtomicU8::new(0);
    pub static RAW_PEAK: AtomicU8 = AtomicU8::new(0);
    pub static OUT_RATE: AtomicU64 = AtomicU64::new(0);
    pub static OUT_CALLBACKS: AtomicU64 = AtomicU64::new(0);
    pub static OUT_LEVEL: AtomicU8 = AtomicU8::new(0);
    pub static OUT_PEAK: AtomicU8 = AtomicU8::new(0);

    pub fn reset() {
        for a in [&MIC_RATE, &MIC_CHUNKS, &MIC_SAMPLES, &MIC_DROPPED, &OUT_RATE, &OUT_CALLBACKS] {
            a.store(0, Relaxed);
        }
        for a in [&RAW_LEVEL, &RAW_PEAK, &OUT_LEVEL, &OUT_PEAK] {
            a.store(0, Relaxed);
        }
    }

    pub fn report() -> (serde_json::Value, serde_json::Value) {
        let mic = serde_json::json!({
            "device_rate": MIC_RATE.load(Relaxed),
            "chunks": MIC_CHUNKS.load(Relaxed),
            "seconds_captured": MIC_SAMPLES.load(Relaxed) as f64 / MIC_RATE.load(Relaxed).max(1) as f64,
            "chunks_dropped": MIC_DROPPED.load(Relaxed),
            "raw_level": RAW_LEVEL.load(Relaxed),
            "raw_peak": RAW_PEAK.swap(0, Relaxed),
        });
        let out = serde_json::json!({
            "device_rate": OUT_RATE.load(Relaxed),
            "callbacks": OUT_CALLBACKS.load(Relaxed),
            "level": OUT_LEVEL.load(Relaxed),
            "peak": OUT_PEAK.swap(0, Relaxed),
            "muted_for_tests": crate::pruebas::var("COLABIDE_CALL_MUTE_SPEAKER").is_ok(),
        });
        (mic, out)
    }
}

// ---------------- remuestreo ----------------

/// Lineal: suficiente para voz y barato. Mantiene el estado entre trozos.
pub struct Resampler {
    step: f64,
    pos: f64,
    prev: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { step: from as f64 / to as f64, pos: 0.0, prev: 0.0 }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if (self.step - 1.0).abs() < 1e-9 {
            out.extend_from_slice(input);
            return;
        }
        if input.is_empty() {
            return;
        }
        // Índice 0 = la última muestra del trozo anterior.
        let at = |i: usize| if i == 0 { self.prev } else { input[i - 1] };
        let last = input.len() as f64;
        while self.pos < last {
            let i = self.pos.floor() as usize;
            let f = (self.pos - i as f64) as f32;
            out.push(at(i) * (1.0 - f) + at(i + 1) * f);
            self.pos += self.step;
        }
        self.pos -= last;
        self.prev = input[input.len() - 1];
    }
}

// ---------------- mezclador ----------------

struct Voice {
    buf: VecDeque<f32>,
    playing: bool,
}

/// Contadores de una voz en el mezclador.
#[derive(Default, Clone)]
struct MixStat {
    packets: u64,
    samples_in: u64,
    samples_played: u64,
    underruns: u64,
    trimmed: u64,
}

#[derive(Default)]
pub struct Mixer {
    voices: HashMap<String, Voice>,
    stats: HashMap<String, MixStat>,
}

impl Mixer {
    pub fn push(&mut self, from: &str, pcm: &[i16]) {
        let v = self.voices.entry(from.to_string()).or_insert_with(|| Voice { buf: VecDeque::new(), playing: false });
        v.buf.extend(pcm.iter().map(|s| *s as f32 / 32768.0));
        let st = self.stats.entry(from.to_string()).or_default();
        st.packets += 1;
        st.samples_in += pcm.len() as u64;
        if v.buf.len() > MAX_BUFFER {
            let extra = v.buf.len() - TRIM_TO;
            v.buf.drain(..extra);
            st.trimmed += extra as u64;
        }
    }

    /// Por voz (clave acortada): paquetes, ms recibidos y sonados, cortes por falta de datos,
    /// ms recortados por ir con retraso y lo que hay ahora en el búfer.
    pub fn report(&self) -> serde_json::Value {
        let ms = |n: u64| n * 1000 / RATE as u64;
        let mut out = serde_json::Map::new();
        for (k, s) in &self.stats {
            let v = self.voices.get(k);
            out.insert(
                k.chars().take(8).collect(),
                serde_json::json!({
                    "packets": s.packets,
                    "ms_received": ms(s.samples_in),
                    "ms_played": ms(s.samples_played),
                    "underruns": s.underruns,
                    "ms_trimmed": ms(s.trimmed),
                    "buffered_ms": v.map(|v| ms(v.buf.len() as u64)).unwrap_or(0),
                    "playing": v.is_some_and(|v| v.playing),
                }),
            );
        }
        serde_json::Value::Object(out)
    }

    pub fn remove(&mut self, from: &str) {
        self.voices.remove(from);
    }

    /// n muestras a 48 kHz con todas las voces sumadas.
    pub fn pull(&mut self, n: usize) -> Vec<f32> {
        let mut out = vec![0f32; n];
        for (k, v) in self.voices.iter_mut() {
            if !v.playing && v.buf.len() >= PREBUFFER {
                v.playing = true;
            }
            if !v.playing {
                continue;
            }
            let mut played = 0u64;
            let mut under = false;
            for o in out.iter_mut() {
                match v.buf.pop_front() {
                    Some(s) => {
                        *o += s;
                        played += 1;
                    }
                    None => {
                        v.playing = false;
                        under = true;
                        break;
                    }
                }
            }
            if let Some(st) = self.stats.get_mut(k) {
                st.samples_played += played;
                st.underruns += under as u64;
            }
        }
        for o in &mut out {
            *o = o.clamp(-1.0, 1.0);
        }
        out
    }
}

/// Nivel de una trama para el SFU (0 silencio … 127 muy fuerte; ~-50 dBFS es 0).
pub fn level(pcm: &[i16]) -> u8 {
    if pcm.is_empty() {
        return 0;
    }
    let sum: f64 = pcm.iter().map(|s| (*s as f64 / 32768.0).powi(2)).sum();
    let rms = (sum / pcm.len() as f64).sqrt().max(1e-9);
    let db = 20.0 * rms.log10();
    ((db + 50.0) * 127.0 / 50.0).clamp(0.0, 127.0) as u8
}

// ---------------- procesado de voz (WebRTC) ----------------

#[cfg(apm)]
mod apm {
    use std::os::raw::{c_int, c_void};
    unsafe extern "C" {
        fn cl_apm_new() -> *mut c_void;
        fn cl_apm_capture(p: *mut c_void, frame: *mut i16, delay_ms: c_int) -> c_int;
        fn cl_apm_render(p: *mut c_void, frame: *mut i16) -> c_int;
        fn cl_apm_free(p: *mut c_void);
    }
    pub struct Apm(*mut c_void);
    unsafe impl Send for Apm {}
    impl Apm {
        pub fn new() -> Option<Self> {
            let p = unsafe { cl_apm_new() };
            (!p.is_null()).then_some(Self(p))
        }
        /// Lo que sale por el altavoz (10 ms): la referencia para quitar el eco.
        pub fn render(&mut self, f: &mut [i16]) {
            unsafe { cl_apm_render(self.0, f.as_mut_ptr()) };
        }
        /// Lo que entra por el micro (10 ms), procesado en el sitio.
        pub fn capture(&mut self, f: &mut [i16], delay_ms: i32) {
            unsafe { cl_apm_capture(self.0, f.as_mut_ptr(), delay_ms) };
        }
    }
    impl Drop for Apm {
        fn drop(&mut self) {
            unsafe { cl_apm_free(self.0) }
        }
    }
}

#[cfg(not(apm))]
mod apm {
    pub struct Apm;
    impl Apm {
        pub fn new() -> Option<Self> {
            None
        }
        pub fn render(&mut self, _: &mut [i16]) {}
        pub fn capture(&mut self, _: &mut [i16], _: i32) {}
    }
}

/// ¿Se compiló con el procesado de voz de WebRTC?
pub const VOICE_PROCESSING: bool = cfg!(apm);

// ---------------- dispositivos ----------------

pub struct Audio {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Configuración preferida: 48 kHz (sin remuestreo) en f32 o i16; si no, la por defecto.
fn pick<I: Iterator<Item = cpal::SupportedStreamConfigRange>>(ranges: Option<I>, default: Option<cpal::SupportedStreamConfig>) -> Option<cpal::SupportedStreamConfig> {
    if let Some(rs) = ranges {
        let mut best: Option<cpal::SupportedStreamConfig> = None;
        for r in rs {
            if r.min_sample_rate() <= RATE && RATE <= r.max_sample_rate() && matches!(r.sample_format(), SampleFormat::F32 | SampleFormat::I16) {
                let c = r.with_sample_rate(RATE);
                // Mejor pocos canales (mono) y f32.
                let better = best.as_ref().is_none_or(|b| {
                    (c.channels(), c.sample_format() != SampleFormat::F32) < (b.channels(), b.sample_format() != SampleFormat::F32)
                });
                if better {
                    best = Some(c);
                }
            }
        }
        if best.is_some() {
            return best;
        }
    }
    default
}

fn input_stream<T>(dev: &cpal::Device, cfg: cpal::StreamConfig, tx: mpsc::SyncSender<Vec<f32>>) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = cfg.channels.max(1) as usize;
    dev.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            // Primer canal: los micros de portátil son mono aunque se abran en estéreo.
            let mono: Vec<f32> = data.chunks(ch).map(|f| f[0].to_sample::<f32>()).collect();
            stats::MIC_CHUNKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            stats::MIC_SAMPLES.fetch_add(mono.len() as u64, std::sync::atomic::Ordering::Relaxed);
            if tx.try_send(mono).is_err() {
                stats::MIC_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        },
        |e| eprintln!("llamada: micrófono: {e}"),
        None,
    )
    .map_err(|e| e.to_string())
}

fn output_stream<T>(dev: &cpal::Device, cfg: cpal::StreamConfig, mixer: Arc<Mutex<Mixer>>, far: Arc<Mutex<VecDeque<i16>>>) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = cfg.channels.max(1) as usize;
    let mut rs = Resampler::new(RATE, cfg.sample_rate);
    let mut fifo: VecDeque<f32> = VecDeque::new();
    let mut tmp = Vec::new();
    // Pruebas: todo funciona igual (y se mide), pero no suena nada.
    let mute = crate::pruebas::var("COLABIDE_CALL_MUTE_SPEAKER").is_ok();
    stats::OUT_RATE.store(cfg.sample_rate as u64, std::sync::atomic::Ordering::Relaxed);
    dev.build_output_stream(
        cfg,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
            use std::sync::atomic::Ordering::Relaxed;
            stats::OUT_CALLBACKS.fetch_add(1, Relaxed);
            let frames = out.len() / ch;
            while fifo.len() < frames {
                let chunk = mixer.lock().map(|mut m| m.pull(SUB)).unwrap_or_else(|_| vec![0.0; SUB]);
                // Si hay una grabación (con el permiso de todos), lo que suena va también a ella.
                super::record::tap::push(&super::record::tap::OUT, chunk.iter().copied());
                let pcm: Vec<i16> = chunk.iter().map(|s| (*s * 32767.0) as i16).collect();
                let l = level(&pcm);
                stats::OUT_LEVEL.store(l, Relaxed);
                stats::OUT_PEAK.fetch_max(l, Relaxed);
                if let Ok(mut f) = far.lock() {
                    f.extend(chunk.iter().map(|s| (*s * 32767.0) as i16));
                    let n = f.len();
                    if n > RATE as usize / 2 {
                        f.drain(..n - RATE as usize / 2);
                    }
                }
                tmp.clear();
                rs.process(&chunk, &mut tmp);
                fifo.extend(tmp.iter().copied());
            }
            for frame in out.chunks_mut(ch) {
                let s = fifo.pop_front().unwrap_or(0.0);
                let s = if mute { 0.0 } else { s };
                for o in frame {
                    *o = T::from_sample(s);
                }
            }
        },
        |e| eprintln!("llamada: altavoz: {e}"),
        None,
    )
    .map_err(|e| e.to_string())
}

/// Abre altavoz y micrófono. `on_frame` recibe cada trama de 20 ms del micro ya procesada (eco,
/// ruido, ganancia). Sin micrófono se puede escuchar igual (aviso en el Err del segundo valor).
pub fn start(mixer: Arc<Mutex<Mixer>>, mut on_frame: impl FnMut(Vec<i16>) + Send + 'static) -> Result<(Audio, Option<String>), String> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<Option<String>, String>>();
    let thread = std::thread::Builder::new()
        .name("llamada-audio".into())
        .spawn(move || {
            let host = cpal::default_host();
            let far = Arc::new(Mutex::new(VecDeque::<i16>::new()));
            // Altavoz
            let out = (|| -> Result<cpal::Stream, String> {
                let dev = host.default_output_device().ok_or("no hay salida de audio")?;
                let cfg = pick(dev.supported_output_configs().ok(), dev.default_output_config().ok()).ok_or("la salida de audio no tiene configuración")?;
                let s = match cfg.sample_format() {
                    SampleFormat::F32 => output_stream::<f32>(&dev, cfg.config(), mixer.clone(), far.clone()),
                    SampleFormat::I16 => output_stream::<i16>(&dev, cfg.config(), mixer.clone(), far.clone()),
                    SampleFormat::I32 => output_stream::<i32>(&dev, cfg.config(), mixer.clone(), far.clone()),
                    SampleFormat::U16 => output_stream::<u16>(&dev, cfg.config(), mixer.clone(), far.clone()),
                    f => Err(format!("formato de salida no soportado: {f:?}")),
                }?;
                s.play().map_err(|e| e.to_string())?;
                Ok(s)
            })();
            let out = match out {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("altavoz: {e}")));
                    return;
                }
            };
            // Micrófono
            let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(64);
            let mic = (|| -> Result<(cpal::Stream, u32), String> {
                let dev = host.default_input_device().ok_or("no hay micrófono")?;
                let cfg = pick(dev.supported_input_configs().ok(), dev.default_input_config().ok()).ok_or("el micrófono no tiene configuración")?;
                let rate = cfg.sample_rate();
                stats::MIC_RATE.store(rate as u64, std::sync::atomic::Ordering::Relaxed);
                let s = match cfg.sample_format() {
                    SampleFormat::F32 => input_stream::<f32>(&dev, cfg.config(), tx),
                    SampleFormat::I16 => input_stream::<i16>(&dev, cfg.config(), tx),
                    SampleFormat::I32 => input_stream::<i32>(&dev, cfg.config(), tx),
                    SampleFormat::U16 => input_stream::<u16>(&dev, cfg.config(), tx),
                    f => Err(format!("formato de micrófono no soportado: {f:?}")),
                }?;
                s.play().map_err(|e| e.to_string())?;
                Ok((s, rate))
            })();
            let (mic, warn) = match mic {
                Ok((s, rate)) => {
                    let far = far.clone();
                    std::thread::Builder::new()
                        .name("llamada-micro".into())
                        .spawn(move || {
                            let mut rs = Resampler::new(rate, RATE);
                            let mut acc: Vec<f32> = Vec::new();
                            let mut apm = apm::Apm::new();
                            while let Ok(chunk) = rx.recv() {
                                rs.process(&chunk, &mut acc);
                                while acc.len() >= FRAME {
                                    let mut frame: Vec<i16> = acc.drain(..FRAME).map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
                                    // Nivel tal como entra, antes del procesado de voz.
                                    let raw = level(&frame);
                                    stats::RAW_LEVEL.store(raw, std::sync::atomic::Ordering::Relaxed);
                                    stats::RAW_PEAK.fetch_max(raw, std::sync::atomic::Ordering::Relaxed);
                                    if let Some(a) = apm.as_mut() {
                                        for sub in frame.chunks_mut(SUB) {
                                            // Primero lo que sonó (referencia del eco), luego lo que entra.
                                            let mut far_sub: Vec<i16> = Vec::new();
                                            if let Ok(mut f) = far.lock() {
                                                while f.len() >= SUB {
                                                    far_sub.clear();
                                                    far_sub.extend(f.drain(..SUB));
                                                    a.render(&mut far_sub);
                                                }
                                            }
                                            a.capture(sub, 40);
                                        }
                                    }
                                    on_frame(frame);
                                }
                            }
                        })
                        .ok();
                    (Some(s), None)
                }
                Err(e) => (None, Some(format!("sin micrófono ({e}): sólo escuchas"))),
            };
            let _ = ready_tx.send(Ok(warn));
            let _ = stop_rx.recv();
            drop(mic);
            drop(out);
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv() {
        Ok(Ok(warn)) => Ok((Audio { stop: Some(stop_tx), thread: Some(thread) }, warn)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err("el audio no arrancó".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remuestreo_y_mezcla() {
        // 44,1 kHz → 48 kHz: 441 muestras dan ~480, en trozos o de una vez.
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        for _ in 0..10 {
            r.process(&[0.5; 441], &mut out);
        }
        assert!((4795..=4805).contains(&out.len()), "{}", out.len());
        assert!(out[10..].iter().all(|s| (s - 0.5).abs() < 1e-6));

        let mut m = Mixer::default();
        m.push("a", &[16384; 960]);
        assert!(m.pull(480).iter().all(|s| *s == 0.0), "hasta 60 ms no suena (búfer)");
        m.push("a", &[16384; 960 * 2]);
        m.push("b", &[16384; 960 * 3]);
        let mix = m.pull(480);
        assert!((mix[0] - 1.0).abs() < 1e-3, "dos voces se suman: {}", mix[0]);
        // Demasiado retraso: se recorta a 80 ms.
        m.push("c", &vec![1000; RATE as usize]);
        assert!(m.voices["c"].buf.len() <= MAX_BUFFER);
        assert!(level(&[0; 960]) == 0 && level(&[16000; 960]) > 100);
    }
}
