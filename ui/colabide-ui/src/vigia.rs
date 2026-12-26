//! Vigía de cierres: que la ventana no se cierre sin dejar rastro.
//!
//! - Un panic (en la UI o en cualquier hilo) se apunta con la hora, el hilo y la pila en
//!   ~/.colabide/<instancia>/ui-fallos.log (además de salir por stderr como siempre).
//! - Una señal que termina el proceso (SIGSEGV de una biblioteca nativa, SIGABRT, SIGTERM de un
//!   kill/pkill, SIGHUP al cerrar la terminal…) también se apunta, y luego hace lo de siempre.
//! - Se apuntan el inicio, el cierre pedido (botón cerrar, Alt+F4, gestor de ventanas) y el fin
//!   normal: un «inicio» sin «fin» ni fallo detrás es un SIGKILL (p. ej. el OOM killer del kernel:
//!   mirar `journalctl -k | grep -i oom`).
//! - guard(): un fallo al aplicar un mensaje de colabide-go se apunta y la ventana sigue.
//! - Relaunch: si colabide-go muere, la UI lo relanza (como mucho RELAUNCH_MAX veces en
//!   RELAUNCH_WINDOW) en vez de quedarse desconectada.

use std::collections::VecDeque;
use std::io::Write;
use std::os::fd::IntoRawFd;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static LOG: OnceLock<PathBuf> = OnceLock::new();
/// Descriptor ya abierto para el manejador de señales (ahí no se puede abrir nada).
static FD: AtomicI32 = AtomicI32::new(-1);
/// Panics apuntados en esta sesión (tope: un fallo que se repite no llena el disco).
static PANICS: AtomicUsize = AtomicUsize::new(0);
const MAX_PANICS: usize = 20;
/// Al arrancar, si el registro pasa de esto, se guarda como .1 y se empieza otro.
const MAX_LOG: u64 = 512 * 1024;

pub const LOG_NAME: &str = "ui-fallos.log";

pub fn log_path() -> Option<&'static Path> {
    LOG.get().map(PathBuf::as_path)
}

/// Fecha y hora locales (AAAA-MM-DD HH:MM:SS).
fn now_text() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as libc::time_t;
    // SAFETY: localtime_r sólo escribe en tm, que es nuestro.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return t.to_string();
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Apunta una línea (o varias) en el registro.
pub fn note(msg: &str) {
    let Some(p) = log_path() else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{}] {msg}", now_text());
    }
}

/// Instala el gancho de panics y los manejadores de señales. Se llama al principio de main.
pub fn install(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(LOG_NAME);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
        let _ = std::fs::rename(&path, dir.join(format!("{LOG_NAME}.1")));
    }
    if LOG.set(path.clone()).is_err() {
        return; // ya instalado
    }
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        FD.store(f.into_raw_fd(), Ordering::SeqCst);
    }
    note(&format!("inicio de la ventana (pid {}, versión {})", std::process::id(), env!("CARGO_PKG_VERSION")));
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let n = PANICS.fetch_add(1, Ordering::SeqCst);
        if n < MAX_PANICS {
            let th = std::thread::current();
            let name = th.name().unwrap_or("sin nombre").to_string();
            let bt = std::backtrace::Backtrace::force_capture();
            note(&format!("PANIC en el hilo «{name}»: {info}\n{bt}"));
        } else if n == MAX_PANICS {
            note("demasiados panics en esta sesión: no se apuntan más");
        }
        prev(info);
    }));
    install_signals();
}

/// Ejecuta f; si hace panic (ya apuntado por el gancho), la ventana sigue.
pub fn guard<F: FnOnce()>(what: &str, f: F) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
        note(&format!("la ventana sigue abierta tras el fallo anterior ({what})"));
    }
}

const SIGNALS: [(i32, &str); 9] = [
    (libc::SIGSEGV, "SIGSEGV: acceso a memoria no válido (fallo de una biblioteca nativa o desbordamiento de pila)"),
    (libc::SIGBUS, "SIGBUS: error de bus (archivo mapeado que desapareció o memoria no válida)"),
    (libc::SIGILL, "SIGILL: instrucción no válida"),
    (libc::SIGFPE, "SIGFPE: error aritmético"),
    (libc::SIGABRT, "SIGABRT: abort (panic dentro de otro panic o fallo de código nativo)"),
    (libc::SIGTERM, "SIGTERM: alguien pidió terminar el proceso (kill, pkill, el apagado…)"),
    (libc::SIGHUP, "SIGHUP: se cerró la terminal o la sesión desde la que se lanzó"),
    (libc::SIGINT, "SIGINT: Ctrl+C en la terminal desde la que se lanzó"),
    (libc::SIGQUIT, "SIGQUIT: salida pedida desde la terminal"),
];

/// Texto de una señal (para el registro).
pub fn signal_text(sig: i32) -> &'static str {
    SIGNALS.iter().find(|(s, _)| *s == sig).map(|(_, t)| *t).unwrap_or("señal desconocida")
}

/// Escribe n en decimal al final de buf (sin reservar memoria: sirve en un manejador de señal).
fn push_num(buf: &mut [u8], len: &mut usize, mut n: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for &c in &tmp[i..] {
        if *len < buf.len() {
            buf[*len] = c;
            *len += 1;
        }
    }
}

fn push_bytes(buf: &mut [u8], len: &mut usize, s: &[u8]) {
    for &c in s {
        if *len < buf.len() {
            buf[*len] = c;
            *len += 1;
        }
    }
}

/// Línea del registro para una señal, sin reservar memoria: "[t=<segundos>] señal: <texto>\n".
fn signal_line(buf: &mut [u8], sig: i32, secs: u64) -> usize {
    let mut len = 0;
    push_bytes(buf, &mut len, b"[t=");
    push_num(buf, &mut len, secs);
    push_bytes(buf, &mut len, b"] la ventana termina por una se\xc3\xb1al: ");
    push_bytes(buf, &mut len, signal_text(sig).as_bytes());
    push_bytes(buf, &mut len, b"\n");
    len
}

extern "C" fn on_signal(sig: i32) {
    let fd = FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let mut buf = [0u8; 256];
        // SAFETY: time y write son seguras dentro de un manejador de señal.
        let secs = unsafe { libc::time(std::ptr::null_mut()) }.max(0) as u64;
        let len = signal_line(&mut buf, sig, secs);
        unsafe { libc::write(fd, buf.as_ptr().cast(), len) };
    }
    // SA_RESETHAND ya dejó la acción por defecto: al volver del manejador llega y hace lo de siempre
    // (terminar, con volcado si toca). En los fallos síncronos, además, la instrucción se repite.
    unsafe { libc::raise(sig) };
}

fn install_signals() {
    for (sig, _) in SIGNALS {
        // SAFETY: sigaction con un manejador que sólo usa funciones seguras en señales. SA_ONSTACK:
        // con la pila desbordada se usa la pila alternativa que prepara Rust.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(i32) as usize;
            sa.sa_flags = libc::SA_ONSTACK | libc::SA_RESETHAND;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

// ---------------- relanzar colabide-go ----------------

pub const RELAUNCH_MAX: usize = 3;
pub const RELAUNCH_WINDOW: Duration = Duration::from_secs(120);

/// Cuántas veces se relanzó colabide-go hace poco: si muere una y otra vez, se deja de intentar
/// (y se pide al usuario que lo reinicie a mano) para no entrar en un bucle.
pub struct Relaunch {
    times: VecDeque<Instant>,
}

impl Relaunch {
    pub const fn new() -> Self {
        Relaunch { times: VecDeque::new() }
    }

    /// ¿Se puede relanzar ahora? Si sí, cuenta este intento.
    pub fn allow(&mut self, now: Instant) -> bool {
        while self.times.front().is_some_and(|t| now.duration_since(*t) > RELAUNCH_WINDOW) {
            self.times.pop_front();
        }
        if self.times.len() >= RELAUNCH_MAX {
            return false;
        }
        self.times.push_back(now);
        true
    }

    /// El usuario lo reinicia a mano: se vuelve a contar desde cero.
    pub fn reset(&mut self) {
        self.times.clear();
    }
}

pub static RELAUNCH: std::sync::Mutex<Relaunch> = std::sync::Mutex::new(Relaunch::new());

/// Texto para la barra de estado cuando colabide-go murió; true si hay que relanzarlo.
pub fn go_died(dead: &str, now: Instant) -> (String, bool) {
    let again = RELAUNCH.lock().map(|mut r| r.allow(now)).unwrap_or(false);
    if again {
        note(&format!("{dead} · se relanza"));
        (format!("⚠ {dead} · relanzándolo…"), true)
    } else {
        note(&format!("{dead} · se cerró {RELAUNCH_MAX} veces seguidas: no se relanza más"));
        (format!("⚠ {dead} · se cerró {RELAUNCH_MAX} veces seguidas: revisa su log y pulsa «Guardar y reiniciar el servicio» en Ajustes"), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relanzar_con_tope() {
        let mut r = Relaunch::new();
        let t0 = Instant::now();
        assert!(r.allow(t0));
        assert!(r.allow(t0 + Duration::from_secs(1)));
        assert!(r.allow(t0 + Duration::from_secs(2)));
        assert!(!r.allow(t0 + Duration::from_secs(3)), "la cuarta seguida no");
        // Pasado el tiempo, los intentos viejos ya no cuentan.
        assert!(r.allow(t0 + RELAUNCH_WINDOW + Duration::from_secs(2)));
    }

    #[test]
    fn linea_de_senal_sin_memoria() {
        let mut buf = [0u8; 256];
        let n = signal_line(&mut buf, libc::SIGTERM, 1_766_734_000);
        let s = std::str::from_utf8(&buf[..n]).unwrap();
        assert_eq!(s, "[t=1766734000] la ventana termina por una señal: SIGTERM: alguien pidió terminar el proceso (kill, pkill, el apagado…)\n");
        // Un búfer pequeño se corta sin desbordar.
        let mut small = [0u8; 8];
        assert_eq!(signal_line(&mut small, libc::SIGSEGV, 0), 8);
        assert_eq!(signal_text(12345), "señal desconocida");
    }

    #[test]
    fn guard_sigue_tras_un_panic() {
        let mut after = false;
        guard("prueba", || panic!("fallo de prueba"));
        guard("prueba", || after = true);
        assert!(after);
    }
}
