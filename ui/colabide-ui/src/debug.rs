//! Depurador (DAP) en la UI, como el de VS Code: puntos de interrupción por archivo (clic en el
//! margen o F9; se guardan por proyecto y se reenvían con setBreakpoints), barra de depuración,
//! pila de llamadas, variables (se expanden pidiendo los hijos: carga perezosa) y consola de
//! depuración (salida del programa y evaluar expresiones). El protocolo lo habla colabide-go
//! (dap.go); aquí sólo se pinta y se piden cosas por rpc.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{Dbg, DbgFrame, DbgLine, DbgVar, MainWindow, Rpc};

/// Líneas que se guardan en la consola de depuración.
const CONSOLE_MAX: usize = 2000;

// ---------------- puntos de interrupción ----------------

/// Puntos de interrupción: ruta (tal como la abre el editor) → líneas (0 = primera).
#[derive(Default, Debug, Clone, PartialEq)]
pub struct Breakpoints {
    by_file: BTreeMap<String, BTreeSet<u32>>,
}

impl Breakpoints {
    /// Pone o quita el punto; devuelve true si queda puesto.
    pub fn toggle(&mut self, path: &str, line: u32) -> bool {
        let set = self.by_file.entry(path.to_string()).or_default();
        let on = if set.remove(&line) {
            false
        } else {
            set.insert(line);
            true
        };
        if set.is_empty() {
            self.by_file.remove(path);
        }
        on
    }

    /// Sustituye los puntos de un archivo (p. ej. con las líneas que confirmó el adaptador).
    pub fn set_lines(&mut self, path: &str, lines: impl IntoIterator<Item = u32>) {
        let set: BTreeSet<u32> = lines.into_iter().collect();
        if set.is_empty() {
            self.by_file.remove(path);
        } else {
            self.by_file.insert(path.to_string(), set);
        }
    }

    pub fn lines(&self, path: &str) -> Vec<u32> {
        self.by_file.get(path).map(|s| s.iter().copied().collect()).unwrap_or_default()
    }

    /// Para DAP las líneas empiezan en 1.
    pub fn dap_lines(&self, path: &str) -> Vec<u32> {
        self.lines(path).iter().map(|l| l + 1).collect()
    }

    /// {ruta: [líneas desde 1]}: lo que se manda al iniciar y lo que se guarda en disco.
    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        for (p, set) in &self.by_file {
            m.insert(p.clone(), json!(set.iter().map(|l| l + 1).collect::<Vec<_>>()));
        }
        Value::Object(m)
    }

    pub fn from_json(v: &Value) -> Self {
        let mut b = Breakpoints::default();
        for (p, lines) in v.as_object().into_iter().flatten() {
            let ls = lines
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
                .filter(|l| *l >= 1)
                .map(|l| (l - 1) as u32);
            b.set_lines(p, ls);
        }
        b
    }

    /// "ruta:línea" (desde 1), ordenados por archivo y línea.
    pub fn list(&self) -> Vec<String> {
        self.by_file
            .iter()
            .flat_map(|(p, set)| set.iter().map(move |l| format!("{p}:{}", l + 1)))
            .collect()
    }

    /// Quita el de una etiqueta de list(); devuelve el archivo afectado.
    pub fn remove_label(&mut self, label: &str) -> Option<String> {
        let (p, l) = label.rsplit_once(':')?;
        let line = l.parse::<u32>().ok()?.checked_sub(1)?;
        let set = self.by_file.get_mut(p)?;
        if !set.remove(&line) {
            return None;
        }
        if set.is_empty() {
            self.by_file.remove(p);
        }
        Some(p.to_string())
    }
}

/// Líneas (desde 1) que quedan tras setBreakpoints: las que confirmó el adaptador (que puede
/// moverlas a la siguiente línea con código) o, si no las confirmó, las pedidas.
pub fn adjusted_lines(requested: &[u64], result: &Value) -> Vec<u64> {
    let res = result.as_array().cloned().unwrap_or_default();
    requested
        .iter()
        .enumerate()
        .map(|(i, &want)| {
            let r = res.get(i);
            let verified = r.and_then(|r| r["verified"].as_bool()).unwrap_or(false);
            let line = r.and_then(|r| r["line"].as_u64()).unwrap_or(0);
            if verified && line > 0 { line } else { want }
        })
        .collect()
}

/// Líneas (desde 1) que el adaptador no confirmó tras setBreakpoints.
pub fn unverified_lines(requested: &[u64], result: &Value) -> Vec<u64> {
    let res = result.as_array().cloned().unwrap_or_default();
    requested
        .iter()
        .enumerate()
        .filter(|(i, _)| !res.get(*i).and_then(|r| r["verified"].as_bool()).unwrap_or(false))
        .map(|(_, &l)| l)
        .collect()
}

/// Texto de la línea de la consola con los puntos pendientes ("" si no queda ninguno).
pub fn pending_text(pending: &BTreeSet<(String, u64)>) -> String {
    if pending.is_empty() {
        return String::new();
    }
    let list: Vec<String> = pending
        .iter()
        .map(|(p, l)| format!("{}:{l}", p.rsplit('/').next().unwrap_or(p)))
        .collect();
    format!("Puntos pendientes hasta cargar el programa: {}", list.join(", "))
}

/// Línea (0 = primera) de un desplazamiento en bytes.
pub fn line_of(text: &str, offset: usize) -> u32 {
    let end = offset.min(text.len());
    text.as_bytes()[..end].iter().filter(|&&b| b == b'\n').count() as u32
}

// ---------------- estado ----------------

#[derive(Default, Clone)]
struct VarRow {
    key: String,
    name: String,
    value: String,
    kind: String,
    depth: i32,
    var_ref: i64,
    open: bool,
}

#[derive(Default, Clone)]
struct Frame {
    id: i64,
    name: String,
    path: String,
    line: i64,
    offset: i64,
}

#[derive(Default)]
struct State {
    /// Proyecto cuyos puntos están cargados.
    project: Option<String>,
    bps: Breakpoints,
    state: String,
    thread: i64,
    frames: Vec<Frame>,
    frame_sel: usize,
    vars: Vec<VarRow>,
    /// La última línea de la consola sigue abierta (llegó sin salto de línea).
    open_line: bool,
    configs: Vec<String>,
    /// Puntos que el adaptador aún no confirmó (ruta, línea desde 1): gdb los deja «pendientes»
    /// hasta cargar el programa y luego los resuelve solo.
    pending: BTreeSet<(String, u64)>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
    static CONSOLE: RefCell<Option<Rc<VecModel<DbgLine>>>> = const { RefCell::new(None) };
}

fn store_path() -> std::path::PathBuf {
    crate::data_dir().join("debug-breakpoints.json")
}

/// Carga los puntos del proyecto si cambió (sólo toca el estado: se puede llamar al pintar).
fn ensure_project(project: &str) {
    ST.with(|s| {
        let mut s = s.borrow_mut();
        if s.project.as_deref() == Some(project) {
            return;
        }
        s.project = Some(project.to_string());
        s.bps = if project.is_empty() {
            Breakpoints::default()
        } else {
            std::fs::read(store_path())
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .map(|v| Breakpoints::from_json(&v[project]))
                .unwrap_or_default()
        };
    });
}

fn save() {
    let (project, bps) = ST.with(|s| {
        let s = s.borrow();
        (s.project.clone().unwrap_or_default(), s.bps.to_json())
    });
    if project.is_empty() {
        return; // sala ajena o sin carpeta: no se guarda
    }
    let path = store_path();
    let mut all = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or_else(|| json!({}));
    if !all.is_object() {
        all = json!({});
    }
    if bps.as_object().is_some_and(|m| m.is_empty()) {
        if let Some(m) = all.as_object_mut() {
            m.remove(&project);
        }
    } else {
        all[project.as_str()] = bps;
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, all.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn sync_project(ui: &MainWindow) {
    ensure_project(ui.get_project_folder().as_str());
}

/// Repinta los puntos (margen del editor y lista de la vista).
fn refresh_bps(ui: &MainWindow) {
    let g = ui.global::<Dbg>();
    let list: Vec<SharedString> = ST.with(|s| s.borrow().bps.list().into_iter().map(Into::into).collect());
    g.set_bp_list(ModelRc::new(VecModel::from(list)));
    g.set_bp_rev(g.get_bp_rev().wrapping_add(1));
}

fn send_file(rpc: &Rpc, path: &str) {
    let lines = ST.with(|s| s.borrow().bps.dap_lines(path));
    rpc.call("debug.breakpoints", json!({ "path": path, "lines": lines }));
}

fn set_msg(ui: &MainWindow, text: &str, bad: bool) {
    let g = ui.global::<Dbg>();
    g.set_msg(text.into());
    g.set_msg_bad(bad);
}

fn set_state(ui: &MainWindow, state: &str) {
    ST.with(|s| s.borrow_mut().state = state.to_string());
    let g = ui.global::<Dbg>();
    g.set_state(state.into());
    g.set_active(matches!(state, "starting" | "running" | "stopped"));
}

// ---------------- conexión con la ventana ----------------

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let g = ui.global::<Dbg>();
    let w = ui.as_weak();
    // Lo pide el margen del editor al pintar (y cada vez que cambia bp-rev o el archivo).
    g.on_bps_for(move |path, _rev| {
        if let Some(ui) = w.upgrade() {
            ensure_project(ui.get_project_folder().as_str());
        }
        let lines: Vec<i32> = ST.with(|s| s.borrow().bps.lines(path.as_str()).into_iter().map(|l| l as i32).collect());
        ModelRc::new(VecModel::from(lines))
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_act(move |a| {
        if let Some(ui) = w.upgrade() {
            act(&ui, &r, a.as_str());
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_toggle_bp(move |path, line| {
        if let Some(ui) = w.upgrade() {
            toggle(&ui, &r, path.as_str(), line);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_remove_bp(move |label| {
        let Some(ui) = w.upgrade() else { return };
        sync_project(&ui);
        if let Some(path) = ST.with(|s| s.borrow_mut().bps.remove_label(label.as_str())) {
            save();
            refresh_bps(&ui);
            send_file(&r, &path);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_pick_frame(move |i| {
        if let Some(ui) = w.upgrade() {
            pick_frame(&ui, &r, i.max(0) as usize);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_toggle_var(move |key| {
        if let Some(ui) = w.upgrade() {
            toggle_var(&ui, &r, key.as_str());
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_evaluate(move || {
        if let Some(ui) = w.upgrade() {
            evaluate(&ui, &r);
        }
    });
    let w = ui.as_weak();
    g.on_clear_console(move || {
        let Some(ui) = w.upgrade() else { return };
        console_model(&ui).set_vec(Vec::new());
        ST.with(|s| s.borrow_mut().open_line = false);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_shown(move || {
        if let Some(ui) = w.upgrade() {
            shown(&ui, &r);
        }
    });
}

/// Al abrir la vista: configuraciones, puntos y el estado de una sesión que ya estuviera en marcha.
fn shown(ui: &MainWindow, rpc: &Rpc) {
    sync_project(ui);
    refresh_bps(ui);
    rpc.call("debug.configs", json!({}));
    rpc.call("debug.state", json!({}));
}

fn open_view(ui: &MainWindow, rpc: &Rpc) {
    if !(ui.get_show_left() && ui.get_left_view() == "debug") {
        ui.set_show_left(true);
        ui.set_left_view("debug".into());
    }
    shown(ui, rpc);
}

/// Atajos y paleta: debug-start (F5), debug-stop (Mayús+F5), debug-bp (F9), debug-next (F10),
/// debug-in (F11), debug-out (Mayús+F11), debug-restart, debug-pause, debug-view.
pub fn command(ui: &MainWindow, rpc: &Rpc, what: &str) {
    let state = ST.with(|s| s.borrow().state.clone());
    match what {
        "start" => match state.as_str() {
            "stopped" => act(ui, rpc, "continue"),
            "running" | "starting" => {}
            _ => act(ui, rpc, "start"),
        },
        "stop" | "restart" | "pause" => act(ui, rpc, what),
        "next" | "in" | "out" => {
            if state == "stopped" {
                act(ui, rpc, what);
            }
        }
        "bp" => {
            let path = ui.get_editor_path().to_string();
            let text = crate::editor::ED.with(|e| e.borrow().view.clone());
            let line = line_of(text.as_str(), crate::vista::caret(ui));
            toggle(ui, rpc, &path, line as i32);
        }
        "view" => open_view(ui, rpc),
        _ => {}
    }
}

pub fn act(ui: &MainWindow, rpc: &Rpc, a: &str) {
    let (state, thread) = ST.with(|s| {
        let s = s.borrow();
        (s.state.clone(), s.thread)
    });
    let active = matches!(state.as_str(), "starting" | "running" | "stopped");
    match a {
        "start" => start(ui, rpc),
        "continue" => rpc.call("debug.continue", json!({ "thread_id": thread })),
        "pause" if active => rpc.call("debug.pause", json!({ "thread_id": thread })),
        "next" => rpc.call("debug.next", json!({ "thread_id": thread })),
        "in" => rpc.call("debug.stepIn", json!({ "thread_id": thread })),
        "out" => rpc.call("debug.stepOut", json!({ "thread_id": thread })),
        "restart" if active => {
            set_msg(ui, "Reiniciando…", false);
            rpc.call("debug.restart", json!({}));
        }
        "restart" => start(ui, rpc),
        "stop" if active => rpc.call("debug.stop", json!({})),
        _ => {}
    }
}

fn start(ui: &MainWindow, rpc: &Rpc) {
    sync_project(ui);
    let g = ui.global::<Dbg>();
    // Configuración elegida; sin elegir (vista sin abrir) decide colabide-go: la primera de
    // launch.json o la automática según el archivo.
    let name = ST
        .with(|s| s.borrow().configs.get(g.get_config_index().max(0) as usize).cloned())
        .unwrap_or_default();
    let file = ui.get_editor_path().to_string();
    let text = crate::editor::ED.with(|e| e.borrow().view.clone());
    let line = line_of(text.as_str(), crate::vista::caret(ui)) + 1;
    let bps = ST.with(|s| s.borrow().bps.to_json());
    set_msg(ui, "Iniciando…", false);
    rpc.call(
        "debug.start",
        json!({ "name": name, "file": file, "line": line, "breakpoints": bps }),
    );
    open_view(ui, rpc);
}

/// Clic en el margen o F9 sobre la línea (0 = primera) de un archivo.
pub fn toggle(ui: &MainWindow, rpc: &Rpc, path: &str, line: i32) {
    if path.is_empty() || line < 0 {
        return;
    }
    sync_project(ui);
    ST.with(|s| s.borrow_mut().bps.toggle(path, line as u32));
    save();
    refresh_bps(ui);
    send_file(rpc, path);
}

// ---------------- consola ----------------

fn console_model(ui: &MainWindow) -> Rc<VecModel<DbgLine>> {
    CONSOLE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(m) = c.as_ref() {
            return m.clone();
        }
        let m = Rc::new(VecModel::<DbgLine>::default());
        ui.global::<Dbg>().set_console(ModelRc::from(m.clone()));
        *c = Some(m.clone());
        m
    })
}

/// Añade texto a la consola respetando los saltos de línea (un trozo sin \n sigue en la misma línea).
fn push_text(ui: &MainWindow, cat: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    let m = console_model(ui);
    let mut open = ST.with(|s| s.borrow().open_line);
    let text = text.replace('\t', "    ").replace('\r', "");
    let mut pieces: Vec<&str> = text.split_inclusive('\n').collect();
    // Una avalancha de líneas: sólo cabe la cola.
    if pieces.len() > CONSOLE_MAX {
        pieces.drain(..pieces.len() - CONSOLE_MAX);
        open = false;
    }
    for piece in pieces {
        let (content, ends) = match piece.strip_suffix('\n') {
            Some(c) => (c, true),
            None => (piece, false),
        };
        let n = m.row_count();
        let joined = open && n > 0 && m.row_data(n - 1).is_some_and(|r| r.cat == cat);
        if joined {
            let mut row = m.row_data(n - 1).unwrap_or_default();
            row.text = format!("{}{}", row.text, content).into();
            m.set_row_data(n - 1, row);
        } else {
            m.push(DbgLine {
                text: content.into(),
                cat: cat.into(),
            });
        }
        open = !ends;
    }
    ST.with(|s| s.borrow_mut().open_line = open);
    let extra = m.row_count().saturating_sub(CONSOLE_MAX);
    if extra > 0 {
        let rest: Vec<DbgLine> = m.iter().skip(extra).collect();
        m.set_vec(rest);
    }
}

/// Quita de los pendientes el punto confirmado (si la línea no casa y el archivo sólo tenía
/// uno pendiente, es ese: el adaptador lo movió a la siguiente línea con código).
fn resolve_pending(path: &str, line: u64) {
    if path.is_empty() {
        return;
    }
    ST.with(|s| {
        let mut s = s.borrow_mut();
        if s.pending.remove(&(path.to_string(), line)) {
            return;
        }
        let same: Vec<(String, u64)> = s.pending.iter().filter(|(f, _)| f == path).cloned().collect();
        if same.len() == 1 {
            s.pending.remove(&same[0]);
        }
    });
}

/// Fila de la consola con los pendientes (categoría "pending": atenuada, como información).
fn pending_row(ui: &MainWindow) -> Option<usize> {
    let m = console_model(ui);
    (0..m.row_count())
        .rev()
        .find(|&i| m.row_data(i).is_some_and(|r| r.cat == "pending"))
}

/// Pone al día la línea de pendientes: la crea, la cambia o, si ya se confirmaron todos, la
/// deja como «confirmados» (información normal).
fn show_pending(ui: &MainWindow) {
    let text = ST.with(|s| pending_text(&s.borrow().pending));
    let m = console_model(ui);
    match (pending_row(ui), text.is_empty()) {
        (Some(i), false) => m.set_row_data(
            i,
            DbgLine {
                text: text.into(),
                cat: "pending".into(),
            },
        ),
        (Some(i), true) => m.set_row_data(
            i,
            DbgLine {
                text: "Puntos de interrupción confirmados al cargar el programa.".into(),
                cat: "console".into(),
            },
        ),
        (None, false) => push_line(ui, "pending", &text),
        (None, true) => {}
    }
}

/// Una sesión nueva: la línea de pendientes de la anterior queda como texto normal.
fn retire_pending_row(ui: &MainWindow) {
    if let Some(i) = pending_row(ui) {
        let m = console_model(ui);
        if let Some(mut row) = m.row_data(i) {
            row.cat = "console".into();
            m.set_row_data(i, row);
        }
    }
}

fn push_line(ui: &MainWindow, cat: &str, text: &str) {
    let open = ST.with(|s| s.borrow().open_line);
    let prefix = if open { "\n" } else { "" };
    push_text(ui, cat, &format!("{prefix}{text}\n"));
}

// ---------------- pila y variables ----------------

fn show_frames(ui: &MainWindow) {
    let rows: Vec<DbgFrame> = ST.with(|s| {
        let s = s.borrow();
        s.frames
            .iter()
            .enumerate()
            .map(|(i, f)| DbgFrame {
                id: f.id as i32,
                name: f.name.as_str().into(),
                place: if f.path.is_empty() {
                    SharedString::default()
                } else {
                    format!("{}:{}", f.path.rsplit('/').next().unwrap_or(&f.path), f.line).into()
                },
                current: i == s.frame_sel,
            })
            .collect()
    });
    ui.global::<Dbg>().set_frames(ModelRc::new(VecModel::from(rows)));
}

fn show_vars(ui: &MainWindow) {
    let rows: Vec<DbgVar> = ST.with(|s| {
        s.borrow()
            .vars
            .iter()
            .map(|v| DbgVar {
                key: v.key.as_str().into(),
                name: v.name.as_str().into(),
                value: v.value.as_str().into(),
                kind: v.kind.as_str().into(),
                depth: v.depth,
                expandable: v.var_ref > 0,
                open: v.open,
            })
            .collect()
    });
    ui.global::<Dbg>().set_vars(ModelRc::new(VecModel::from(rows)));
}

fn parse_vars(list: &Value, parent: &str, depth: i32) -> Vec<VarRow> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            let name = v["name"].as_str().unwrap_or("").to_string();
            VarRow {
                key: format!("{parent}/{name}"),
                value: v["value"].as_str().unwrap_or("").to_string(),
                kind: v["type"].as_str().unwrap_or("").to_string(),
                depth,
                var_ref: v["ref"].as_i64().unwrap_or(0),
                open: false,
                name,
            }
        })
        .collect()
}

fn parse_frames(list: &Value) -> Vec<Frame> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|f| Frame {
            id: f["id"].as_i64().unwrap_or(0),
            name: f["name"].as_str().unwrap_or("").to_string(),
            path: f["path"].as_str().unwrap_or("").to_string(),
            line: f["line"].as_i64().unwrap_or(0),
            offset: f["offset"].as_i64().unwrap_or(-1),
        })
        .collect()
}

/// Lleva el editor al marco (abre el archivo si hace falta) y marca la línea.
fn reveal_frame(ui: &MainWindow, rpc: &Rpc, f: &Frame) {
    let g = ui.global::<Dbg>();
    if f.path.is_empty() || f.line < 1 {
        g.set_stop_path("".into());
        g.set_stop_line(-1);
        return;
    }
    if f.path.starts_with('/') {
        // Fuera del proyecto: el editor sólo abre archivos de la carpeta.
        g.set_stop_path("".into());
        g.set_stop_line(-1);
        push_line(ui, "console", &format!("Parado en {}:{} (fuera del proyecto)", f.path, f.line));
        return;
    }
    g.set_stop_path(f.path.as_str().into());
    g.set_stop_line((f.line - 1) as i32);
    if f.offset >= 0 {
        crate::lsp::goto(ui, rpc, &f.path, f.offset as usize, 0);
    } else {
        crate::open_project_file(ui, rpc, &f.path);
    }
}

fn pick_frame(ui: &MainWindow, rpc: &Rpc, i: usize) {
    let Some(f) = ST.with(|s| s.borrow().frames.get(i).cloned()) else {
        return;
    };
    ST.with(|s| s.borrow_mut().frame_sel = i);
    show_frames(ui);
    reveal_frame(ui, rpc, &f);
    rpc.call("debug.scopes", json!({ "frame_id": f.id }));
}

fn toggle_var(ui: &MainWindow, rpc: &Rpc, key: &str) {
    let action = ST.with(|s| {
        let mut s = s.borrow_mut();
        let i = s.vars.iter().position(|v| v.key == key)?;
        if s.vars[i].var_ref <= 0 {
            return None;
        }
        if s.vars[i].open {
            // Plegar: fuera los descendientes.
            let depth = s.vars[i].depth;
            let end = s.vars[i + 1..]
                .iter()
                .position(|v| v.depth <= depth)
                .map(|n| i + 1 + n)
                .unwrap_or(s.vars.len());
            s.vars.drain(i + 1..end);
            s.vars[i].open = false;
            Some(None)
        } else {
            s.vars[i].open = true;
            Some(Some(s.vars[i].var_ref))
        }
    });
    match action {
        Some(Some(r)) => rpc.call("debug.variables", json!({ "ref": r, "key": key })),
        Some(None) => {}
        None => return,
    }
    show_vars(ui);
}

fn evaluate(ui: &MainWindow, rpc: &Rpc) {
    let g = ui.global::<Dbg>();
    let expr = g.get_expr().trim().to_string();
    if expr.is_empty() {
        return;
    }
    let frame = ST.with(|s| {
        let s = s.borrow();
        if s.state == "stopped" {
            s.frames.get(s.frame_sel).map(|f| f.id).unwrap_or(0)
        } else {
            0
        }
    });
    push_line(ui, "input", &format!("› {expr}"));
    g.set_expr("".into());
    rpc.call("debug.evaluate", json!({ "expression": expr, "frame_id": frame }));
}

fn clear_session(ui: &MainWindow) {
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.frames.clear();
        s.vars.clear();
        s.frame_sel = 0;
    });
    let g = ui.global::<Dbg>();
    g.set_stop_path("".into());
    g.set_stop_line(-1);
    show_frames(ui);
    show_vars(ui);
}

fn on_stopped(ui: &MainWindow, rpc: &Rpc, p: &Value) {
    let frames = parse_frames(&p["frames"]);
    let vars = parse_vars(&p["vars"], "", 0);
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.thread = p["thread_id"].as_i64().unwrap_or(s.thread);
        s.frames = frames.clone();
        s.frame_sel = 0;
        s.vars = vars;
    });
    set_state(ui, "stopped");
    show_frames(ui);
    show_vars(ui);
    let reason = match p["reason"].as_str().unwrap_or("") {
        "breakpoint" => "punto de interrupción",
        "step" => "paso",
        "pause" => "pausa",
        "exception" => "excepción",
        "entry" => "inicio",
        "goto" => "salto",
        r => r,
    }
    .to_string();
    let place = frames.first().map(|f| format!("{}:{}", f.path, f.line)).unwrap_or_default();
    let text = format!("Parado ({reason}) en {place}");
    set_msg(ui, &text, false);
    ui.set_status_text(text.into());
    if let Some(d) = p["text"]
        .as_str()
        .filter(|t| !t.is_empty())
        .or(p["description"].as_str().filter(|t| !t.is_empty() && reason == "excepción"))
    {
        push_line(ui, "stderr", d);
    }
    // Si se paró en un punto, ese punto ya está confirmado aunque el adaptador no lo dijera.
    if let Some(f) = frames.first() {
        resolve_pending(&f.path, f.line.max(0) as u64);
        show_pending(ui);
    }
    match frames.iter().find(|f| !f.path.is_empty()) {
        Some(f) => reveal_frame(ui, rpc, f),
        None => {
            let g = ui.global::<Dbg>();
            g.set_stop_path("".into());
            g.set_stop_line(-1);
        }
    }
}

// ---------------- avisos y respuestas de colabide-go ----------------

pub fn on_notify(ui: &MainWindow, rpc: &Rpc, note: &str, p: &Value) {
    match note {
        "debug_state" => {
            let st = p["state"].as_str().unwrap_or("");
            let name = p["name"].as_str().unwrap_or("");
            match st {
                "starting" => {
                    ST.with(|s| s.borrow_mut().pending.clear());
                    retire_pending_row(ui);
                    clear_session(ui);
                    set_state(ui, "starting");
                    ui.global::<Dbg>().set_title(name.into());
                    let adapter = p["adapter"].as_str().unwrap_or("");
                    set_msg(ui, &format!("Iniciando «{name}» con {adapter}…"), false);
                }
                "running" => {
                    clear_session(ui);
                    set_state(ui, "running");
                    set_msg(ui, &format!("«{name}» en marcha"), false);
                }
                "ended" => {
                    clear_session(ui);
                    set_state(ui, "ended");
                    let m = p["message"].as_str().unwrap_or("la sesión terminó");
                    set_msg(ui, m, false);
                    push_line(ui, "console", &format!("— {m} —"));
                    ui.set_status_text(format!("Depuración: {m}").into());
                }
                _ => {}
            }
        }
        "debug_stopped" => on_stopped(ui, rpc, p),
        // Un punto que cambió (gdb confirma los pendientes al cargar el programa).
        "debug_breakpoint" => {
            if p["verified"].as_bool() == Some(true) {
                let (path, line) = (p["path"].as_str().unwrap_or(""), p["line"].as_u64().unwrap_or(0));
                resolve_pending(path, line);
                show_pending(ui);
            }
        }
        "debug_output" => {
            for seg in p["segs"].as_array().into_iter().flatten() {
                push_text(ui, seg["cat"].as_str().unwrap_or("stdout"), seg["text"].as_str().unwrap_or(""));
            }
        }
        "debug_breakpoints" => {
            let path = p["path"].as_str().unwrap_or("");
            if path.is_empty() || path.starts_with('/') {
                return;
            }
            let requested: Vec<u64> = p["requested"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
            let unverified = unverified_lines(&requested, &p["result"]);
            ST.with(|s| {
                let mut s = s.borrow_mut();
                s.pending.retain(|(f, _)| f != path);
                s.pending.extend(unverified.into_iter().map(|l| (path.to_string(), l)));
            });
            show_pending(ui);
            let lines = adjusted_lines(&requested, &p["result"]);
            if lines == requested {
                return;
            }
            sync_project(ui);
            ST.with(|s| {
                s.borrow_mut()
                    .bps
                    .set_lines(path, lines.iter().filter(|l| **l >= 1).map(|l| (*l - 1) as u32))
            });
            save();
            refresh_bps(ui);
        }
        _ => {}
    }
}

pub fn on_result(ui: &MainWindow, rpc: &Rpc, method: &str, params: &Value, res: &Value) {
    match method {
        "debug.configs" => {
            let names: Vec<String> = res["names"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(String::from))
                .collect();
            let g = ui.global::<Dbg>();
            let keep = ST.with(|s| s.borrow().configs.get(g.get_config_index().max(0) as usize).cloned());
            let idx = keep.and_then(|k| names.iter().position(|n| *n == k)).unwrap_or(0);
            ST.with(|s| s.borrow_mut().configs = names.clone());
            let model: Vec<SharedString> = names.iter().map(|n| n.as_str().into()).collect();
            g.set_configs(ModelRc::new(VecModel::from(model)));
            g.set_config_index(idx as i32);
            if let Some(e) = res["error"].as_str() {
                set_msg(ui, e, true);
            }
        }
        "debug.start" => {
            let name = res["name"].as_str().unwrap_or("");
            let adapter = res["adapter"].as_str().unwrap_or("");
            if ST.with(|s| s.borrow().state != "ended") {
                set_msg(ui, &format!("Depurando «{name}» con {adapter}"), false);
            }
        }
        "debug.state" => {
            let st = res["state"].as_str().unwrap_or("ended");
            let mine = ST.with(|s| s.borrow().state.clone());
            if st == "stopped" && res["stopped"].is_object() && mine != "stopped" {
                on_stopped(ui, rpc, &res["stopped"]);
            } else if st == "running" && mine != "running" {
                set_state(ui, "running");
            } else if st == "ended" && matches!(mine.as_str(), "starting" | "running" | "stopped") {
                clear_session(ui);
                set_state(ui, "ended");
            }
        }
        "debug.scopes" => {
            ST.with(|s| s.borrow_mut().vars = parse_vars(&res["vars"], "", 0));
            show_vars(ui);
        }
        "debug.variables" => {
            let key = params["key"].as_str().unwrap_or("");
            ST.with(|s| {
                let mut s = s.borrow_mut();
                let Some(i) = s.vars.iter().position(|v| v.key == key) else {
                    return;
                };
                if !s.vars[i].open {
                    return; // se plegó mientras llegaba
                }
                let depth = s.vars[i].depth;
                let end = s.vars[i + 1..]
                    .iter()
                    .position(|v| v.depth <= depth)
                    .map(|n| i + 1 + n)
                    .unwrap_or(s.vars.len());
                let kids = parse_vars(&res["vars"], key, depth + 1);
                s.vars.splice(i + 1..end, kids).for_each(drop);
            });
            show_vars(ui);
        }
        "debug.evaluate" => {
            let mut out = res["result"].as_str().unwrap_or("").to_string();
            if let Some(t) = res["type"].as_str().filter(|t| !t.is_empty()) {
                out = format!("{out}  ({t})");
            }
            push_line(ui, "result", &out);
        }
        _ => {}
    }
}

pub fn on_error(ui: &MainWindow, method: &str, params: &Value, text: &str) {
    match method {
        "debug.start" | "debug.restart" => {
            if ST.with(|s| s.borrow().state == "starting") {
                clear_session(ui);
            }
            set_state(ui, "");
            set_msg(ui, text, true);
            push_line(ui, "stderr", text);
            ui.set_status_text(format!("Depuración: {text}").into());
        }
        "debug.evaluate" => push_line(ui, "stderr", text),
        "debug.variables" => {
            let key = params["key"].as_str().unwrap_or("");
            ST.with(|s| {
                if let Some(v) = s.borrow_mut().vars.iter_mut().find(|v| v.key == key) {
                    v.open = false;
                }
            });
            show_vars(ui);
            push_line(ui, "stderr", text);
        }
        // Sin sesión (p. ej. F10 tras terminar): no hace falta avisar.
        _ if text.contains("no hay ninguna sesión") => {}
        _ => set_msg(ui, text, true),
    }
}

// ---------------- pruebas (sólo con --features pruebas) ----------------

/// Estado para las pruebas e2e: sesión, dónde está parado, variables visibles, puntos y consola.
#[cfg(feature = "pruebas")]
pub fn test_state(ui: &MainWindow) -> Value {
    let g = ui.global::<Dbg>();
    let console: Vec<String> = {
        let m = console_model(ui);
        let n = m.row_count();
        (n.saturating_sub(15)..n)
            .filter_map(|i| m.row_data(i))
            .map(|l| format!("[{}] {}", l.cat, l.text))
            .collect()
    };
    let editor = ui.get_editor_path().to_string();
    ST.with(|s| {
        let s = s.borrow();
        json!({
            "state": s.state,
            "active": g.get_active(),
            "stopped_at": if g.get_stop_line() >= 0 { format!("{}:{}", g.get_stop_path(), g.get_stop_line() + 1) } else { String::new() },
            "frames": s.frames.iter().map(|f| format!("{} {}:{}", f.name, f.path, f.line)).collect::<Vec<_>>(),
            "vars": s.vars.iter().map(|v| format!("{}{} = {}", "  ".repeat(v.depth.max(0) as usize), v.name, v.value)).collect::<Vec<_>>(),
            "bps": s.bps.list(),
            "editor_bps": s.bps.dap_lines(&editor),
            "configs": s.configs,
            "msg": g.get_msg().to_string(),
            "msg_bad": g.get_msg_bad(),
            "console": console,
        })
    })
}

/// bp:<archivo>:<línea desde 1> → pone o quita el punto (como un clic en el margen).
#[cfg(feature = "pruebas")]
pub fn test_bp(ui: &MainWindow, rpc: &Rpc, c: &str) {
    if let Some((path, l)) = c.rsplit_once(':')
        && let Ok(n) = l.parse::<i32>()
    {
        toggle(ui, rpc, path, n - 1);
    }
}

/// debug:start|continue|next|in|out|pause|restart|stop|open | debug:eval=<expr> |
/// debug:var=<nombre> (expande/pliega) | debug:frame=<n> (elige el marco n de la pila)
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, rpc: &Rpc, c: &str) {
    if let Some(e) = c.strip_prefix("eval=") {
        ui.global::<Dbg>().set_expr(e.into());
        evaluate(ui, rpc);
    } else if let Some(n) = c.strip_prefix("var=") {
        let key = ST.with(|s| s.borrow().vars.iter().find(|v| v.name == n).map(|v| v.key.clone()));
        if let Some(k) = key {
            toggle_var(ui, rpc, &k);
        }
    } else if let Some(n) = c.strip_prefix("frame=").and_then(|n| n.parse::<usize>().ok()) {
        pick_frame(ui, rpc, n);
    } else if c == "open" {
        open_view(ui, rpc);
    } else {
        act(ui, rpc, c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puntos_por_archivo() {
        let mut b = Breakpoints::default();
        assert!(b.toggle("src/main.py", 4));
        assert!(b.toggle("src/main.py", 1));
        assert!(b.toggle("otro.go", 9));
        assert_eq!(b.lines("src/main.py"), vec![1, 4]);
        assert_eq!(b.dap_lines("src/main.py"), vec![2, 5]);
        assert_eq!(b.list(), vec!["otro.go:10", "src/main.py:2", "src/main.py:5"]);
        // Otro clic en la misma línea lo quita; sin puntos, el archivo desaparece.
        assert!(!b.toggle("otro.go", 9));
        assert!(b.lines("otro.go").is_empty());
        assert_eq!(b.list(), vec!["src/main.py:2", "src/main.py:5"]);
        assert!(b.dap_lines("nada.rs").is_empty());
    }

    #[test]
    fn guardar_y_leer() {
        let mut b = Breakpoints::default();
        b.toggle("a.py", 0);
        b.toggle("a.py", 7);
        b.toggle("dir/b.c", 2);
        let v = b.to_json();
        assert_eq!(v, json!({ "a.py": [1, 8], "dir/b.c": [3] }));
        assert_eq!(Breakpoints::from_json(&v), b);
        // Basura en el archivo: se ignora sin romper nada.
        let raro = Breakpoints::from_json(&json!({ "x.py": [0, "3", 2], "y": "no" }));
        assert_eq!(raro.lines("x.py"), vec![1]);
        assert!(raro.lines("y").is_empty());
    }

    #[test]
    fn quitar_desde_la_lista_y_lineas_del_adaptador() {
        let mut b = Breakpoints::default();
        b.toggle("src/a.rs", 3);
        b.toggle("src/a.rs", 5);
        assert_eq!(b.remove_label("src/a.rs:4").as_deref(), Some("src/a.rs"));
        assert_eq!(b.remove_label("src/a.rs:4"), None);
        assert_eq!(b.remove_label("sin-linea"), None);
        assert_eq!(b.lines("src/a.rs"), vec![5]);
        // El adaptador movió la línea 3 a la 4 y no confirmó la 9.
        let res = json!([{ "verified": true, "line": 4 }, { "verified": false, "line": 9, "message": "sin código" }]);
        assert_eq!(adjusted_lines(&[3, 9], &res), vec![4, 9]);
        assert_eq!(adjusted_lines(&[2], &json!(null)), vec![2]);
        b.set_lines("src/a.rs", [3u32, 8]);
        assert_eq!(b.dap_lines("src/a.rs"), vec![4, 9]);
        b.set_lines("src/a.rs", []);
        assert!(b.list().is_empty());
    }

    #[test]
    fn puntos_pendientes() {
        let res = json!([{ "verified": false, "message": "pending" }, { "verified": true, "line": 9 }]);
        assert_eq!(unverified_lines(&[5, 9], &res), vec![5]);
        assert_eq!(unverified_lines(&[3], &json!(null)), vec![3]);
        let mut p = BTreeSet::new();
        assert_eq!(pending_text(&p), "");
        p.insert(("src/prog.c".to_string(), 5));
        p.insert(("otro.c".to_string(), 2));
        assert_eq!(pending_text(&p), "Puntos pendientes hasta cargar el programa: otro.c:2, prog.c:5");
    }

    #[test]
    fn linea_del_cursor() {
        let t = "uno\ndos\ntres";
        assert_eq!(line_of(t, 0), 0);
        assert_eq!(line_of(t, 4), 1);
        assert_eq!(line_of(t, 9), 2);
        assert_eq!(line_of(t, 999), 2);
    }
}
