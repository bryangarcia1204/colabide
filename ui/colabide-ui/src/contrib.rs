//! Lo que declaran las extensiones de VS Code en «contributes» y el IDE aplica sin arrancar su
//! host: atajos de teclado (con su condición «when»), entradas en los menús del editor y del
//! explorador, botones en la barra del editor, fragmentos (snippets.rs), guías y conflictos en la
//! ficha de la extensión y «Ejecutar tarea» (tasks.rs). Los datos llegan de colabide-go
//! (contrib.list y contrib.tasks, en vscontrib.go), que ya deja fuera las extensiones desactivadas.
//! Los atajos del IDE siempre ganan; un «when» que no se entiende deja el atajo o la entrada sin activar.

use std::cell::RefCell;
use std::collections::HashMap;

use serde_json::{Value, json};
use slint::{ModelRc, SharedString, VecModel};

use crate::editor::ED;
use crate::snippets::{self, Snip};
use crate::tasks::{self, Task};
use crate::{MainWindow, PaletteItem, Rpc};

// ---------------------------------------------------------------- condiciones «when»

/// Claves de contexto que se entienden (las demás hacen que la condición no se entienda).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    EditorFocus,
    EditorOpen,
    LangId,
    ExtName,
    FileName,
    Scheme,
    HasSelection,
    Readonly,
    IsFolder,
    ExplorerFocus,
    IsLinux,
    Never,
}

impl Key {
    fn parse(s: &str) -> Option<Key> {
        Some(match s {
            "editorTextFocus" | "editorFocus" | "textInputFocus" | "inputFocus" => Key::EditorFocus,
            "editorIsOpen" => Key::EditorOpen,
            "editorLangId" | "resourceLangId" => Key::LangId,
            "resourceExtname" => Key::ExtName,
            "resourceFilename" => Key::FileName,
            "resourceScheme" => Key::Scheme,
            "editorHasSelection" => Key::HasSelection,
            "editorReadonly" | "activeEditorIsReadonly" => Key::Readonly,
            "explorerResourceIsFolder" => Key::IsFolder,
            "filesExplorerFocus" | "explorerViewletFocus" | "explorerViewletVisible" => Key::ExplorerFocus,
            "isLinux" => Key::IsLinux,
            "isMac" | "isWindows" | "isWeb" | "isIOS" => Key::Never,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Const(bool),
    Key(Key),
    /// clave == valor (o != si el bool es true)
    Cmp(Key, String, bool),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

/// Dónde se evalúa: el editor (atajos, menú y barra del editor) o una fila del explorador.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    pub editor_focus: bool,
    /// Ruta del recurso (relativa al proyecto o absoluta); vacía si no hay.
    pub path: String,
    pub lang: String,
    pub has_selection: bool,
    pub readonly: bool,
    pub is_folder: bool,
    pub explorer: bool,
}

impl Ctx {
    fn value(&self, k: Key) -> String {
        let b = |x: bool| if x { "true" } else { "false" }.to_string();
        let name = self.path.rsplit('/').next().unwrap_or(&self.path);
        match k {
            Key::EditorFocus => b(self.editor_focus),
            Key::EditorOpen => b(!self.path.is_empty() && !self.explorer),
            Key::LangId => self.lang.clone(),
            // Como path.extname de Node: «.gitignore» no tiene extensión.
            Key::ExtName => name.rfind('.').filter(|i| *i > 0).map(|i| name[i..].to_string()).unwrap_or_default(),
            Key::FileName => name.to_string(),
            Key::Scheme => {
                if self.path.is_empty() {
                    String::new()
                } else {
                    "file".into()
                }
            }
            Key::HasSelection => b(self.has_selection),
            Key::Readonly => b(self.readonly),
            Key::IsFolder => b(self.is_folder),
            Key::ExplorerFocus => b(self.explorer),
            Key::IsLinux => b(true),
            Key::Never => b(false),
        }
    }
}

pub fn eval(e: &Expr, c: &Ctx) -> bool {
    match e {
        Expr::Const(b) => *b,
        Expr::Key(k) => {
            let v = c.value(*k);
            !v.is_empty() && v != "false"
        }
        Expr::Cmp(k, v, neg) => (c.value(*k) == *v) != *neg,
        Expr::Not(x) => !eval(x, c),
        Expr::And(v) => v.iter().all(|x| eval(x, c)),
        Expr::Or(v) => v.iter().any(|x| eval(x, c)),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    LParen,
    RParen,
    Not,
    And,
    Or,
    Eq,
    Ne,
    Word(String),
    Str(String),
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || "._-:/@*+#$".contains(c)
}

fn lex(s: &str) -> Result<Vec<Tok>, String> {
    let c: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(&ch) = c.get(i) {
        let next = c.get(i + 1).copied();
        match ch {
            ' ' | '\t' | '\n' | '\r' => i += 1,
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '&' if next == Some('&') => {
                out.push(Tok::And);
                i += 2;
            }
            '|' if next == Some('|') => {
                out.push(Tok::Or);
                i += 2;
            }
            '=' if next == Some('=') => {
                i += if c.get(i + 2) == Some(&'=') { 3 } else { 2 };
                out.push(Tok::Eq);
            }
            '!' if next == Some('=') => {
                i += if c.get(i + 2) == Some(&'=') { 3 } else { 2 };
                out.push(Tok::Ne);
            }
            '!' => {
                out.push(Tok::Not);
                i += 1;
            }
            '\'' | '"' => {
                let mut s = String::new();
                i += 1;
                loop {
                    match c.get(i) {
                        None => return Err("comillas sin cerrar".into()),
                        Some(&q) if q == ch => {
                            i += 1;
                            break;
                        }
                        Some(&x) => {
                            s.push(x);
                            i += 1;
                        }
                    }
                }
                out.push(Tok::Str(s));
            }
            _ if is_word(ch) => {
                let mut s = String::new();
                while let Some(&x) = c.get(i) {
                    if !is_word(x) {
                        break;
                    }
                    s.push(x);
                    i += 1;
                }
                out.push(Tok::Word(s));
            }
            _ => return Err(format!("«{ch}» no se entiende")),
        }
    }
    Ok(out)
}

struct Parser {
    t: Vec<Tok>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }
    fn or(&mut self) -> Result<Expr, String> {
        let mut v = vec![self.and()?];
        while self.peek() == Some(&Tok::Or) {
            self.i += 1;
            v.push(self.and()?);
        }
        Ok(if v.len() == 1 { v.remove(0) } else { Expr::Or(v) })
    }
    fn and(&mut self) -> Result<Expr, String> {
        let mut v = vec![self.unary()?];
        while self.peek() == Some(&Tok::And) {
            self.i += 1;
            v.push(self.unary()?);
        }
        Ok(if v.len() == 1 { v.remove(0) } else { Expr::And(v) })
    }
    fn unary(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(&Tok::Not) {
            self.i += 1;
            return Ok(Expr::Not(Box::new(self.unary()?)));
        }
        self.primary()
    }
    fn primary(&mut self) -> Result<Expr, String> {
        let t = self.peek().cloned().ok_or("falta algo al final")?;
        self.i += 1;
        match t {
            Tok::LParen => {
                let e = self.or()?;
                if self.peek() != Some(&Tok::RParen) {
                    return Err("falta «)»".into());
                }
                self.i += 1;
                Ok(e)
            }
            Tok::Word(w) if w == "true" => Ok(Expr::Const(true)),
            Tok::Word(w) if w == "false" => Ok(Expr::Const(false)),
            Tok::Word(w) => {
                let k = Key::parse(&w).ok_or_else(|| format!("no sé qué es «{w}»"))?;
                let neg = match self.peek() {
                    Some(Tok::Eq) => false,
                    Some(Tok::Ne) => true,
                    _ => return Ok(Expr::Key(k)),
                };
                self.i += 1;
                match self.peek().cloned() {
                    Some(Tok::Word(v)) | Some(Tok::Str(v)) => {
                        self.i += 1;
                        Ok(Expr::Cmp(k, v, neg))
                    }
                    _ => Err("falta el valor tras ==".into()),
                }
            }
            other => Err(format!("no esperaba {other:?}")),
        }
    }
}

/// Condición «when»: Ok(None) si no hay (siempre vale); Err si no se entiende (nunca vale).
pub fn parse_when(s: &str) -> Result<Option<Expr>, String> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    let mut p = Parser { t: lex(s)?, i: 0 };
    let e = p.or()?;
    if p.i != p.t.len() {
        return Err("sobra algo (operadores como =~, in o < aún no)".into());
    }
    Ok(Some(e))
}

fn active(cond: &Result<Option<Expr>, String>, c: &Ctx) -> bool {
    match cond {
        Ok(None) => true,
        Ok(Some(e)) => eval(e, c),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------- teclas

/// «ctrl+shift+alt+K» de VS Code → acorde como los de keymap («ctrl+alt+shift+k»).
pub fn norm_key(k: &str) -> Result<String, String> {
    let k = k.trim().to_lowercase();
    if k.is_empty() {
        return Err("sin tecla".into());
    }
    if k.split_whitespace().count() > 1 {
        return Err("es una secuencia de dos pulsaciones (aún no)".into());
    }
    let mut parts: Vec<&str> = if k.len() > 1 && k.ends_with("++") {
        let mut p: Vec<&str> = k[..k.len() - 2].split('+').collect();
        p.push("+");
        p
    } else {
        k.split('+').collect()
    };
    let key = parts.pop().unwrap_or_default();
    let (mut ctrl, mut shift, mut alt) = (false, false, false);
    for m in parts {
        match m {
            "ctrl" => ctrl = true,
            "shift" => shift = true,
            "alt" => alt = true,
            "cmd" | "meta" | "win" | "super" => return Err("usa la tecla Windows/Cmd, que aquí no hace atajos".into()),
            o => return Err(format!("modificador desconocido «{o}»")),
        }
    }
    let fkey = key.len() >= 2 && key.starts_with('f') && key[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n));
    let name = match key {
        "escape" | "enter" | "tab" | "space" | "backspace" | "delete" | "insert" | "home" | "end" | "pageup" | "pagedown" | "up" | "down"
        | "left" | "right" => key.to_string(),
        _ if fkey => key.to_string(),
        _ if key.chars().count() == 1 => key.to_string(),
        o => return Err(format!("tecla «{o}» no soportada aquí")),
    };
    if !ctrl && !alt && !fkey {
        return Err("sin Ctrl ni Alt la tecla dejaría de escribirse".into());
    }
    let mut out = String::new();
    if ctrl {
        out.push_str("ctrl+");
    }
    if alt {
        out.push_str("alt+");
    }
    if shift {
        out.push_str("shift+");
    }
    out.push_str(&name);
    Ok(out)
}

/// Teclas que el editor o los campos de texto resuelven antes que el mapa de atajos.
const RESERVED: &[&str] = &[
    "enter",
    "tab",
    "shift+tab",
    "escape",
    "alt+up",
    "alt+down",
    "alt+shift+up",
    "alt+shift+down",
    "ctrl+tab",
    "ctrl+shift+tab",
    "ctrl+pageup",
    "ctrl+pagedown",
    "ctrl+v",
    "ctrl+a",
];

/// Por qué un acorde de una extensión no vale aquí (lo tiene el IDE); None si está libre.
fn ide_conflict(chord: &str) -> Option<String> {
    if let Some(cmd) = crate::keymap::owner(chord) {
        return Some(format!("el IDE ya usa {} para «{}»; gana el del IDE", crate::keymap::pretty(chord), crate::command_title(cmd)));
    }
    RESERVED.contains(&chord).then(|| format!("{} es una tecla del editor; gana el IDE", crate::keymap::pretty(chord)))
}

// ---------------------------------------------------------------- datos

#[derive(Clone, Debug)]
pub struct Kb {
    pub ext: String,
    pub key: String,
    pub chord: Result<String, String>,
    pub command: String,
    pub when: String,
    pub cond: Result<Option<Expr>, String>,
    pub args: Value,
}

#[derive(Clone, Debug)]
pub struct Menu {
    pub ext: String,
    pub menu: String,
    pub command: String,
    pub title: String,
    pub when: String,
    pub cond: Result<Option<Expr>, String>,
    pub group: String,
}

#[derive(Default)]
pub struct Data {
    pub kbs: Vec<Kb>,
    /// acorde → índices en kbs (en orden de llegada: gana el último que valga).
    pub by_chord: HashMap<String, Vec<usize>>,
    pub menus: Vec<Menu>,
    /// (id, extensiones en minúsculas con punto, nombres de archivo)
    pub langs: Vec<(String, Vec<String>, Vec<String>)>,
    pub walks: Vec<Value>,
    /// (extensión, tipo de tarea)
    pub task_defs: Vec<(String, String)>,
}

impl Data {
    pub fn from_json(v: &Value) -> (Data, Vec<Snip>) {
        let s = |x: &Value, k: &str| x[k].as_str().unwrap_or_default().to_string();
        let arr = |k: &str| v[k].as_array().cloned().unwrap_or_default();
        let strs = |x: &Value| -> Vec<String> { x.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect() };
        let mut d = Data::default();
        for k in arr("keybindings") {
            let (key, when) = (s(&k, "key"), s(&k, "when"));
            d.kbs.push(Kb {
                ext: s(&k, "ext"),
                chord: norm_key(&key),
                key,
                command: s(&k, "command"),
                cond: parse_when(&when),
                when,
                args: k["args"].clone(),
            });
        }
        for (i, kb) in d.kbs.iter().enumerate() {
            if let Ok(c) = &kb.chord {
                d.by_chord.entry(c.clone()).or_default().push(i);
            }
        }
        for m in arr("menus") {
            let when = s(&m, "when");
            d.menus.push(Menu {
                ext: s(&m, "ext"),
                menu: s(&m, "menu"),
                command: s(&m, "command"),
                title: s(&m, "title"),
                cond: parse_when(&when),
                when,
                group: s(&m, "group"),
            });
        }
        for l in arr("languages") {
            let exts = strs(&l["extensions"]).into_iter().map(|e| e.to_lowercase()).collect();
            d.langs.push((s(&l, "id"), exts, strs(&l["filenames"])));
        }
        d.walks = arr("walkthroughs");
        d.task_defs = arr("task_defs").iter().map(|t| (s(t, "ext"), s(t, "type"))).collect();
        let snips = arr("snippets").iter().map(Snip::from_json).collect();
        (d, snips)
    }
}

#[derive(Default)]
struct State {
    data: Data,
    /// Firma de las instaladas (id@versión:desactivada): si no cambia, no se vuelve a pedir.
    sig: String,
    /// Índices en data.menus de lo que se ve ahora.
    editor_menu: Vec<usize>,
    title: Vec<usize>,
    explorer_menu: Vec<usize>,
    explorer_path: String,
    last_editor: Option<(String, bool)>,
    tasks: Vec<Task>,
    folder: String,
    #[cfg(feature = "pruebas")]
    last_run: String,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

// ---------------------------------------------------------------- lenguajes

/// Id de lenguaje de VS Code de un archivo: los que declaran las extensiones y, si no, los de siempre.
pub fn lang_id(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_lowercase();
    let ext = ST.with(|s| {
        s.borrow()
            .data
            .langs
            .iter()
            .find(|(_, exts, files)| files.iter().any(|f| f.eq_ignore_ascii_case(name)) || exts.iter().any(|e| lower.ends_with(e.as_str())))
            .map(|l| l.0.clone())
    });
    ext.unwrap_or_else(|| builtin_lang(&lower))
}

fn builtin_lang(name: &str) -> String {
    match name {
        "dockerfile" | "containerfile" => return "dockerfile".into(),
        "makefile" | "gnumakefile" => return "makefile".into(),
        "cmakelists.txt" => return "cmake".into(),
        ".gitignore" | ".dockerignore" => return "ignore".into(),
        _ => {}
    }
    let Some((_, ext)) = name.rsplit_once('.').filter(|(b, _)| !b.is_empty()) else { return "plaintext".into() };
    let id = match ext {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyw" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "json" => "json",
        "jsonc" | "code-snippets" | "code-workspace" => "jsonc",
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "php" | "phtml" => "php",
        "sh" | "bash" | "zsh" => "shellscript",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "cs" => "csharp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "rb" => "ruby",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" | "svg" => "xml",
        "sql" => "sql",
        "lua" => "lua",
        "dart" => "dart",
        "swift" => "swift",
        "vue" => "vue",
        "svelte" => "svelte",
        "gd" => "gdscript",
        "ex" | "exs" => "elixir",
        "hs" => "haskell",
        "zig" => "zig",
        "pl" | "pm" => "perl",
        "ps1" => "powershell",
        "bat" | "cmd" => "bat",
        "ini" => "ini",
        "txt" => "plaintext",
        "tex" => "latex",
        "scala" => "scala",
        "clj" => "clojure",
        "graphql" | "gql" => "graphql",
        "proto" => "proto3",
        "slint" => "slint",
        o => o,
    };
    id.to_string()
}

// ---------------------------------------------------------------- carga

/// Tras vscode.list: si cambió lo instalado (o se activó/desactivó algo), se piden sus aportes.
pub fn on_vscode_list(rpc: &Rpc, res: &Value) {
    let sig = res["installed"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| format!("{}@{}:{}", e["id"].as_str().unwrap_or(""), e["version"].as_str().unwrap_or(""), e["disabled"].as_bool() == Some(true)))
        .collect::<Vec<_>>()
        .join(",");
    let changed = ST.with(|s| {
        let mut s = s.borrow_mut();
        let ch = s.sig != sig;
        s.sig = sig;
        ch
    });
    if changed {
        rpc.call("contrib.list", json!({}));
    }
}

/// Respuestas de contrib.list y contrib.tasks; true si eran suyas.
pub fn on_result(ui: &MainWindow, method: &str, res: &Value) -> bool {
    match method {
        "contrib.list" => {
            let (d, snips) = Data::from_json(res);
            snippets::set(snips);
            ui.set_vsc_explorer_on(d.menus.iter().any(|m| m.menu == "explorer/context"));
            ST.with(|s| {
                let mut s = s.borrow_mut();
                s.data = d;
                s.last_editor = None;
                s.explorer_path.clear();
            });
            editor_changed(ui);
            ui.set_vsc_explorer_menu(model(Vec::new()));
            true
        }
        "contrib.tasks" => {
            on_tasks(ui, res);
            true
        }
        _ => false,
    }
}

pub fn on_error(ui: &MainWindow, method: &str, msg: &str) {
    match method {
        "contrib.tasks" => ui.set_status_text(format!("⚠ tareas: {msg}").into()),
        _ => ui.set_status_text(format!("⚠ aportes de las extensiones: {msg}").into()),
    }
}

fn model(v: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

fn abs_path(ui: &MainWindow, path: &str) -> String {
    let folder = ui.get_project_folder().to_string();
    if path.starts_with('/') || folder.is_empty() { path.to_string() } else { format!("{folder}/{path}") }
}

/// URI de archivo como la serializa VS Code ($mid 1: el host la convierte en vscode.Uri); fsPath
/// va también para el host sencillo, que pasa los argumentos tal cual.
pub fn file_uri(abs: &str) -> Value {
    let mut enc = String::with_capacity(abs.len());
    for b in abs.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    json!({ "$mid": 1, "scheme": "file", "authority": "", "path": abs, "fsPath": abs, "external": format!("file://{enc}") })
}

fn exec(ui: &MainWindow, rpc: &Rpc, command: &str, args: Vec<Value>) {
    ui.set_status_text(format!("ejecutando {command}…").into());
    #[cfg(feature = "pruebas")]
    ST.with(|s| s.borrow_mut().last_run = format!("{command} {}", Value::Array(args.clone())));
    rpc.call("vscode.run", json!({ "command": command, "args": args }));
}

// ---------------------------------------------------------------- menús

fn group_key(g: &str) -> (u8, String, i64) {
    let (name, order) = g.split_once('@').map(|(n, o)| (n, o.trim().parse().unwrap_or(0))).unwrap_or((g, 0));
    (
        if name == "navigation" {
            0
        } else if name.is_empty() {
            2
        } else {
            1
        },
        name.to_string(),
        order,
    )
}

/// Entradas de un menú que valen en ese contexto, ordenadas como VS Code (navigation primero,
/// luego por grupo y por @orden).
pub fn filter_menus(menus: &[Menu], which: &str, c: &Ctx) -> Vec<usize> {
    let mut v: Vec<usize> = menus.iter().enumerate().filter(|(_, m)| m.menu == which && active(&m.cond, c)).map(|(i, _)| i).collect();
    v.sort_by_key(|i| group_key(&menus[*i].group));
    v
}

fn editor_ctx(ui: &MainWindow) -> Ctx {
    let (path, write) = ED.with(|e| {
        let e = e.borrow();
        (e.path.clone(), e.write)
    });
    Ctx {
        editor_focus: !path.is_empty(),
        lang: if path.is_empty() { String::new() } else { lang_id(&path) },
        path,
        has_selection: crate::vista::has_selection(ui),
        readonly: !write,
        is_folder: false,
        explorer: false,
    }
}

/// Otra pestaña delante (o se cerró): menú del clic derecho y botones de la barra del editor.
pub fn editor_changed(ui: &MainWindow) {
    let c = editor_ctx(ui);
    let (menu, bar) = ST.with(|s| {
        let mut s = s.borrow_mut();
        s.last_editor = Some((c.path.clone(), c.has_selection));
        let (em, tb): (Vec<usize>, Vec<usize>) = if c.path.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            (filter_menus(&s.data.menus, "editor/context", &c), filter_menus(&s.data.menus, "editor/title", &c).into_iter().take(5).collect())
        };
        let titles = |v: &[usize]| v.iter().map(|i| s.data.menus[*i].title.clone()).collect::<Vec<_>>();
        let out = (titles(&em), titles(&tb));
        s.editor_menu = em;
        s.title = tb;
        out
    });
    ui.set_vsc_editor_menu(model(menu));
    ui.set_vsc_title_buttons(model(bar));
}

/// El cursor se movió: sólo se recalcula si cambió la selección (editorHasSelection).
pub fn cursor_moved(ui: &MainWindow) {
    let path = ED.with(|e| e.borrow().path.clone());
    let sel = crate::vista::has_selection(ui);
    let same = ST.with(|s| s.borrow().last_editor.as_ref().is_some_and(|(p, h)| *p == path && *h == sel));
    if !same {
        editor_changed(ui);
    }
}

/// El ratón entró en una fila del explorador: su menú contextual se prepara para ese archivo
/// (el menú de Slint se abre sin preguntar a Rust, así que se deja listo antes del clic).
fn explorer_hover(ui: &MainWindow, path: &str) {
    if ST.with(|s| s.borrow().explorer_path == path) {
        return;
    }
    let abs = abs_path(ui, path);
    let c = Ctx {
        editor_focus: false,
        lang: lang_id(path),
        path: path.to_string(),
        has_selection: false,
        readonly: false,
        is_folder: std::path::Path::new(&abs).is_dir(),
        explorer: true,
    };
    let titles = ST.with(|s| {
        let mut s = s.borrow_mut();
        let v = filter_menus(&s.data.menus, "explorer/context", &c);
        let t: Vec<String> = v.iter().map(|i| s.data.menus[*i].title.clone()).collect();
        s.explorer_menu = v;
        s.explorer_path = path.to_string();
        t
    });
    ui.set_vsc_explorer_menu(model(titles));
}

/// Acciones del explorador que son suyas (vsc-hover, vsc-menu:N); true si lo era.
pub fn tree_action(ui: &MainWindow, rpc: &Rpc, action: &str, path: &str) -> bool {
    if action == "vsc-hover" {
        explorer_hover(ui, path);
        return true;
    }
    let Some(n) = action.strip_prefix("vsc-menu:") else { return false };
    explorer_hover(ui, path);
    let cmd = ST.with(|s| {
        let s = s.borrow();
        n.parse::<usize>().ok().and_then(|n| s.explorer_menu.get(n)).map(|i| s.data.menus[*i].command.clone())
    });
    if let Some(cmd) = cmd {
        let uri = file_uri(&abs_path(ui, path));
        exec(ui, rpc, &cmd, vec![uri.clone(), json!([uri])]);
    }
    true
}

/// Comandos que son suyos: run-task, task:N, vsc-menu:N (menú del editor), vsc-title:N.
pub fn run_command(ui: &MainWindow, rpc: &Rpc, id: &str) -> bool {
    if id == "run-task" {
        request_tasks(ui, rpc);
        return true;
    }
    if let Some(n) = id.strip_prefix("task:") {
        if let Ok(n) = n.parse::<usize>() {
            run_task(ui, rpc, n);
        }
        return true;
    }
    let (list, n) = if let Some(n) = id.strip_prefix("vsc-menu:") {
        (true, n)
    } else if let Some(n) = id.strip_prefix("vsc-title:") {
        (false, n)
    } else {
        return false;
    };
    let cmd = ST.with(|s| {
        let s = s.borrow();
        let v = if list { &s.editor_menu } else { &s.title };
        n.parse::<usize>().ok().and_then(|n| v.get(n)).map(|i| s.data.menus[*i].command.clone())
    });
    let path = ED.with(|e| e.borrow().path.clone());
    if let (Some(cmd), false) = (cmd, path.is_empty()) {
        exec(ui, rpc, &cmd, vec![file_uri(&abs_path(ui, &path))]);
    }
    true
}

// ---------------------------------------------------------------- atajos

/// Una pulsación que el mapa del IDE no resolvió: ¿es un atajo de una extensión? true si se usó.
#[allow(clippy::too_many_arguments)]
pub fn key(ui: &MainWindow, rpc: &Rpc, text: &str, ctrl: bool, shift: bool, alt: bool, editor: bool, sel: bool) -> bool {
    let Some(ch) = crate::keymap::chord(text, ctrl, shift, alt) else { return false };
    // Lo normal (letras que se escriben) sale aquí sin más: una búsqueda en un HashMap.
    let candidates = ST.with(|s| s.borrow().data.by_chord.get(&ch).cloned());
    let Some(candidates) = candidates else { return false };
    if ide_conflict(&ch).is_some() {
        return false; // los del IDE ganan
    }
    let (path, write) = ED.with(|e| {
        let e = e.borrow();
        (e.path.clone(), e.write)
    });
    let c = Ctx {
        editor_focus: editor,
        lang: if path.is_empty() { String::new() } else { lang_id(&path) },
        path,
        has_selection: sel,
        readonly: !write,
        is_folder: false,
        explorer: false,
    };
    let hit = ST.with(|s| {
        let s = s.borrow();
        candidates.iter().rev().map(|i| &s.data.kbs[*i]).find(|k| active(&k.cond, &c)).map(|k| (k.command.clone(), k.args.clone()))
    });
    let Some((cmd, args)) = hit else { return false };
    exec(ui, rpc, &cmd, if args.is_null() { Vec::new() } else { vec![args] });
    true
}

// ---------------------------------------------------------------- ficha de la extensión

/// Los enlaces «command:» de las guías no se pueden seguir desde la ficha: se deja su texto.
fn strip_command_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find("](command:") {
        out.push_str(&rest[..at + 1]);
        let after = &rest[at + 1..];
        match after.find(')') {
            Some(end) => rest = &after[end + 1..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Markdown con lo que aporta la extensión aquí (atajos con sus conflictos, menús, fragmentos,
/// tipos de tarea y guías); va delante de su README en la ficha.
pub fn detail_md(id: &str) -> String {
    ST.with(|s| detail_for(&s.borrow().data, id))
}

pub fn detail_for(d: &Data, id: &str) -> String {
    let mine = |e: &str| e.eq_ignore_ascii_case(id);
    let mut md = String::new();
    let kbs: Vec<&Kb> = d.kbs.iter().filter(|k| mine(&k.ext)).collect();
    if !kbs.is_empty() {
        md.push_str("## Atajos de teclado\n\n");
        for k in kbs {
            let label = match &k.chord {
                Ok(c) => crate::keymap::pretty(c),
                Err(_) => k.key.clone(),
            };
            let when = if k.when.is_empty() { String::new() } else { format!(" (cuando {})", k.when) };
            let status = match (&k.chord, &k.cond) {
                (Err(e), _) => format!("✗ no se activa: {e}"),
                (Ok(c), _) if ide_conflict(c).is_some() => format!("⚠ conflicto: {}", ide_conflict(c).unwrap_or_default()),
                (_, Err(e)) => format!("✗ no se activa: la condición no se entiende ({e})"),
                _ => "✓ activo".to_string(),
            };
            md.push_str(&format!("- \u{60}{label}\u{60} → {}{when} — {status}\n", k.command));
        }
        md.push('\n');
    }
    let menus: Vec<&Menu> = d.menus.iter().filter(|m| mine(&m.ext)).collect();
    if !menus.is_empty() {
        md.push_str("## Menús\n\n");
        for m in menus {
            let place = match m.menu.as_str() {
                "editor/context" => "menú del editor",
                "explorer/context" => "menú del explorador",
                "editor/title" => "barra del editor",
                o => o,
            };
            let when = match &m.cond {
                Err(e) => format!(" — ✗ no sale: la condición no se entiende ({e})"),
                Ok(Some(_)) => format!(" (cuando {})", m.when),
                Ok(None) => String::new(),
            };
            md.push_str(&format!("- {}: {}{when}\n", place, m.title));
        }
        md.push('\n');
    }
    let (n, langs) = snippets::count_for(id);
    if n > 0 {
        md.push_str(&format!("## Fragmentos\n\n{n} fragmento(s) en el autocompletado para: {}.\n\n", langs.join(", ")));
    }
    let defs: Vec<&str> = d.task_defs.iter().filter(|(e, _)| mine(e)).map(|(_, t)| t.as_str()).collect();
    if !defs.is_empty() {
        md.push_str(&format!(
            "## Tipos de tarea\n\n{}: las resuelve su código en el host. Las de .vscode/tasks.json de tipo shell, process o npm se lanzan con «Ejecutar tarea».\n\n",
            defs.join(", ")
        ));
    }
    let walks: Vec<&Value> = d.walks.iter().filter(|w| mine(w["ext"].as_str().unwrap_or_default())).collect();
    if !walks.is_empty() {
        md.push_str("## Guías\n\n");
        for w in walks {
            md.push_str(&format!("### {}\n\n", w["title"].as_str().unwrap_or_default()));
            if let Some(desc) = w["description"].as_str().filter(|x| !x.is_empty()) {
                md.push_str(&format!("{}\n\n", strip_command_links(desc)));
            }
            for (i, st) in w["steps"].as_array().into_iter().flatten().enumerate() {
                md.push_str(&format!("**{}. {}**\n\n", i + 1, st["title"].as_str().unwrap_or_default()));
                if let Some(desc) = st["description"].as_str().filter(|x| !x.is_empty()) {
                    md.push_str(&format!("{}\n\n", strip_command_links(desc)));
                }
                if let Some(m) = st["markdown"].as_str().filter(|x| !x.is_empty()) {
                    md.push_str(&format!("{}\n\n", strip_command_links(m)));
                }
            }
        }
    }
    md
}

// ---------------------------------------------------------------- tareas

fn request_tasks(ui: &MainWindow, rpc: &Rpc) {
    if ui.get_project_folder().is_empty() {
        ui.set_status_text("abre una carpeta (sala propia) para ejecutar tareas".into());
        return;
    }
    ui.set_status_text("leyendo .vscode/tasks.json…".into());
    rpc.call("contrib.tasks", json!({}));
}

fn on_tasks(ui: &MainWindow, res: &Value) {
    if res["missing"].as_bool() == Some(true) {
        ui.set_status_text("Este proyecto no tiene .vscode/tasks.json.".into());
        return;
    }
    let mut list: Vec<Task> = res["tasks"].as_array().into_iter().flatten().map(Task::from_json).collect();
    // La predeterminada primero; el resto en el orden del archivo.
    list.sort_by_key(|t| !t.default);
    if list.is_empty() {
        ui.set_status_text("No hay tareas en .vscode/tasks.json.".into());
        return;
    }
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.tasks = list;
        s.folder = res["folder"].as_str().unwrap_or_default().to_string();
    });
    ui.set_status_text("".into());
    ui.set_palette_mode("tasks".into());
    ui.set_palette_placeholder("Elige la tarea que quieres ejecutar".into());
    ui.set_palette_index(0);
    crate::palette_filter(ui, "");
    ui.set_palette_visible(true);
}

/// Lo que se ve en la paleta mientras se elige tarea.
pub fn task_items(text: &str) -> Vec<PaletteItem> {
    let q = text.trim().to_lowercase();
    ST.with(|s| {
        s.borrow()
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| q.is_empty() || t.label.to_lowercase().contains(&q))
            .map(|(i, t)| PaletteItem {
                id: format!("cmd:task:{i}").into(),
                label: if t.default {
                    format!("{} (predeterminada)", t.label)
                } else if !t.group.is_empty() {
                    format!("{} [{}]", t.label, t.group)
                } else {
                    t.label.clone()
                }
                .into(),
                detail: if !t.runnable {
                    format!("✗ {}", t.reason)
                } else if !t.detail.is_empty() {
                    t.detail.clone()
                } else {
                    format!("{} · {} {}", t.kind, t.command, t.args.join(" "))
                }
                .into(),
            })
            .collect()
    })
}

fn run_task(ui: &MainWindow, rpc: &Rpc, n: usize) {
    ui.set_palette_mode("commands".into());
    let Some((t, folder)) = ST.with(|s| {
        let s = s.borrow();
        s.tasks.get(n).cloned().map(|t| (t, s.folder.clone()))
    }) else {
        return;
    };
    let (path, line) = ED.with(|e| {
        let e = e.borrow();
        let caret = crate::caret_doc(ui).min(e.text.len());
        (e.path.clone(), e.text.get(..caret).map(|t| t.matches('\n').count() + 1).unwrap_or(1))
    });
    let file = if path.is_empty() { String::new() } else { abs_path(ui, &path) };
    let vars = tasks::Vars { folder, file, line };
    match tasks::launch(&t, &vars) {
        Ok(l) => {
            crate::terminal::open_task(ui, rpc, &format!("Tarea: {}", t.label), &l.script, &l.display);
            ui.set_status_text(format!("tarea «{}» lanzada en la terminal", t.label).into());
        }
        Err(e) => ui.set_status_text(format!("⚠ la tarea «{}» no se puede lanzar: {e}", t.label).into()),
    }
}

// ---------------------------------------------------------------- pruebas

/// Para el estado de la guía de pruebas (guia.rs).
#[cfg(feature = "pruebas")]
pub fn state() -> Value {
    ST.with(|s| {
        let s = s.borrow();
        let d = &s.data;
        let titles = |v: &[usize]| v.iter().map(|i| d.menus[*i].title.clone()).collect::<Vec<_>>();
        json!({
            "keybindings": d.kbs.iter().map(|k| format!("{} → {} [{}]", k.key, k.command, match &k.chord { Ok(c) => c.clone(), Err(e) => format!("✗ {e}") })).collect::<Vec<_>>(),
            "editor_menu": titles(&s.editor_menu),
            "title_buttons": titles(&s.title),
            "explorer_menu": titles(&s.explorer_menu),
            "explorer_path": s.explorer_path,
            "snippets": snippets::count(),
            "walkthroughs": d.walks.len(),
            "tasks": s.tasks.iter().map(|t| t.label.clone()).collect::<Vec<_>>(),
            "last_run": s.last_run,
        })
    })
}

/// Órdenes de prueba «contrib:…» (COLABIDE_SNAPSHOT_CMDS / COLABIDE_ORDENES).
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, rpc: &Rpc, c: &str) {
    let (a, rest) = c.split_once(':').unwrap_or((c, ""));
    match a {
        "reload" => rpc.call("contrib.list", json!({})),
        // key:ctrl+alt+h → como pulsarla con el foco en el editor (si hay archivo abierto).
        "key" => {
            let parts: Vec<&str> = rest.split('+').collect();
            let has = |m: &str| parts.contains(&m);
            let k = parts.last().copied().unwrap_or_default();
            use slint::platform::Key as K;
            const F: [K; 12] = [K::F1, K::F2, K::F3, K::F4, K::F5, K::F6, K::F7, K::F8, K::F9, K::F10, K::F11, K::F12];
            let text = match k.strip_prefix('f').and_then(|n| n.parse::<usize>().ok()).filter(|n| (1..=12).contains(n)) {
                Some(n) => char::from(F[n - 1].clone()).to_string(),
                None => k.to_string(),
            };
            let editor = ED.with(|e| !e.borrow().path.is_empty());
            let sel = crate::vista::has_selection(ui);
            if !key(ui, rpc, &text, has("ctrl"), has("shift"), has("alt"), editor, sel) {
                ui.set_status_text(format!("ningún atajo de extensión para {rest}").into());
            }
        }
        // hover:src/a.md → el ratón sobre esa fila del explorador.
        "hover" => explorer_hover(ui, rest),
        // xmenu:0:src/a.md → la entrada 0 del menú del explorador sobre ese archivo.
        "xmenu" => {
            let (n, p) = rest.split_once(':').unwrap_or((rest, ""));
            tree_action(ui, rpc, &format!("vsc-menu:{n}"), p);
        }
        // emenu:0 → la entrada 0 del menú del clic derecho del editor.
        "emenu" => {
            editor_changed(ui);
            run_command(ui, rpc, &format!("vsc-menu:{rest}"));
        }
        // title:0 → el botón 0 de la barra del editor.
        "title" => {
            run_command(ui, rpc, &format!("vsc-title:{rest}"));
        }
        // tasks → «Ejecutar tarea» (abre la paleta con las tareas).
        "tasks" => request_tasks(ui, rpc),
        // task:<etiqueta> → lanza esa tarea (antes hace falta «tasks»).
        "task" => {
            let i = ST.with(|s| s.borrow().tasks.iter().position(|t| t.label == rest));
            match i {
                Some(i) => {
                    ui.set_palette_visible(false);
                    run_task(ui, rpc, i);
                }
                None => ui.set_status_text(format!("no hay tarea «{rest}» (¿falta contrib:tasks?)").into()),
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(path: &str, lang: &str) -> Ctx {
        Ctx { editor_focus: true, path: path.into(), lang: lang.into(), ..Default::default() }
    }

    #[test]
    fn condiciones_when() {
        let md = ctx("docs/README.md", "markdown");
        let ok = |w: &str, c: &Ctx| eval(&parse_when(w).unwrap().unwrap(), c);
        assert!(ok("editorTextFocus", &md));
        assert!(ok("editorLangId == markdown", &md));
        assert!(ok("editorLangId == 'markdown'", &md));
        assert!(ok("resourceExtname == .md", &md));
        assert!(!ok("resourceExtname != .md", &md));
        assert!(ok("!editorHasSelection && editorTextFocus", &md));
        assert!(ok("editorLangId == rust || resourceExtname == .md", &md));
        assert!(!ok("editorLangId == rust || (resourceExtname == .md && editorReadonly)", &md));
        assert!(ok("!(editorLangId == rust)", &md));
        assert!(ok("isLinux && !isWindows", &md));
        assert!(ok("resourceFilename == README.md", &md));
        assert!(ok("editorHasSelection == false", &md));
        assert!(ok("true", &md) && !ok("false", &md));
        let dir = Ctx { path: "src".into(), is_folder: true, explorer: true, ..Default::default() };
        assert!(ok("explorerResourceIsFolder && filesExplorerFocus", &dir));
        assert!(!ok("editorTextFocus", &dir));
        assert_eq!(parse_when("").unwrap(), None);
        assert_eq!(parse_when("  ").unwrap(), None);
        // Lo que no se entiende: error (el atajo o la entrada no se activan).
        assert!(parse_when("config.foo.bar").is_err());
        assert!(parse_when("resourceExtname =~ /md/").is_err());
        assert!(parse_when("editorLangId in supportedLangs").is_err());
        assert!(parse_when("editorLangId ==").is_err());
        assert!(parse_when("(editorTextFocus").is_err());
        assert!(parse_when("view == foo").is_err());
        assert!(!active(&parse_when("raro"), &md), "no entendida: nunca vale");
        assert!(active(&parse_when(""), &md), "sin when: siempre vale");
        // .gitignore no tiene extensión (como en Node).
        assert!(!ok("resourceExtname", &ctx(".gitignore", "ignore")));
    }

    #[test]
    fn teclas() {
        assert_eq!(norm_key("Ctrl+Shift+Alt+K").unwrap(), "ctrl+alt+shift+k");
        assert_eq!(norm_key("shift+ctrl+/").unwrap(), "ctrl+shift+/");
        assert_eq!(norm_key("ctrl++").unwrap(), "ctrl++");
        assert_eq!(norm_key("f5").unwrap(), "f5");
        assert_eq!(norm_key("shift+F12").unwrap(), "shift+f12");
        assert_eq!(norm_key("alt+enter").unwrap(), "alt+enter");
        assert!(norm_key("ctrl+k ctrl+c").unwrap_err().contains("dos pulsaciones"));
        assert!(norm_key("cmd+k").is_err());
        assert!(norm_key("ctrl+numpad_add").is_err());
        assert!(norm_key("shift+a").is_err(), "sin Ctrl/Alt se dejaría de escribir");
        assert!(norm_key("escape").is_err());
        assert!(norm_key("ctrl+f13").is_err());
        // Los del IDE ganan.
        assert!(ide_conflict("ctrl+s").is_some_and(|m| m.contains("gana el del IDE")));
        assert!(ide_conflict("ctrl+v").is_some());
        assert!(ide_conflict("ctrl+alt+shift+9").is_none());
    }

    fn sample() -> Value {
        json!({
            "keybindings": [
                {"ext": "acme.demo", "key": "ctrl+alt+h", "command": "demo.saludar", "when": "editorTextFocus && editorLangId == markdown"},
                {"ext": "acme.demo", "key": "ctrl+s", "command": "demo.guardar"},
                {"ext": "acme.demo", "key": "ctrl+alt+j", "command": "demo.raro", "when": "config.demo.on"},
                {"ext": "acme.demo", "key": "ctrl+k ctrl+d", "command": "demo.doble"},
                {"ext": "otra.ext", "key": "ctrl+alt+h", "command": "otra.cmd", "when": "editorLangId == rust", "args": {"x": 1}}
            ],
            "menus": [
                {"ext": "acme.demo", "menu": "editor/context", "command": "demo.b", "title": "B", "group": "z_grupo"},
                {"ext": "acme.demo", "menu": "editor/context", "command": "demo.a", "title": "A", "group": "navigation@2", "when": "resourceExtname == .md"},
                {"ext": "acme.demo", "menu": "editor/context", "command": "demo.c", "title": "C", "group": "navigation@1"},
                {"ext": "acme.demo", "menu": "explorer/context", "command": "demo.dir", "title": "Carpeta", "when": "explorerResourceIsFolder"},
                {"ext": "acme.demo", "menu": "editor/title", "command": "demo.t", "title": "T", "when": "resourceLangId =~ /x/"}
            ],
            "languages": [{"id": "demo", "extensions": [".DM"]}],
            "walkthroughs": [{"ext": "acme.demo", "id": "w", "title": "Empezar", "description": "Hola [abrir](command:demo.abrir) ya",
                "steps": [{"id": "1", "title": "Paso uno", "description": "Pulsa **aquí**", "markdown": "# Uno"}]}],
            "task_defs": [{"ext": "acme.demo", "type": "demo-task"}],
            "snippets": [{"ext": "acme.demo", "language": "markdown", "name": "T", "prefix": "tbl", "body": "|$1|"}]
        })
    }

    #[test]
    fn menus_y_orden() {
        let (d, snips) = Data::from_json(&sample());
        assert_eq!(snips.len(), 1);
        let md = ctx("a.md", "markdown");
        let titles = |v: Vec<usize>| v.iter().map(|i| d.menus[*i].title.clone()).collect::<Vec<_>>();
        assert_eq!(titles(filter_menus(&d.menus, "editor/context", &md)), ["C", "A", "B"], "navigation@1, navigation@2, otro grupo");
        assert_eq!(titles(filter_menus(&d.menus, "editor/context", &ctx("a.rs", "rust"))), ["C", "B"]);
        assert!(filter_menus(&d.menus, "editor/title", &md).is_empty(), "when no entendido: no sale");
        let dir = Ctx { path: "src".into(), is_folder: true, explorer: true, ..Default::default() };
        assert_eq!(titles(filter_menus(&d.menus, "explorer/context", &dir)), ["Carpeta"]);
        assert!(filter_menus(&d.menus, "explorer/context", &Ctx { path: "a.md".into(), explorer: true, ..Default::default() }).is_empty());
        // Atajos: el mismo acorde para dos extensiones, cada una con su when.
        assert_eq!(d.by_chord.get("ctrl+alt+h").map(|v| v.len()), Some(2));
        assert!(d.kbs[3].chord.is_err());
    }

    #[test]
    fn ficha_con_conflictos_y_guias() {
        let (d, _) = Data::from_json(&sample());
        let md = detail_for(&d, "acme.demo");
        assert!(md.contains("## Atajos de teclado"), "{md}");
        assert!(md.contains("Ctrl+Alt+H\u{60} → demo.saludar (cuando editorTextFocus && editorLangId == markdown) — ✓ activo"), "{md}");
        assert!(md.contains("demo.guardar — ⚠ conflicto: el IDE ya usa Ctrl+S"), "{md}");
        assert!(md.contains("demo.raro (cuando config.demo.on) — ✗ no se activa: la condición no se entiende"), "{md}");
        assert!(md.contains("demo.doble — ✗ no se activa: es una secuencia"), "{md}");
        assert!(md.contains("- menú del editor: A (cuando resourceExtname == .md)"), "{md}");
        assert!(md.contains("barra del editor: T — ✗ no sale"), "{md}");
        assert!(md.contains("## Tipos de tarea\n\ndemo-task"), "{md}");
        assert!(md.contains("### Empezar\n\nHola [abrir] ya"), "los enlaces command: pierden el destino: {md}");
        assert!(md.contains("**1. Paso uno**\n\nPulsa **aquí**\n\n# Uno"), "{md}");
        assert!(!md.contains("otra.cmd"), "sólo lo de esta extensión");
        assert_eq!(detail_for(&d, "nadie.nada"), "");
    }

    #[test]
    fn lenguajes_y_uri() {
        assert_eq!(builtin_lang("main.rs"), "rust");
        assert_eq!(builtin_lang("app.tsx"), "typescriptreact");
        assert_eq!(builtin_lang("dockerfile"), "dockerfile");
        assert_eq!(builtin_lang("notas"), "plaintext");
        assert_eq!(builtin_lang(".gitignore"), "ignore");
        assert_eq!(builtin_lang("x.raro"), "raro");
        let (d, _) = Data::from_json(&sample());
        ST.with(|s| s.borrow_mut().data = d);
        assert_eq!(lang_id("src/a.dm"), "demo", "lenguaje declarado por una extensión");
        assert_eq!(lang_id("src/a.md"), "markdown");
        ST.with(|s| s.borrow_mut().data = Data::default());
        let u = file_uri("/home/u/mi proyecto/ñ.md");
        assert_eq!(u["$mid"], 1);
        assert_eq!(u["fsPath"], "/home/u/mi proyecto/ñ.md");
        assert_eq!(u["external"], "file:///home/u/mi%20proyecto/%C3%B1.md");
        assert_eq!(group_key("navigation@3"), (0u8, String::from("navigation"), 3i64));
        assert_eq!(strip_command_links("a [x](command:y) b [c](https://d)"), "a [x] b [c](https://d)");
    }
}
