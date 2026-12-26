#![recursion_limit = "256"]
//! colabide-ui: ventana Slint. No habla con el core Rust: todo pasa por colabide-go (IPC).
//!
//! Socket: $COLABIDE_SOCKET o ~/.colabide/<$COLABIDE_INSTANCE|default>/ui.sock

slint::include_modules!();

mod api;
mod jsontree;
mod vigia;
mod ai_admin;
mod exts;
mod icontheme;
mod webview;
mod ctr;
mod tools;
mod ssh;
mod db;
#[cfg(feature = "pruebas")]
mod guia;
mod pruebas;
mod sqlassist;
mod editor;
mod vista;
mod sysmon;
mod ext;
mod git;
mod keymap;
mod call;
mod chat;
mod terminal;
mod vscode;
mod contrib;
mod snippets;
mod tasks;
mod multicursor;
mod textmate;
mod theme;
mod timeline;
mod highlight;
mod lsp;
mod imgview;
mod rustmode;
mod disk;
mod debug;
mod md;
mod migrate;
mod syntax;
mod textops;
mod tree;
mod settings;
mod treeview;
mod extperf;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use slint::{Model, ModelRc, SharedString, VecModel};

use editor::ED;

thread_local! {
    /// Id del tema elegido en Ajustes (puede ser de una extensión que aún no cargó).
    static THEME_WANTED: RefCell<String> = RefCell::new("dark".into());
    /// Sala de la que ya se pidieron todos los diagnósticos.
    static DIAG_ROOM: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Conexión con colabide-go: escritor + qué método corresponde a cada id.
#[derive(Clone, Default)]
struct Rpc {
    stream: Arc<Mutex<Option<UnixStream>>>,
    calls: Arc<Mutex<(u64, HashMap<u64, (String, Value)>)>>,
}

impl Rpc {
    fn call(&self, method: &str, params: Value) {
        let id = {
            let mut c = self.calls.lock().unwrap();
            c.0 += 1;
            let id = c.0;
            c.1.insert(id, (method.to_string(), params.clone()));
            id
        };
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Some(s) = self.stream.lock().unwrap().as_mut() {
            let _ = writeln!(s, "{msg}");
        }
    }

    fn method_of(&self, id: u64) -> Option<(String, Value)> {
        self.calls.lock().unwrap().1.remove(&id)
    }

    /// Pide todo lo que la UI muestra (al conectar y tras cambios).
    fn refresh(&self) {
        self.call("status", json!({}));
        self.call("peers", json!({}));
        self.call("quarantine.list", json!({}));
        self.call("ext.list", json!({}));
        self.call("net.paths", json!({}));
        crate::ai_admin::initial(self); // permisos y modelo de Gestionar IA (una vez)
    }
}

fn socket_path() -> PathBuf {
    if let Ok(p) = crate::pruebas::var("COLABIDE_SOCKET") {
        return p.into();
    }
    let instance = crate::pruebas::var("COLABIDE_INSTANCE").unwrap_or_else(|_| "default".into());
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".colabide").join(instance).join("ui.sock")
}

fn instance() -> String {
    crate::pruebas::var("COLABIDE_INSTANCE").unwrap_or_else(|_| "default".into())
}

pub(crate) fn data_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".colabide").join(instance())
}

// ---------------- colabide-go lanzado por la UI ----------------

/// Proceso colabide-go que arrancó esta ventana (si lo arrancó ella).
static GO_CHILD: Mutex<Option<std::process::Child>> = Mutex::new(None);
/// La UI puede (re)arrancar colabide-go: al principio y tras "reiniciar el servicio".
static MAY_SPAWN: AtomicBool = AtomicBool::new(true);

/// Busca colabide-go: junto al ejecutable (y, sólo en desarrollo, la variable de pruebas, el repo
/// (target/release → go/colabide-go) o en el PATH.
fn find_go() -> Option<PathBuf> {
    if let Ok(p) = crate::pruebas::var("COLABIDE_GO") {
        return Some(p.into());
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    #[allow(unused_mut)]
    let mut candidates = vec![dir.join("colabide-go")];
    // Sólo en desarrollo: el del repo o el del PATH. En la versión final, únicamente el que va
    // junto a la UI (nadie puede colarle otro programa con ese nombre por el PATH).
    #[cfg(feature = "pruebas")]
    {
        if let Some(root) = dir.parent().and_then(|p| p.parent()) {
            candidates.push(root.join("go/colabide-go/colabide-go"));
        }
        if let Ok(path) = std::env::var("PATH") {
            candidates.extend(std::env::split_paths(&path).map(|d| d.join("colabide-go")));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn spawn_go() -> Result<PathBuf, String> {
    use std::os::unix::process::CommandExt;
    let bin = find_go().ok_or("no encuentro colabide-go junto a la aplicación: reinstala ColabIDE")?;
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let log_path = dir.join("colabide-go.log");
    // El log de la vez anterior se guarda como .1 (si murió, ahí está por qué; al relanzarlo no se pierde).
    if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 0) {
        let _ = std::fs::rename(&log_path, dir.join("colabide-go.log.1"));
    }
    let log = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("-instance").arg(instance());
    if let Ok(port) = crate::pruebas::var("COLABIDE_PORT") {
        cmd.arg("-port").arg(port);
    }
    cmd.stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log);
    // Si la UI muere de golpe, el kernel manda SIGTERM a colabide-go (guarda y cierra).
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| format!("{}: {e}", bin.display()))?;
    *GO_CHILD.lock().unwrap() = Some(child);
    Ok(log_path)
}

/// Si colabide-go (lanzado por nosotros) terminó, devuelve la última línea de su log.
fn go_exited() -> Option<String> {
    let mut slot = GO_CHILD.lock().unwrap();
    let child = slot.as_mut()?;
    match child.try_wait() {
        Ok(Some(status)) => {
            *slot = None;
            let log = std::fs::read_to_string(data_dir().join("colabide-go.log")).unwrap_or_default();
            let last = log.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").to_string();
            Some(format!("colabide-go se cerró ({status}): {last}"))
        }
        _ => None,
    }
}

/// Al cerrar la ventana: SIGTERM para que guarde los documentos, y esperar un poco.
fn stop_go() {
    if let Some(mut child) = GO_CHILD.lock().unwrap().take() {
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        for _ in 0..30 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
    }
}

// ---------------- ajustes de la UI (ui.json) ----------------

fn settings_path() -> PathBuf {
    data_dir().join("ui.json")
}

fn load_settings(ui: &MainWindow) {
    let Ok(text) = settings::read_limited(&settings_path(), settings::JSON_MAX) else { return };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return };
    let b = |k: &str, d: bool| v.get(k).and_then(Value::as_bool).unwrap_or(d);
    ui.set_show_left(b("show_left", true));
    ui.set_show_right(b("show_right", true));
    ui.set_show_terminal(b("show_terminal", false));
    // «wv» (vista web lateral) no se restaura: su contenedor se elige otra vez en la barra.
    // «tree» (vista de árbol de una extensión) tampoco: su contenedor se elige en la barra.
    if let Some(s) = v.get("left_view").and_then(Value::as_str).filter(|s| *s != "wv" && *s != "tree") {
        ui.set_left_view(s.into());
    }
    if let Some(s) = v.get("bottom_view").and_then(Value::as_str).filter(|s| matches!(*s, "terminal" | "problems" | "output" | "call")) {
        ui.set_bottom_view(s.into());
    }
    if let Some(n) = v.get("font_size").and_then(Value::as_i64) {
        ui.set_editor_font_size(n.clamp(9, 28) as i32);
    }
    if let Some(b) = v.get("git_share_identity").and_then(Value::as_bool) {
        ui.set_git_share_identity(b);
    }
    if let Some(k) = v.get("keys") {
        keymap::load(k);
    }
    if let Some(id) = v.get("theme").and_then(Value::as_str) {
        // Si es de una extensión aún no cargada, se vuelve a elegir al llegar ext.list.
        THEME_WANTED.with(|w| *w.borrow_mut() = id.to_string());
        theme::select(ui, id);
    }
    if let Some(id) = v.get("icon_theme").and_then(Value::as_str) {
        // Se aplica cuando llegue vscode.list con las extensiones instaladas.
        icontheme::select(id);
    }
    if let Some(m) = chat::mode_from_settings(&v) {
        ui.set_chat_provider(m);
    }
    if let Some(b) = v.get("timeline_open").and_then(Value::as_bool) {
        ui.set_tl_open(b);
    }
    // Última herramienta usada: el icono de Herramientas vuelve a ella.
    if let Some(t) = v.get("tools_tool").and_then(Value::as_str).filter(|t| tools::is_tool(t)) {
        ui.global::<Tools>().set_tool(t.into());
    }
    if let Some(n) = v.get("history_max_entries").and_then(Value::as_i64) {
        ui.set_hist_max_entries(n.clamp(1, 1000) as i32);
    }
    if let Some(n) = v.get("history_max_kb").and_then(Value::as_i64) {
        ui.set_hist_max_kb(n.clamp(1, 16384) as i32);
    }
    if let Some(m) = v.get("autosave").and_then(Value::as_str).filter(|m| ["focus", "delay", "manual"].contains(m)) {
        ui.set_autosave_mode(m.into());
    }
    if let Some(n) = v.get("tab_width").and_then(Value::as_i64) {
        ui.set_tab_width(n.clamp(1, 8) as i32);
        editor::set_tab_width(n as usize);
    }
    let recents: Vec<SharedString> =
        v.get("recents").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(Into::into).collect();
    if let Some(first) = recents.first() {
        ui.set_browse_path(first.clone());
    }
    ui.set_recents(ModelRc::new(VecModel::from(recents)));
    extperf::load_idle(&v); // vscode_idle_minutes: apagado del host de extensiones por inactividad
}

fn save_settings(ui: &MainWindow) {
    let recents: Vec<String> = ui.get_recents().iter().map(|s| s.to_string()).collect();
    let v = json!({
        "show_left": ui.get_show_left(),
        "show_right": ui.get_show_right(),
        "show_terminal": ui.get_show_terminal(),
        "left_view": ui.get_left_view().as_str(),
        "bottom_view": ui.get_bottom_view().as_str(),
        "font_size": ui.get_editor_font_size(),
        "tab_width": ui.get_tab_width(),
        "autosave": ui.get_autosave_mode().as_str(),
        "git_share_identity": ui.get_git_share_identity(),
        "timeline_open": ui.get_tl_open(),
        "tools_tool": ui.global::<Tools>().get_tool().as_str(),
        "chat_provider": chat::provider_name(ui.get_chat_provider()),
        "theme": THEME_WANTED.with(|w| w.borrow().clone()),
        "icon_theme": icontheme::wanted(),
        "keys": keymap::to_json(),
        "history_max_entries": ui.get_hist_max_entries(),
        "history_max_kb": ui.get_hist_max_kb(),
        "recents": recents,
        "vscode_idle_minutes": extperf::idle_minutes(),
    });
    // Temporal + renombrar: un corte de luz no deja ui.json a medias.
    let _ = settings::write_atomic(&settings_path(), &serde_json::to_vec_pretty(&v).unwrap_or_default());
}

/// settings.json: ajustes del servicio que lee colabide-go al arrancar.
fn service_settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

fn load_service_settings(ui: &MainWindow) {
    let v: Value = std::fs::read_to_string(service_settings_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    ui.set_set_alias(s(&v, "alias"));
    ui.set_set_port(v.get("port").and_then(Value::as_u64).map(|p| p.to_string()).unwrap_or_default().into());
    ui.set_set_download(s(&v, "download_dir"));
}

fn save_service_settings(alias: &str, port: &str, download: &str) -> Result<(), String> {
    let mut v: serde_json::Map<String, Value> = std::fs::read_to_string(service_settings_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut put = |k: &str, val: Value| {
        if val.is_null() || val.as_str() == Some("") {
            v.remove(k);
        } else {
            v.insert(k.into(), val);
        }
    };
    put("alias", json!(alias.trim()));
    let port = port.trim();
    if port.is_empty() {
        put("port", Value::Null);
    } else {
        match port.parse::<u16>() {
            Ok(p) if p >= 1024 => put("port", json!(p)),
            _ => return Err(format!("puerto no válido: {port} (1024–65535)")),
        }
    }
    put("download_dir", json!(download.trim()));
    settings::write_atomic(&service_settings_path(), &serde_json::to_vec_pretty(&Value::Object(v)).unwrap_or_default()).map_err(|e| e.to_string())
}

fn add_recent(ui: &MainWindow, folder: &str) {
    if folder.is_empty() {
        return;
    }
    let mut list: Vec<SharedString> = ui.get_recents().iter().filter(|s| s.as_str() != folder).collect();
    list.insert(0, folder.into());
    list.truncate(8);
    ui.set_recents(ModelRc::new(VecModel::from(list)));
    save_settings(ui);
}

/// Lista las subcarpetas visibles de \`path\` ("" o "~" = HOME).
fn browse(ui: &MainWindow, path: &str) {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let raw = match path.trim() {
        "" | "~" => home.clone(),
        p if p.starts_with("~/") => format!("{home}{}", &p[1..]),
        p => p.to_string(),
    };
    let dir = match std::fs::canonicalize(&raw) {
        Ok(d) if d.is_dir() => d,
        _ => {
            ui.set_status_text(format!("no existe la carpeta {raw}").into());
            return;
        }
    };
    let mut dirs: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    dirs.sort_by_key(|d| d.to_lowercase());
    let shown = dir.display().to_string();
    // "/" + "/x" daría "//x": la raíz se muestra sin barra final.
    ui.set_browse_path(if shown == "/" { "".into() } else { shown.into() });
    ui.set_browse_dirs(ModelRc::new(VecModel::from(dirs.into_iter().map(SharedString::from).collect::<Vec<_>>())));
}

/// Depuración: COLABIDE_SNAPSHOT=archivo.png guarda una captura de la ventana
/// tras COLABIDE_SNAPSHOT_DELAY ms (3000) y cierra. COLABIDE_SNAPSHOT_OPEN=ruta
/// abre ese archivo del proyecto; COLABIDE_SNAPSHOT_DIALOG=1 muestra "Abrir carpeta".
#[cfg(feature = "pruebas")]
fn snapshot_hook(ui: &MainWindow) {
    let Ok(out) = crate::pruebas::var("COLABIDE_SNAPSHOT") else { return };
    let delay = crate::pruebas::var("COLABIDE_SNAPSHOT_DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(3000);
    if crate::pruebas::var("COLABIDE_SNAPSHOT_DIALOG").is_ok() {
        ui.set_show_open_dialog(true);
        browse(ui, "~");
    }
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(delay), move || {
        let Some(ui) = weak.upgrade() else { return };
        let res = ui.window().take_snapshot().map_err(|e| e.to_string()).and_then(|buf| {
            let f = std::fs::File::create(&out).map_err(|e| e.to_string())?;
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), buf.width(), buf.height());
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().map_err(|e| e.to_string())?;
            w.write_image_data(buf.as_bytes()).map_err(|e| e.to_string())
        });
        if let Err(e) = res {
            eprintln!("captura: {e}");
        }
        let _ = slint::quit_event_loop();
    });
}

/// Captura de la ventana del IDE en un PNG (pruebas). Las vistas web nativas (wry) no salen:
/// son ventanas aparte del sistema y la captura sólo dibuja lo de Slint.
#[cfg(feature = "pruebas")]
fn snap_now(ui: &MainWindow, out: &str) -> Result<(), String> {
    let buf = ui.window().take_snapshot().map_err(|e| e.to_string())?;
    let f = std::fs::File::create(out).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), buf.width(), buf.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| e.to_string())?;
    w.write_image_data(buf.as_bytes()).map_err(|e| e.to_string())
}

// ---------------- estado de pestañas, árbol y búsquedas ----------------

thread_local! {
    static TREE: RefCell<tree::Tree> = RefCell::new(tree::Tree::default());
    /// Letras tecleadas en el explorador para buscar (se acumulan unos 700 ms).
    static TREE_TYPE: RefCell<tree::TypeAhead> = RefCell::new(tree::TypeAhead::default());
    /// Rutas de las pestañas abiertas, en orden.
    static TABS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Editores de las pestañas que no están delante (la activa vive en ED).
    static PARKED: RefCell<HashMap<String, editor::Editor>> = RefCell::new(HashMap::new());
    /// Rutas que este IDE está renombrando o borrando (doc.fs pendiente). El core suelta sus
    /// documentos antes y avisa con doc_reset: no hay que reabrir la ruta vieja.
    static FS_PENDING: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Pestañas que son un vistazo (archivo de más de 4 MiB): sin documento en el core.
    static PEEKED: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
    /// Archivo del aviso de recorte que está en la barra de estado: al pasar a otro, se quita.
    static NOTICE_OF: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Líneas visibles del editor (primera, cuántas).
    static VIEWPORT: Cell<(usize, usize)> = const { Cell::new((0, 60)) };
    static PALETTE: RefCell<Vec<PaletteItem>> = const { RefCell::new(Vec::new()) };
    /// Lo escrito en la paleta (para showInputBox de las extensiones de VS Code).
    static PALETTE_TEXT: RefCell<String> = const { RefCell::new(String::new()) };
    /// Selección pendiente tras abrir un archivo: (ruta, offset, largo) en el documento.
    static JUMP: RefCell<Option<(String, usize, usize)>> = const { RefCell::new(None) };
    /// Ruta a borrar cuando se confirme.
    static TO_DELETE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    /// Portapapeles del explorador: (cortar, rutas).
    static TREE_CLIP: RefCell<(bool, Vec<String>)> = const { RefCell::new((false, Vec::new())) };
    /// Cuándo se abrió un archivo con un clic en el explorador (para no quitarle el foco).
    static TREE_OPEN: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    static LAST_SEARCH: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

const COMMANDS: &[(&str, &str, &str)] = &[
    ("save", "Guardar", "Ctrl+S"),
    ("complete", "Completar", "Ctrl+Espacio"),
    ("hover", "Mostrar información del símbolo", "Ctrl+I"),
    ("definition", "Ir a la definición", "F12"),
    ("rename", "Renombrar símbolo", "F2"),
    ("format", "Formatear documento", "Mayús+Alt+F"),
    ("problems", "Ver problemas", "Ctrl+Mayús+M"),
    ("next-problem", "Siguiente problema", "F8"),
    ("prev-problem", "Problema anterior", "Mayús+F8"),
    ("lsp-status", "Estado de los servidores de lenguaje", ""),
    ("toggle-comment", "Comentar/descomentar líneas", "Ctrl+/"),
    ("move-line-up", "Mover línea arriba", "Alt+↑"),
    ("move-line-down", "Mover línea abajo", "Alt+↓"),
    ("copy-line-up", "Duplicar línea arriba", "Mayús+Alt+↑"),
    ("copy-line-down", "Duplicar línea abajo", "Mayús+Alt+↓"),
    ("delete-line", "Borrar línea", "Ctrl+Mayús+K"),
    ("select-line", "Seleccionar línea", "Ctrl+L"),
    ("select-next", "Seleccionar palabra / añadir cursor en la siguiente aparición", "Ctrl+D"),
    ("cursor-add-above", "Añadir cursor arriba", "Ctrl+Alt+↑"),
    ("cursor-add-below", "Añadir cursor abajo", "Ctrl+Alt+↓"),
    ("cursors-clear", "Quitar los cursores extra", "Esc"),
    ("indent", "Aumentar sangría", "Ctrl+]"),
    ("outdent", "Reducir sangría", "Ctrl+["),
    ("undo", "Deshacer (sólo lo tuyo)", "Ctrl+Z"),
    ("redo", "Rehacer", "Ctrl+Y"),
    ("find", "Buscar en el archivo", "Ctrl+F"),
    ("replace", "Reemplazar en el archivo", "Ctrl+H"),
    ("search", "Buscar en el proyecto", "Ctrl+Mayús+F"),
    ("quick-open", "Ir a un archivo…", "Ctrl+P"),
    ("new-file", "Nuevo archivo", "Ctrl+N"),
    ("new-dir", "Nueva carpeta", "Ctrl+Mayús+N"),
    ("close-tab", "Cerrar pestaña", "Ctrl+W"),
    ("db-run", "Base de datos: ejecutar la sentencia actual", "Ctrl+Intro"),
    ("db-run-all", "Base de datos: ejecutar el script entero", "Ctrl+Mayús+Intro"),
    ("db-open", "Base de datos: abrir el gestor", ""),
    ("debug-start", "Depurar: iniciar o continuar", "F5"),
    ("debug-stop", "Depurar: parar", "Mayús+F5"),
    ("debug-bp", "Depurar: poner o quitar punto de interrupción", "F9"),
    ("debug-next", "Depurar: paso sobre", "F10"),
    ("debug-in", "Depurar: entrar", "F11"),
    ("debug-out", "Depurar: salir", "Mayús+F11"),
    ("debug-restart", "Depurar: reiniciar", ""),
    ("debug-pause", "Depurar: pausa", ""),
    ("debug-view", "Depurar: abrir la vista Ejecutar y depurar", ""),
    ("close-all", "Cerrar todas las pestañas", ""),
    ("next-tab", "Pestaña siguiente", "Ctrl+Tab"),
    ("prev-tab", "Pestaña anterior", "Ctrl+Mayús+Tab"),
    ("open-folder", "Abrir carpeta…", "Ctrl+O"),
    ("refresh", "Recargar el explorador", ""),
    ("explorer", "Mostrar el explorador", "Ctrl+Mayús+E"),
    ("toggle-left", "Mostrar/ocultar panel izquierdo", "Ctrl+B"),
    ("toggle-right", "Mostrar/ocultar colaboración", ""),
    ("toggle-terminal", "Mostrar/ocultar terminal", "Ctrl+J"),
    ("run-task", "Ejecutar tarea (.vscode/tasks.json)", ""),
    ("md-preview", "Vista previa de Markdown", "Ctrl+Mayús+V"),
    ("rust-mode", "Rust: modo de análisis (cuánto trabaja rust-analyzer)", ""),
    ("disk-space", "Espacio en disco: cachés y compilaciones (qué ocupa y qué borrar)", ""),
    ("settings", "Abrir ajustes", "Ctrl+,"),
    ("git", "Control de código (Git)", "Ctrl+Mayús+G"),
    ("git-commit", "Git: Commit", ""),
    ("git-pull", "Git: Pull", ""),
    ("git-push", "Git: Push", ""),
    ("git-fetch", "Git: Fetch", ""),
    ("git-publish", "Git: Publicar en GitHub…", ""),
    ("git-remote-add", "Git: Añadir remoto…", ""),
    ("git-clone", "Git: Clonar repositorio…", ""),
    ("git-branch-new", "Git: Nueva rama…", ""),
    ("git-checkout", "Git: Cambiar de rama…", ""),
    ("git-stash", "Git: Stash", ""),
    ("git-merge-abort", "Git: Abortar merge", ""),
    ("font-up", "Aumentar fuente", "Ctrl++"),
    ("font-down", "Reducir fuente", "Ctrl+-"),
];

fn on_mcp_servers(ui: &MainWindow, res: &Value) {
    let rows: Vec<McpRow> = res["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let st = |k: &str| s[k].as_str().unwrap_or_default().to_string();
            let (state, ok) = if s["disabled"].as_bool() == Some(true) {
                ("desactivado".to_string(), true)
            } else if s["pending"].as_bool() == Some(true) {
                // Se enseña la orden exacta: es lo que se ejecutaría al aprobar.
                let args: Vec<&str> = s["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str()).collect();
                let what = if st("url").is_empty() { format!("{} {}", st("command"), args.join(" ")) } else { st("url") };
                (format!("{} · {}", st("problem"), what.trim()), false)
            } else if !st("problem").is_empty() {
                (st("problem"), false)
            } else if s["running"].as_bool() == Some(true) {
                (format!("en marcha · {} herramientas", s["tools"].as_i64().unwrap_or(0)), true)
            } else if !st("error").is_empty() {
                (st("error"), false)
            } else {
                (format!("parado · {}", st("transport")), true)
            };
            McpRow { name: st("name").into(), source: st("source").into(), state: state.into(), ok, pending: s["pending"].as_bool() == Some(true) }
        })
        .collect();
    if rows.is_empty() {
        ui.set_mcp_msg("No hay servidores MCP configurados en ninguna de esas herramientas.".into());
    }
    ui.set_mcp_rows(ModelRc::new(VecModel::from(rows)));
}

thread_local! {
    /// Archivos de la barra de aviso de compilación (el primero se abre con «Ver»).
    static BUILD_ALERTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn on_build_alerts(ui: &MainWindow, res: &Value) {
    let items: Vec<(String, String)> = res["alerts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| (a["path"].as_str().unwrap_or_default().to_string(), a["alias"].as_str().unwrap_or_default().to_string()))
        .collect();
    let text = match items.as_slice() {
        [] => String::new(),
        [(p, who)] => format!("{who} cambió {p}, que se ejecuta al compilar o instalar: revísalo antes de compilar"),
        [(p, who), rest @ ..] => format!("{who} cambió {p} y {} más que se ejecutan al compilar o instalar: revísalos antes de compilar", rest.len()),
    };
    ui.set_build_alert(text.into());
    BUILD_ALERTS.with(|b| *b.borrow_mut() = items.into_iter().map(|i| i.0).collect());
}

fn command_title(id: &str) -> String {
    COMMANDS.iter().find(|c| c.0 == id).map(|c| c.1.to_string()).unwrap_or_else(|| match id {
        "palette" => "Paleta de comandos".into(),
        "copy-line" => "Copiar línea (sin selección)".into(),
        "cut-line" => "Cortar línea (sin selección)".into(),
        o => o.to_string(),
    })
}

/// Filas de Ajustes → Atajos.
fn refresh_keys(ui: &MainWindow) {
    let rows: Vec<KeyRow> = keymap::DEFAULTS
        .iter()
        .map(|(cmd, _, _)| KeyRow {
            cmd: (*cmd).into(),
            title: command_title(cmd).into(),
            keys: keymap::label(cmd).unwrap_or_default().into(),
            changed: keymap::is_changed(cmd),
        })
        .collect();
    ui.set_key_rows(ModelRc::new(VecModel::from(rows)));
}

fn badge(path: &str) -> (SharedString, slint::Color) {
    let (b, (r, g, bl)) = tree::file_badge(tree::name_of(path));
    (b.into(), slint::Color::from_rgb_u8(r, g, bl))
}

thread_local! {
    /// Carpetas del árbol que son enlaces simbólicos (ruta -> destino escrito en el enlace).
    static TREE_LINKS: RefCell<std::collections::HashMap<String, String>> = RefCell::new(Default::default());
}

/// Elige el tema de iconos ("" = los del IDE), lo guarda y repinta el árbol.
fn set_icon_theme(ui: &MainWindow, id: &str) {
    icontheme::select(id);
    icon_themes_ui(ui);
    refresh_tree(ui);
    save_settings(ui);
}

/// Selector de Ajustes: «Los de ColabIDE» + los temas de las extensiones instaladas.
fn icon_themes_ui(ui: &MainWindow) {
    let list = icontheme::list();
    let want = icontheme::wanted();
    let mut names: Vec<SharedString> = vec!["Los de ColabIDE".into()];
    names.extend(list.iter().map(|a| SharedString::from(a.label.as_str())));
    ui.set_icon_theme_names(ModelRc::new(VecModel::from(names)));
    ui.set_icon_theme_index(list.iter().position(|a| a.id == want).map(|i| i as i32 + 1).unwrap_or(0));
    let err = icontheme::error();
    ui.set_icon_theme_msg(
        if !err.is_empty() {
            format!("⚠ {err}")
        } else if !want.is_empty() && !list.iter().any(|a| a.id == want) {
            "El tema elegido no está instalado o su extensión está desactivada: se usan los del IDE (vuelve solo al activarla).".into()
        } else if list.is_empty() {
            "Instala uno en Extensiones (p. ej. Material Icon Theme) y aparecerá aquí.".into()
        } else {
            String::new()
        }
        .into(),
    );
}

fn refresh_tree(ui: &MainWindow) {
    let light = ui.global::<Theme>().get_light();
    let active = ED.with(|e| e.borrow().path.clone());
    let (rows, seed) = TREE.with(|t| {
        let t = t.borrow();
        (t.rows(), t.edit_seed())
    });
    let rows: Vec<TreeRow> = rows
        .into_iter()
        .map(|r| {
            let (b, tint) = badge(&r.name);
            let (g, gc) = git::decorate(&r.path, r.dir);
            let icon = icontheme::image_for(tree::name_of(&r.path), r.dir, r.open, light);
            TreeRow {
                active: !r.dir && r.path == active,
                name: TREE_LINKS
                    .with(|l| l.borrow().get(&r.path).map(|to| format!("{}  → {to}", r.name)))
                    .unwrap_or_else(|| r.name.clone())
                    .into(),
                path: r.path.into(),
                depth: r.depth as i32,
                dir: r.dir,
                open: r.open,
                editing: r.editing,
                selected: r.selected,
                badge: b,
                tint,
                git: g.into(),
                git_color: gc,
                has_icon: icon.is_some(),
                icon: icon.unwrap_or_default(),
            }
        })
        .collect();
    ui.set_tree_edit_seed(seed.0.into());
    ui.set_tree_edit_select_end(seed.1 as i32);
    ui.set_tree_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_tree_root_selected(TREE.with(|t| t.borrow().selected.is_empty()));
}

fn refresh_tabs(ui: &MainWindow) {
    let (active, active_dirty) = ED.with(|e| {
        let e = e.borrow();
        (e.path.clone(), e.dirty)
    });
    let rows: Vec<TabRow> = TABS.with(|t| {
        t.borrow()
            .iter()
            .map(|p| {
                let dirty = if *p == active { active_dirty } else { PARKED.with(|m| m.borrow().get(p).map(|e| e.dirty).unwrap_or(false)) };
                let (b, tint) = badge(p);
                TabRow { path: p.as_str().into(), name: tree::name_of(p).into(), dirty, active: *p == active, badge: b, tint }
            })
            .collect()
    });
    ui.set_tabs(ModelRc::new(VecModel::from(rows)));
}

fn kind_color(k: highlight::Kind) -> slint::Color {
    theme::syntax_color(k)
}

/// Recalcula el resaltado de las líneas visibles.
fn highlight_now(ui: &MainWindow) {
    // Las marcas de Ctrl+F no dependen de lo visible: se recolocan al cambiar el texto
    // (local_edit las mueve y repite la búsqueda al dejar de escribir; replace_text las rehace).
    let (first, count) = VIEWPORT.with(|v| v.get());
    let runs = ED.with(|e| {
        let mut guard = e.borrow_mut();
        let ed = &mut *guard;
        if highlight::lang_for(&ed.path).is_none() && ed.ts.is_none() && !textmate::has(&ed.path) {
            return None;
        }
        // Archivos enormes: sin resaltado (se recorrería todo en cada tecla).
        if ed.text.len() > 2 * 1024 * 1024 {
            return None;
        }
        Some(syntax::runs_cached(&ed.text, &ed.path, ed.ts.as_ref(), &ed.sem, first, count + 2, editor::tab_width(), &mut ed.hl))
    });
    match runs {
        Some(runs) => {
            let rows: Vec<HlRun> = runs
                .into_iter()
                .map(|r| HlRun { line: r.line as i32, col: r.col as i32, text: r.text.into(), color: kind_color(r.kind) })
                .collect();
            ui.set_editor_runs(ModelRc::new(VecModel::from(rows)));
            ui.set_editor_highlight(true);
        }
        None => {
            ui.set_editor_highlight(false);
            ui.set_editor_runs(ModelRc::new(VecModel::<HlRun>::default()));
        }
    }
}

fn update_pos(ui: &MainWindow) {
    let v = vista::caret(ui);
    let (line, col) = ED.with(|e| editor::line_col(&e.borrow().view, v));
    ui.set_editor_pos(format!("Ln {}, Col {}", line + 1, col + 1).into());
}

/// Guarda el editor activo entre las pestañas de fondo.
fn park_current(ui: &MainWindow) {
    let caret = caret_doc(ui);
    let ed = ED.with(|e| std::mem::take(&mut *e.borrow_mut()));
    if !ed.path.is_empty() && !imgview::as_image(&ed.path) {
        let mut ed = ed;
        ed.caret = caret;
        ed.top = VIEWPORT.with(|v| v.get().0);
        PARKED.with(|m| m.borrow_mut().insert(ed.path.clone(), ed));
    }
}

/// Pone delante el editor \`ed\` (ya cargado).
fn show_editor(ui: &MainWindow, rpc: &Rpc, ed: editor::Editor) {
    let (path, write, text, caret, stale, top) = (ed.path.clone(), ed.write, ed.text.clone(), ed.caret, ed.stale, ed.top);
    // El aviso de recorte de otro archivo ya no viene a cuento.
    if NOTICE_OF.with(|n| n.borrow().as_ref().is_some_and(|p| *p != path)) {
        NOTICE_OF.with(|n| *n.borrow_mut() = None);
        ui.set_status_text("".into());
    }
    multicursor::clear();
    ED.with(|e| *e.borrow_mut() = ed);
    imgview::hide(ui);
    front_editor(ui);
    ui.set_editor_path(path.as_str().into());
    ui.set_editor_is_md(md::is_md(&path));
    ui.set_editor_write(write);
    VIEWPORT.with(|v| v.set((top, v.get().1)));
    clear_flash(ui);
    // El cursor vuelve a su sitio sin arrastrar la vista: se queda donde se estaba leyendo.
    vista::hold_quiet(ui);
    replace_text(ui, text, Some(caret));
    ui.invoke_editor_scroll_to_line(top as i32);
    sync_viewport(ui);
    // Otra vez cuando ya está medido (la altura del documento nuevo puede llegar después);
    // y la ventana de texto se pinta para lo que de verdad está a la vista.
    let weak = ui.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(120), move || {
        if let Some(ui) = weak.upgrade() {
            vista::hold_quiet(&ui);
            ui.invoke_editor_scroll_to_line(top as i32);
            sync_viewport(&ui);
        }
    });
    let weak = ui.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(300), move || {
        if let Some(ui) = weak.upgrade() {
            sync_viewport(&ui);
        }
    });
    if stale {
        request_text(rpc);
    }
    TREE.with(|t| t.borrow_mut().reveal(&path));
    refresh_tabs(ui);
    refresh_tree(ui);
    update_pos(ui);
    lsp::editor_shown(ui);
    git::editor_shown(ui, rpc);
    contrib::editor_changed(ui);
    // Las extensiones de VS Code sólo enseñan los estados de lenguaje del archivo activo.
    rpc.call("vscode.active", json!({ "path": path.as_str() }));
    // Abierto con un clic en el explorador: el foco se queda allí (flechas, Ctrl+C, Supr…).
    let from_tree = TREE_OPEN.with(|t| t.take()).is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5));
    if !from_tree {
        ui.invoke_editor_focus();
    }
}

/// Principio de un archivo de más de 4 MiB, en solo lectura y avisando de por qué.
fn open_peek(ui: &MainWindow, rpc: &Rpc, path: &str, res: &Value) {
    let size = res["size"].as_u64().unwrap_or(0);
    let shown = res["shown"].as_u64().unwrap_or(0);
    let text = s(res, "text").to_string();
    if ED.with(|e| e.borrow().path != path) {
        park_current(ui);
    }
    PARKED.with(|m| m.borrow_mut().remove(path));
    TABS.with(|t| {
        let mut t = t.borrow_mut();
        if !t.iter().any(|x| x == path) {
            t.push(path.to_string());
        }
    });
    PEEKED.with(|p| p.borrow_mut().insert(path.to_string()));
    let text = editor::clip_long_lines(&text, editor::LINE_CLIP).unwrap_or(text);
    let mut ed = editor::Editor { path: path.to_string(), text, write: false, clipped: true, peek_of: size, ..Default::default() };
    ed.set_saved();
    show_editor(ui, rpc, ed);
    NOTICE_OF.with(|n| *n.borrow_mut() = Some(path.to_string()));
    ui.set_status_text(
        format!(
            "{} pesa {}, más que el máximo del editor ({}): se muestran sus primeros {} en solo lectura para no agotar la memoria ni volver lento el editor. El archivo no se ha cambiado.",
            tree::name_of(path),
            human_size(size),
            human_size(4 * 1024 * 1024),
            human_size(shown)
        )
        .into(),
    );
}

/// La ventana de texto, el resaltado y la selección, para la primera línea que el editor
/// tiene de verdad a la vista (si VIEWPORT se quedó con otra, el texto salía en blanco).
fn sync_viewport(ui: &MainWindow) {
    let new = (ui.get_editor_first_line().max(0) as usize, ui.get_editor_view_lines().max(1) as usize);
    if VIEWPORT.with(|v| v.replace(new)) != new {
        vista::viewport(ui, new.0, new.1);
        highlight_now(ui);
        show_selection(ui);
    }
}

fn clear_editor(ui: &MainWindow) {
    ED.with(|e| *e.borrow_mut() = editor::Editor::default());
    imgview::hide(ui);
    ui.set_editor_path("".into());
    ui.set_editor_is_md(false);
    vista::clear(ui);
    ui.set_editor_highlight(false);
    ui.set_editor_runs(ModelRc::new(VecModel::<HlRun>::default()));
    ui.set_editor_cursors(ModelRc::new(VecModel::<CursorMark>::default()));
    ui.set_editor_diags(ModelRc::new(VecModel::<DiagMark>::default()));
    lsp::close_completion(ui);
    ui.set_hover_text("".into());
    ui.set_find_visible(false);
    contrib::editor_changed(ui);
    refresh_tabs(ui);
    refresh_tree(ui);
}

/// Al dejar la pestaña actual se guarda (salvo en modo manual o como invitado).
fn save_on_leave(ui: &MainWindow, rpc: &Rpc) {
    let (path, dirty) = ED.with(|e| {
        let ed = e.borrow();
        (ed.path.clone(), ed.dirty)
    });
    if !path.is_empty() && dirty && !ui.get_joined() && ui.get_autosave_mode() != "manual" {
        rpc.call("doc.save", json!({ "path": path }));
    }
}

/// Una imagen del proyecto en su pestaña (el editor queda debajo, sin documento).
fn open_image(ui: &MainWindow, rpc: &Rpc, path: &str) {
    let folder = ui.get_project_folder().to_string();
    if folder.is_empty() || ui.get_joined() {
        show_cannot_view(ui, path, "las imágenes sólo se ven en el equipo donde está el proyecto (el del anfitrión)");
        return;
    }
    let r = imgview::load(std::path::Path::new(&folder), path);
    show_image(ui, rpc, path, r);
}

fn show_image(ui: &MainWindow, rpc: &Rpc, path: &str, r: Result<(slint::Image, String), String>) {
    match r {
        Ok((img, info)) => {
            save_on_leave(ui, rpc);
            park_current(ui);
            clear_editor(ui);
            ED.with(|e| e.borrow_mut().path = path.to_string());
            ui.set_editor_path(path.into());
            ui.set_editor_info(info.as_str().into());
            clear_flash(ui);
            ui.set_lsp_status("".into());
            // Debajo no hay documento: que el teclado no escriba en ningún sitio.
            ui.set_editor_write(false);
            ui.invoke_leave_editor();
            front_editor(ui);
            imgview::show(ui, img, &info);
            TABS.with(|t| {
                let mut t = t.borrow_mut();
                if !t.iter().any(|p| p == path) {
                    t.push(path.to_string());
                }
            });
            refresh_tabs(ui);
        }
        Err(why) => show_cannot_view(ui, path, &why),
    }
}

/// Abrir un archivo lo pone delante: las vistas del centro (BD, APIs, contenedores, herramientas)
/// no se cierran, quedan detrás en su pestaña (un clic en ella las trae otra vez).
fn front_editor(ui: &MainWindow) {
    ui.set_center_back(true);
}

/// Pone delante una vista del centro ("api", "ctr", "tools", "db"): las otras se cierran y el
/// editor queda detrás. Una sola vista abierta a la vez, para que su pestaña nunca quede tapada.
pub fn front_view(ui: &MainWindow, which: &str) {
    ui.global::<Api>().set_open(which == "api");
    ui.global::<Ctr>().set_open(which == "ctr");
    ui.global::<Tools>().set_open(which == "tools");
    ui.global::<Db>().set_open(which == "db");
    ui.set_center_back(false);
}

/// SVG: pasar de la imagen a su código (en el editor) y al revés.
fn svg_toggle(ui: &MainWindow, rpc: &Rpc, to_code: bool) {
    let path = ED.with(|e| e.borrow().path.clone());
    if !imgview::is_svg(&path) {
        return;
    }
    if to_code {
        imgview::set_svg_code(&path, true);
        clear_editor(ui);
        match PARKED.with(|m| m.borrow_mut().remove(&path)) {
            Some(ed) => show_editor(ui, rpc, ed),
            None => rpc.call("doc.open", json!({ "path": path })),
        }
    } else {
        // Se dibuja lo que hay en el editor, aunque aún no esté guardado.
        let text = ED.with(|e| e.borrow().text.clone());
        let r = imgview::load_svg_text(&text);
        if r.is_ok() {
            imgview::set_svg_code(&path, false);
        }
        show_image(ui, rpc, &path, r);
    }
}

/// «Motivo: …» del diálogo de «No se puede visualizar», en una frase natural: los errores del
/// core son cortos («ruta no válida») y aquí se leen como explicación.
fn cannot_view_reason(why: &str) -> String {
    let why = why.trim().trim_end_matches('.');
    let natural = match why {
        "ruta no válida" => "la ruta no es válida".to_string(),
        "no es un archivo de texto UTF-8" => "no es un archivo de texto (UTF-8): es binario o usa otra codificación".to_string(),
        "archivo demasiado grande para el editor (máx. 4 MiB)" => "el archivo es demasiado grande para el editor (máx. 4 MiB)".to_string(),
        "el documento no está abierto" => "el documento ya no está abierto".to_string(),
        w if w.starts_with("es demasiado grande") => format!("la imagen {w}"),
        w if w.starts_with("sin permiso para ") => format!("no tienes permiso para {}", &w["sin permiso para ".len()..]),
        w if w.starts_with("E/S: ") => format!("no se pudo leer el archivo ({})", &w["E/S: ".len()..]),
        "" => "no se sabe".to_string(),
        w => w.to_string(),
    };
    format!("Motivo: {natural}.")
}

/// Aviso bien visible (no sólo en la barra de estado) de que algo no se puede ver, y por qué.
fn show_cannot_view(ui: &MainWindow, path: &str, why: &str) {
    TO_DELETE.with(|d| *d.borrow_mut() = None);
    ui.set_confirm_title(format!("No se puede visualizar «{}»", tree::name_of(path)).into());
    ui.set_confirm_text(cannot_view_reason(why).into());
    ui.set_confirm_ok("Entendido".into());
    ui.set_confirm_single(true);
    ui.set_confirm_visible(true);
    ui.set_status_text(format!("No se puede visualizar {path}: {why}").into());
}

/// doc.fs que mueve o borra: se apunta para que su doc_reset no reabra la ruta vieja.
fn fs_move_or_delete(rpc: &Rpc, action: &str, path: &str, to: &str) {
    if action == "rename" || action == "delete" {
        FS_PENDING.with(|p| p.borrow_mut().push(path.to_string()));
    }
    rpc.call("doc.fs", json!({ "action": action, "path": path, "to": to }));
}

fn fs_done(path: &str) {
    FS_PENDING.with(|p| {
        let mut p = p.borrow_mut();
        if let Some(i) = p.iter().position(|x| x == path) {
            p.remove(i);
        }
    });
}

/// doc_reset porque el archivo ya no está (movido o borrado), no porque se recargara.
fn reset_is_gone(reason: &str) -> bool {
    reason.contains("se movió o se borró")
}

/// `path` es (o está dentro de) algo que se está moviendo o borrando desde aquí.
fn fs_pending_covers(pending: &[String], path: &str) -> bool {
    pending.iter().any(|p| path == p || path.strip_prefix(p.as_str()).is_some_and(|r| r.starts_with('/')))
}

fn activate(ui: &MainWindow, rpc: &Rpc, path: &str) {
    if ED.with(|e| e.borrow().path == path) {
        return;
    }
    if imgview::as_image(path) {
        open_image(ui, rpc, path);
        return;
    }
    save_on_leave(ui, rpc);
    park_current(ui);
    match PARKED.with(|m| m.borrow_mut().remove(path)) {
        Some(ed) => show_editor(ui, rpc, ed),
        // Pestaña sin cargar (p. ej. tras un reinicio del documento): se abre.
        None => {
            clear_editor(ui);
            rpc.call("doc.open", json!({ "path": path }));
        }
    }
}

/// Archivos del proyecto que ve el explorador.
pub fn project_files() -> Vec<String> {
    TREE.with(|t| t.borrow().files().map(String::from).collect())
}

/// Texto de un archivo abierto en el editor (a la vista o en otra pestaña), aunque no esté guardado.
pub fn open_text(path: &str) -> Option<String> {
    ED.with(|e| {
        let e = e.borrow();
        (e.path == path).then(|| e.text.clone())
    })
    .or_else(|| PARKED.with(|m| m.borrow().get(path).map(|ed| ed.text.clone())))
}

pub(crate) fn open_project_file(ui: &MainWindow, rpc: &Rpc, path: &str) {
    open_file(ui, rpc, path);
}

fn open_file(ui: &MainWindow, rpc: &Rpc, path: &str) {
    if TABS.with(|t| t.borrow().iter().any(|p| p == path)) {
        activate(ui, rpc, path);
        return;
    }
    if imgview::as_image(path) {
        open_image(ui, rpc, path);
        return;
    }
    // Editor propio de una extensión (p. ej. SQLite Viewer para .db/.sqlite): como en VS Code.
    if let Some((view_type, label)) = exts::custom_editor_for(path) {
        ui.set_status_text(format!("Abriendo «{}» con {label}…", tree::name_of(path)).into());
        rpc.call("vscode.open_custom", json!({ "path": path, "view_type": view_type }));
        return;
    }
    open_file_text(ui, rpc, path);
}

/// Abrir como texto (sin editor propio de extensión).
pub(crate) fn open_file_text(ui: &MainWindow, rpc: &Rpc, path: &str) {
    if ED.with(|e| e.borrow().path != path) {
        save_on_leave(ui, rpc);
    }
    rpc.call("doc.open", json!({ "path": path }));
}

fn close_tab(ui: &MainWindow, rpc: &Rpc, path: &str) {
    let Some(idx) = TABS.with(|t| t.borrow().iter().position(|p| p == path)) else { return };
    TABS.with(|t| t.borrow_mut().remove(idx));
    // Un vistazo no tiene documento en el core: nada que cerrar ni guardar.
    let peek = PEEKED.with(|p| p.borrow_mut().remove(path));
    // El core guarda al cerrar: no hace falta preguntar por cambios sin guardar.
    if !imgview::as_image(path) && !peek {
        rpc.call("doc.close", json!({ "path": path }));
    }
    if ED.with(|e| e.borrow().path == path) {
        ED.with(|e| *e.borrow_mut() = editor::Editor::default());
        let next = TABS.with(|t| {
            let t = t.borrow();
            if t.is_empty() { None } else { Some(t[idx.min(t.len() - 1)].clone()) }
        });
        match next {
            Some(n) => {
                ui.set_editor_path("".into());
                activate(ui, rpc, &n)
            }
            None => clear_editor(ui),
        }
    } else {
        PARKED.with(|m| m.borrow_mut().remove(path));
        refresh_tabs(ui);
    }
}

fn close_all(ui: &MainWindow, rpc: &Rpc) {
    let all = TABS.with(|t| std::mem::take(&mut *t.borrow_mut()));
    for p in all {
        rpc.call("doc.close", json!({ "path": p }));
    }
    PARKED.with(|m| m.borrow_mut().clear());
    clear_editor(ui);
}

fn cycle_tab(ui: &MainWindow, rpc: &Rpc, step: isize) {
    let active = ED.with(|e| e.borrow().path.clone());
    let next = TABS.with(|t| {
        let t = t.borrow();
        if t.len() < 2 {
            return None;
        }
        let i = t.iter().position(|p| *p == active).unwrap_or(0) as isize;
        Some(t[(i + step).rem_euclid(t.len() as isize) as usize].clone())
    });
    if let Some(n) = next {
        activate(ui, rpc, &n);
    }
}

/// Selecciona un tramo del documento activo (offsets del documento).
fn select_doc_range(ui: &MainWindow, off: usize, len: usize) {
    let (a, b) = ED.with(|e| {
        let ed = e.borrow();
        (editor::doc_to_view(&ed.text, off), editor::doc_to_view(&ed.text, off + len))
    });
    vista::select(ui, a, b);
}

/// Cambio hecho en la vista (tecla, reemplazo…): se traduce al documento y se manda al core.
fn local_edit(ui: &MainWindow, rpc: &Rpc, text: &str) {
    // Cambio hecho por código sobre la vista entera: la ventana del TextInput se rehace después,
    // con la selección de antes desplazada por el cambio.
    let (a, c) = vista::sel(ui);
    local_edit_with(ui, rpc, AfterEdit::Shift(a, c), |ed| editor::apply_local_edit(ed, text));
}

/// Qué pasa con la ventana del TextInput (editor virtualizado, ver vista.rs) tras un cambio.
enum AfterEdit {
    /// Tecla escrita en el TextInput: la ventana sólo crece o mengua.
    Typed,
    /// Se rehace con esta selección (de antes del cambio), desplazada por él.
    Shift(usize, usize),
    /// Se rehace con el cursor detrás de lo insertado.
    CaretAfter,
}

/// Tecla en el TextInput: `win` es su texto, la ventana de la vista.
fn local_edit_window(ui: &MainWindow, rpc: &Rpc, win: &str, caret: usize) {
    match vista::typed_range(win) {
        // Escribir o borrar con una selección que sale de la ventana (Ctrl+A…): se sustituye entera.
        Some((a, b, ins)) => local_edit_with(ui, rpc, AfterEdit::CaretAfter, move |ed| Some(editor::apply_view_edit(ed, a, b - a, ins))),
        None => {
            let w = vista::win();
            local_edit_with(ui, rpc, AfterEdit::Typed, |ed| editor::apply_window_edit(ed, w.off, w.len, win, Some(caret)));
        }
    }
}

fn local_edit_with(ui: &MainWindow, rpc: &Rpc, after: AfterEdit, apply: impl FnOnce(&mut editor::Editor) -> Option<editor::LocalEdit>) {
    let joined = ui.get_joined();
    let msg = ED.with(|e| {
        let mut ed = e.borrow_mut();
        // La parte pura (y medida por el test de presupuesto) está en editor.rs.
        let le = apply(&mut ed)?;
        // Escribir y deshacer a mano hasta lo guardado deja la pestaña limpia (como VS Code).
        let became_dirty = !joined && ed.refresh_dirty();
        let m = json!({ "path": ed.path, "index": le.index, "delete": le.delete, "insert": &le.insert, "seq": ed.sent_seq });
        Some((m, became_dirty, le))
    });
    if let Some((m, became_dirty, le)) = msg {
        rpc.call("doc.edit", m);
        // La ventana del TextInput sigue al cambio (o se rehace si la vista cambió por fuera de ella).
        let shift = |x: usize| editor::shift_offset(x, le.view_index, le.view_delete, le.view_insert.len());
        match after {
            AfterEdit::Typed if !le.redraw => vista::grown(&le),
            AfterEdit::Shift(a, c) if !le.redraw => vista::reload(ui, shift(a), shift(c)),
            _ => {
                let caret = ED.with(|e| editor::doc_to_view(&e.borrow().text, le.index + le.insert.len()));
                vista::reload(ui, caret, caret);
            }
        }
        if multicursor::active() {
            multi_follow(ui, rpc, le.index, le.delete, &le.insert);
            if became_dirty {
                refresh_tabs(ui);
            }
            return;
        }
        update_lines(ui);
        show_cursors(ui);
        highlight_now(ui);
        ts_parse_soon(ui);
        if le.redraw {
            refresh_find_marks(ui);
        } else {
            find_marks_after_edit(ui, le.view_index, le.view_delete, &le.view_insert, le.view_removed_lines);
        }
        lsp::set_marks(ui);
        if became_dirty {
            refresh_tabs(ui);
        }
        lsp::after_edit(ui, rpc, &le.insert, le.delete);
        git::gutter_soon(ui, rpc, 600);
    }
}

thread_local! {
    /// Reanálisis de Tree-sitter aplazado (archivos grandes, ver syntax::TsDoc::pending).
    static TS_TIMER: slint::Timer = slint::Timer::default();
}

/// Archivo grande: el árbol se reanaliza 150 ms después de la primera tecla sin reanalizar
/// (no se reinicia con cada tecla, así los colores se corrigen también mientras se escribe)
/// y se repinta lo visible.
fn ts_parse_soon(ui: &MainWindow) {
    if !ED.with(|e| e.borrow().ts.as_ref().is_some_and(|t| t.pending())) {
        return;
    }
    TS_TIMER.with(|t| {
        if t.running() {
            return;
        }
        let weak = ui.as_weak();
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(150), move || {
            let Some(ui) = weak.upgrade() else { return };
            let parsed = ED.with(|e| {
                let mut guard = e.borrow_mut();
                let ed = &mut *guard;
                match ed.ts.as_mut() {
                    Some(ts) if ts.pending() => {
                        ts.parse_pending(&ed.text);
                        true
                    }
                    _ => false,
                }
            });
            if parsed {
                highlight_now(&ui);
            }
        });
    });
}

thread_local! {
    /// Aviso pasajero de la barra de estado («guardado …») y su temporizador.
    static FLASH: RefCell<String> = const { RefCell::new(String::new()) };
    static FLASH_TIMER: slint::Timer = slint::Timer::default();
}

/// Aviso que no se queda: se borra a los 4 s, o antes al cambiar de pestaña. Si entretanto la
/// barra enseña otro mensaje, ése no se toca.
fn flash_status(ui: &MainWindow, text: String) {
    ui.set_status_text(text.as_str().into());
    FLASH.with(|f| *f.borrow_mut() = text);
    let weak = ui.as_weak();
    FLASH_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_secs(4), move || {
            if let Some(ui) = weak.upgrade() {
                clear_flash(&ui);
            }
        })
    });
}

fn clear_flash(ui: &MainWindow) {
    let flashed = FLASH.with(|f| std::mem::take(&mut *f.borrow_mut()));
    FLASH_TIMER.with(|t| t.stop());
    if flash_still_shown(&ui.get_status_text(), &flashed) {
        ui.set_status_text("".into());
    }
}

/// ¿La barra sigue enseñando el aviso pasajero (y no otro mensaje que llegó después)?
fn flash_still_shown(current: &str, flashed: &str) -> bool {
    !flashed.is_empty() && current == flashed
}

#[cfg(test)]
mod pulido_tests {
    use super::*;

    #[test]
    fn motivo_natural_al_no_poder_visualizar() {
        assert_eq!(cannot_view_reason("ruta no válida"), "Motivo: la ruta no es válida.");
        assert_eq!(cannot_view_reason("sin permiso para leer"), "Motivo: no tienes permiso para leer.");
        assert_eq!(cannot_view_reason("es demasiado grande (60 MB; el máximo es 50 MB)"), "Motivo: la imagen es demasiado grande (60 MB; el máximo es 50 MB).");
        assert!(cannot_view_reason("no es un archivo de texto UTF-8").starts_with("Motivo: no es un archivo de texto"));
        // Los que ya son una frase se dejan, sin doble punto.
        assert_eq!(cannot_view_reason("esa imagen está fuera del proyecto."), "Motivo: esa imagen está fuera del proyecto.");
        assert!(!cannot_view_reason("ruta no válida").contains("Por:"));
    }

    #[test]
    fn aviso_de_guardado_pasajero() {
        assert!(flash_still_shown("guardado a.txt", "guardado a.txt"));
        assert!(!flash_still_shown("ruta copiada", "guardado a.txt"), "otro mensaje posterior no se borra");
        assert!(!flash_still_shown("", ""), "sin aviso pendiente no se borra nada");
    }
}

fn mark_saved(ui: &MainWindow, path: &str) {
    // Lo que hay ahora es lo guardado: deshacer hasta aquí dejará la pestaña limpia.
    let changed = ED.with(|e| {
        let mut ed = e.borrow_mut();
        if ed.path != path {
            return false;
        }
        let was = ed.dirty;
        ed.set_saved();
        was
    }) || PARKED.with(|m| match m.borrow_mut().get_mut(path) {
        Some(ed) => {
            let was = ed.dirty;
            ed.set_saved();
            was
        }
        _ => false,
    });
    if changed {
        refresh_tabs(ui);
    }
}

/// Tras sustituir el texto entero (copia del core, cambios de otros): ¿vuelve a ser lo guardado?
fn update_dirty(ui: &MainWindow) {
    if !ui.get_joined() && ED.with(|e| e.borrow_mut().refresh_dirty()) {
        refresh_tabs(ui);
    }
}

// ---------------- buscar / reemplazar ----------------

/// Marca en el editor las coincidencias de la búsqueda (`current` = la seleccionada).
/// (primera línea visible, líneas visibles): para el estado de pruebas.
pub(crate) fn viewport_now() -> (usize, usize) {
    VIEWPORT.with(|v| v.get())
}

fn set_find_marks(ui: &MainWindow, matches: &[(usize, usize)], current: Option<usize>) {
    const MAX_MARKS: usize = 2000;
    let shown = &matches[..matches.len().min(MAX_MARKS)];
    let pos = ED.with(|e| editor::positions(&e.borrow().view, shown));
    let marks: Vec<editor::Mark> = pos
        .into_iter()
        .zip(shown)
        .enumerate()
        .map(|(i, ((line, col, len), &(a, b)))| editor::Mark { a, b, line, col, len, current: Some(i) == current })
        .collect();
    show_find_marks(ui, marks);
}

thread_local! {
    /// Marcas de Ctrl+F que se ven ahora (para moverlas con cada tecla sin volver a buscar).
    static FIND_MARKS: RefCell<Vec<editor::Mark>> = const { RefCell::new(Vec::new()) };
    /// La búsqueda completa se repite 250 ms después de la última tecla, no en cada una.
    static FIND_TIMER: slint::Timer = slint::Timer::default();
}

fn show_find_marks(ui: &MainWindow, marks: Vec<editor::Mark>) {
    let rows: Vec<FindMark> =
        marks.iter().map(|m| FindMark { line: m.line as i32, col: m.col as i32, len: m.len as i32, current: m.current }).collect();
    ui.set_find_marks(ModelRc::new(VecModel::from(rows)));
    FIND_MARKS.with(|f| *f.borrow_mut() = marks);
}

/// Tecla con Ctrl+F abierto: las marcas se mueven ya con la edición (no saltan) y la
/// búsqueda en todo el documento se hace cuando se deja de escribir.
fn find_marks_after_edit(ui: &MainWindow, vi: usize, vd: usize, ins: &str, removed_lines: usize) {
    if !ui.get_find_visible() {
        return;
    }
    let mut marks = FIND_MARKS.with(|f| std::mem::take(&mut *f.borrow_mut()));
    ED.with(|e| editor::shift_marks(&mut marks, &e.borrow().view, vi, vd, ins, removed_lines));
    show_find_marks(ui, marks);
    let weak = ui.as_weak();
    FIND_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(250), move || {
            if let Some(ui) = weak.upgrade() {
                refresh_find_marks(&ui);
            }
        })
    });
}

/// Tras cambiar el texto con la búsqueda abierta: recolocar las marcas.
fn refresh_find_marks(ui: &MainWindow) {
    if !ui.get_find_visible() {
        return;
    }
    let (q, case) = (ui.get_find_query().to_string(), ui.get_find_case());
    let matches = ED.with(|e| editor::find_all(&e.borrow().view, &q, case));
    let (a, c) = vista::sel(ui);
    let cur = matches.iter().position(|m| *m == (c.min(a), c.max(a)));
    set_find_marks(ui, &matches, cur);
}

fn find(ui: &MainWindow, query: &str, case: bool, backwards: bool) {
    let matches = ED.with(|e| editor::find_all(&e.borrow().view, query, case));
    if query.is_empty() {
        ui.set_find_info("".into());
        set_find_marks(ui, &[], None);
        return;
    }
    if matches.is_empty() {
        ui.set_find_info("Sin resultados".into());
        set_find_marks(ui, &[], None);
        return;
    }
    let (a, c) = vista::sel(ui);
    let (s0, s1) = (c.min(a), c.max(a));
    let on_match = matches.contains(&(s0, s1));
    let idx = if backwards {
        matches.iter().rposition(|m| m.0 < s0).unwrap_or(matches.len() - 1)
    } else {
        // Mientras se escribe se queda en la misma coincidencia; con Intro pasa a la siguiente.
        matches.iter().position(|m| if on_match { m.0 > s0 } else { m.0 >= s0 }).unwrap_or(0)
    };
    let (ma, mb) = matches[idx];
    // El editor va a la coincidencia, pero el foco se queda en el buscador hasta Intro/clic.
    vista::show(ui, ma, mb);
    if let Some((line, col, len)) = ED.with(|e| editor::positions(&e.borrow().view, &[(ma, mb)])).into_iter().next() {
        ui.invoke_editor_reveal(line as i32, col as i32, (col + len) as i32);
    }
    ui.set_find_info(format!("{} de {}", idx + 1, matches.len()).into());
    set_find_marks(ui, &matches, Some(idx));
}

fn replace(ui: &MainWindow, rpc: &Rpc, query: &str, with: &str, case: bool, all: bool) {
    if query.is_empty() || !ED.with(|e| e.borrow().write) {
        return;
    }
    let view = ED.with(|e| e.borrow().view.clone());
    let matches = editor::find_all(&view, query, case);
    if all {
        if matches.is_empty() {
            ui.set_find_info("Sin resultados".into());
            return;
        }
        let mut out = String::with_capacity(view.len());
        let mut last = 0;
        for (a, b) in &matches {
            out.push_str(&view[last..*a]);
            out.push_str(with);
            last = *b;
        }
        out.push_str(&view[last..]);
        local_edit(ui, rpc, &out);
        ui.set_find_info(format!("{} reemplazos", matches.len()).into());
        return;
    }
    let (a, c) = vista::sel(ui);
    let (s0, s1) = (c.min(a), c.max(a));
    if matches.contains(&(s0, s1)) {
        let mut out = view.clone();
        out.replace_range(s0..s1, with);
        local_edit(ui, rpc, &out);
        let after = ED.with(|e| e.borrow().view.len()).min(s0 + with.len());
        vista::set_cursor(ui, after);
    }
    find(ui, query, case, false);
}

// ---------------- paleta ----------------

/// Candidatos guardados de Quick Open y cuántos se ven en la lista.
const QUICK_OPEN_KEEP: usize = 512;
const QUICK_OPEN_SHOWN: usize = 14;
/// A partir de cuántos archivos la puntuación va en un hilo aparte.
const QUICK_OPEN_THREAD: usize = 20_000;

thread_local! {
    /// Archivos del proyecto para Quick Open: (ruta, ruta en minúsculas). Se toma al abrir la
    /// paleta y se comparte con el hilo de puntuación sin copiarla en cada tecla.
    static PALETTE_FILES: RefCell<Option<Arc<Vec<(String, String)>>>> = const { RefCell::new(None) };
    /// Número de la última búsqueda: el resultado de un hilo viejo se descarta.
    static PALETTE_GEN: Cell<u64> = const { Cell::new(0) };
}

fn palette_files() -> Arc<Vec<(String, String)>> {
    PALETTE_FILES.with(|p| {
        p.borrow_mut()
            .get_or_insert_with(|| {
                Arc::new(TREE.with(|t| t.borrow().files().map(|f| (f.to_string(), f.to_lowercase())).collect()))
            })
            .clone()
    })
}

/// Los `limit` mejores (puntuación, índice en `files`), ordenados: cada ruta se puntúa una
/// sola vez y sólo se ordenan los que quedan tras una selección parcial (no la lista entera).
fn quick_open_top(files: &[(String, String)], q: &str, limit: usize) -> Vec<(i32, usize)> {
    let mut scored: Vec<(i32, usize)> =
        files.iter().enumerate().filter_map(|(i, (_, low))| fuzzy_score_lower(low, q).map(|s| (s, i))).collect();
    let cmp = |a: &(i32, usize), b: &(i32, usize)| b.0.cmp(&a.0).then_with(|| files[a.1].0.cmp(&files[b.1].0));
    if limit == 0 {
        return Vec::new();
    }
    if scored.len() > limit {
        scored.select_nth_unstable_by(limit - 1, cmp);
        scored.truncate(limit);
    }
    scored.sort_unstable_by(cmp);
    scored
}

fn file_items<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<PaletteItem> {
    paths
        .map(|f| PaletteItem { id: format!("file:{f}").into(), label: tree::name_of(f).into(), detail: tree::parent_of(f).into() })
        .collect()
}

fn show_palette_items(ui: &MainWindow, items: Vec<PaletteItem>) {
    ui.set_palette_index(0);
    PALETTE.with(|p| *p.borrow_mut() = items.clone());
    ui.set_palette_items(ModelRc::new(VecModel::from(items)));
}

/// Puntuación de Quick Open: `p` es la ruta ya en minúsculas y `q` lo escrito en minúsculas.
fn fuzzy_score_lower(p: &str, q: &str) -> Option<i32> {
    if q.is_empty() {
        return Some(0);
    }
    let name = tree::name_of(p);
    if let Some(i) = name.find(q) {
        return Some(1000 - i as i32 * 5 - p.len() as i32);
    }
    if let Some(i) = p.find(q) {
        return Some(600 - i as i32 - p.len() as i32);
    }
    // Subsecuencia: "mnrs" casa con "src/main.rs"
    let mut it = p.chars();
    for c in q.chars() {
        it.find(|&x| x == c)?;
    }
    Some(200 - p.len() as i32)
}

fn palette_filter(ui: &MainWindow, text: &str) {
    PALETTE_TEXT.with(|t| *t.borrow_mut() = text.to_string());
    let generation = PALETTE_GEN.with(|g| {
        g.set(g.get() + 1);
        g.get()
    });
    let items: Vec<PaletteItem> = if ui.get_palette_mode() == "prompt" && vscode::prompt_active() {
        vscode::prompt_items(text)
    } else if ui.get_palette_mode() == "tasks" {
        contrib::task_items(text)
    } else if let Some(q) = text.strip_prefix('>') {
        let q = q.trim().to_lowercase();
        COMMANDS
            .iter()
            .filter(|(_, label, _)| q.is_empty() || label.to_lowercase().contains(&q))
            .map(|(id, label, keys)| PaletteItem {
                id: format!("cmd:{id}").into(),
                label: (*label).into(),
                detail: keymap::label(id).unwrap_or_else(|| keys.to_string()).into(),
            })
            .chain(ext::commands().into_iter().filter(|(_, t, _)| q.is_empty() || t.to_lowercase().contains(&q)).map(|(id, title, ext)| {
                PaletteItem { id: format!("cmd:{id}").into(), label: title.into(), detail: format!("extensión {ext}").into() }
            }))
            .chain(vscode::palette_items(&q))
            .collect()
    } else {
        let q = text.trim().to_lowercase();
        let files = palette_files();
        if files.len() > QUICK_OPEN_THREAD {
            // Proyecto enorme: se puntúa en otro hilo y la lista se cambia al terminar,
            // salvo que entretanto se haya seguido escribiendo (otra búsqueda más nueva).
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let top = quick_open_top(&files, &q, QUICK_OPEN_KEEP);
                let paths: Vec<String> = top.iter().take(QUICK_OPEN_SHOWN).map(|&(_, i)| files[i].0.clone()).collect();
                let _ = slint::invoke_from_event_loop(move || {
                    if PALETTE_GEN.with(|g| g.get()) != generation {
                        return;
                    }
                    if let Some(ui) = weak.upgrade().filter(|ui| ui.get_palette_visible()) {
                        show_palette_items(&ui, file_items(paths.iter().map(String::as_str)));
                    }
                });
            });
            return;
        }
        let top = quick_open_top(&files, &q, QUICK_OPEN_KEEP);
        file_items(top.iter().take(QUICK_OPEN_SHOWN).map(|&(_, i)| files[i].0.as_str()))
    };
    show_palette_items(ui, items);
}

fn open_palette(ui: &MainWindow, commands: bool) {
    // Lista de archivos nueva en cada apertura (mientras está abierta se reutiliza).
    PALETTE_FILES.with(|p| *p.borrow_mut() = None);
    ui.set_palette_mode(if commands { "commands" } else { "files" }.into());
    palette_filter(ui, if commands { ">" } else { "" });
    ui.set_palette_visible(true);
}

#[cfg(test)]
mod quick_open_tests {
    use super::*;

    #[test]
    fn quick_open_con_100000_rutas() {
        // Rutas sintéticas: 100.000 archivos en carpetas anidadas.
        let files: Vec<(String, String)> = (0..100_000)
            .map(|i| {
                let p = format!("src/modulo_{}/sub_{}/Archivo{}.rs", i % 97, i % 13, i);
                let low = p.to_lowercase();
                (p, low)
            })
            .collect();
        let t = std::time::Instant::now();
        let top = quick_open_top(&files, "archivo4242", QUICK_OPEN_KEEP);
        let took = t.elapsed();
        // Referencia: puntuar y ordenar todo.
        let mut all: Vec<(i32, usize)> =
            files.iter().enumerate().filter_map(|(i, (_, l))| fuzzy_score_lower(l, "archivo4242").map(|s| (s, i))).collect();
        all.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| files[a.1].0.cmp(&files[b.1].0)));
        all.truncate(QUICK_OPEN_KEEP);
        assert_eq!(top, all, "los mejores y en el mismo orden que ordenando todo");
        assert_eq!(files[top[0].1].0, "src/modulo_71/sub_4/Archivo4242.rs", "el nombre exacto va primero");
        // Sin texto: todos valen, sólo se guardan los 512 primeros.
        let empty = quick_open_top(&files, "", QUICK_OPEN_KEEP);
        assert_eq!(empty.len(), QUICK_OPEN_KEEP);
        assert!(empty.windows(2).all(|w| files[w[0].1].0 <= files[w[1].1].0));
        assert!(quick_open_top(&files, "zzzzqqq", QUICK_OPEN_KEEP).is_empty());
        assert!(quick_open_top(&files, "", 0).is_empty());
        // Subsecuencia.
        assert!(fuzzy_score_lower("src/modulo_71/sub_4/archivo4242.rs", "m71s4a4242").is_some());
        assert!(fuzzy_score_lower("src/modulo_71/sub_4/archivo4242.rs", "zz").is_none());
        let limit = if cfg!(debug_assertions) { 3000 } else { 150 };
        assert!(took.as_millis() < limit, "Quick Open tardó {took:?} con 100.000 rutas");
        assert!(files.len() > QUICK_OPEN_THREAD, "con tantas rutas se puntúa en otro hilo");
    }
}

// ---------------- comandos ----------------

fn begin_new(ui: &MainWindow, dir: bool) {
    if ui.get_room_id().is_empty() {
        ui.set_status_text("abre una carpeta primero".into());
        return;
    }
    let ctx = TREE.with(|t| t.borrow().selected.clone());
    TREE.with(|t| t.borrow_mut().begin_new(&ctx, dir));
    ui.set_show_left(true);
    ui.set_left_view("files".into());
    refresh_tree(ui);
}

/// Selección actual en offsets del documento: (ancla, cursor).
fn selection_doc(ui: &MainWindow) -> (usize, usize) {
    let (a, c) = vista::sel(ui);
    ED.with(|e| {
        let t = &e.borrow().text;
        (editor::view_to_doc(t, a).0, editor::view_to_doc(t, c).0)
    })
}

/// Dibuja la selección de las líneas visibles.
fn show_selection(ui: &MainWindow) {
    let (a, c) = vista::sel(ui);
    let (first, count) = VIEWPORT.with(|v| v.get());
    let spans = if a == c { Vec::new() } else { ED.with(|e| editor::selection_spans(&e.borrow().view, a, c, first, count.max(1) + 2)) };
    if spans.is_empty() && ui.get_editor_selection().row_count() == 0 {
        return;
    }
    let marks: Vec<FindMark> =
        spans.into_iter().map(|(line, col, len)| FindMark { line: line as i32, col: col as i32, len: len as i32, current: false }).collect();
    ui.set_editor_selection(ModelRc::new(VecModel::from(marks)));
}

/// Selecciona [ancla, cursor] (offsets del documento).
fn select_doc(ui: &MainWindow, anchor: usize, caret: usize) {
    let (a, c) = ED.with(|e| {
        let t = &e.borrow().text;
        (editor::doc_to_view(t, anchor), editor::doc_to_view(t, caret))
    });
    vista::select(ui, a, c);
    show_selection(ui);
}

/// Aplica una operación de texto como una edición local más (un solo paso de Ctrl+Z).
fn apply_op(ui: &MainWindow, rpc: &Rpc, op: textops::Op) {
    if ED.with(|e| e.borrow().text == op.doc) {
        select_doc(ui, op.anchor, op.caret);
        return;
    }
    let view = editor::render(&op.doc);
    local_edit(ui, rpc, &view);
    select_doc(ui, op.anchor, op.caret);
}

/// Comandos de edición (Enter, Tab, comentar, mover líneas…). true si era uno de ellos.
fn text_command(ui: &MainWindow, rpc: &Rpc, id: &str) -> bool {
    const IDS: &[&str] = &[
        "newline", "tab", "indent", "outdent", "toggle-comment", "move-line-up", "move-line-down", "copy-line-up", "copy-line-down",
        "delete-line", "select-line", "select-next", "copy-line", "cut-line", "cursor-add-above", "cursor-add-below", "cursors-clear",
    ];
    if !IDS.contains(&id) {
        return false;
    }
    let (path, doc) = ED.with(|e| {
        let ed = e.borrow();
        (ed.path.clone(), ed.text.clone())
    });
    if path.is_empty() {
        return true;
    }
    let (a, c) = selection_doc(ui);
    let unit = textops::indent_unit(&doc);
    // Las que sólo seleccionan o copian valen también en sólo lectura.
    match id {
        "select-line" => {
            let (s, e) = textops::select_line(&doc, a, c);
            select_doc(ui, s, e);
            return true;
        }
        "select-next" if a != c => {
            // Con algo seleccionado: un cursor más en la siguiente aparición.
            let (s, e) = (a.min(c), a.max(c));
            let needle = doc[s..e].to_string();
            let from = multicursor::get().iter().map(|x| x.0.max(x.1)).chain([e]).max().unwrap_or(e);
            if let Some((ns, ne)) = multicursor::next_occurrence(&doc, &needle, from) {
                if ns != s {
                    multicursor::add(ns, ne, c);
                    show_cursors(ui);
                }
            }
            return true;
        }
        "select-next" => {
            if let Some((s, e)) = textops::select_next(&doc, a, c) {
                select_doc(ui, s, e);
            }
            return true;
        }
        "cursor-add-above" | "cursor-add-below" => {
            let up = id == "cursor-add-above";
            let heads: Vec<usize> = multicursor::get().iter().map(|x| x.1).chain([c]).collect();
            let from = if up { heads.iter().min() } else { heads.iter().max() }.copied().unwrap_or(c);
            if let Some(p) = multicursor::vertical(&doc, from, up) {
                multicursor::add(p, p, c);
                show_cursors(ui);
            }
            return true;
        }
        "cursors-clear" => {
            multicursor::clear();
            show_cursors(ui);
            return true;
        }
        "copy-line" => {
            let (s, e) = textops::line_text(&doc, c);
            ui.invoke_copy_text(doc[s..e].into());
            ui.invoke_editor_focus();
            return true;
        }
        _ => {}
    }
    if !ui.get_editor_write() {
        ui.set_status_text("sólo lectura: no tienes permiso para escribir".into());
        return true;
    }
    let op = match id {
        "newline" => Some(textops::newline(&doc, a, c, &unit)),
        "tab" => Some(textops::tab(&doc, a, c, &unit)),
        "indent" => Some(textops::indent(&doc, a, c, &unit)),
        "outdent" => Some(textops::outdent(&doc, a, c, &unit)),
        "toggle-comment" => match textops::comment_prefix(&path) {
            Some(p) => Some(textops::toggle_comment(&doc, a, c, p)),
            None => {
                ui.set_status_text("este tipo de archivo no tiene comentarios de línea".into());
                None
            }
        },
        "move-line-up" => textops::move_lines(&doc, a, c, true),
        "move-line-down" => textops::move_lines(&doc, a, c, false),
        "copy-line-up" => Some(textops::copy_lines(&doc, a, c, false)),
        "copy-line-down" => Some(textops::copy_lines(&doc, a, c, true)),
        "delete-line" => Some(textops::delete_lines(&doc, a, c)),
        "cut-line" => {
            let (s, e) = textops::line_text(&doc, c);
            ui.invoke_copy_text(doc[s..e].into());
            ui.invoke_editor_focus();
            Some(textops::delete_lines(&doc, c, c))
        }
        _ => None,
    };
    if let Some(op) = op {
        lsp::close_completion(ui);
        apply_op(ui, rpc, op);
    }
    true
}

fn run_command(ui: &MainWindow, rpc: &Rpc, id: &str) {
    if text_command(ui, rpc, id) {
        return;
    }
    if let Some(cmd) = id.strip_prefix("ext:") {
        return ext::run(ui, rpc, cmd);
    }
    // Comandos «Git: …» de la paleta (git-commit, git-push, git-publish…).
    if let Some(what) = id.strip_prefix("git-") {
        return git::command(ui, rpc, what);
    }
    // Menús, barra del editor y tareas de las extensiones de VS Code.
    if contrib::run_command(ui, rpc, id) {
        return;
    }
    // Depurador: F5, Mayús+F5, F9, F10, F11, Mayús+F11 y los de la paleta (debug-*).
    if let Some(what) = id.strip_prefix("debug-") {
        return debug::command(ui, rpc, what);
    }
    if id == "ext-reload" {
        return ext::load(rpc);
    }
    if id == "register-links" {
        let m = register_scheme().unwrap_or_else(|e| e);
        return ui.set_status_text(m.into());
    }
    // Desde el menú del clic derecho: sobre lo que hay bajo el ratón.
    if let Some(cmd) = id.strip_prefix("menu-") {
        lsp::caret_to_mouse(ui);
        return run_command(ui, rpc, cmd);
    }
    let path = ED.with(|e| e.borrow().path.clone());
    match id {
        // El editor perdió el foco (otra parte de la app u otra ventana).
        "autosave-blur" => {
            if !ui.get_joined() && ui.get_autosave_mode() != "manual" && ui.get_room_id() != "" {
                rpc.call("doc.save_all", json!({}));
            }
        }
        "save" if !path.is_empty() => {
            if ui.get_joined() {
                ui.set_status_text("en una sala ajena, el anfitrión guarda los cambios solo".into());
            } else {
                rpc.call("doc.save", json!({ "path": path }));
            }
        }
        "undo" | "redo" if !path.is_empty() => {
            let seq = ED.with(|e| {
                let mut ed = e.borrow_mut();
                ed.sent_seq += 1;
                ed.sent_seq
            });
            rpc.call(&format!("doc.{id}"), json!({ "path": path, "seq": seq }));
        }
        "editor-select-all" | "editor-copy" | "editor-cut" | "editor-doc-end" => vista::menu(ui, rpc, id),
        "find" | "replace" if !path.is_empty() => {
            // Con texto seleccionado (una línea), se busca eso.
            let (a, c) = vista::sel(ui);
            let sel = ED.with(|e| e.borrow().view.get(c.min(a)..c.max(a)).map(str::to_string)).unwrap_or_default();
            if !sel.is_empty() && !sel.contains('\n') && sel.len() < 200 {
                ui.set_find_query(sel.into());
            }
            ui.set_find_replace(id == "replace");
            ui.set_find_visible(false);
            ui.set_find_visible(true);
        }
        "git" => {
            ui.set_show_left(true);
            ui.set_left_view("git".into());
            save_settings(ui);
            git::refresh_soon(rpc);
        }
        "search" => {
            ui.set_show_left(true);
            ui.set_left_view("search".into());
            save_settings(ui);
        }
        "explorer" => {
            ui.set_show_left(true);
            ui.set_left_view("files".into());
            save_settings(ui);
        }
        // Ctrl+, y el botón de Ajustes: el overlay de ajustes (abre y cierra).
        "settings" => settings::toggle(ui, rpc),
        // Un panel abierto con su icono pide lo mismo que al abrirlo con el atajo.
        "opened:git" => git::refresh_soon(rpc),
        "opened:settings" => {
            rpc.call("lsp.status", json!({}));
            rpc.call("mcp.servers", json!({}));
        }
        _ if id.starts_with("opened:") => {}
        "palette" => open_palette(ui, true),
        "quick-open" => open_palette(ui, false),
        "toggle-left" => {
            ui.set_show_left(!ui.get_show_left());
            save_settings(ui);
        }
        "toggle-right" => {
            ui.set_show_right(!ui.get_show_right());
            save_settings(ui);
        }
        "md-preview" => md::toggle(ui),
        "disk-space" => ui.global::<Tools>().invoke_pick("disk".into()),
        "rust-mode" => {
            let f = ui.get_project_folder().to_string();
            if f.is_empty() || !std::path::Path::new(&f).join("Cargo.toml").is_file() {
                ui.set_status_text("Este proyecto no es de Rust (no hay Cargo.toml).".into());
            } else {
                rustmode::ask(rpc, &f);
            }
        }
        "svg-code" => svg_toggle(ui, rpc, true),
        "svg-image" => svg_toggle(ui, rpc, false),
        "toggle-terminal" => {
            ui.set_show_terminal(!ui.get_show_terminal());
            if ui.get_show_terminal() {
                ui.set_term_focus_tick(ui.get_term_focus_tick() + 1);
            }
            save_settings(ui);
        }
        "font-up" | "font-down" => {
            let d = if id == "font-up" { 1 } else { -1 };
            ui.set_editor_font_size((ui.get_editor_font_size() + d).clamp(9, 28));
            save_settings(ui);
        }
        "new-file" => begin_new(ui, false),
        "new-dir" => begin_new(ui, true),
        "close-tab" if !path.is_empty() => close_tab(ui, rpc, &path),
        "db-run" => db::run_editor(ui, false),
        "db-run-all" => db::run_editor(ui, true),
        "db-open" => {
            ui.set_left_view("db".into());
            ui.global::<Db>().invoke_shown();
        }
        "close-all" => close_all(ui, rpc),
        "next-tab" => cycle_tab(ui, rpc, 1),
        "prev-tab" => cycle_tab(ui, rpc, -1),
        "open-folder" => ui.invoke_pick_folder(),
        "refresh" => rpc.call("doc.files", json!({})),
        "hover" | "definition" | "complete" | "rename" | "format" | "completion-close" | "hover-close" | "problems" | "lsp-status" | "next-problem"
        | "prev-problem" => lsp::command(ui, rpc, id),
        _ => {}
    }
}

/// Diálogo de carpetas del escritorio (zenity en GNOME, kdialog en KDE); si no
/// hay ninguno, el explorador propio de la ventana.
fn pick_folder(ui: &MainWindow) {
    let start = {
        let p = ui.get_browse_path().to_string();
        if p.is_empty() { std::env::var("HOME").unwrap_or_default() } else { p }
    };
    if crate::pruebas::var("COLABIDE_SNAPSHOT").is_ok() || crate::pruebas::var("COLABIDE_NO_SYSTEM_DIALOG").is_ok() {
        ui.set_show_open_dialog(true);
        browse(ui, &start);
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let tries: [(&str, Vec<String>); 2] = [
            (
                "zenity",
                vec!["--file-selection".into(), "--directory".into(), "--title=Abrir carpeta".into(), format!("--filename={start}/")],
            ),
            ("kdialog", vec!["--getexistingdirectory".into(), start.clone(), "--title".into(), "Abrir carpeta".into()]),
        ];
        for (bin, args) in tries {
            match std::process::Command::new(bin).args(&args).stderr(std::process::Stdio::null()).output() {
                Ok(out) => {
                    let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if out.status.success() && !chosen.is_empty() {
                        let _ = weak.upgrade_in_event_loop(move |ui| ui.invoke_open_folder(chosen.into()));
                    }
                    return; // cancelado o elegido: no probar más
                }
                Err(_) => continue, // no instalado
            }
        }
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_show_open_dialog(true);
            browse(&ui, &start);
        });
    });
}

/// Pruebas: COLABIDE_SNAPSHOT_CMDS="open:src/main.go,find,expand:src,new-file,palette,search:hola"

/// Una orden de prueba (COLABIDE_SNAPSHOT_CMDS o el archivo COLABIDE_ORDENES).
#[cfg(feature = "pruebas")]
pub(crate) fn test_cmd(ui: &MainWindow, rpc: &Rpc, cmd: &str) {
    match cmd.split_once(':') {
                // Lo mismo que el selector de Ajustes (id vacío = los del IDE).
                Some(("icontheme", id)) => set_icon_theme(ui, id),
                // ai:<orden> → Gestionar IA (ai_admin::test_cmd).
                Some(("ai", c)) => ai_admin::test_cmd(ui, rpc, c),
                // wvprobe: → lee qué muestra cada vista web (texto, tablas, errores de JS).
                Some(("wvprobe", _)) => webview::probe(),
                // snap:/ruta/x.png → captura SÓLO de la ventana del IDE (nunca del escritorio), para revisar tamaños.
                Some(("snap", p)) if p.ends_with(".png") => {
                    if let Err(e) = snap_now(&ui, p) {
                        eprintln!("captura: {e}");
                    }
                }
                // wvside:<clave o título del contenedor> → como pulsar su botón en la barra de actividad.
                Some(("wvside", c)) => webview::side_open_test(&ui, &rpc, c),
                // wvsidepick:<viewType> → como elegir esa vista en las pestañas del panel lateral.
                Some(("wvsidepick", vt)) => webview::side_pick(&ui, &rpc, vt),
                // wvcmd:<título>:<command:id?args> → como si la persona pulsara ese enlace en la vista.
                Some(("wvcmd", c)) => {
                    let (title, href) = c.split_once(':').unwrap_or((c, ""));
                    if let Some(h) = webview::handle_by_title(title) {
                        webview::command_link(&rpc, &h, href);
                    }
                }
                // wvfree: → libera ya las vistas ocultas sin retainContextWhenHidden (sin esperar 10 s).
                Some(("wvfree", _)) => webview::free_hidden_now(),
                // tree:abrir:<clave o título> | tree:vista:<id> | tree:expandir:<etiqueta> | tree:clic:<etiqueta> | tree:refrescar
                Some(("tree", c)) => treeview::test_cmd(&ui, &rpc, c),
                // perf:abrir | perf:cerrar | perf:menos | perf:mas → sección «Rendimiento» del gestor de extensiones.
                Some(("perf", c)) => extperf::test_cmd(&ui, c),
                // wv:<acción>:<título> → como pulsar en la pestaña de esa vista (activate | text | close).
                Some(("wv", c)) => {
                    let (a, title) = c.split_once(':').unwrap_or((c, ""));
                    if let Some(h) = webview::handle_by_title(title) {
                        webview::action(&ui, &rpc, a, &h);
                    }
                }
                // Botones del gestor de extensiones: exts:<acción>:<id>
                Some(("exts", c)) => {
                    let (a, id) = c.split_once(':').unwrap_or((c, ""));
                    match a {
                        "search" => ui.global::<Exts>().invoke_search(id.into()),
                        "filter" => ui.global::<Exts>().invoke_filter(id.into()),
                        _ => ui.global::<Exts>().invoke_act(a.into(), id.into()),
                    }
                }
                // ajustes:abrir | cerrar | buscar:<texto> | cat:<id> | cambiar:<clave>=<valor> | restablecer:<clave>
                Some(("ajustes", c)) => settings::test_cmd(&ui, &rpc, c),
                Some(("open", p)) => open_file(&ui, &rpc, p),
                Some(("expand", p)) => {
                    TREE.with(|t| t.borrow_mut().toggle(p));
                    refresh_tree(&ui);
                }
                // press:ctrl+shift+p → como si se pulsara (pasa por el mapa de atajos).
                Some(("press", chord)) => {
                    let parts: Vec<&str> = chord.split('+').collect();
                    let has = |m: &str| parts.contains(&m);
                    let key = parts.last().copied().unwrap_or_default();
                    let key = match key {
                        "f1" => char::from(slint::platform::Key::F1).to_string(),
                        "f12" => char::from(slint::platform::Key::F12).to_string(),
                        "f5" => char::from(slint::platform::Key::F5).to_string(),
                        "f9" => char::from(slint::platform::Key::F9).to_string(),
                        "f10" => char::from(slint::platform::Key::F10).to_string(),
                        "f11" => char::from(slint::platform::Key::F11).to_string(),
                        k => k.to_string(),
                    };
                    ui.invoke_key_chord(key.into(), has("ctrl"), has("shift"), has("alt"), false, false);
                }
                // tools:<herramienta> | tools:rx=<expr> | tools:text=<texto, \\n = salto> | tools:repl=<r>
                // | tools:js=<json> (y formatea) | tools:jwt=<token> | tools:cd=<texto> | tools:diff=<a>|<b>
                Some(("tools", c)) => {
                    let g = ui.global::<Tools>();
                    let un = |s: &str| s.replace("\\n", "\n");
                    if let Some(v) = c.strip_prefix("rx=") {
                        g.set_rx_pattern(v.into());
                        g.invoke_rx_changed();
                    } else if let Some(v) = c.strip_prefix("text=") {
                        g.set_rx_text(un(v).into());
                        g.invoke_rx_changed();
                    } else if let Some(v) = c.strip_prefix("repl=") {
                        g.set_rx_replace(v.into());
                        g.invoke_rx_changed();
                    } else if let Some(v) = c.strip_prefix("js=") {
                        g.set_js_in(un(v).into());
                        g.invoke_js_run("format".into());
                    } else if let Some(v) = c.strip_prefix("jwt=") {
                        g.set_jwt_in(v.into());
                        g.invoke_jwt_run();
                    } else if let Some(v) = c.strip_prefix("cd=") {
                        g.set_cd_in(un(v).into());
                        g.invoke_cd_run("b64enc".into());
                    } else if let Some((a, b)) = c.strip_prefix("diff=").and_then(|v| v.split_once('|')) {
                        g.set_df_a(un(a).into());
                        g.set_df_b(un(b).into());
                        g.invoke_df_run();
                    } else {
                        ui.set_show_left(true);
                        ui.set_left_view("tools".into());
                        g.invoke_pick(c.into());
                    }
                }
                // ssh:open | ssh:connect=<nombre> | ssh:answer=<ok|guardar|no> | ssh:input=<texto>
                // | ssh:terminal | ssh:go=<ruta> | ssh:type=<texto, \\r = Intro>
                Some(("ssh", c)) => {
                    let g = ui.global::<Ssh>();
                    if c == "open" {
                        ui.set_show_left(true);
                        ui.set_left_view("ssh".into());
                        g.invoke_shown();
                    } else if let Some(n) = c.strip_prefix("connect=") {
                        if let Some(r) = g.get_rows().iter().find(|r| r.name == n) {
                            g.invoke_connect(r.id);
                        }
                    } else if let Some(a) = c.strip_prefix("answer=") {
                        g.invoke_answer(a != "no", a == "guardar");
                    } else if let Some(v) = c.strip_prefix("input=") {
                        g.set_ask_input(v.into());
                    } else if c == "terminal" {
                        g.invoke_terminal();
                    } else if let Some(p) = c.strip_prefix("go=") {
                        g.invoke_go(p.into());
                    } else if let Some(t) = c.strip_prefix("type=") {
                        terminal::type_text(&ui, &rpc, &t.replace("\\r", "\r"));
                    }
                }
                // procs:1 → abre la lista de procesos del medidor.
                Some(("procs", _)) => ui.set_show_procs(true),
                // ctr:open | ctr:tab=img | ctr:pick:<n> | ctr:act=<op> (sobre el elegido) | ctr:view=detail
                Some(("ctr", c)) => {
                    let g = ui.global::<Ctr>();
                    if c == "open" {
                        ui.set_show_left(true);
                        ui.set_left_view("ctr".into());
                        g.invoke_shown();
                    } else if let Some(t) = c.strip_prefix("tab=") {
                        g.set_tab(t.into());
                        g.invoke_tab_changed(t.into());
                    } else if let Some(v) = c.strip_prefix("view=") {
                        g.set_view(v.into());
                    } else if c == "term" {
                        g.invoke_terminal(g.get_sel());
                    } else if let Some(op) = c.strip_prefix("act=") {
                        g.invoke_act(g.get_sel(), op.into());
                    } else if let Some(name) = c.strip_prefix("name=") {
                        if let Some(r) = g.get_rows().iter().find(|r| r.name == name) {
                            g.invoke_pick(r);
                        }
                    } else if let Some(n) = c.strip_prefix("pick:").and_then(|n| n.parse::<usize>().ok()) {
                        if let Some(r) = g.get_rows().iter().nth(n) {
                            g.invoke_pick(r);
                        }
                    }
                }
                // chat:perm=<una-vez|siempre|rechazar> (la última tarjeta pendiente)
                // | chat:simular-mcp=<servidor>|<herramienta>|<args JSON> (tarjeta de MCP de terceros).
                Some(("chat", c)) => chat::test_cmd(ui, rpc, c),
                // json:<datos|resultados|api>:<orden> → vista JSON (jsontree::test_cmd): texto=<json> |
                // fila=<n> (flecha de la línea visible n) | todo=on|off | accion=<n>:<linea|valor|ruta|anidado>
                // | volver | copiar.
                Some(("json", c)) => jsontree::test_cmd(ui, c),
                // api:open | api:new | api:url=<url> | api:send | api:save | api:pick:<n> → cliente de APIs.
                // Árbol JSON: api:resp=<json> | api:tree=on|off | api:json-fila=<n> | api:json-todo=on|off.
                Some(("api", c)) => {
                    let a = ui.global::<Api>();
                    match c {
                        _ if api::test_cmd(ui, c) => {}
                        "open" => {
                            ui.set_show_left(true);
                            ui.set_left_view("api".into());
                            a.invoke_shown();
                        }
                        "new" => a.invoke_new_request(),
                        "send" => a.invoke_send(),
                        "save" => a.invoke_save(),
                        _ => {
                            if let Some(u) = c.strip_prefix("url=") {
                                a.set_url(u.into());
                            } else if let Some(n) = c.strip_prefix("name=") {
                                a.set_name(n.into());
                            } else if let Some(t) = c.strip_prefix("bearer=") {
                                a.set_auth_index(1);
                                a.set_auth_a(t.into());
                                a.set_tab("auth".into());
                            } else if let Some(m) = c.strip_prefix("method=") {
                                a.set_method_index(["GET", "POST", "PUT", "PATCH", "DELETE"].iter().position(|x| *x == m).unwrap_or(0) as i32);
                            } else if let Some(n) = c.strip_prefix("pick:").and_then(|n| n.parse::<usize>().ok()) {
                                let row = a.get_rows().iter().filter(|r| r.kind == "req" || r.kind == "hist").nth(n);
                                if let Some(r) = row {
                                    a.invoke_pick(r);
                                }
                            }
                        }
                    }
                }
                // run:cursor-add-below → un comando tal cual (con el editor como destino).
                Some(("run", c)) => run_command(&ui, &rpc, c),
                Some(("db", c)) => db::snapshot(&ui, c),
                Some(("guia", c)) => guia::snapshot(&ui, c),
                // bp:<archivo>:<línea desde 1> → pone/quita un punto de interrupción (como un clic en el margen).
                Some(("bp", c)) => debug::test_bp(&ui, &rpc, c),
                // debug:start|continue|next|in|out|pause|restart|stop|open | debug:eval=<expr> | debug:var=<nombre> | debug:frame=<n>
                Some(("debug", c)) => debug::test_cmd(&ui, &rpc, c),
                // term:ls --color → se teclea en la terminal (y Intro).
                Some(("term", c)) => terminal::type_text(&ui, &rpc, &format!("{c}\r")),
                // call:join | call:mic | call:pin:<n> (n-ésima persona) → la llamada.
                Some(("call", c)) => match c {
                    "join" => ui.invoke_call_join(),
                    "mic" => ui.invoke_call_toggle_mic(),
                    "cam" => ui.invoke_call_toggle_cam(),
                    "screen" => ui.invoke_call_toggle_screen(),
                    // Cerrar el panel de abajo (como quien vuelve a programar).
                    "hide" => ui.set_show_terminal(false),
                    // Grabación: pedirla (o pararla) y responder.
                    "rec" => call::rec_toggle(&ui),
                    "recyes" => call::rec_vote(true),
                    "recno" => call::rec_vote(false),
                    _ => {}
                },
                // vscode:hola.saludar → un comando de una extensión de VS Code.
                Some(("vscode", c)) => vscode::run(&ui, &rpc, c),
                // contrib:key:ctrl+alt+h | contrib:hover:<ruta> | contrib:xmenu:<n>:<ruta> | contrib:emenu:<n> |
                // contrib:title:<n> | contrib:tasks | contrib:task:<etiqueta> | contrib:reload → aportes de VS Code.
                Some(("contrib", c)) => contrib::test_cmd(ui, rpc, c),
                Some(("select", p)) => {
                    TREE.with(|t| t.borrow_mut().selected = p.to_string());
                    refresh_tree(&ui);
                }
                Some(("rename", p)) => {
                    TREE.with(|t| t.borrow_mut().begin_rename(p));
                    refresh_tree(&ui);
                }
                Some(("search", q)) => {
                    run_command(&ui, &rpc, "search");
                    LAST_SEARCH.with(|l| l.borrow_mut().push_back(q.to_string()));
                    rpc.call("doc.search", json!({ "query": q, "case": false }));
                }
                Some(("find", q)) => {
                    run_command(&ui, &rpc, "find");
                    ui.set_find_query(q.into());
                    find(&ui, q, false, false);
                }
                Some(("palette", q)) => {
                    open_palette(&ui, q.starts_with('>'));
                    palette_filter(&ui, q);
                }
                Some(("type", t)) => {
                    let t = t.replace("\\n", "\n");
                    let mut v = ED.with(|e| e.borrow().view.clone());
                    let at = vista::caret(&ui).min(v.len());
                    v.insert_str(at, &t);
                    local_edit(&ui, &rpc, &v);
                    vista::set_cursor(&ui, at + t.len());
                }
                Some(("accept", i)) => lsp::accept(&ui, &rpc, i.parse().unwrap_or(0)),
                Some(("cmd", id)) => run_command(&ui, &rpc, id),
                Some(("git", rest)) => {
                    let (what, arg) = rest.split_once(':').unwrap_or((rest, ""));
                    git::action(&ui, &rpc, what, arg);
                }
                Some(("invite", _)) => ui.invoke_make_invite(),
                Some(("gitcommit", msg)) => {
                    ui.set_git_message(msg.into());
                    git::action(&ui, &rpc, "commit", "");
                }
                Some(("sel", ab)) => {
                    let (a, b) = ab.split_once(':').map(|(a, b)| (a.parse().unwrap_or(0), b.parse().unwrap_or(0))).unwrap_or((0, 0));
                    select_doc(&ui, a, b);
                }
                // Ratón simulado (x:y en píxeles lógicos de la ventana) por el camino real de eventos.
                // drag:x1:y1:x2:y2 (seleccionar arrastrando) y rclick:x:y (menú contextual).
                Some(("drag", v)) | Some(("rclick", v)) => {
                    use slint::platform::{PointerEventButton, WindowEvent};
                    let n: Vec<f32> = v.split(':').map(|x| x.parse().unwrap_or(0.0)).collect();
                    let p = |i: usize| slint::LogicalPosition::new(n.get(i).copied().unwrap_or(0.0), n.get(i + 1).copied().unwrap_or(0.0));
                    let w = ui.window();
                    if cmd.starts_with("rclick") {
                        w.dispatch_event(WindowEvent::PointerMoved { position: p(0) });
                        w.dispatch_event(WindowEvent::PointerPressed { position: p(0), button: PointerEventButton::Right });
                        w.dispatch_event(WindowEvent::PointerReleased { position: p(0), button: PointerEventButton::Right });
                    } else {
                        w.dispatch_event(WindowEvent::PointerMoved { position: p(0) });
                        w.dispatch_event(WindowEvent::PointerPressed { position: p(0), button: PointerEventButton::Left });
                        for k in 1..=10 {
                            let t = k as f32 / 10.0;
                            let q = slint::LogicalPosition::new(p(0).x + (p(2).x - p(0).x) * t, p(0).y + (p(2).y - p(0).y) * t);
                            w.dispatch_event(WindowEvent::PointerMoved { position: q });
                        }
                        w.dispatch_event(WindowEvent::PointerReleased { position: p(2), button: PointerEventButton::Left });
                    }
                }
                Some(("mouse", xy)) | Some(("ctrlclick", xy)) => {
                    use slint::platform::{PointerEventButton, WindowEvent};
                    let (x, y) = xy.split_once(':').map(|(x, y)| (x.parse().unwrap_or(0.0), y.parse().unwrap_or(0.0))).unwrap_or((0.0, 0.0));
                    let position = slint::LogicalPosition::new(x, y);
                    let w = ui.window();
                    w.dispatch_event(WindowEvent::PointerMoved { position });
                    if cmd.starts_with("ctrlclick") {
                        let ctrl: slint::SharedString = slint::platform::Key::Control.into();
                        w.dispatch_event(WindowEvent::KeyPressed { text: ctrl.clone() });
                        w.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
                        w.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
                        w.dispatch_event(WindowEvent::KeyReleased { text: ctrl });
                    }
                }
                Some(("rename-symbol", n)) => {
                    run_command(&ui, &rpc, "rename");
                    lsp::rename(&ui, &rpc, n);
                }
                // Cursor justo detrás de la primera aparición del texto.
                Some(("caret", needle)) => {
                    let v = ED.with(|e| e.borrow().view.clone());
                    if let Some(i) = v.find(needle) {
                        vista::set_cursor(&ui, i + needle.len());
                    }
                }
                _ => run_command(&ui, &rpc, &cmd),
            }
}

#[cfg(feature = "pruebas")]
fn snapshot_cmds(ui: &MainWindow, rpc: &Rpc) {
    let Ok(cmds) = crate::pruebas::var("COLABIDE_SNAPSHOT_CMDS") else { return };
    let delay: u64 = crate::pruebas::var("COLABIDE_SNAPSHOT_DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(3000);
    // COLABIDE_SNAPSHOT_STEP: ms entre órdenes (por defecto delay/6, caben ~4 antes de la captura).
    let step: u64 = crate::pruebas::var("COLABIDE_SNAPSHOT_STEP").ok().and_then(|d| d.parse().ok()).unwrap_or(delay / 6);
    let mut at = delay / 3;
    for cmd in cmds.split(',') {
        let (weak, rpc, cmd) = (ui.as_weak(), rpc.clone(), cmd.to_string());
        slint::Timer::single_shot(Duration::from_millis(at), move || {
            let Some(ui) = weak.upgrade() else { return };
            test_cmd(&ui, &rpc, &cmd);
        });
        at += step;
    }
}

fn open_folder(ui: &MainWindow, rpc: &Rpc, folder: &str) {
    let folder = if folder.is_empty() { "/".to_string() } else { folder.to_string() };
    if !std::path::Path::new(&folder).is_dir() {
        ui.set_status_text(format!("no existe la carpeta {folder}").into());
        return;
    }
    close_all(ui, rpc);
    TREE.with(|t| *t.borrow_mut() = tree::Tree::default());
    refresh_tree(ui);
    rpc.call("room.create", json!({ "folder": folder }));
}

/// Las vistas web de las extensiones sólo pueden ir dentro de la ventana con X11: en Wayland se
/// arranca por XWayland (elegido por el usuario), salvo "wayland_native": true en ui.json.
fn prefer_xwayland() {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let x11 = std::env::var_os("DISPLAY").is_some();
    let native = std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("wayland_native").and_then(Value::as_bool))
        .unwrap_or(false);
    if wayland && x11 && !native {
        // Al principio de main, antes de crear hilos: nadie más lee el entorno a la vez.
        unsafe {
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::set_var("GDK_BACKEND", "x11");
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    prefer_xwayland();
    // Sólo en la versión de pruebas: deja que gdb se enganche para sacar la pila si la ventana se
    // congela (Yama sólo deja a los procesos padre). La versión final no lo lleva.
    #[cfg(all(feature = "pruebas", target_os = "linux"))]
    unsafe {
        libc::prctl(libc::PR_SET_PTRACER, libc::PR_SET_PTRACER_ANY, 0, 0, 0);
    }
    // colabide-ui colabide://join/… (desde el navegador o el chat): si ya hay una ventana, se le pasa
    // la invitación y esta no se abre.
    let invite = std::env::args().skip(1).find(|a| a.starts_with(INVITE_PREFIX));
    if let Some(inv) = &invite
        && pass_invite(inv)
    {
        return Ok(());
    }
    // Panics y señales fatales al registro ~/.colabide/<instancia>/ui-fallos.log (vigia.rs).
    vigia::install(&data_dir());
    let ui = MainWindow::new()?;
    ui.set_code_font(code_font().into());
    ui.set_transfers(ModelRc::new(VecModel::<TransferRow>::default()));
    ui.set_peers(ModelRc::new(VecModel::<PeerRow>::default()));
    ui.set_data_dir(data_dir().display().to_string().into());
    load_settings(&ui);
    load_service_settings(&ui);
    let rpc = Rpc::default();
    api::setup(&ui, &rpc);
    jsontree::setup(&ui);
    ai_admin::setup(&ui, &rpc);
    exts::setup(&ui, &rpc);
    treeview::setup(&ui, &rpc);
    extperf::setup(&ui, &rpc);
    settings::setup(&ui, &rpc);
    {
        let (r, w) = (rpc.clone(), ui.as_weak());
        ui.on_webview_action(move |what, h| {
            if let Some(ui) = w.upgrade() {
                webview::action(&ui, &r, &what, &h);
            }
        });
        ui.on_webview_area(|x, y, w, h, shown| webview::area(x, y, w, h, shown));
        ui.on_webview_side_area(|x, y, w, h, shown| webview::side_area(x, y, w, h, shown));
        let (r, w) = (rpc.clone(), ui.as_weak());
        ui.on_wv_side_open(move |key| {
            if let Some(ui) = w.upgrade() {
                webview::side_open(&ui, &r, &key);
                treeview::on_wv_side(&ui, &key); // pestañas de árbol si el contenedor también las tiene
            }
        });
        let (r, w) = (rpc.clone(), ui.as_weak());
        ui.on_wv_side_pick(move |vt| {
            if let Some(ui) = w.upgrade() {
                webview::side_pick(&ui, &r, &vt);
            }
        });
    }
    ctr::setup(&ui, &rpc);
    tools::setup(&ui, &rpc);
    ssh::setup(&ui, &rpc);
    debug::setup(&ui, &rpc);
    db::setup(&ui, &rpc);
    // Quién cierra la ventana (botón cerrar, Alt+F4, el gestor de ventanas): al registro.
    ui.window().on_close_requested(|| {
        vigia::note("cierre pedido (botón cerrar, Alt+F4 o el gestor de ventanas)");
        slint::CloseRequestResponse::HideWindow
    });
    #[cfg(feature = "pruebas")]
    {
        guia::setup(&ui);
        guia::test_mode(&ui, &rpc);
    }

    // Hilo lector: conecta (arrancando colabide-go si hace falta) y aplica
    // respuestas y notificaciones.
    {
        let weak = ui.as_weak();
        let rpc = rpc.clone();
        std::thread::spawn(move || {
            loop {
                // Este hilo no debe morir por un fallo: arrancó colabide-go y PR_SET_PDEATHSIG va por
                // hilo (con él moriría colabide-go) y la ventana se quedaría sin conexión.
                let vuelta = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let path = socket_path();
                match UnixStream::connect(&path) {
                    Ok(stream) => {
                        *rpc.stream.lock().unwrap() = stream.try_clone().ok();
                        let r3 = rpc.clone();
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            ui.set_connection("conectado".into());
                            ui.set_status_text("".into());
                            terminal::reconnect(&ui, &r3);
                            vscode::load(&r3);
                        });
                        rpc.refresh();
                        // Lo que depende de los ajustes de la UI, también en cada (re)conexión.
                        let r2 = rpc.clone();
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            r2.call("doc.autosave", json!({ "mode": ui.get_autosave_mode().as_str() }));
                            r2.call("doc.history_config", json!({ "max_entries": ui.get_hist_max_entries(), "max_kb": ui.get_hist_max_kb() }));
                            r2.call("mcp.servers", json!({})); // sólo lee configuraciones: no arranca nada
                        });
                        if let Some(inv) = invite.clone() {
                            let _ = weak.upgrade_in_event_loop(move |ui| show_invite(&ui, &inv));
                        }
                        if let Ok(p) = crate::pruebas::var("COLABIDE_SNAPSHOT_OPEN") {
                            rpc.call("doc.open", json!({ "path": p }));
                        }
                        for line in BufReader::new(stream).lines() {
                            let Ok(line) = line else { break };
                            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                            let call = msg.get("id").and_then(Value::as_u64).and_then(|id| rpc.method_of(id));
                            let rpc2 = rpc.clone();
                            // Un fallo al aplicar un mensaje queda en el registro y la ventana sigue.
                            let _ = weak.upgrade_in_event_loop(move |ui| vigia::guard("mensaje de colabide-go", || apply(&ui, &rpc2, call, &msg)));
                        }
                        *rpc.stream.lock().unwrap() = None;
                        let _ = weak.upgrade_in_event_loop(|ui| ui.set_connection("desconectado".into()));
                    }
                    Err(_) => {
                        // Sin socket: lo normal al abrir la UI a mano. La UI arranca su colabide-go.
                        let text = if let Some(dead) = go_exited() {
                            // colabide-go murió: se avisa y se relanza (con tope, vigia.rs).
                            let (text, again) = vigia::go_died(&dead, std::time::Instant::now());
                            if again {
                                MAY_SPAWN.store(true, Ordering::SeqCst);
                            }
                            text
                        } else if crate::pruebas::var("COLABIDE_SOCKET").is_err() && MAY_SPAWN.swap(false, Ordering::SeqCst) {
                            match spawn_go() {
                                Ok(log) => format!("iniciando colabide-go (log en {})…", log.display()),
                                Err(e) => e,
                            }
                        } else if GO_CHILD.lock().unwrap().is_some() {
                            "iniciando colabide-go…".into()
                        } else {
                            format!("esperando a colabide-go en {}", path.display())
                        };
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            ui.set_connection("desconectado".into());
                            ui.set_status_text(text.into());
                        });
                    }
                }
                }));
                if vuelta.is_err() {
                    vigia::note("el hilo de conexión con colabide-go sigue tras el fallo anterior");
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        });
    }

    let weak = ui.as_weak();
    ui.on_browse(move |path| {
        if let Some(ui) = weak.upgrade() {
            browse(&ui, &path);
        }
    });
    let weak = ui.as_weak();
    ui.on_pick_folder(move || {
        if let Some(ui) = weak.upgrade() {
            pick_folder(&ui);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_open_folder(move |folder| {
        if let Some(ui) = weak.upgrade() {
            open_folder(&ui, &r, &folder);
        }
    });
    let weak = ui.as_weak();
    ui.on_editor_alt_click(move |line, col| {
        let Some(ui) = weak.upgrade() else { return };
        if line < 0 {
            return;
        }
        let c = caret_doc(&ui);
        let off = ED.with(|e| {
            let ed = e.borrow();
            let mut start = 0usize;
            for (n, l) in ed.view.split('\n').enumerate() {
                if n == line as usize {
                    let v = start + l.char_indices().nth(col.max(0) as usize).map(|(p, _)| p).unwrap_or(l.len());
                    return Some(editor::view_to_doc(&ed.text, v).0);
                }
                start += l.len() + 1;
            }
            None
        });
        if let Some(o) = off {
            // El clic ya movió el cursor principal ahí: el de antes pasa a ser extra.
            if o != c {
                multicursor::add(c, c, o);
            }
            show_cursors(&ui);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_chat_send(move |t| {
        if let Some(ui) = weak.upgrade() {
            chat::send(&ui, &r, &t);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_chat_reset(move || {
        if let Some(ui) = weak.upgrade() {
            chat::reset(&ui, &r);
        }
    });
    let r = rpc.clone();
    ui.on_chat_stop(move || chat::stop(&r));
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_term_key(move |t, c, a, s| weak.upgrade().is_some_and(|ui| terminal::key(&ui, &r, &t, c, a, s)));
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_term_resized(move |c, rows| {
        if let Some(ui) = weak.upgrade() {
            terminal::resized(&ui, &r, c, rows);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_term_paste(move |t| {
        if let Some(ui) = weak.upgrade() {
            terminal::paste(&ui, &r, &t);
        }
    });
    let weak = ui.as_weak();
    ui.on_term_scrolled(move |n| {
        if let Some(ui) = weak.upgrade() {
            terminal::scroll(&ui, n);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    {
        let (weak, rpc) = (ui.as_weak(), rpc.clone());
        ui.on_rust_ask_pick(move |mode| {
            if let Some(ui) = weak.upgrade() {
                rustmode::pick(&ui, &rpc, &mode);
            }
        });
    }
    ui.on_term_new(move || {
        if let Some(ui) = weak.upgrade() {
            terminal::new_tab(&ui, &r);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_term_restart(move || {
        if let Some(ui) = weak.upgrade() {
            terminal::restart(&ui, &r);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_term_tab_select(move |k| {
        if let Some(ui) = weak.upgrade() {
            terminal::select(&ui, &r, k);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_term_tab_close(move |k| {
        if let Some(ui) = weak.upgrade() {
            terminal::close_tab(&ui, &r, k);
        }
    });
    let weak = ui.as_weak();
    ui.on_term_copy_all(move || weak.upgrade().map(|ui| terminal::copy_text(&ui).into()).unwrap_or_default());
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_chat_permission(move |req, allow| {
        if let Some(ui) = weak.upgrade() {
            chat::permission(&ui, &r, &req, allow);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_chat_permission_always(move |req| {
        if let Some(ui) = weak.upgrade() {
            chat::permission_always(&ui, &r, &req);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.global::<FocusHub>().on_leave({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_leave_editor();
            }
        }
    });
    ui.on_md_link({
        let (r, weak) = (rpc.clone(), ui.as_weak());
        move |url| {
            if let Some(ui) = weak.upgrade() {
                md::link(&ui, &r, &url);
            }
        }
    });
    ui.on_build_alert_action({
        let (r, weak) = (rpc.clone(), ui.as_weak());
        move |what| {
            let Some(ui) = weak.upgrade() else { return };
            match what.as_str() {
                "open" => {
                    if let Some(p) = BUILD_ALERTS.with(|b| b.borrow().first().cloned()) {
                        open_file(&ui, &r, &p);
                    }
                }
                _ => r.call("doc.build_alerts_clear", json!({})),
            }
        }
    });
    ui.on_mcp_action(move |what, name| {
        let Some(ui) = weak.upgrade() else { return };
        match what.as_str() {
            "tools" => {
                ui.set_mcp_msg(format!("Arrancando {name}…").into());
                r.call("mcp.tools", json!({ "server": name.as_str() }));
            }
            "install" => {
                ui.set_mcp_msg("Registrando…".into());
                r.call("mcp.install", json!({}));
            }
            "approve" => {
                ui.set_mcp_msg(format!("{name} aprobado tal como está ahora (si el archivo cambia, se vuelve a pedir).").into());
                r.call("mcp.approve", json!({ "server": name.as_str() }));
            }
            _ => r.call("mcp.servers", json!({})),
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_clone_start(move |dest| {
        let Some(ui) = weak.upgrade() else { return };
        let mut dest = dest.trim().to_string();
        if dest.is_empty() {
            dest = format!("~/colabide/{}", ui.get_project_name());
        }
        ui.set_clone_busy(true);
        ui.set_clone_done("".into());
        ui.set_clone_msg("Preguntando al anfitrión por el remoto…".into());
        r.call("room.clone", json!({ "dest": dest }));
    });
    let weak = ui.as_weak();
    ui.on_clone_open(move || {
        let Some(ui) = weak.upgrade() else { return };
        let _ = std::process::Command::new("xdg-open").arg(ui.get_clone_done().as_str()).spawn();
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    {
        let (weak, rpc) = (ui.as_weak(), rpc.clone());
        ui.on_ext_import(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_ext_busy(true);
            ui.set_ext_msg("Leyendo las extensiones de VS Code de este equipo (sólo se leen; lo útil se copia a ColabIDE)…".into());
            rpc.call("ext.import", serde_json::json!({}));
        });
    }
    ui.on_ext_install(move |src| {
        let Some(ui) = weak.upgrade() else { return };
        let src = src.trim().to_string();
        if src.is_empty() {
            return;
        }
        // Una carpeta o un .zip local van con ruta absoluta (~ incluida); una URL tal cual.
        let src = if src.starts_with("http://") || src.starts_with("https://") {
            src
        } else if let Some(rest) = src.strip_prefix("~/") {
            format!("{}/{rest}", std::env::var("HOME").unwrap_or_default())
        } else {
            src
        };
        ui.set_ext_busy(true);
        ui.set_ext_msg(if src.starts_with("http") { "Descargando y comprobando…" } else { "Instalando…" }.into());
        r.call("ext.install", json!({ "dir": src }));
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_key_chord(move |text, ctrl, shift, alt, editor, sel| {
        let Some(ui) = weak.upgrade() else { return false };
        // Archivo grande (editor virtualizado): Ctrl+A, Ctrl+Inicio/Fin, copiar… sobre el documento.
        if editor && vista::before_key(&ui, &r, &text, ctrl, shift, alt) {
            return true;
        }
        if editor && multicursor::active() && !ctrl && !alt {
            let key = keymap::chord(&text, false, false, false).unwrap_or_default();
            match key.as_str() {
                "escape" => {
                    multicursor::clear();
                    show_cursors(&ui);
                    return true;
                }
                "backspace" | "delete" | "enter" if !shift => {
                    let kind = match key.as_str() {
                        "backspace" => multicursor::Kind::Back,
                        "delete" => multicursor::Kind::Del,
                        _ => multicursor::Kind::Insert("\n".into()),
                    };
                    multi_edit(&ui, &r, kind);
                    return true;
                }
                "left" | "right" | "up" | "down" | "home" | "end" => {
                    let doc = ED.with(|e| e.borrow().text.clone());
                    multicursor::moved(&doc, &key, shift);
                    show_cursors(&ui);
                    return false; // el principal lo mueve el TextInput
                }
                _ => {}
            }
        }
        match keymap::lookup(&text, ctrl, shift, alt, editor, sel) {
            Some(cmd) => {
                run_command(&ui, &r, cmd);
                true
            }
            // Si no es del IDE, puede ser un atajo de una extensión de VS Code (los del IDE ganan).
            None => contrib::key(&ui, &r, &text, ctrl, shift, alt, editor, sel),
        }
    });
    let weak = ui.as_weak();
    ui.on_key_start(move |cmd| {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_key_msg("".into());
        ui.set_key_capture(cmd);
    });
    let weak = ui.as_weak();
    ui.on_key_captured(move |text, ctrl, shift, alt| {
        let Some(ui) = weak.upgrade() else { return };
        let cmd = ui.get_key_capture().to_string();
        ui.set_key_capture("".into());
        let Some(ch) = keymap::chord(&text, ctrl, shift, alt) else { return };
        match ch.as_str() {
            "escape" => {}
            "backspace" => keymap::clear(&cmd),
            _ => match keymap::assign(&cmd, &ch) {
                Ok(Some(lost)) => ui.set_key_msg(format!("{} quedó sin atajo (era {}).", command_title(&lost), keymap::pretty(&ch)).into()),
                Ok(None) => {}
                Err(e) => ui.set_key_msg(e.into()),
            },
        }
        refresh_keys(&ui);
        save_settings(&ui);
    });
    let weak = ui.as_weak();
    ui.on_key_reset(move || {
        let Some(ui) = weak.upgrade() else { return };
        keymap::reset_all();
        ui.set_key_msg("".into());
        refresh_keys(&ui);
        save_settings(&ui);
    });
    refresh_keys(&ui);
    let weak = ui.as_weak();
    ui.on_theme_picked(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        theme::select_index(&ui, i.max(0) as usize);
        THEME_WANTED.with(|w| *w.borrow_mut() = theme::current_id());
        highlight_now(&ui);
        refresh_tree(&ui); // claro/oscuro: algunos temas de iconos cambian
        save_settings(&ui);
    });
    let weak = ui.as_weak();
    ui.on_icon_theme_picked(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let id = if i <= 0 { String::new() } else { icontheme::list().get(i as usize - 1).map(|a| a.id.clone()).unwrap_or_default() };
        set_icon_theme(&ui, &id);
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_settings_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        r.call("doc.autosave", json!({ "mode": ui.get_autosave_mode().as_str() }));
        r.call("doc.history_config", json!({ "max_entries": ui.get_hist_max_entries(), "max_kb": ui.get_hist_max_kb() }));
        let tw = ui.get_tab_width().clamp(1, 8) as usize;
        if tw != editor::tab_width() {
            // Cambia la vista (tabs → espacios): se redibuja conservando el cursor.
            let caret = caret_doc(&ui);
            editor::set_tab_width(tw);
            let text = ED.with(|e| e.borrow().text.clone());
            if ED.with(|e| !e.borrow().path.is_empty()) {
                replace_text(&ui, text, Some(caret));
            }
        }
        save_settings(&ui);
    });
    let weak = ui.as_weak();
    ui.on_save_service(move |alias, port, download| {
        let Some(ui) = weak.upgrade() else { return };
        if let Err(e) = save_service_settings(&alias, &port, &download) {
            ui.set_status_text(e.into());
            return;
        }
        if GO_CHILD.lock().unwrap().is_some() {
            ui.set_status_text("ajustes guardados · reiniciando colabide-go…".into());
            std::thread::spawn(|| {
                stop_go();
                MAY_SPAWN.store(true, Ordering::SeqCst);
            });
        } else if ui.get_connection() != "conectado" && crate::pruebas::var("COLABIDE_SOCKET").is_err() {
            // colabide-go murió y ya no se relanzaba solo: este botón lo vuelve a arrancar.
            if let Ok(mut r) = vigia::RELAUNCH.lock() {
                r.reset();
            }
            MAY_SPAWN.store(true, Ordering::SeqCst);
            ui.set_status_text("ajustes guardados · arrancando colabide-go…".into());
        } else {
            ui.set_status_text("ajustes guardados en settings.json · reinicia colabide-go para aplicarlos".into());
        }
    });
    let r = rpc.clone();
    ui.on_join_room(move |id, addr, fp| {
        // Una invitación (colabide://join/…) lleva sala, huella y direcciones: basta con ella.
        if id.trim().starts_with("colabide://") {
            r.call("room.join", json!({ "invite": id.trim() }));
        } else {
            r.call("room.join", json!({ "id": id.trim(), "addr": addr.trim(), "fingerprint": fp.trim() }));
        }
    });
    let r = rpc.clone();
    ui.on_make_invite(move || r.call("room.invite", json!({})));
    let r = rpc.clone();
    ui.on_send_file(move |path| r.call("transfer.send", json!({ "path": path.trim() })));
    let r = rpc.clone();
    ui.on_approve(move |id, accept| r.call("room.approve", json!({ "request_id": id.as_str(), "accept": accept })));
    let r = rpc.clone();
    ui.on_set_perms(move |fp, perms| {
        let list: Vec<&str> = perms.split(',').collect();
        r.call("room.set_perms", json!({ "fingerprint": fp.as_str(), "perms": list }));
    });
    // Activar o quitar un permiso suelto (admin: elige/hace de relevo; net: peticiones de API
    // desde la red del anfitrión).
    let r = rpc.clone();
    let w = ui.as_weak();
    ui.on_toggle_perm(move |fp, name| {
        let Some(ui) = w.upgrade() else { return };
        let Some(g) = ui.get_guests().iter().find(|g| g.fingerprint == fp) else { return };
        let mut list: Vec<String> = g.perms.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty() && p != "none" && p != "sin permisos").collect();
        if let Some(i) = list.iter().position(|p| p == name.as_str()) {
            list.remove(i);
        } else {
            list.push(name.to_string());
        }
        r.call("room.set_perms", json!({ "fingerprint": fp.as_str(), "perms": list }));
    });
    let r = rpc.clone();
    ui.on_kick(move |fp| r.call("room.kick", json!({ "fingerprint": fp.as_str() })));
    // Terminal de los invitados: qué programas, y si escriben/ejecutan/tienen red.
    let r = rpc.clone();
    ui.on_tp_load(move || r.call("term.policy", json!({})));
    let r = rpc.clone();
    ui.on_tp_save(move |progs, write, exec, net| {
        let list: Vec<&str> = progs.split([' ', ',', '\n', '\t']).filter(|p| !p.is_empty()).collect();
        r.call("term.policy.set", json!({ "programs": list, "write": write, "exec": exec, "net": net }));
    });
    let r = rpc.clone();
    ui.on_tp_defaults(move || {
        r.call("term.policy.set", json!({ "programs": TP_DEFAULTS.with(|d| d.borrow().clone()), "write": false, "exec": false, "net": false }));
    });

    // Llamada: la ventana habla directamente con el core por media.sock (no pasa por Go).
    {
        let w = ui.as_weak();
        ui.on_call_join(move || {
            if let Some(ui) = w.upgrade() {
                call::join(&ui, &data_dir());
                ui.set_bottom_view("call".into());
                ui.set_show_terminal(true);
            }
        });
        let w = ui.as_weak();
        ui.on_call_leave(move || {
            if let Some(ui) = w.upgrade() {
                call::leave(&ui);
            }
        });
        let w = ui.as_weak();
        ui.on_call_toggle_mic(move || {
            if let Some(ui) = w.upgrade() {
                call::toggle_mic(&ui);
            }
        });
        let w = ui.as_weak();
        ui.on_call_toggle_cam(move || {
            if let Some(ui) = w.upgrade() {
                call::toggle_cam(&ui);
            }
        });
        let w = ui.as_weak();
        ui.on_call_toggle_screen(move || {
            if let Some(ui) = w.upgrade() {
                call::toggle_screen(&ui);
            }
        });
        let w = ui.as_weak();
        ui.on_call_rec_toggle(move || {
            if let Some(ui) = w.upgrade() {
                call::rec_toggle(&ui);
            }
        });
        ui.on_call_rec_vote(call::rec_vote);
        let w = ui.as_weak();
        ui.on_call_pin(move |id| {
            if let Some(ui) = w.upgrade() {
                call::pin(&ui, &id);
            }
        });
    }
    let r = rpc.clone();
    ui.on_refresh_files(move || r.call("doc.files", json!({})));

    // Explorador
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_tree_row_clicked(move |path, dir, ctrl, shift| {
        let Some(ui) = weak.upgrade() else { return };
        let plain = !ctrl && !shift;
        TREE.with(|t| {
            let mut t = t.borrow_mut();
            t.click(&path, ctrl, shift);
            if dir && plain {
                t.toggle(&path);
            }
        });
        refresh_tree(&ui);
        if !dir && plain {
            TREE_OPEN.with(|t| t.set(Some(std::time::Instant::now())));
            open_file(&ui, &r, &path);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_tree_action(move |action, path| {
        let Some(ui) = weak.upgrade() else { return };
        if contrib::tree_action(&ui, &r, &action, &path) {
            return;
        }
        // Sobre qué actúa: lo seleccionado si la fila pulsada está en la selección; si no, esa fila.
        let targets = |path: &str| -> Vec<String> {
            TREE.with(|t| {
                let mut t = t.borrow_mut();
                let sel = t.selection();
                if path.is_empty() || sel.iter().any(|p| p == path) {
                    return sel;
                }
                t.click(path, false, false);
                vec![path.to_string()]
            })
        };
        let action = match action.as_str() {
            "delete-sel" => "delete".to_string(),
            "props-sel" => "props".to_string(),
            a => a.to_string(),
        };
        match action.as_str() {
            "select-root" => {
                TREE.with(|t| t.borrow_mut().select_root());
                refresh_tree(&ui);
            }
            "select-all" => {
                TREE.with(|t| t.borrow_mut().select_all());
                refresh_tree(&ui);
                let n = TREE.with(|t| t.borrow().multi.len());
                ui.set_status_text(format!("{n} elementos seleccionados").into());
            }
            "copy" | "cut" => {
                let list = targets(&path);
                if list.is_empty() {
                    return;
                }
                let n = list.len();
                TREE_CLIP.with(|c| *c.borrow_mut() = (action == "cut", list));
                refresh_tree(&ui);
                ui.set_status_text(
                    format!("{n} {} — pega con Ctrl+V en la carpeta de destino", if action == "cut" { "cortados" } else { "copiados" }).into(),
                );
            }
            "paste" | "paste-root" => {
                let (cut, list) = TREE_CLIP.with(|c| c.borrow().clone());
                if list.is_empty() {
                    ui.set_status_text("No hay nada copiado ni cortado en el explorador".into());
                    return;
                }
                let dir = if action == "paste-root" {
                    String::new()
                } else {
                    TREE.with(|t| {
                        let t = t.borrow();
                        let base = if path.is_empty() { t.selected.clone() } else { path.to_string() };
                        if base.is_empty() { String::new() } else { t.target_dir(&base) }
                    })
                };
                for p in &list {
                    let dest = tree::join(&dir, tree::name_of(p));
                    if cut {
                        if dest != *p {
                            fs_move_or_delete(&r, "rename", p, &dest);
                        }
                    } else {
                        r.call("doc.fs", json!({ "action": "copy", "path": p, "to": dest }));
                    }
                }
                if cut {
                    TREE_CLIP.with(|c| *c.borrow_mut() = (false, Vec::new()));
                }
                ui.set_status_text(format!("{} {} en «{}»", list.len(), if cut { "movidos" } else { "copiados" }, if dir.is_empty() { "/" } else { &dir }).into());
            }
            "rename-sel" => {
                let p = TREE.with(|t| t.borrow().selected.clone());
                if !p.is_empty() {
                    TREE.with(|t| t.borrow_mut().begin_rename(&p));
                    refresh_tree(&ui);
                }
            }
            // Intro en el árbol: abre lo seleccionado (una carpeta se pliega o despliega).
            "open-sel" => {
                let (p, dir) = TREE.with(|t| {
                    let t = t.borrow();
                    (t.selected.clone(), t.is_dir(&t.selected))
                });
                if p.is_empty() || TREE.with(|t| t.borrow().editing.is_some()) {
                    return;
                }
                if dir {
                    TREE.with(|t| t.borrow_mut().toggle(&p));
                    refresh_tree(&ui);
                } else {
                    open_file(&ui, &r, &p);
                }
            }
            "props" => {
                let p = if path.is_empty() { TREE.with(|t| t.borrow().selected.clone()) } else { path.to_string() };
                if !p.is_empty() {
                    r.call("doc.fs", json!({ "action": "stat", "path": p }));
                }
            }
            "new-file" | "new-dir" => {
                TREE.with(|t| t.borrow_mut().begin_new(&path, action == "new-dir"));
                refresh_tree(&ui);
            }
            "rename" => {
                TREE.with(|t| t.borrow_mut().begin_rename(&path));
                refresh_tree(&ui);
            }
            "delete" => {
                let list = targets(&path);
                let Some(first) = list.first().cloned() else { return };
                let name = tree::name_of(&first).to_string();
                let dir = TREE.with(|t| t.borrow().is_dir(&first));
                let n = list.len();
                TO_DELETE.with(|d| *d.borrow_mut() = Some(list));
                ui.set_confirm_title(
                    if n > 1 {
                        format!("¿Mover {n} elementos a la papelera?")
                    } else {
                        format!("¿Mover {} «{name}» a la papelera?", if dir { "la carpeta" } else { "el archivo" })
                    }
                    .into(),
                );
                ui.set_confirm_text(
                    if ui.get_joined() {
                        "Irá a la papelera del equipo del anfitrión; desde allí se puede recuperar."
                    } else {
                        "Podrás recuperarlo desde la papelera del sistema."
                    }
                    .into(),
                );
                ui.set_confirm_ok("Mover a la papelera".into());
                ui.set_confirm_single(false);
                ui.set_confirm_visible(true);
            }
            "copy-path" => {
                let folder = ui.get_project_folder().to_string();
                let full = if folder.is_empty() { path.to_string() } else { format!("{folder}/{path}") };
                ui.invoke_copy_text(full.into());
                ui.set_status_text("ruta copiada".into());
            }
            "copy-rel" => {
                ui.invoke_copy_text(path.clone());
                ui.set_status_text("ruta relativa copiada".into());
            }
            _ => {}
        }
    });
    // Escribir con el foco en el árbol: selecciona (sin abrir) el primero que empieza así.
    let weak = ui.as_weak();
    ui.on_tree_type_ahead(move |typed| {
        let Some(ui) = weak.upgrade() else { return false };
        if !tree::is_type_ahead_key(&typed) || TREE.with(|t| t.borrow().editing.is_some()) {
            return false;
        }
        let Some(query) = TREE_TYPE.with(|ta| ta.borrow_mut().push(&typed, std::time::Instant::now())) else { return false };
        let hit = TREE.with(|t| {
            let mut t = t.borrow_mut();
            let rows = t.rows();
            let current = rows.iter().position(|r| !t.selected.is_empty() && r.path == t.selected);
            let i = tree::find_prefix(&rows, &query, current)?;
            t.click(&rows[i].path, false, false);
            Some(i)
        });
        if let Some(i) = hit {
            refresh_tree(&ui);
            ui.set_tree_reveal_row(i as i32);
            ui.set_tree_reveal_tick(ui.get_tree_reveal_tick().wrapping_add(1));
        }
        true
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_tree_commit(move |name| {
        let Some(ui) = weak.upgrade() else { return };
        match TREE.with(|t| t.borrow_mut().commit(&name)) {
            Some(Ok((action, path, to))) => fs_move_or_delete(&r, &action, &path, &to),
            Some(Err(msg)) => {
                ui.set_status_text(msg.into());
                TREE.with(|t| t.borrow_mut().cancel());
            }
            None => {}
        }
        refresh_tree(&ui);
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_tree_move(move |from, idx| {
        let Some(ui) = weak.upgrade() else { return };
        // El permiso lo comprueba el anfitrión (doc.fs).
        let rows = TREE.with(|t| t.borrow().rows());
        match tree::drop_target(&rows, &from, idx as i64) {
            Ok(Some(to)) => {
                if rows.iter().any(|r| r.path == to) {
                    ui.set_status_text(format!("ya existe {to}").into());
                } else {
                    ui.set_status_text(format!("movido a {to}").into());
                    fs_move_or_delete(&r, "rename", from.as_str(), &to);
                }
            }
            Ok(None) => {}
            Err(e) => ui.set_status_text(e.into()),
        }
    });
    let weak = ui.as_weak();
    ui.on_tree_cancel(move || {
        if let Some(ui) = weak.upgrade() {
            TREE.with(|t| t.borrow_mut().cancel());
            refresh_tree(&ui);
        }
    });
    let weak = ui.as_weak();
    ui.on_tree_collapse(move || {
        if let Some(ui) = weak.upgrade() {
            TREE.with(|t| t.borrow_mut().collapse_all());
            refresh_tree(&ui);
        }
    });
    let r = rpc.clone();
    ui.on_confirm_accepted(move || {
        for p in TO_DELETE.with(|d| d.borrow_mut().take()).unwrap_or_default() {
            fs_move_or_delete(&r, "delete", &p, "");
        }
    });

    // Pestañas
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_tab_activate(move |p| {
        if let Some(ui) = weak.upgrade() {
            activate(&ui, &r, &p);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_tab_close(move |p| {
        if let Some(ui) = weak.upgrade() {
            close_tab(&ui, &r, &p);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_git_action(move |what, path| {
        if let Some(ui) = weak.upgrade() {
            git::action(&ui, &r, &what, &path);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_command(move |id| {
        if let Some(ui) = weak.upgrade() {
            run_command(&ui, &r, &id);
        }
    });
    lsp::init(&ui, &rpc);
    git::start_poll(&ui, &rpc);
    rpc.call("doc.autosave", json!({ "mode": ui.get_autosave_mode().as_str() }));
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_completion_accept(move |i| {
        if let Some(ui) = weak.upgrade() {
            lsp::accept(&ui, &r, i);
        }
    });
    let weak = ui.as_weak();
    ui.on_editor_mouse(move |l, c| {
        if let Some(ui) = weak.upgrade() {
            lsp::mouse_at(&ui, l, c);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_editor_ctrl_click(move |l, c| {
        if let Some(ui) = weak.upgrade() {
            lsp::ctrl_click(&ui, &r, l, c);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_rename_accepted(move |name| {
        if let Some(ui) = weak.upgrade() {
            lsp::rename(&ui, &r, &name);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_open_problem(move |i| {
        if let Some(ui) = weak.upgrade() {
            lsp::open_problem(&ui, &r, i);
        }
    });
    let weak = ui.as_weak();
    ui.on_migrate_answer(move |a| {
        if let Some(ui) = weak.upgrade() {
            migrate::answer(&ui, &a);
        }
    });
    migrate::maybe_ask(&ui);

    // Editor
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_editor_edited(move |text, caret| {
        if let Some(ui) = weak.upgrade() {
            // caret: el cursor del TextInput ya tras el cambio (Slint lo mueve antes de «edited»).
            local_edit_window(&ui, &r, &text, caret.max(0) as usize);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_editor_cursor(move |_offset| {
        let Some(ui) = weak.upgrade() else { return };
        // El TextInput da offsets de su ventana: vista.rs los pasa a la vista entera.
        vista::cursor_moved(&ui);
        let caret = vista::caret(&ui);
        {
            update_pos(&ui);
            show_selection(&ui);
            lsp::cursor_moved(&ui);
            git::caret_moved(&ui);
            contrib::cursor_moved(&ui);
        }
        let msg = ED.with(|e| {
            let mut ed = e.borrow_mut();
            let off = editor::view_to_doc(&ed.text, caret).0;
            // Un vistazo (archivo de más de 4 MiB) no tiene documento en el core.
            if ed.path.is_empty() || imgview::as_image(&ed.path) || ed.last_cursor == Some(off) || ed.peek_of > 0 {
                return None;
            }
            ed.last_cursor = Some(off);
            Some(json!({ "path": ed.path, "offset": off }))
        });
        if let Some(m) = msg {
            r.call("doc.cursor", m);
        }
    });
    let weak = ui.as_weak();
    ui.on_editor_viewport(move |first, count| {
        let Some(ui) = weak.upgrade() else { return };
        let new = (first.max(0) as usize, count.max(1) as usize);
        if VIEWPORT.with(|v| v.replace(new)) != new {
            vista::viewport(&ui, new.0, new.1);
            highlight_now(&ui);
            show_selection(&ui);
        }
    });

    // Buscar
    let weak = ui.as_weak();
    ui.on_find(move |q, case, back| {
        if let Some(ui) = weak.upgrade() {
            find(&ui, &q, case, back);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_replace(move |q, with, case, all| {
        if let Some(ui) = weak.upgrade() {
            replace(&ui, &r, &q, &with, case, all);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_project_search(move |q, case| {
        let Some(ui) = weak.upgrade() else { return };
        if q.trim().is_empty() {
            ui.set_search_results(ModelRc::new(VecModel::<SearchRow>::default()));
            ui.set_search_info("".into());
            return;
        }
        ui.set_search_info("buscando…".into());
        LAST_SEARCH.with(|l| l.borrow_mut().push_back(q.to_string()));
        r.call("doc.search", json!({ "query": q.as_str(), "case": case }));
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_open_result(move |path, off, len| {
        let Some(ui) = weak.upgrade() else { return };
        let (off, len) = (off.max(0) as usize, len.max(0) as usize);
        if ED.with(|e| e.borrow().path == path.as_str()) {
            select_doc_range(&ui, off, len);
        } else {
            JUMP.with(|j| *j.borrow_mut() = Some((path.to_string(), off, len)));
            open_file(&ui, &r, &path);
            // Si la pestaña ya estaba cargada, activate() no pasa por doc.open.
            if ED.with(|e| e.borrow().path == path.as_str()) {
                JUMP.with(|j| j.borrow_mut().take());
                select_doc_range(&ui, off, len);
            }
        }
    });

    // Paleta
    let weak = ui.as_weak();
    ui.on_palette_filter(move |t| {
        if let Some(ui) = weak.upgrade() {
            palette_filter(&ui, &t);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_palette_run(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let item = PALETTE.with(|p| p.borrow().get(i.max(0) as usize).cloned());
        ui.set_palette_visible(false);
        let Some(item) = item else { return };
        if let Some(cmd) = item.id.strip_prefix("cmd:") {
            run_command(&ui, &r, cmd);
        } else if let Some(cmd) = item.id.strip_prefix("vsc:") {
            vscode::run(&ui, &r, cmd);
        } else if item.id.starts_with("vans:") {
            let text = PALETTE_TEXT.with(|t| t.borrow().clone());
            vscode::answer(&ui, &r, &item.id, &text);
        } else if let Some(f) = item.id.strip_prefix("file:") {
            open_file(&ui, &r, f);
        }
    });

    let (r, weak) = (rpc.clone(), ui.as_weak());
    ui.on_palette_cancel(move || {
        if let Some(ui) = weak.upgrade() {
            vscode::cancel(&ui, &r);
        }
    });
    let (r, weak) = (rpc.clone(), ui.as_weak());
    let r2 = rpc.clone();
    let w = ui.as_weak();
    ui.on_vs_status_clicked(move |cmd| {
        let Some(ui) = w.upgrade() else { return };
        if !cmd.is_empty() {
            vscode::run(&ui, &r2, cmd.as_str());
        }
    });
    ui.on_vs_action(move |action, id| {
        if let Some(ui) = weak.upgrade() {
            vscode::action(&ui, &r, &action, &id);
        }
    });
    let r = rpc.clone();
    ui.on_quarantine_action(move |action, name| {
        r.call(&format!("quarantine.{action}"), json!({ "name": name.as_str() }));
    });

    #[cfg(feature = "pruebas")]
    {
        snapshot_hook(&ui);
        snapshot_cmds(&ui, &rpc);
    }
    // Si la ventana no cabe en la pantalla (portátil pequeño o escala > 100 %), se maximiza.
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(0), move || {
        let Some(ui) = weak.upgrade() else { return };
        use slint::winit_030::WinitWindowAccessor;
        ui.window().with_winit_window(|w| {
            let Some(m) = w.current_monitor().or_else(|| w.primary_monitor()) else { return };
            let (ms, ws) = (m.size(), w.outer_size());
            if ws.width as f64 > ms.width as f64 * 0.95 || ws.height as f64 > ms.height as f64 * 0.9 {
                w.set_maximized(true);
            }
        });
    });
    // Medidor de CPU/RAM/disco/red de la barra superior.
    let _sysmon = sysmon::start(&ui);
    let result = ui.run();
    #[cfg(feature = "pruebas")]
    eprintln!("[pruebas] fin del bucle de eventos: {result:?}");
    vigia::note(&format!("fin normal de la ventana: {result:?}"));
    // Al cerrar: se sale de la llamada (y se cierra bien una grabación en curso).
    call::leave(&ui);
    ssh::shutdown();
    stop_go();
    result
}

fn code_font() -> String {
    let out = std::process::Command::new("fc-match").args(["-f", "%{family[0]}", "monospace"]).output();
    match out {
        Ok(o) if o.status.success() && !o.stdout.is_empty() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => "monospace".into(),
    }
}

thread_local! {
    /// Cuántos números de línea hay pintados en el margen. Va aparte de `Editor` (que se copia
    /// al cambiar de archivo o de vista): si no, el margen podía quedarse en «1» tras cambiar.
    static GUTTER_N: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

fn update_lines(ui: &MainWindow) {
    ED.with(|e| {
        let mut ed = e.borrow_mut();
        let n = editor::count_lines(&ed.text);
        ed.lines = n;
        if GUTTER_N.with(|g| g.replace(n)) != n {
            ui.set_editor_line_count(n.max(1) as i32);
        }
        // El margen sólo numera las líneas de la ventana del TextInput.
        vista::gutter(ui);
        let others = ed.cursors.len();
        let lines = if n == 1 { "1 línea".to_string() } else { format!("{} líneas", editor::miles(n)) };
        let mut info = if others == 0 { lines } else { format!("{lines} · {} más aquí", others) };
        if ed.peek_of > 0 {
            info = format!(
                "{info} · sólo el principio: {} de {} (máximo del editor) · solo lectura (el archivo no cambia)",
                human_size(ed.text.len() as u64),
                human_size(ed.peek_of)
            );
        } else if ed.clipped {
            info = format!("{info} · recortadas las líneas de más de {} caracteres para que el editor no se vuelva lento · solo lectura (el archivo no cambia)", editor::miles(editor::LINE_CLIP));
        }
        ui.set_editor_info(info.into());
    });
}

fn show_cursors(ui: &MainWindow) {
    let marks: Vec<CursorMark> = ED.with(|e| {
        let ed = e.borrow();
        ed.cursors
            .iter()
            .map(|(fp, alias, off)| {
                let (line, col) = editor::line_col(&ed.view, editor::doc_to_view(&ed.text, *off));
                CursorMark { alias: alias.as_str().into(), line: line as i32, col: col as i32, color: editor::color_for(fp) }
            })
            .chain(multicursor::get().into_iter().map(|(_, h)| {
                let (line, col) = editor::line_col(&ed.view, editor::doc_to_view(&ed.text, h));
                CursorMark { alias: "".into(), line: line as i32, col: col as i32, color: theme::accent() }
            }))
            .collect()
    });
    ui.set_editor_cursors(ModelRc::new(VecModel::from(marks)));
    // Selecciones de los cursores extra.
    let (first, count) = VIEWPORT.with(|v| v.get());
    let sel: Vec<FindMark> = ED.with(|e| {
        let ed = e.borrow();
        multicursor::get()
            .into_iter()
            .filter(|(a, h)| a != h)
            .flat_map(|(a, h)| {
                let (va, vh) = (editor::doc_to_view(&ed.text, a), editor::doc_to_view(&ed.text, h));
                editor::selection_spans(&ed.view, va, vh, first, count.max(1) + 2)
            })
            .map(|(line, col, len)| FindMark { line: line as i32, col: col as i32, len: len as i32, current: false })
            .collect()
    });
    ui.set_editor_extra_selection(ModelRc::new(VecModel::from(sel)));
}

/// Edición con todos los cursores a la vez (el principal incluido).
fn multi_edit(ui: &MainWindow, rpc: &Rpc, kind: multicursor::Kind) {
    if !ui.get_editor_write() {
        return;
    }
    let (a, c) = selection_doc(ui);
    let joined = ui.get_joined();
    let out = ED.with(|e| {
        let mut ed = e.borrow_mut();
        let mut carets = vec![(a, c)];
        carets.extend(multicursor::get());
        let (edits, pos) = multicursor::plan(&ed.text, &carets, &kind);
        if edits.is_empty() {
            return None;
        }
        let mut msgs = Vec::new();
        for (i, d, ins) in &edits {
            ed.sent_seq += 1;
            for cur in ed.cursors.iter_mut() {
                cur.2 = editor::shift_offset(cur.2, *i, *d, ins.len());
            }
            msgs.push(json!({ "path": ed.path, "index": i, "delete": d, "insert": ins, "seq": ed.sent_seq }));
        }
        let doc = multicursor::apply(&ed.text, &edits);
        if !joined {
            ed.dirty = !ed.matches_saved(&doc);
        }
        Some((doc, pos, msgs))
    });
    let Some((doc, pos, msgs)) = out else { return };
    for m in msgs {
        rpc.call("doc.edit", m);
    }
    multicursor::set(pos[1..].iter().map(|&p| (p, p)).collect());
    replace_text(ui, doc, Some(pos[0]));
    refresh_tabs(ui);
    git::gutter_soon(ui, rpc, 600);
}

/// Tras escribir/pegar en el cursor principal: lo mismo en los extra.
fn multi_follow(ui: &MainWindow, rpc: &Rpc, i: usize, d: usize, ins: &str) {
    multicursor::shift(i, d, ins.len());
    if ins.is_empty() && d == 0 {
        return;
    }
    let kind = if ins.is_empty() { multicursor::Kind::DeleteSel } else { multicursor::Kind::Insert(ins.to_string()) };
    let primary = i + ins.len();
    let out = ED.with(|e| {
        let mut ed = e.borrow_mut();
        let extra = multicursor::get();
        let (edits, pos) = multicursor::plan(&ed.text, &extra, &kind);
        let mut msgs = Vec::new();
        let mut p = primary;
        for (i, d, ins) in &edits {
            ed.sent_seq += 1;
            p = editor::shift_offset(p, *i, *d, ins.len());
            for cur in ed.cursors.iter_mut() {
                cur.2 = editor::shift_offset(cur.2, *i, *d, ins.len());
            }
            msgs.push(json!({ "path": ed.path, "index": i, "delete": d, "insert": ins, "seq": ed.sent_seq }));
        }
        (multicursor::apply(&ed.text, &edits), pos, msgs, p)
    });
    let (doc, pos, msgs, p) = out;
    for m in msgs {
        rpc.call("doc.edit", m);
    }
    multicursor::set(pos.into_iter().map(|q| (q, q)).collect());
    replace_text(ui, doc, Some(p));
}

/// Cursor local en offset del documento.
fn caret_doc(ui: &MainWindow) -> usize {
    let v = vista::caret(ui);
    ED.with(|e| editor::view_to_doc(&e.borrow().text, v).0)
}

/// Sustituye el documento (y la vista) intentando conservar el cursor local.
/// `caret`: posición en el documento; None = deducirla del cambio.
fn replace_text(ui: &MainWindow, new_text: String, caret: Option<usize>) {
    // Editor recortado: todo texto que llegue (recarga, deshacer, cambios remotos) se recorta igual.
    let new_text = if ED.with(|e| e.borrow().clipped) {
        editor::clip_long_lines(&new_text, editor::LINE_CLIP).unwrap_or(new_text)
    } else {
        new_text
    };
    let caret = caret.map(|c| c.min(new_text.len()));
    // Mismo texto (p. ej. la copia del servidor justo tras abrir): no tocar nada, o se perdería
    // la selección (la de Ctrl+F) y el cursor saltaría.
    if caret.is_none() && ED.with(|e| e.borrow().text == new_text) {
        return;
    }
    let caret = caret.unwrap_or_else(|| {
        let old_caret = caret_doc(ui);
        ED.with(|e| match editor::diff(&e.borrow().text, &new_text) {
            Some((i, d, ins)) => editor::shift_offset(old_caret, i, d, ins.len()),
            None => old_caret,
        })
    });
    let vcaret = ED.with(|e| {
        let mut guard = e.borrow_mut();
        let ed = &mut *guard;
        let change = editor::diff(&ed.text, &new_text);
        if let Some((i, d, ins)) = &change {
            lsp::shift(ed, *i, *d, ins.len());
        }
        ed.view = editor::render(&new_text);
        let vc = editor::doc_to_view(&new_text, caret);
        if ed.ts.is_none() {
            ed.ts = syntax::TsDoc::for_path(&ed.path);
        }
        match &change {
            // Cambio remoto, deshacer, multicursor…: árbol incremental y resaltado desde el cambio.
            Some((i, d, ins)) => {
                ed.hl.invalidate_from(*i);
                if let Some(ts) = ed.ts.as_mut() {
                    ts.edit(&ed.text, &new_text, *i, i + d, i + ins.len());
                }
            }
            // El mismo texto (abrir, volver a una pestaña): puede venir de una copia que cambió
            // sin su árbol, así que se rehace todo.
            None => {
                ed.hl.clear();
                if let Some(ts) = ed.ts.as_mut() {
                    ts.reparse(&new_text);
                }
            }
        }
        ed.text = new_text;
        vc
    });
    vista::reload(ui, vcaret, vcaret);
    update_lines(ui);
    show_cursors(ui);
    highlight_now(ui);
    ts_parse_soon(ui);
    lsp::set_marks(ui);
    let p = ED.with(|e| e.borrow().path.clone());
    if lsp::has_lsp(&p) || sqlassist::handles(&p) {
        lsp::schedule(450);
    }
    // Ctrl+F abierto: si la búsqueda se hizo antes de que llegara el texto (o en otro archivo),
    // se repite ahora; si ya había resultado, sólo se recolocan las marcas.
    if ui.get_find_visible() && !ui.get_find_query().is_empty() {
        let info = ui.get_find_info();
        if info.is_empty() || info == "Sin resultados" {
            find(ui, &ui.get_find_query(), ui.get_find_case(), false);
        } else {
            refresh_find_marks(ui);
        }
    }
}

fn request_text(rpc: &Rpc) {
    let path = ED.with(|e| {
        let mut ed = e.borrow_mut();
        if ed.text_requested || ed.path.is_empty() {
            return None;
        }
        ed.text_requested = true;
        Some(ed.path.clone())
    });
    if let Some(p) = path {
        rpc.call("doc.text", json!({ "path": p }));
    }
}

fn set_remote_cursors(list: &Value) -> Vec<(String, String, usize)> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            (
                c.get("fingerprint").and_then(Value::as_str).unwrap_or_default().to_string(),
                c.get("alias").and_then(Value::as_str).unwrap_or_default().to_string(),
                c.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize,
            )
        })
        .collect()
}

fn s(v: &Value, k: &str) -> SharedString {
    v.get(k).and_then(Value::as_str).unwrap_or_default().into()
}

fn short(fp: &str) -> String {
    if fp.len() > 16 { format!("{}…{}", &fp[..8], &fp[fp.len() - 8..]) } else { fp.to_string() }
}

fn names(v: Option<&Value>) -> String {
    let list: Vec<&str> = v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if list.is_empty() { "sin permisos".into() } else { list.join(", ") }
}

/// "25/12/2026 18:05" en la hora del equipo.
fn local_datetime(ts: i64) -> String {
    let t = ts as libc::time_t;
    // SAFETY: tm es POD; localtime_r sólo escribe en él.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:02}/{:02}/{} {:02}:{:02}", tm.tm_mday, tm.tm_mon + 1, tm.tm_year + 1900, tm.tm_hour, tm.tm_min)
}

/// rwx a partir del modo octal ("644" -> "rw-r--r--").
fn perms_text(octal: &str) -> String {
    let m = u32::from_str_radix(octal, 8).unwrap_or(0);
    (0..9).rev().map(|i| if m & (1 << i) == 0 { '-' } else { ['x', 'w', 'r'][i % 3] }).collect()
}

/// Propiedades (Alt+Intro o menú): en el diálogo de aviso, con un solo botón.
fn show_properties(ui: &MainWindow, path: &str, st: &Value) {
    let dir = st["kind"] == "dir";
    let mut lines = vec![format!("Ruta: {path}")];
    if let Some(l) = st["link"].as_str() {
        lines.push(format!("Enlace simbólico → {l}"));
        lines.push(format!("Destino real: {}", st["real"].as_str().unwrap_or_default()));
    }
    lines.push(format!("Tipo: {}", if dir { "carpeta".to_string() } else { tree::name_of(path).rsplit_once('.').map_or("archivo".into(), |(_, e)| format!("archivo .{e}")) }));
    let size = st["size"].as_u64().unwrap_or(0);
    if dir {
        lines.push(format!(
            "Contenido: {} archivos y {} carpetas · {}{}",
            st["files"].as_u64().unwrap_or(0),
            st["dirs"].as_u64().unwrap_or(0),
            human_size(size),
            if st["capped"].as_bool() == Some(true) { " (cuenta parcial: demasiados archivos)" } else { "" }
        ));
    } else {
        lines.push(format!("Tamaño: {} ({size} bytes)", human_size(size)));
    }
    lines.push(format!("Modificado: {}", local_datetime(st["modified"].as_i64().unwrap_or(0))));
    lines.push(format!("Último acceso: {}", local_datetime(st["accessed"].as_i64().unwrap_or(0))));
    let mode = st["mode"].as_str().unwrap_or("0");
    lines.push(format!("Permisos: {} ({mode})", perms_text(mode)));
    TO_DELETE.with(|d| *d.borrow_mut() = None);
    ui.set_confirm_title(format!("Propiedades de «{}»", tree::name_of(path)).into());
    ui.set_confirm_text(lines.join("\n").into());
    ui.set_confirm_ok("Cerrar".into());
    ui.set_confirm_single(true);
    ui.set_confirm_visible(true);
}

fn human_size(n: u64) -> String {
    // Coma decimal, como se escribe en español (21,6 KiB).
    let s = match n {
        n if n >= 1 << 30 => format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MiB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1} KiB", n as f64 / 1024.0),
        n => format!("{n} B"),
    };
    s.replace('.', ",")
}

thread_local! {
    static TP_DEFAULTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn tp_notes(v: &Value) -> String {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" · ")
}

fn has_perm(g: &Value, name: &str) -> bool {
    g.get("perms").and_then(Value::as_array).is_some_and(|a| a.iter().any(|p| p.as_str() == Some(name)))
}

fn set_guests(ui: &MainWindow, list: &Value) {
    let rows: Vec<GuestRow> = list
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| GuestRow {
            fingerprint: s(g, "fingerprint"),
            alias: s(g, "alias"),
            perms: names(g.get("perms")).into(),
            admin: has_perm(g, "admin"),
            net_api: has_perm(g, "net"),
            terminal: has_perm(g, "terminal"),
            execute: has_perm(g, "execute"),
            containers: has_perm(g, "containers"),
            net: NET_BY_FP.with(|n| n.borrow().get(&s(g, "fingerprint").to_uppercase()).cloned().unwrap_or_default()).into(),
        })
        .collect();
    ui.set_guests(ModelRc::new(VecModel::from(rows)));
}

fn set_requests(ui: &MainWindow, list: &Value) {
    let rows: Vec<RequestRow> = list
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| RequestRow {
            request_id: s(r, "request_id"),
            alias: s(r, "alias"),
            fingerprint: s(r, "fingerprint"),
        })
        .collect();
    ui.set_requests(ModelRc::new(VecModel::from(rows)));
}

fn upsert_transfer(ui: &MainWindow, id: SharedString, f: impl FnOnce(&mut TransferRow)) {
    let model = ui.get_transfers();
    let Some(vec) = model.as_any().downcast_ref::<VecModel<TransferRow>>() else { return };
    let pos = vec.iter().position(|t| t.id == id);
    let mut row = pos.and_then(|i| vec.row_data(i)).unwrap_or(TransferRow {
        id: id.clone(),
        name: id.chars().take(8).collect::<String>().into(),
        progress: 0.0,
        state: "pendiente".into(),
    });
    f(&mut row);
    match pos {
        Some(i) => vec.set_row_data(i, row),
        None => vec.push(row),
    }
}

/// Aplica una respuesta (con el método y parámetros que la pidieron) o una notificación.
fn apply(ui: &MainWindow, rpc: &Rpc, call: Option<(String, Value)>, msg: &Value) {
    let (method, params) = match &call {
        Some((m, p)) => (Some(m.as_str()), p.clone()),
        None => (None, Value::Null),
    };
    if let Some(err) = msg.get("error") {
        let text = s(err, "message");
        if method == Some("doc.git") {
            git::on_error(ui, &params, &text);
            return;
        }
        if method == Some("doc.lsp") {
            lsp::on_error(ui, &params, &text);
            return;
        }
        if matches!(method, Some("mcp.tools" | "mcp.install" | "mcp.servers" | "mcp.approve")) {
            ui.set_mcp_msg(format!("⚠ {text}").into());
            return;
        }
        if method == Some("chat.send") {
            chat::on_error(ui, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("ai.")) {
            ai_admin::on_error(ui, m, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("debug.")) {
            debug::on_error(ui, m, &params, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("api.")) {
            api::on_error(ui, m, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("ctr.") || m.starts_with("k8s.")) {
            ctr::on_error(ui, m, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("tool.")) {
            tools::on_error(ui, m, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("db.")) {
            db::on_error(ui, m, &params, &text);
            return;
        }
        // «+ Script» de la base de datos: se avisa (no hay carpeta abierta, sin permiso…).
        if method == Some("doc.fs") && params["db"].as_bool() == Some(true) {
            ui.set_status_text(format!("No pude crear el script: {text}").into());
            return;
        }
        if method == Some("term.open") {
            terminal::on_error(ui, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("vscode.config_")) {
            settings::on_error(ui, rpc, m, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("contrib.")) {
            contrib::on_error(ui, m, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("vscode.tree_") || *m == "vscode.perf") {
            treeview::on_error(ui, m, &params, &text);
            return;
        }
        if let Some(m) = method.filter(|m| m.starts_with("vscode.")) {
            exts::on_error(ui, m, &params, &text);
            vscode::on_error(ui, m, &text);
            return;
        }
        if method == Some("room.clone") {
            ui.set_clone_busy(false);
            ui.set_clone_msg(format!("⚠ {text}").into());
            return;
        }
        if method == Some("ext.install") || method == Some("ext.import") {
            ui.set_ext_busy(false);
            ui.set_ext_msg(format!("⚠ {text}").into());
            return;
        }
        // Un vistazo no tiene documento en el core: lo que se pida sobre él (LSP, cursor…) falla
        // sin más y no debe tapar el aviso de por qué se ve recortado.
        if method.is_some_and(|m| m.starts_with("doc.") && m != "doc.fs")
            && PEEKED.with(|p| p.borrow().contains(s(&params, "path").as_str()))
        {
            return;
        }
        ui.set_status_text(format!("{}: {text}", method.unwrap_or("error")).into());
        match method {
            Some("doc.text") => ED.with(|e| e.borrow_mut().text_requested = false),
            // No se pudo abrir (borrado, renombrado, binario…): fuera su pestaña.
            // Demasiado grande para el editor: se ve su principio en solo lectura (anfitrión).
            Some("doc.open") if text.contains("demasiado grande para el editor") && !ui.get_joined() => {
                rpc.call("doc.fs", json!({ "action": "peek", "path": s(&params, "path").as_str() }));
            }
            Some("doc.open") => {
                let p = s(&params, "path").to_string();
                webview::text_failed(&p);
                show_cannot_view(ui, &p, &text);
                let loaded = ED.with(|e| e.borrow().path == p) || PARKED.with(|m| m.borrow().contains_key(&p));
                if !loaded {
                    TABS.with(|t| t.borrow_mut().retain(|x| *x != p));
                    if ED.with(|e| e.borrow().path.is_empty()) {
                        let next = TABS.with(|t| t.borrow().last().cloned());
                        match next {
                            Some(n) => activate(ui, rpc, &n),
                            None => clear_editor(ui),
                        }
                    }
                    refresh_tabs(ui);
                }
            }
            Some("doc.search") => {
                LAST_SEARCH.with(|l| l.borrow_mut().pop_front());
                ui.set_search_info(text);
            }
            Some("doc.fs") => {
                let p = s(&params, "path").to_string();
                let action = s(&params, "action").to_string();
                if action == "peek" {
                    webview::text_failed(&p);
                    show_cannot_view(ui, &p, &text);
                }
                if action == "rename" || action == "delete" {
                    fs_done(&p);
                    // El core ya había soltado el documento: si sigue a la vista, se reabre.
                    if ED.with(|e| e.borrow().path == p) {
                        ED.with(|e| e.borrow_mut().path.clear());
                        rpc.call("doc.open", json!({ "path": p }));
                    }
                }
                rpc.call("doc.files", json!({}))
            }
            Some("term.policy.set") => ui.set_tp_notes(text),
            _ => {}
        }
        return;
    }
    if let Some(method) = method {
        let res = msg.get("result").cloned().unwrap_or(Value::Null);
        if method.starts_with("ai.") && ai_admin::on_result(ui, rpc, method, &res) {
            return;
        }
        if method.starts_with("debug.") {
            debug::on_result(ui, rpc, method, &params, &res);
            return;
        }
        if method.starts_with("api.") && api::on_result(ui, rpc, method, &res) {
            return;
        }
        if method == "term.policy" {
            let p = &res["policy"];
            let progs: Vec<String> = p["programs"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
            ui.set_tp_programs(progs.join(" ").into());
            ui.set_tp_write(p["write"] == true);
            ui.set_tp_exec(p["exec"] == true);
            ui.set_tp_net(p["net"] == true);
            let defs: Vec<String> = res["defaults"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
            TP_DEFAULTS.with(|d| *d.borrow_mut() = defs);
            ui.set_tp_notes(tp_notes(&res["notes"]).into());
            return;
        }
        if method == "term.policy.set" {
            let n = tp_notes(&res["notes"]);
            ui.set_tp_notes(if n.is_empty() { "Guardado: se aplica a las terminales que abran desde ahora.".into() } else { format!("Guardado. {n}").into() });
            rpc.call("term.policy", json!({}));
            return;
        }
        if method.starts_with("tool.") && tools::on_result(ui, rpc, method, &res) {
            return;
        }
        if method.starts_with("db.") && db::on_result(ui, method, &params, &res) {
            return;
        }
        if ctr::on_result(ui, rpc, method, &params, &res) {
            return;
        }
        match method {
            "status" => {
                ui.set_fingerprint(s(&res, "fingerprint"));
                ui.set_alias(s(&res, "alias"));
                ui.set_port(res.get("port").map(|p| p.to_string()).unwrap_or_default().into());
                let addrs: Vec<&str> =
                    res.get("addrs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                ui.set_room_addrs(addrs.join("  ").into());
                let had_room = !ui.get_room_id().is_empty();
                if let Some(h) = res.get("hosted") {
                    let folder = s(h, "folder");
                    let name = std::path::Path::new(folder.as_str())
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| folder.to_string());
                    if ui.get_recents().row_data(0).as_ref().map(|s| s.as_str()) != Some(folder.as_str()) {
                        add_recent(ui, &folder);
                    }
                    let opened = ui.get_project_folder() != folder;
                    ui.set_project_folder(folder.clone());
                    ui.set_project_name(name.into());
                    ui.set_joined(false);
                    if opened {
                        rustmode::on_project_open(ui, rpc, &folder);
                    }
                    ui.set_room_id(s(h, "id"));
                    set_guests(ui, h.get("guests").unwrap_or(&Value::Null));
                    set_requests(ui, h.get("requests").unwrap_or(&Value::Null));
                }
                if res.get("hosted").is_none() {
                    if let Some(j) = res.get("joined") {
                        ui.set_room_id(s(j, "id"));
                        ui.set_joined(true);
                        ui.set_project_name(format!("sala {} (remota)", s(j, "id")).into());
                        ui.set_my_perms(names(j.get("perms")).into());
                    }
                }
                // Al conectar (o restaurar la sesión) cargar el explorador una vez.
                if !had_room && !ui.get_room_id().is_empty() {
                    rpc.call("doc.files", json!({}));
                }
            }
            "peers" => {
                let rows: Vec<PeerRow> = res
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| PeerRow { alias: s(p, "alias"), fingerprint: s(p, "fingerprint"), addr: s(p, "addr") })
                    .collect();
                ui.set_peers(ModelRc::new(VecModel::from(rows)));
            }
            "quarantine.list" => {
                let rows: Vec<QuarantineRow> = res
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|q| QuarantineRow {
                        name: s(q, "name"),
                        size: human_size(q.get("size").and_then(Value::as_u64).unwrap_or(0)).into(),
                    })
                    .collect();
                ui.set_quarantine(ModelRc::new(VecModel::from(rows)));
            }
            "room.create" => {
                terminal::close(ui, rpc);
                // Go ya configuró el core antes de responder: la lista llega completa.
                rpc.call("doc.files", json!({}));
                rpc.call("status", json!({}));
                let id = s(&res, "id");
                let addrs = res.get("addrs").and_then(Value::as_array).map(|a| {
                    a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" o ")
                });
                ui.set_room_id(id.clone());
                ui.set_room_invite(Default::default());
                ui.set_status_text(
                    format!("sala {id} · comparte el id, {} y tu huella", addrs.unwrap_or_else(|| "tu dirección".into())).into(),
                );
            }
            "net.paths" => on_net_paths(ui, rpc, &res),
            "room.invite" => {
                let inv = s(&res, "invite");
                ui.invoke_copy_text(inv.clone());
                ui.set_room_invite(inv);
                ui.set_status_text(
                    if res["internet"] == true {
                        "invitación copiada: mándala por chat o correo (vale en tu red y por internet)"
                    } else {
                        "invitación copiada (sólo red local)"
                    }
                    .into(),
                );
            }
            "room.join" => {
                terminal::close(ui, rpc); // ahora la terminal es la del anfitrión
                close_all(ui, rpc);
                ui.set_room_id(s(&res, "id"));
                ui.set_joined(true);
                ui.set_project_name(format!("sala {} (remota)", s(&res, "id")).into());
                ui.set_my_perms(names(res.get("perms")).into());
                ui.set_status_text(
                    if s(&res, "addr").starts_with("iroh:") { "dentro de la sala (por internet)" } else { "dentro de la sala" }.into(),
                );
                rpc.call("doc.files", json!({}));
            }
            "doc.files" => {
                let list: Vec<tree::Entry> = res
                    .get("files")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|f| tree::Entry {
                        path: s(f, "path").to_string(),
                        dir: f.get("dir").and_then(Value::as_bool).unwrap_or(false),
                    })
                    .collect();
                TREE_LINKS.with(|l| {
                    *l.borrow_mut() = res["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|f| Some((f["path"].as_str()?.to_string(), f["link"].as_str()?.to_string())))
                        .collect()
                });
                TREE.with(|t| t.borrow_mut().set_entries(list));
                refresh_tree(ui);
                // Una vez por sala: los errores que ya conoce el anfitrión (luego llegan en vivo).
                let room = ui.get_room_id().to_string();
                if DIAG_ROOM.with(|d| d.replace(room.clone())) != room {
                    rpc.call("doc.lsp", json!({ "method": "all_diagnostics" }));
                    git::refresh_soon(rpc);
                    git::share_identity(ui, rpc);
                }
            }
            "doc.open" => {
                let path = res.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
                let text = res.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
                let write = res.get("write").and_then(Value::as_bool).unwrap_or(false);
                let cursors = set_remote_cursors(res.get("cursors").unwrap_or(&Value::Null));
                if ED.with(|e| e.borrow().path != path) {
                    park_current(ui);
                }
                PARKED.with(|m| m.borrow_mut().remove(&path));
                TABS.with(|t| {
                    let mut t = t.borrow_mut();
                    if !t.contains(&path) {
                        t.push(path.clone());
                    }
                });
                // Líneas enormes (minificados…): copia recortada y en solo lectura.
                let ed_text_for_count = text.clone();
                let (text, clipped) = match editor::clip_long_lines(&text, editor::LINE_CLIP) {
                    Some(c) => (c, true),
                    None => (text, false),
                };
                let write = write && !clipped;
                if clipped {
                    NOTICE_OF.with(|n| *n.borrow_mut() = Some(path.clone()));
                    let n = editor::long_lines(&ed_text_for_count, editor::LINE_CLIP);
                    ui.set_status_text(
                        format!(
                            "{}: {} de más de {} caracteres (código minificado o datos en una sola línea). Se {} en solo lectura porque líneas así vuelven lento el editor; el archivo no se ha cambiado.",
                            tree::name_of(&path),
                            if n == 1 { "1 línea".to_string() } else { format!("{} líneas", editor::miles(n)) },
                            editor::miles(editor::LINE_CLIP),
                            if n == 1 { "muestra recortada" } else { "muestran recortadas" }
                        )
                        .into(),
                    );
                }
                let mut ed = editor::Editor { path: path.clone(), text, write, cursors, clipped, ..Default::default() };
                ed.set_saved();
                show_editor(ui, rpc, ed);
                // «Texto» en el editor propio de una extensión: su visor se cierra ahora que el texto ya se ve.
                webview::text_opened(ui, rpc, &path);
                if let Some((_, off, len)) = JUMP.with(|j| j.borrow_mut().take_if(|(p, _, _)| *p == path)) {
                    select_doc_range(ui, off, len);
                }
            }
            "doc.lsp" => lsp::on_result(ui, rpc, &params, &res),
            "term.open" => terminal::on_open(ui, rpc, &res),
            "vscode.list" => {
                webview::set_containers(ui, res["installed"].as_array().map(Vec::as_slice).unwrap_or_default());
                vscode::on_list(ui, &res);
                exts::on_list(ui, &res);
                contrib::on_vscode_list(rpc, &res);
                icon_themes_ui(ui);
                refresh_tree(ui);
                treeview::load(rpc);
                extperf::resume(ui, rpc);
            }
            m @ ("vscode.search" | "vscode.details" | "vscode.enable" | "vscode.remove" | "vscode.install" | "vscode.market_install" | "vscode.restart") => {
                exts::on_result(ui, rpc, m, &params, &res);
                if m == "vscode.install" || m == "vscode.remove" {
                    ui.set_vs_msg("".into());
                }
            }
            m @ ("contrib.list" | "contrib.tasks") => {
                contrib::on_result(ui, m, &res);
            }
            "vscode.run" => vscode::on_run(ui),
            "vscode.tree_containers" => treeview::on_containers(ui, rpc, &res),
            "vscode.tree_children" => treeview::on_children(ui, rpc, &params, &res),
            "vscode.tree_click" | "vscode.tree_visible" | "vscode.tree_expand" => {}
            "vscode.perf" => extperf::on_perf(ui, &res),
            m @ ("vscode.config_schema" | "vscode.config_set") => settings::on_result(ui, m, &res),
            "ext.list" => ext::on_list(ui, &res),
            "doc.rust_info" => rustmode::on_info(ui, &res),
            "mcp.servers" | "mcp.approve" => on_mcp_servers(ui, &res),
            "doc.build_alerts" | "doc.build_alerts_clear" => on_build_alerts(ui, &res),
            "mcp.tools" => {
                let names: Vec<&str> = res["tools"].as_array().into_iter().flatten().filter_map(|t| t["name"].as_str()).collect();
                ui.set_mcp_msg(format!("{}: {} herramienta(s): {}", s(&res, "server"), names.len(), names.join(", ")).into());
                rpc.call("mcp.servers", json!({}));
            }
            "mcp.install" => ui.set_mcp_msg(s(&res, "output").as_str().into()),
            "room.clone" => {
                ui.set_clone_msg(format!("Clonando {} en {}…", s(&res, "url"), s(&res, "dest")).into());
            }
            "ext.import" => {
                ui.set_ext_busy(false);
                let (text, rows) = ext::import_report(&res);
                ui.set_ext_msg(text.into());
                ui.set_ext_import_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
                ext::load(rpc);
            }
            "ext.install" => {
                ui.set_ext_busy(false);
                ui.set_ext_src("".into());
                ui.set_ext_msg(format!("Instalada {} {}", s(&res, "installed"), s(&res, "version")).into());
            }
            "doc.git" => git::on_result(ui, rpc, &params, &res),
            "ext.run" => ext::on_run(ui, rpc, &params, &res),
            "lsp.status" => lsp::on_status(ui, &res),
            "doc.text" => {
                let path = s(&res, "path").to_string();
                let seq = res.get("ui_seq").and_then(Value::as_u64).unwrap_or(0);
                let text = res.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
                let active = ED.with(|e| e.borrow().path == path || path.is_empty());
                if active {
                    let ok = ED.with(|e| {
                        let mut ed = e.borrow_mut();
                        ed.text_requested = false;
                        // Si mientras tanto se escribió algo más, esta copia ya es vieja.
                        let ok = seq == ed.sent_seq;
                        if ok {
                            ed.stale = false;
                        }
                        ok
                    });
                    if ok {
                        replace_text(ui, text, None);
                        update_dirty(ui);
                    }
                } else {
                    PARKED.with(|m| {
                        if let Some(ed) = m.borrow_mut().get_mut(&path) {
                            ed.text_requested = false;
                            if seq == ed.sent_seq {
                                ed.text = text;
                                ed.stale = false;
                            }
                        }
                    });
                }
            }
            "doc.edit" => {
                if ED.with(|e| e.borrow().stale) {
                    request_text(rpc);
                }
            }
            "doc.undo" | "doc.redo" => {
                let path = s(&res, "path").to_string();
                if !res.get("done").and_then(Value::as_bool).unwrap_or(false) {
                    ui.set_status_text(if method == "doc.undo" { "nada que deshacer" } else { "nada que rehacer" }.into());
                    return;
                }
                let seq = res.get("ui_seq").and_then(Value::as_u64).unwrap_or(0);
                let text = s(&res, "text").to_string();
                let joined = ui.get_joined();
                let ok = ED.with(|e| {
                    let mut ed = e.borrow_mut();
                    if ed.path != path {
                        return None;
                    }
                    // Deshacer o rehacer hasta lo guardado: la pestaña queda limpia.
                    if !joined {
                        ed.dirty = !ed.matches_saved(&text);
                    }
                    Some(seq == ed.sent_seq)
                });
                match ok {
                    Some(true) => {
                        replace_text(ui, text, None);
                        refresh_tabs(ui);
                    }
                    Some(false) => {
                        ED.with(|e| e.borrow_mut().stale = true);
                        request_text(rpc);
                    }
                    None => {}
                }
            }
            "doc.save" => {
                let p = s(&params, "path").to_string();
                mark_saved(ui, &p);
                flash_status(ui, format!("guardado {p}"));
            }
            "doc.search" => {
                let q = LAST_SEARCH.with(|l| l.borrow_mut().pop_front()).unwrap_or_default();
                let hits = res.get("results").and_then(Value::as_array).cloned().unwrap_or_default();
                let truncated = res.get("truncated").and_then(Value::as_bool).unwrap_or(false);
                let mut rows = Vec::new();
                let mut files = 0;
                let mut last = String::new();
                for h in &hits {
                    let path = s(h, "path").to_string();
                    if path != last {
                        files += 1;
                        rows.push(SearchRow { path: path.as_str().into(), line: 0, text: "".into(), offset: 0, len: 0, header: true });
                        last = path.clone();
                    }
                    rows.push(SearchRow {
                        path: path.into(),
                        line: h.get("line").and_then(Value::as_i64).unwrap_or(0) as i32,
                        text: s(h, "text"),
                        offset: h.get("offset").and_then(Value::as_i64).unwrap_or(0) as i32,
                        len: h.get("len").and_then(Value::as_i64).unwrap_or(0) as i32,
                        header: false,
                    });
                }
                ui.set_search_info(
                    if hits.is_empty() {
                        format!("Sin resultados para «{q}»")
                    } else {
                        format!("{} resultados en {files} archivos{}", hits.len(), if truncated { " (se muestran los primeros)" } else { "" })
                    }
                    .into(),
                );
                ui.set_search_results(ModelRc::new(VecModel::from(rows)));
            }
            "doc.fs" => {
                let action = s(&params, "action").to_string();
                let path = s(&params, "path").to_string();
                let to = s(&params, "to").to_string();
                if action == "rename" || action == "delete" {
                    fs_done(&path);
                }
                match action.as_str() {
                    "stat" => {
                        show_properties(ui, &path, &res);
                        return;
                    }
                    "peek" => {
                        open_peek(ui, rpc, &path, &res);
                        return;
                    }
                    "copy" => {}
                    "create_file" => open_file(ui, rpc, &path),
                    "create_script" => {
                        let made = s(&res, "path").to_string();
                        open_file(ui, rpc, &made);
                        ui.set_status_text(format!("Nuevo script: {made}").into());
                    }
                    "rename" => {
                        // Las pestañas del archivo (o de lo que había en la carpeta) siguen a su nuevo nombre.
                        let prefix = format!("{path}/");
                        let moved: Vec<String> = TABS.with(|t| {
                            t.borrow().iter().filter(|p| **p == path || p.starts_with(&prefix)).cloned().collect()
                        });
                        let active = ED.with(|e| e.borrow().path.clone());
                        // Renombrado desde el explorador: el foco se queda allí (como VS Code).
                        TREE_OPEN.with(|t| t.set(Some(std::time::Instant::now())));
                        // Editores propios (vistas web) del archivo: se cierran y se reabren con el nombre nuevo.
                        let (webs, web_front) = webview::path_gone(ui, rpc, &path);
                        for (i, old) in webs.iter().enumerate() {
                            let new = format!("{to}{}", &old[path.len()..]);
                            if web_front && i == 0 {
                                TREE_OPEN.with(|t| t.set(Some(std::time::Instant::now())));
                            }
                            open_file(ui, rpc, &new);
                        }
                        for old in moved {
                            let new = format!("{to}{}", &old[path.len()..]);
                            lsp::forget(ui, &old);
                            close_tab(ui, rpc, &old);
                            if old == active {
                                open_file(ui, rpc, &new);
                            } else {
                                TABS.with(|t| t.borrow_mut().push(new));
                            }
                        }
                        refresh_tabs(ui);
                    }
                    "delete" => {
                        lsp::forget(ui, &path);
                        let prefix = format!("{path}/");
                        let gone: Vec<String> = TABS.with(|t| {
                            t.borrow().iter().filter(|p| **p == path || p.starts_with(&prefix)).cloned().collect()
                        });
                        // Borrado desde el explorador: la pestaña que pase a verse no le quita el foco.
                        TREE_OPEN.with(|t| t.set(Some(std::time::Instant::now())));
                        webview::path_gone(ui, rpc, &path);
                        for p in gone {
                            close_tab(ui, rpc, &p);
                        }
                        ui.set_status_text(format!("{path} movido a la papelera").into());
                    }
                    _ => {}
                }
                rpc.call("doc.files", json!({}));
            }
            "room.approve" | "room.set_perms" | "room.kick" => rpc.call("status", json!({})),
            "quarantine.release" => {
                ui.set_status_text(format!("liberado en {}", s(&res, "path")).into());
                rpc.call("quarantine.list", json!({}));
            }
            "quarantine.delete" => rpc.call("quarantine.list", json!({})),
            "quarantine.scan" => {
                let clean = res.get("clean").and_then(Value::as_bool).unwrap_or(false);
                ui.set_status_text(
                    format!("{}: {}", s(&res, "engine"), if clean { "limpio" } else { "¡AMENAZA ENCONTRADA!" }).into(),
                );
            }
            _ => {}
        }
        return;
    }

    let p = msg.get("params").cloned().unwrap_or(Value::Null);
    let id = s(&p, "transfer_id");
    let note = msg.get("method").and_then(Value::as_str).unwrap_or_default();
    match note {
        "started" => ui.set_fingerprint(s(&p, "fingerprint")),
        "peer_discovered" | "peer_lost" => rpc.call("peers", json!({})),
        "join_request" => {
            ui.set_status_text(format!("{} quiere entrar ({})", s(&p, "alias"), short(&s(&p, "fingerprint"))).into());
            rpc.call("status", json!({}));
        }
        "guests_changed" => set_guests(ui, &p),
        "policy_updated" => {
            let write = names(p.get("perms")).split(", ").any(|x| x == "write");
            PARKED.with(|m| m.borrow_mut().values_mut().for_each(|e| e.write = write));
            if ED.with(|e| {
                let mut ed = e.borrow_mut();
                ed.write = write;
                !ed.path.is_empty()
            }) {
                ui.set_editor_write(write);
            }
            ui.set_my_perms(names(p.get("perms")).into());
            ui.set_status_text("el anfitrión ha cambiado tus permisos".into());
        }
        "transfer_incoming" => {
            let name = s(&p, "file_name");
            upsert_transfer(ui, id, |r| {
                r.name = name;
                r.state = "recibiendo".into();
            });
        }
        "transfer_progress" => {
            let bytes = p.get("bytes").and_then(Value::as_f64).unwrap_or(0.0);
            let total = p.get("total").and_then(Value::as_f64).unwrap_or(0.0).max(1.0);
            upsert_transfer(ui, id, |r| r.progress = (bytes / total) as f32);
        }
        "transfer_completed" => upsert_transfer(ui, id, |r| {
            r.progress = 1.0;
            r.state = "completado".into();
        }),
        "transfer_quarantined" => {
            upsert_transfer(ui, id, |r| r.state = "en cuarentena".into());
            rpc.call("quarantine.list", json!({}));
        }
        "transfer_failed" => {
            let e = s(&p, "error");
            upsert_transfer(ui, id, |r| r.state = format!("error: {e}").into());
        }
        "files_changed" => {
            rpc.call("doc.files", json!({}));
            git::refresh_soon(rpc);
        }
        "doc_saved" => {
            mark_saved(ui, &s(&p, "path"));
            git::refresh_soon(rpc);
            // El historial se escribe en otro hilo: se pide un poco después.
            if ED.with(|e| e.borrow().path == s(&p, "path").as_str()) {
                timeline::refresh_soon(ui, rpc, 700);
            }
        }
        "lsp_diagnostics" => lsp::on_diagnostics(ui, &p),
        "guest_build_file" => {
            let (who, path) = (s(&p, "alias"), s(&p, "path"));
            terminal::notice(ui, &format!("ColabIDE: {who} cambió {path}, que se ejecuta al compilar o instalar. Revísalo antes."));
            rpc.call("doc.build_alerts", json!({}));
        }
        "ext_changed" => ext::load(rpc),
        "lsp_status" => lsp::on_progress(ui, &p),
        "net_paths" => on_net_paths(ui, rpc, &p),
        "open_invite" => show_invite(ui, s(&p, "invite").as_str()),
        "debug_state" | "debug_stopped" | "debug_output" | "debug_breakpoints" | "debug_breakpoint" => debug::on_notify(ui, rpc, note, &p),
        "term_output" | "term_exit" => terminal::on_notify(ui, rpc, note, &p),
        "term_show" => terminal::reveal(ui, p["id"].as_str().unwrap_or_default()),
        "term_adopt" => {
            terminal::adopt(ui, p["id"].as_str().unwrap_or_default(), p["title"].as_str().unwrap_or("Extensión"));
            let (cols, rows) = terminal::size(ui);
            rpc.call("term.resize", json!({ "id": p["id"].as_str().unwrap_or_default(), "cols": cols, "rows": rows }));
        }
        "vscode_message" | "vscode_prompt" | "vscode_output" | "vscode_changed" | "vscode_status" => vscode::on_notify(ui, rpc, note, &p),
        "vscode_webview" => webview::on_event(ui, rpc, &p),
        "vscode_tree" => treeview::on_event(ui, rpc, &p),
        "vscode_open" => open_file(ui, rpc, &s(&p, "path")),
        "ai_usage" => ai_admin::on_usage(ui, &p),
        "chat_delta" | "chat_tool" | "chat_done" | "chat_permission" => {
            chat::on_notify(ui, note, &p);
        }
        "clone_done" => {
            ui.set_clone_busy(false);
            match p.get("error").and_then(Value::as_str) {
                Some(e) => ui.set_clone_msg(format!("⚠ No se pudo clonar: {e}").into()),
                None => {
                    ui.set_clone_msg(format!("Copia en {}", s(&p, "dest")).into());
                    ui.set_clone_done(s(&p, "dest").as_str().into());
                }
            }
        }
        "doc_changed" => {
            let path = s(&p, "path").to_string();
            if ED.with(|e| e.borrow().path == path) {
                git::gutter_soon(ui, rpc, 400);
            }
            let seq = p.get("ui_seq").and_then(Value::as_u64).unwrap_or(0);
            let ops: Vec<Value> = p.get("ops").and_then(Value::as_array).cloned().unwrap_or_default();
            let joined = ui.get_joined();
            // Pestaña de fondo: se actualiza su copia sin tocar la vista.
            let parked = PARKED.with(|m| {
                let mut m = m.borrow_mut();
                let ed = m.get_mut(&path)?;
                if ed.stale || seq != ed.sent_seq || ed.clipped {
                    ed.stale = true;
                } else {
                    match editor::apply_ops(&ed.text, &ops) {
                        Some(t) => {
                            ed.caret = editor::transform_offset(ed.caret, &ops);
                            ed.text = t;
                            if !joined {
                                ed.refresh_dirty();
                            }
                        }
                        None => ed.stale = true,
                    }
                }
                Some(())
            });
            if parked.is_some() {
                refresh_tabs(ui);
                return;
            }
            let applied = ED.with(|e| {
                let mut ed = e.borrow_mut();
                if ed.path != path {
                    return None;
                }
                if !joined {
                    ed.dirty = true;
                }
                if ed.stale || seq != ed.sent_seq || ed.clipped {
                    ed.stale = true;
                    return Some(None);
                }
                match editor::apply_ops(&ed.text, &ops) {
                    Some(t) => Some(Some(t)),
                    None => {
                        ed.stale = true;
                        Some(None)
                    }
                }
            });
            match applied {
                Some(Some(t)) => {
                    let caret = editor::transform_offset(caret_doc(ui), &ops);
                    multicursor::transform(&ops);
                    replace_text(ui, t, Some(caret));
                    update_dirty(ui);
                    refresh_tabs(ui);
                }
                // Desfase: pedir el texto (si hay teclas en vuelo, se pedirá al confirmarse).
                Some(None) => {
                    let pending = ED.with(|e| {
                        let ed = e.borrow();
                        seq != ed.sent_seq
                    });
                    if !pending {
                        request_text(rpc);
                    }
                }
                None => {}
            }
        }
        "doc_cursors" => {
            let path = s(&p, "path").to_string();
            let list = set_remote_cursors(p.get("cursors").unwrap_or(&Value::Null));
            let mine = ED.with(|e| {
                let mut ed = e.borrow_mut();
                if ed.path != path {
                    return None;
                }
                ed.cursors = list.clone();
                Some(())
            });
            match mine {
                Some(()) => {
                    update_lines(ui);
                    show_cursors(ui);
                }
                None => PARKED.with(|m| {
                    if let Some(ed) = m.borrow_mut().get_mut(&path) {
                        ed.cursors = list;
                    }
                }),
            }
        }
        "doc_reset" => {
            let path = s(&p, "path").to_string();
            if FS_PENDING.with(|f| fs_pending_covers(&f.borrow(), &path)) {
                // Lo movemos o borramos nosotros: la respuesta de doc.fs lleva la pestaña al nuevo
                // nombre o la cierra (reabrir aquí la ruta vieja daba «No se puede visualizar»).
            } else if reset_is_gone(s(&p, "reason").as_str()) {
                // Lo movió o borró otro (el anfitrión, para un invitado): el nombre nuevo no se
                // sabe, así que la pestaña se cierra avisando, sin intentar reabrir lo que ya no está.
                if TABS.with(|t| t.borrow().iter().any(|x| *x == path)) {
                    close_tab(ui, rpc, &path);
                    ui.set_status_text(format!("{path} se movió o se borró desde otro equipo de la sala; se cerró su pestaña").into());
                }
            } else if ED.with(|e| e.borrow().path == path) {
                ui.set_status_text(format!("{path}: {}", s(&p, "reason")).into());
                ED.with(|e| e.borrow_mut().path.clear());
                rpc.call("doc.open", json!({ "path": path }));
            } else {
                // De fondo: se recarga cuando se vuelva a su pestaña.
                PARKED.with(|m| m.borrow_mut().remove(&path));
            }
        }
        // Archivo con cambios sin guardar que cambió en disco: «Recargar / Mantener el mío».
        "log" if s(&p, "level").as_str() == "disk_changed" => git::disk_changed(ui, &s(&p, "message")),
        "log" => ui.set_status_text(s(&p, "message")),
        _ => {}
    }
}

thread_local! {
    /// Huella (en mayúsculas) → "directa · 18 ms" de cada par conectado por internet.
    static NET_BY_FP: std::cell::RefCell<std::collections::HashMap<String, String>> = Default::default();
}

/// "directa · 18 ms", "por relay · 140 ms" o "conectando…".
fn net_label(path: &str, rtt: u64) -> String {
    let ms = if rtt == 0 { "<1 ms".to_string() } else { format!("{rtt} ms") };
    match path {
        "direct" => format!("directa · {ms}"),
        "relay" => format!("por relay · {ms}"),
        _ => "conectando…".into(),
    }
}

/// Resumen de las conexiones por internet: barra de estado (verde directa, ámbar relay) y
/// detalle por persona en el panel de colaboración.
fn net_summary(peers: &[Value]) -> (String, slint::Color, String) {
    let ok = slint::Color::from_rgb_u8(0x73, 0xc9, 0x91);
    let warn = slint::Color::from_rgb_u8(0xe5, 0xc0, 0x7b);
    let muted = slint::Color::from_rgb_u8(0x6b, 0x71, 0x7d);
    let label = |p: &Value| net_label(p["path"].as_str().unwrap_or(""), p["rtt_ms"].as_u64().unwrap_or(0));
    let relays = peers.iter().filter(|p| p["path"] == "relay").count();
    let direct = peers.iter().filter(|p| p["path"] == "direct").count();
    let color = if relays > 0 { warn } else if direct > 0 { ok } else { muted };
    let text = match peers {
        [] => String::new(),
        [p] => format!("Internet: {}", label(p)),
        _ if relays > 0 => format!("Internet: {} ({relays} por relay)", peers.len()),
        _ => format!("Internet: {} directas", peers.len()),
    };
    let detail = peers
        .iter()
        .map(|p| {
            let who = p["alias"].as_str().filter(|a| !a.is_empty()).unwrap_or("par");
            format!("Conexión con {who} por internet: {}", label(p))
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, color, detail)
}

fn on_net_paths(ui: &MainWindow, rpc: &Rpc, p: &Value) {
    let peers = p["peers"].as_array().cloned().unwrap_or_default();
    let (text, color, detail) = net_summary(&peers);
    ui.set_net_text(text.into());
    ui.set_net_color(color);
    ui.set_net_detail(detail.into());
    NET_BY_FP.with(|n| {
        let mut n = n.borrow_mut();
        n.clear();
        for q in &peers {
            if let Some(fp) = q["fingerprint"].as_str().filter(|f| !f.is_empty()) {
                n.insert(fp.to_uppercase(), net_label(q["path"].as_str().unwrap_or(""), q["rtt_ms"].as_u64().unwrap_or(0)));
            }
        }
    });
    if !ui.get_joined() && !ui.get_room_id().is_empty() {
        rpc.call("room.guests", json!({}));
    }
}

#[cfg(test)]
mod net_tests {
    use super::*;

    #[test]
    fn aviso_de_archivo_movido_no_es_recarga() {
        // El texto lo pone el core (docs.rs, release_docs): si cambia allí, este test avisa.
        let core = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/colabide-core/src/docs.rs")).unwrap();
        assert!(core.contains("reason: \"el archivo se movió o se borró\""), "el core sigue usando ese motivo");
        assert!(reset_is_gone("el archivo se movió o se borró"));
        assert!(!reset_is_gone("el anfitrión recargó el archivo"), "una recarga sí se reabre");
    }

    #[test]
    fn renombrar_desde_aqui_no_reabre_la_ruta_vieja() {
        let pend = vec!["prueba_ren.txt".to_string(), "src/viejo".to_string()];
        assert!(fs_pending_covers(&pend, "prueba_ren.txt"));
        assert!(fs_pending_covers(&pend, "src/viejo/a.rs"), "lo de dentro de una carpeta movida");
        assert!(!fs_pending_covers(&pend, "src/viejo2/a.rs"), "otra carpeta con el mismo prefijo");
        assert!(!fs_pending_covers(&pend, "prueba_ren.txt.bak"));
        assert!(!fs_pending_covers(&[], "x"));
        // fs_move_or_delete apunta y fs_done quita (una vez por llamada).
        FS_PENDING.with(|p| p.borrow_mut().push("a".into()));
        FS_PENDING.with(|p| p.borrow_mut().push("a".into()));
        fs_done("a");
        assert!(FS_PENDING.with(|p| fs_pending_covers(&p.borrow(), "a")), "queda la otra");
        fs_done("a");
        assert!(!FS_PENDING.with(|p| fs_pending_covers(&p.borrow(), "a")));
    }

    #[test]
    fn resumen_de_conexiones() {
        assert_eq!(net_summary(&[]).0, "");
        let one = [json!({"alias": "anfitrión", "path": "direct", "rtt_ms": 18})];
        let (t, _, d) = net_summary(&one);
        assert_eq!(t, "Internet: directa · 18 ms");
        assert_eq!(d, "Conexión con anfitrión por internet: directa · 18 ms");
        let two = [json!({"alias": "Ana", "path": "relay", "rtt_ms": 140}), json!({"alias": "", "path": "direct", "rtt_ms": 9})];
        let (t, c, d) = net_summary(&two);
        assert_eq!(t, "Internet: 2 (1 por relay)");
        assert_eq!(c, slint::Color::from_rgb_u8(0xe5, 0xc0, 0x7b));
        assert!(d.contains("Ana por internet: por relay · 140 ms") && d.contains("par por internet: directa · 9 ms"));
        assert_eq!(net_label("direct", 0), "directa · <1 ms");
        assert_eq!(net_label("connecting", 0), "conectando…");
    }
}

const INVITE_PREFIX: &str = "colabide://join/";

/// Manda la invitación a las ventanas ya abiertas; true si alguna la recibió.
fn pass_invite(inv: &str) -> bool {
    let Ok(mut st) = UnixStream::connect(socket_path()) else { return false };
    let _ = st.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": "ui.invite", "params": { "invite": inv } });
    if writeln!(st, "{msg}").is_err() {
        return false;
    }
    // Antes de la respuesta pueden llegar avisos (el propio open_invite): se salta hasta la del id 1.
    for line in BufReader::new(st).lines().take(64) {
        let Ok(line) = line else { return false };
        if let Ok(v) = serde_json::from_str::<Value>(&line)
            && v["id"] == 1
        {
            return v["result"]["delivered"].as_i64().unwrap_or(0) > 0;
        }
    }
    false
}

/// Pone la invitación en "Unirse" y abre el panel; entrar es decisión del usuario (cierra lo abierto).
fn show_invite(ui: &MainWindow, inv: &str) {
    if !inv.starts_with(INVITE_PREFIX) {
        return;
    }
    ui.set_join_text(inv.into());
    ui.set_show_right(true);
    // Un enlace puede venir de cualquier web: no se entra solo y se avisa de con quién.
    ui.set_status_text("invitación recibida: únete sólo si te la mandó alguien de confianza (revisa y pulsa Unirse en Colaboración)".into());
    ui.window().show().ok();
}

/// Registra ColabIDE como programa para los enlaces colabide:// (sólo en este usuario, como hace
/// cualquier aplicación: ~/.local/share/applications y xdg-mime).
fn register_scheme() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .ok_or("sin HOME")?;
    let apps = data.join("applications");
    std::fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=ColabIDE\nComment=IDE colaborativo\nExec=\"{}\" %u\nTerminal=false\nCategories=Development;IDE;\nMimeType=x-scheme-handler/colabide;\n",
        exe.display()
    );
    std::fs::write(apps.join("colabide.desktop"), desktop).map_err(|e| e.to_string())?;
    let ok = std::process::Command::new("xdg-mime")
        .args(["default", "colabide.desktop", "x-scheme-handler/colabide"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = std::process::Command::new("update-desktop-database").arg(&apps).status();
    if ok {
        Ok("los enlaces colabide:// se abren con ColabIDE".into())
    } else {
        Err("no se pudo registrar (¿falta xdg-mime?)".into())
    }
}
