//! Conexiones SSH/SFTP (Fase 10, punto 4) con colabide-ssh (copia del motor de DuxCommander).
//!
//! Personales: el catálogo vive en la carpeta de datos de esta ventana, las contraseñas sólo en
//! el llavero del sistema (si se pide recordarlas) y nunca pasan por colabide-go ni por la sala.
//! La clave del servidor se comprueba siempre contra known_hosts y un cambio bloquea la conexión.
//!
//! Todo lo que espera a la red va en un hilo aparte; los resultados vuelven al hilo de la
//! ventana con invoke_from_event_loop. La terminal remota se pinta en la misma terminal de abajo
//! (ids "ssh:N"); el explorador sigue la carpeta que anuncie el shell (OSC 7 o el título).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use colabide_ssh::SshError;
use colabide_ssh::catalog::{self, AuthMethod, Catalog, Connection, Jump};
use colabide_ssh::client::{ConnectOptions, Hop, HostKeyDecision, HostKeyPrompt, InteractivePrompt, Prompter, Session, StoredPrompter, Target};
use colabide_ssh::secrets::{KeyringStore, MemoryStore, Secret, SecretKind, SecretStore};
use colabide_ssh::sftp::SftpVfs;
use colabide_ssh::terminal::{Terminal, TerminalEvent, TerminalOptions};
use colabide_ssh::vfs::{Vfs, WriteOptions};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};

use crate::{MainWindow, Rpc, Ssh, SshEntry, SshRow};

/// Respuesta a una pregunta: aceptar, guardar/recordar, texto.
type Answer = (bool, bool, String);

struct State {
    catalog: Catalog,
    session: Option<(String, Arc<Session>)>,
    sftp: Option<Arc<SftpVfs>>,
    cwd: PathBuf,
    entries: Vec<SshEntry>,
    terms: HashMap<String, Arc<Mutex<Terminal>>>,
    seq: u32,
    ask: Option<Sender<Answer>>,
    confirm: String,
    rpc: Option<Rpc>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State {
        catalog: Catalog::new(),
        session: None,
        sftp: None,
        cwd: PathBuf::from("/"),
        entries: Vec::new(),
        terms: HashMap::new(),
        seq: 0,
        ask: None,
        confirm: String::new(),
        rpc: None,
    });
}

fn g(ui: &MainWindow) -> Ssh<'_> {
    ui.global::<Ssh>()
}

fn catalog_path() -> PathBuf {
    crate::data_dir().join("ssh-conexiones.toml")
}

fn known_hosts() -> PathBuf {
    if let Some(p) = crate::pruebas::var_os("COLABIDE_SSH_KNOWN_HOSTS") {
        return PathBuf::from(p);
    }
    colabide_ssh::known_hosts::default_path().unwrap_or_else(|_| crate::data_dir().join("known_hosts"))
}

fn store() -> Arc<dyn SecretStore> {
    // Pruebas: nada al llavero real.
    if crate::pruebas::var_os("COLABIDE_SSH_MEMSTORE").is_some() {
        thread_local! { static M: Arc<MemoryStore> = Arc::new(MemoryStore::new()); }
        return M.with(|m| m.clone() as Arc<dyn SecretStore>);
    }
    Arc::new(KeyringStore::new("ColabIDE SSH"))
}

/// Errores de colabide-ssh (códigos estables) en castellano.
pub fn explain(e: &SshError) -> String {
    match e {
        SshError::AuthFailed => "El servidor no aceptó las credenciales.".into(),
        SshError::AuthCancelled | SshError::Cancelled => "Cancelado.".into(),
        SshError::HostKeyChanged { host, port, new, .. } => format!(
            "¡LA CLAVE DEL SERVIDOR {host}:{port} HA CAMBIADO! ({new}). Puede ser una reinstalación o alguien en medio. No se conecta: compruébalo con quien administre el servidor y, si es correcto, borra la línea vieja de known_hosts."
        ),
        SshError::HostKeyRejected => "No se confió en la clave del servidor.".into(),
        SshError::HostKeyRevoked => "La clave del servidor está revocada en known_hosts.".into(),
        SshError::HostKeyUnsupported => "Tipo de clave del servidor no admitido.".into(),
        SshError::Timeout => "El servidor no responde (tiempo agotado).".into(),
        SshError::Unreachable => "No se puede llegar al servidor (¿nombre, puerto o red?).".into(),
        SshError::AgentUnavailable => "No hay agente SSH (SSH_AUTH_SOCK) o no tiene claves.".into(),
        SshError::KeyNotFound => "No encuentro el archivo de clave.".into(),
        SshError::KeyInvalid => "El archivo de clave no es válido.".into(),
        SshError::KeyPassphraseWrong => "Frase de paso incorrecta.".into(),
        SshError::ConnectionLost => "Se perdió la conexión.".into(),
        SshError::ChannelRefused => "El servidor rechazó abrir el canal (¿SFTP desactivado?).".into(),
        SshError::NoCommonAlgorithm => "El servidor sólo usa algoritmos que no admitimos.".into(),
        SshError::InvalidTarget(w) => format!("Datos de conexión no válidos ({w})."),
        SshError::Jump(inner) => format!("En el salto: {}", explain(inner)),
        other => format!("Error SSH: {other}"),
    }
}

fn say(ui: &MainWindow, msg: impl Into<SharedString>, bad: bool) {
    g(ui).set_msg(msg.into());
    g(ui).set_msg_bad(bad);
}

fn auth_text(c: &Connection) -> &'static str {
    match c.auth {
        AuthMethod::Agent => "agente",
        AuthMethod::KeyFile { .. } => "clave",
        AuthMethod::Password => "contraseña",
        AuthMethod::KeyboardInteractive => "interactiva",
    }
}

fn show_rows(ui: &MainWindow) {
    let rows: Vec<SshRow> = ST.with(|st| {
        let st = st.borrow();
        let cur = st.session.as_ref().map(|s| s.0.clone()).unwrap_or_default();
        st.catalog
            .connections()
            .iter()
            .map(|c| SshRow {
                id: c.id.as_str().into(),
                name: c.name.as_str().into(),
                detail: format!("{}@{}{} · {}", c.user, c.host, if c.port == 22 { String::new() } else { format!(":{}", c.port) }, auth_text(c)).into(),
                connected: c.id == cur,
            })
            .collect()
    });
    g(ui).set_rows(ModelRc::new(VecModel::from(rows)));
}

fn load(ui: &MainWindow) {
    match Catalog::load(&catalog_path()) {
        Ok(rep) => {
            if !rep.rejected.is_empty() {
                say(ui, format!("{} conexión(es) del catálogo no son válidas y se ignoran.", rep.rejected.len()), true);
            }
            ST.with(|st| st.borrow_mut().catalog = rep.catalog);
        }
        Err(e) if !catalog_path().exists() => {
            let _ = e;
        }
        Err(e) => say(ui, format!("No pude leer el catálogo: {}", e.code()), true),
    }
    show_rows(ui);
}

fn save(ui: &MainWindow) {
    let r = ST.with(|st| st.borrow().catalog.save(&catalog_path()));
    if let Err(e) = r {
        say(ui, format!("No pude guardar: {}", e.code()), true);
    }
    show_rows(ui);
}

// ---------------- preguntas desde el hilo de la conexión ----------------

struct UiPrompter {
    ui: Weak<MainWindow>,
}

impl UiPrompter {
    fn ask(&self, kind: &'static str, text: String) -> Option<Answer> {
        let (tx, rx) = channel();
        let w = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            ST.with(|st| st.borrow_mut().ask = Some(tx));
            g(&ui).set_ask_input(SharedString::new());
            g(&ui).set_ask_remember(false);
            g(&ui).set_ask_text(text.into());
            g(&ui).set_ask(kind.into());
            // El panel tiene que estar a la vista para contestar.
            ui.set_show_left(true);
            ui.set_left_view("ssh".into());
        });
        let r = rx.recv_timeout(Duration::from_secs(180)).ok();
        let w = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                g(&ui).set_ask(SharedString::new());
                g(&ui).set_ask_input(SharedString::new());
            }
        });
        r
    }

    fn secret(&self, kind: &'static str, text: String, hop: &Hop<'_>, sk: SecretKind) -> Option<Secret> {
        let (ok, remember, value) = self.ask(kind, text)?;
        if !ok {
            return None;
        }
        let s = Secret::new(value);
        if remember && let Some(id) = hop.connection_id {
            let _ = store().set(id, sk, &s);
        }
        Some(s)
    }
}

impl Prompter for UiPrompter {
    fn unknown_host_key(&self, p: &HostKeyPrompt) -> HostKeyDecision {
        let text = format!(
            "Primera vez que te conectas a {}:{}. Su clave ({}) es\n{}\n¿Es la del servidor? Si puedes, compárala con quien lo administra.",
            p.host, p.port, p.key_type, p.fingerprint
        );
        match self.ask("hostkey", text) {
            Some((true, true, _)) => HostKeyDecision::AcceptAndSave,
            Some((true, false, _)) => HostKeyDecision::AcceptOnce,
            _ => HostKeyDecision::Reject,
        }
    }

    fn password(&self, hop: &Hop<'_>, attempt: u32) -> Option<Secret> {
        let again = if attempt > 0 { " (otra vez: la anterior no valió)" } else { "" };
        self.secret("password", format!("Contraseña de {}@{}{again}", hop.user, hop.host), hop, SecretKind::Password)
    }

    fn passphrase(&self, hop: &Hop<'_>, key: &Path, attempt: u32) -> Option<Secret> {
        let again = if attempt > 0 { " (incorrecta, otra vez)" } else { "" };
        self.secret("passphrase", format!("Frase de paso de {}{again}", key.display()), hop, SecretKind::Passphrase)
    }

    fn keyboard_interactive(&self, hop: &Hop<'_>, name: &str, instructions: &str, prompts: &[InteractivePrompt]) -> Option<Vec<Secret>> {
        let mut out = Vec::new();
        for p in prompts {
            let (ok, _, v) = self.ask("interactive", format!("{}@{} {name} {instructions}\n{}", hop.user, hop.host, p.text))?;
            if !ok {
                return None;
            }
            out.push(Secret::new(v));
        }
        Some(out)
    }
}

// ---------------- explorador ----------------

fn human(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{} kB", n >> 10),
        n => format!("{n} B"),
    }
}

/// Lista dir en un hilo y lo muestra.
fn list(ui: &MainWindow, dir: PathBuf) {
    let Some(vfs) = ST.with(|st| st.borrow().sftp.clone()) else { return };
    g(ui).set_busy(true);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let res = vfs.resolve_dir(&dir).and_then(|d| vfs.list(&d).map(|l| (d, l)));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            g(&ui).set_busy(false);
            match res {
                Ok((d, mut list)) => {
                    list.sort_by(|a, b| b.is_dir_like().cmp(&a.is_dir_like()).then_with(|| a.display.to_lowercase().cmp(&b.display.to_lowercase())));
                    let rows: Vec<SshEntry> = list
                        .iter()
                        .map(|e| SshEntry {
                            name: e.display.as_str().into(),
                            dir: e.is_dir_like(),
                            size: if e.is_dir_like() { SharedString::new() } else { human(e.size).into() },
                            date: SharedString::new(),
                        })
                        .collect();
                    g(&ui).set_path(d.to_string_lossy().as_ref().into());
                    g(&ui).set_entries(ModelRc::new(VecModel::from(rows.clone())));
                    ST.with(|st| {
                        let mut st = st.borrow_mut();
                        st.cwd = d;
                        st.entries = rows;
                    });
                }
                Err(e) => say(&ui, format!("No puedo abrir {}: {}", dir.display(), e), true),
            }
        });
    });
}

/// La terminal remota anunció su carpeta (OSC 7 o título "usuario@host: ruta").
pub fn term_moved(ui: &MainWindow, id: &str, dir: &str) {
    if !id.starts_with("ssh:") || !g(ui).get_follow() || g(ui).get_cur().is_empty() {
        return;
    }
    let home = ST.with(|st| st.borrow().sftp.as_ref().and_then(|v| v.home_dir().ok()));
    let path = match dir.strip_prefix('~') {
        Some(rest) => match home {
            Some(h) => h.join(rest.trim_start_matches('/')),
            None => return,
        },
        None if dir.starts_with('/') => PathBuf::from(dir),
        None => return,
    };
    if ST.with(|st| st.borrow().cwd != path) {
        list(ui, path);
    }
}

// ---------------- terminal remota ----------------

pub fn term_write(id: &str, bytes: &[u8]) {
    if let Some(t) = ST.with(|st| st.borrow().terms.get(id).cloned())
        && let Ok(t) = t.lock()
    {
        let _ = t.write(bytes);
    }
}

pub fn term_resize(id: &str, cols: usize, rows: usize) {
    if let Some(t) = ST.with(|st| st.borrow().terms.get(id).cloned())
        && let Ok(t) = t.lock()
    {
        let _ = t.resize(cols as u32, rows as u32);
    }
}

pub fn term_close(id: &str) {
    if let Some(t) = ST.with(|st| st.borrow_mut().terms.remove(id))
        && let Ok(mut t) = t.lock()
    {
        t.close();
    }
}

fn open_terminal(ui: &MainWindow, cd: Option<PathBuf>) {
    let Some((cid, sess)) = ST.with(|st| st.borrow().session.clone()) else { return };
    let label = g(ui).get_cur_label().to_string();
    let id = ST.with(|st| {
        let mut st = st.borrow_mut();
        st.seq += 1;
        format!("ssh:{}", st.seq)
    });
    let (cols, rows) = crate::terminal::size(ui);
    let w = ui.as_weak();
    let tid = id.clone();
    let cb = Box::new(move |ev: TerminalEvent| {
        let (w, tid) = (w.clone(), tid.clone());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(rpc) = ST.with(|st| st.borrow().rpc.clone()) else { return };
            match ev {
                TerminalEvent::Output(b) | TerminalEvent::ErrorOutput(b) => crate::terminal::feed(&ui, &rpc, &tid, &b),
                TerminalEvent::Exit(code) => crate::terminal::ended(&ui, &tid, &format!("[sesión SSH terminada ({code})]")),
                TerminalEvent::Closed => {
                    ST.with(|st| st.borrow_mut().terms.remove(&tid));
                    // ¿Se cerró sólo este shell o se cayó la conexión entera?
                    if ST.with(|st| st.borrow().session.as_ref().is_some_and(|(_, s)| s.is_closed())) {
                        crate::terminal::ended(&ui, &tid, "[se perdió la conexión SSH]");
                        lost(&ui);
                    } else {
                        crate::terminal::ended(&ui, &tid, "[sesión SSH cerrada]");
                    }
                }
            }
        });
    });
    let opts = TerminalOptions { cols: cols as u32, rows: rows as u32, term: "xterm-256color".into() };
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = sess.open_terminal(&opts, cb);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            match r {
                Ok(t) => {
                    let t = Arc::new(Mutex::new(t));
                    ST.with(|st| st.borrow_mut().terms.insert(id.clone(), t));
                    crate::terminal::attach(&ui, &id, &format!("SSH · {label}"));
                    ui.set_show_terminal(true);
                    if let Some(d) = cd {
                        term_write(&id, cd_line(&d).as_bytes());
                    }
                    let _ = cid;
                }
                Err(e) => say(&ui, format!("No pude abrir la terminal: {}", explain(&e)), true),
            }
        });
    });
}

fn cd_line(d: &Path) -> String {
    let q = colabide_ssh::sftp::shell_quote(d.to_string_lossy().as_bytes());
    format!(" cd {}\r", String::from_utf8_lossy(&q))
}

// ---------------- conectar ----------------

fn connect(ui: &MainWindow, id: &str) {
    if ST.with(|st| st.borrow().session.is_some()) {
        disconnect(ui);
    }
    let resolved = ST.with(|st| st.borrow().catalog.resolve(id));
    let resolved = match resolved {
        Ok(r) => r,
        Err(e) => return say(ui, format!("Conexión no válida: {}", e.code()), true),
    };
    let target = match Target::from_resolved(&resolved) {
        Ok(t) => t,
        Err(e) => return say(ui, explain(&e), true),
    };
    let label = format!("{}@{}", resolved.connection.user, resolved.connection.host);
    let initial = resolved.connection.initial_dir.clone();
    say(ui, format!("Conectando a {label}…"), false);
    g(ui).set_busy(true);
    let w = ui.as_weak();
    let prompter: Arc<dyn Prompter> = Arc::new(StoredPrompter::new(store(), UiPrompter { ui: ui.as_weak() }));
    let id = id.to_string();
    std::thread::spawn(move || {
        let opts = ConnectOptions::new(known_hosts());
        let r = Session::connect(&target, &opts, prompter, &AtomicBool::new(false)).and_then(|s| {
            let v = s.sftp()?;
            Ok((s, v))
        });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            g(&ui).set_busy(false);
            match r {
                Ok((s, vfs)) => {
                    let home = vfs.home_dir().unwrap_or_else(|_| PathBuf::from("/"));
                    let start = initial.map(PathBuf::from).unwrap_or(home);
                    ST.with(|st| {
                        let mut st = st.borrow_mut();
                        st.session = Some((id.clone(), Arc::new(s)));
                        st.sftp = Some(Arc::new(vfs));
                    });
                    g(&ui).set_cur(id.as_str().into());
                    g(&ui).set_cur_label(label.as_str().into());
                    say(&ui, format!("Conectado a {label}."), false);
                    show_rows(&ui);
                    list(&ui, start);
                }
                Err(e) => say(&ui, explain(&e), true),
            }
        });
    });
}

fn disconnect(ui: &MainWindow) {
    drop_session(ui, "[desconectado del servidor SSH]");
    say(ui, "Desconectado.", false);
}

/// La conexión se cayó (red, servidor apagado, keepalive sin respuesta).
fn lost(ui: &MainWindow) {
    let label = g(ui).get_cur_label().to_string();
    drop_session(ui, "[se perdió la conexión SSH]");
    let m = format!("Se perdió la conexión SSH con {label}. Vuelve a conectar cuando quieras.");
    say(ui, m.clone(), true);
    // Aunque el panel SSH no esté a la vista.
    ui.set_status_text(m.into());
}

/// Cierra la sesión y avisa en cada pestaña SSH, que deja de aceptar teclas para ella.
fn drop_session(ui: &MainWindow, why: &str) {
    let ids: Vec<String> = ST.with(|st| st.borrow().terms.keys().cloned().collect());
    for id in ids {
        crate::terminal::ended(ui, &id, why);
        term_close(&id);
    }
    if let Some((_, s)) = ST.with(|st| {
        let mut st = st.borrow_mut();
        st.sftp = None;
        st.entries.clear();
        st.session.take()
    }) {
        s.close();
    }
    g(ui).set_cur(SharedString::new());
    g(ui).set_entries(ModelRc::default());
    show_rows(ui);
}

/// «⟳ Reiniciar» en una pestaña SSH: otro shell en la misma conexión, en la carpeta del panel.
pub fn reopen_terminal(ui: &MainWindow) -> bool {
    if ST.with(|st| st.borrow().session.as_ref().is_none_or(|(_, s)| s.is_closed())) {
        return false;
    }
    let d = ST.with(|st| st.borrow().cwd.clone());
    open_terminal(ui, Some(d));
    true
}

pub fn notify(ui: &MainWindow, msg: &str) {
    say(ui, msg.to_string(), true);
}

thread_local! {
    static WATCH: slint::Timer = slint::Timer::default();
}

/// Vigila la conexión aunque no haya ninguna terminal abierta: si se cae, se avisa.
fn start_watch(ui: &MainWindow) {
    let w = ui.as_weak();
    WATCH.with(|t| {
        t.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(3), move || {
            let Some(ui) = w.upgrade() else { return };
            if ST.with(|st| st.borrow().session.as_ref().is_some_and(|(_, s)| s.is_closed())) {
                lost(&ui);
            }
        });
    });
}

/// Al cerrar la ventana.
pub fn shutdown() {
    let ids: Vec<String> = ST.with(|st| st.borrow().terms.keys().cloned().collect());
    for id in ids {
        term_close(&id);
    }
    if let Some((_, s)) = ST.with(|st| st.borrow_mut().session.take()) {
        s.close();
    }
}

fn downloads_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if let Some(d) = crate::pruebas::var_os("COLABIDE_SSH_DOWNLOADS") {
        return PathBuf::from(d);
    }
    for d in ["Descargas", "Downloads"] {
        if home.join(d).is_dir() {
            return home.join(d);
        }
    }
    home
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    start_watch(ui);
    ST.with(|st| st.borrow_mut().rpc = Some(rpc.clone()));
    let s = g(ui);
    let w = ui.as_weak();
    s.on_shown(move || {
        if let Some(ui) = w.upgrade() {
            load(&ui);
        }
    });
    let w = ui.as_weak();
    s.on_connect(move |id| {
        if let Some(ui) = w.upgrade() {
            connect(&ui, &id);
        }
    });
    let w = ui.as_weak();
    s.on_disconnect(move || {
        if let Some(ui) = w.upgrade() {
            disconnect(&ui);
        }
    });
    let w = ui.as_weak();
    s.on_edit(move |id| {
        let Some(ui) = w.upgrade() else { return };
        let s = g(&ui);
        let c = ST.with(|st| st.borrow().catalog.get(&id).cloned());
        s.set_f_id(id.clone());
        s.set_f_name(c.as_ref().map(|c| c.name.clone()).unwrap_or_default().into());
        s.set_f_host(c.as_ref().map(|c| c.host.clone()).unwrap_or_default().into());
        s.set_f_port(c.as_ref().map(|c| c.port).unwrap_or(22).to_string().into());
        s.set_f_user(c.as_ref().map(|c| c.user.clone()).unwrap_or_else(|| std::env::var("USER").unwrap_or_default()).into());
        let (auth, key) = match c.as_ref().map(|c| &c.auth) {
            Some(AuthMethod::KeyFile { path }) => (1, path.to_string_lossy().into_owned()),
            Some(AuthMethod::Password) => (2, String::new()),
            _ => (0, String::new()),
        };
        s.set_f_auth(auth);
        s.set_f_key(key.into());
        s.set_f_jump(match c.as_ref().and_then(|c| c.jump.clone()) {
            Some(Jump::Address(a)) => a.into(),
            Some(Jump::Connection(id)) => id.into(),
            None => SharedString::new(),
        });
        s.set_f_dir(c.as_ref().and_then(|c| c.initial_dir.clone()).unwrap_or_default().into());
        s.set_form(true);
    });
    let w = ui.as_weak();
    s.on_save_form(move || {
        let Some(ui) = w.upgrade() else { return };
        let s = g(&ui);
        let name = if s.get_f_name().trim().is_empty() { s.get_f_host().to_string() } else { s.get_f_name().to_string() };
        let mut c = match Connection::new(name.trim(), s.get_f_host().trim(), s.get_f_user().trim()) {
            Ok(c) => c,
            Err(e) => return say(&ui, format!("Revisa los datos: {}", e.code()), true),
        };
        if !s.get_f_id().is_empty() {
            c.id = s.get_f_id().to_string();
        }
        c.port = match s.get_f_port().trim().parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return say(&ui, "Puerto no válido.", true),
        };
        c.auth = match s.get_f_auth() {
            1 => {
                let k = s.get_f_key().trim().to_string();
                let k = match k.strip_prefix("~/") {
                    Some(r) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(r),
                    None => PathBuf::from(k),
                };
                AuthMethod::KeyFile { path: k }
            }
            2 => AuthMethod::Password,
            _ => AuthMethod::Agent,
        };
        let j = s.get_f_jump().trim().to_string();
        c.jump = if j.is_empty() { None } else if ST.with(|st| st.borrow().catalog.get(&j).is_some()) { Some(Jump::Connection(j)) } else { Some(Jump::Address(j)) };
        let d = s.get_f_dir().trim().to_string();
        c.initial_dir = (!d.is_empty()).then_some(d);
        let c = match catalog::normalize(c) {
            Ok(c) => c,
            Err(e) => return say(&ui, format!("Revisa los datos: {}", e.code()), true),
        };
        let r = ST.with(|st| {
            let mut st = st.borrow_mut();
            if st.catalog.get(&c.id).is_some() { st.catalog.update(c) } else { st.catalog.add(c) }
        });
        if let Err(e) = r {
            return say(&ui, format!("No se pudo guardar: {}", e.code()), true);
        }
        s.set_form(false);
        save(&ui);
        say(&ui, "Guardada.", false);
    });
    let w = ui.as_weak();
    s.on_remove(move |id| {
        let Some(ui) = w.upgrade() else { return };
        let confirmed = ST.with(|st| st.borrow().confirm == id.as_str());
        if !confirmed {
            ST.with(|st| st.borrow_mut().confirm = id.to_string());
            g(&ui).set_confirm(id);
            return;
        }
        ST.with(|st| {
            let mut st = st.borrow_mut();
            st.confirm.clear();
            let _ = st.catalog.remove(&id);
        });
        for k in [SecretKind::Password, SecretKind::Passphrase] {
            let _ = store().delete(&id, k);
        }
        g(&ui).set_confirm(SharedString::new());
        save(&ui);
    });
    let w = ui.as_weak();
    s.on_import_config(move || {
        let Some(ui) = w.upgrade() else { return };
        let Some(p) = catalog::default_ssh_config_path() else { return say(&ui, "No hay ~/.ssh/config.", true) };
        let user = std::env::var("USER").unwrap_or_default();
        match catalog::import_ssh_config(&p, &user) {
            Ok(imp) => {
                let mut added = 0;
                ST.with(|st| {
                    let mut st = st.borrow_mut();
                    for h in imp.hosts {
                        if st.catalog.get(&h.connection.id).is_none() && st.catalog.add(h.connection).is_ok() {
                            added += 1;
                        }
                    }
                });
                save(&ui);
                say(&ui, format!("Importadas {added} conexión(es) de ~/.ssh/config (sólo se lee, no se cambia)."), false);
            }
            Err(e) => say(&ui, format!("No pude leer ~/.ssh/config: {}", e.code()), true),
        }
    });
    let w = ui.as_weak();
    s.on_answer(move |ok, keep| {
        let Some(ui) = w.upgrade() else { return };
        let text = g(&ui).get_ask_input().to_string();
        g(&ui).set_ask_input(SharedString::new());
        if let Some(tx) = ST.with(|st| st.borrow_mut().ask.take()) {
            let _ = tx.send((ok, keep, text));
        }
    });
    let w = ui.as_weak();
    s.on_open(move |e| {
        let Some(ui) = w.upgrade() else { return };
        if !e.dir {
            return;
        }
        let d = ST.with(|st| st.borrow().cwd.join(e.name.as_str()));
        list(&ui, d);
    });
    let w = ui.as_weak();
    s.on_up(move || {
        let Some(ui) = w.upgrade() else { return };
        let d = ST.with(|st| st.borrow().cwd.parent().map(Path::to_path_buf));
        if let Some(d) = d {
            list(&ui, d);
        }
    });
    let w = ui.as_weak();
    s.on_go(move |p| {
        if let Some(ui) = w.upgrade() {
            list(&ui, PathBuf::from(p.as_str()));
        }
    });
    let w = ui.as_weak();
    s.on_refresh(move || {
        let Some(ui) = w.upgrade() else { return };
        let d = ST.with(|st| st.borrow().cwd.clone());
        list(&ui, d);
    });
    let w = ui.as_weak();
    s.on_terminal(move || {
        let Some(ui) = w.upgrade() else { return };
        let d = ST.with(|st| st.borrow().cwd.clone());
        open_terminal(&ui, Some(d));
    });
    let w = ui.as_weak();
    s.on_cd_here(move || {
        let Some(ui) = w.upgrade() else { return };
        let d = ST.with(|st| st.borrow().cwd.clone());
        match crate::terminal::current_id(&ui).filter(|id| id.starts_with("ssh:")) {
            Some(id) => term_write(&id, cd_line(&d).as_bytes()),
            None => open_terminal(&ui, Some(d)),
        }
    });
    let w = ui.as_weak();
    s.on_download(move |e| {
        let Some(ui) = w.upgrade() else { return };
        let Some(vfs) = ST.with(|st| st.borrow().sftp.clone()) else { return };
        let src = ST.with(|st| st.borrow().cwd.join(e.name.as_str()));
        // Nunca un nombre con rutas: sólo el nombre del archivo, en Descargas.
        let Some(name) = Path::new(e.name.as_str()).file_name().map(|n| n.to_owned()) else { return };
        let dst = downloads_dir().join(&name);
        if dst.exists() {
            return say(&ui, format!("Ya existe {}: no se sobrescribe.", dst.display()), true);
        }
        say(&ui, format!("Bajando {}…", e.name), false);
        let w = ui.as_weak();
        std::thread::spawn(move || {
            let r = (|| -> Result<u64, String> {
                let mut rd = vfs.open_read(&src, 0).map_err(|e| e.to_string())?;
                let part = dst.with_extension("colabide-parcial");
                let mut f = std::fs::File::create(&part).map_err(|e| e.to_string())?;
                let n = std::io::copy(&mut rd, &mut f).map_err(|e| e.to_string())?;
                std::fs::rename(&part, &dst).map_err(|e| e.to_string())?;
                Ok(n)
            })();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    match r {
                        Ok(n) => say(&ui, format!("Bajado a {} ({}).", dst.display(), human(n)), false),
                        Err(e) => say(&ui, format!("No se pudo bajar: {e}"), true),
                    }
                }
            });
        });
    });
    let w = ui.as_weak();
    s.on_upload(move |p| {
        let Some(ui) = w.upgrade() else { return };
        let Some(vfs) = ST.with(|st| st.borrow().sftp.clone()) else { return };
        let local = PathBuf::from(p.trim());
        let Some(name) = local.file_name().map(|n| n.to_owned()) else { return say(&ui, "Escribe la ruta de un archivo.", true) };
        if !local.is_file() {
            return say(&ui, "Ese archivo no existe en tu equipo.", true);
        }
        let dst = ST.with(|st| st.borrow().cwd.join(&name));
        say(&ui, format!("Subiendo {}…", name.to_string_lossy()), false);
        let w = ui.as_weak();
        std::thread::spawn(move || {
            let r = (|| -> Result<u64, String> {
                let mut f = std::fs::File::open(&local).map_err(|e| e.to_string())?;
                let mut wr = vfs.open_write(&dst, WriteOptions { create_new: true, append: false }).map_err(|e| e.to_string())?;
                let n = std::io::copy(&mut f, &mut wr).map_err(|e| e.to_string())?;
                wr.finish().map_err(|e| e.to_string())?;
                Ok(n)
            })();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = w.upgrade() else { return };
                match r {
                    Ok(n) => {
                        say(&ui, format!("Subido ({}).", human(n)), false);
                        g(&ui).set_upload_path(SharedString::new());
                        let d = ST.with(|st| st.borrow().cwd.clone());
                        list(&ui, d);
                    }
                    Err(e) if e.contains("already_exists") => say(&ui, "Ya hay un archivo con ese nombre ahí: no se sobrescribe.", true),
                    Err(e) => say(&ui, format!("No se pudo subir: {e}"), true),
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errores_en_castellano() {
        assert!(explain(&SshError::HostKeyChanged { host: "h".into(), port: 22, old: vec![], new: "SHA256:x".into() }).contains("HA CAMBIADO"));
        assert!(explain(&SshError::Jump(Box::new(SshError::AuthFailed))).starts_with("En el salto"));
        assert_eq!(cd_line(Path::new("/tmp/a b")), " cd '/tmp/a b'\r");
        assert_eq!(human(1536), "1 kB");
    }
}
