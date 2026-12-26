//! Lado UI del LSP: colores semánticos, errores, información, definición y
//! completado. Las peticiones salen con un temporizador tras dejar de teclear
//! (nada de trabajo por tecla) y las respuestas viejas se descartan por `gen`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::editor::{self, Diag, ED};
use crate::highlight::Kind;
use crate::{CompletionRow, DiagMark, JUMP, MainWindow, PARKED, ProblemRow, Rpc, caret_doc, highlight_now, open_file, s, select_doc_range};

#[derive(Default)]
struct Completion {
    items: Vec<Value>,
    /// Índices de `items` que pasan el filtro, en orden.
    shown: Vec<usize>,
    incomplete: bool,
    /// Byte donde empieza la palabra que se completa.
    word_start: usize,
    /// Dónde debería estar el cursor (si se mueve a otro sitio, se cierra).
    caret: usize,
    open: bool,
}

thread_local! {
    static TIMER: slint::Timer = slint::Timer::default();
    static STATUS_TIMER: slint::Timer = slint::Timer::default();
    static RPC: RefCell<Option<Rpc>> = const { RefCell::new(None) };
    static UI: RefCell<Option<slint::Weak<MainWindow>>> = const { RefCell::new(None) };
    static PROBLEMS: RefCell<BTreeMap<String, Vec<Diag>>> = RefCell::new(BTreeMap::new());
    static PROBLEM_ROWS: RefCell<Vec<Option<(String, usize, usize)>>> = const { RefCell::new(Vec::new()) };
    static COMP: RefCell<Completion> = RefCell::new(Completion::default());
    static MOUSE_TIMER: slint::Timer = slint::Timer::default();
    /// Última línea/columna del ratón sobre el editor.
    static MOUSE_POS: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((-1, 0)) };
    /// Última posición del ratón dentro del editor (para el menú del clic derecho).
    static LAST_IN: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((-1, 0)) };
    /// Palabra bajo el ratón: (línea, primera columna, columna tras la última, offset en el documento).
    static MOUSE_WORD: std::cell::Cell<Option<(i32, i32, i32, usize)>> = const { std::cell::Cell::new(None) };
    /// Errores/avisos bajo el ratón (texto ya formateado): van encima del hover del símbolo.
    static MOUSE_DIAG: RefCell<String> = const { RefCell::new(String::new()) };
    /// Dónde estaba el cursor al pulsar F2.
    static RENAME_AT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn init(ui: &MainWindow, rpc: &Rpc) {
    RPC.with(|r| *r.borrow_mut() = Some(rpc.clone()));
    UI.with(|u| *u.borrow_mut() = Some(ui.as_weak()));
}

thread_local! {
    /// Hay extensiones de VS Code con código activas (host real): pueden dar hover, completado y
    /// diagnósticos para cualquier lenguaje, haya o no servidor de lenguaje.
    static VSX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn set_vsx(on: bool) {
    VSX.with(|v| v.set(on));
}

/// ¿Se le pide al orquestador hover/completado/diagnósticos para este archivo?
pub fn wants_lsp(path: &str) -> bool {
    has_lsp(path) || (VSX.with(|v| v.get()) && !path.is_empty())
}

/// ¿Hay servidor de lenguaje posible para esta ruta? (mismas extensiones que el core)
pub fn has_lsp(path: &str) -> bool {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    matches!(
        ext.as_str(),
        "rs" | "go" | "py" | "pyi" | "pyw" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "c" | "h" | "cc" | "cpp"
            | "cxx" | "hpp" | "hh" | "json" | "jsonc" | "toml" | "sh" | "bash" | "php" | "phtml"
    )
}

/// Pide tokens y diagnósticos dentro de `ms` (se reinicia con cada tecla).
pub fn schedule(ms: u64) {
    TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(ms), request_tokens);
    });
}

fn request_tokens() {
    let Some(rpc) = RPC.with(|r| r.borrow().clone()) else { return };
    let (path, rev) = ED.with(|e| {
        let ed = e.borrow();
        (ed.path.clone(), ed.rev)
    });
    if crate::sqlassist::handles(&path) {
        return lint_sql(&path);
    }
    if path.is_empty() || !wants_lsp(&path) {
        return;
    }
    rpc.call("doc.lsp", json!({ "method": "tokens", "path": path, "gen": rev }));
}

/// SQL/Redis: el linter es local (sqlassist), sin servidor de lenguaje.
fn lint_sql(path: &str) {
    let Some(ui) = UI.with(|u| u.borrow().as_ref().and_then(|w| w.upgrade())) else { return };
    let text = ED.with(|e| e.borrow().text.clone());
    let d = crate::sqlassist::dialect_for(path);
    let diags: Vec<Diag> = crate::sqlassist::lint(&text, d)
        .into_iter()
        .map(|x| Diag {
            start: x.a.min(text.len()),
            end: x.b.min(text.len()).max(x.a.min(text.len())),
            line: text[..x.a.min(text.len())].matches('\n').count(),
            severity: x.severity,
            message: x.message,
            source: "sql".into(),
        })
        .collect();
    ED.with(|e| e.borrow_mut().diags = diags.clone());
    set_problems(&ui, path, diags);
    set_marks(&ui);
}

/// Lo que vino del caché se muestra al momento y se pide otra vez al servidor
/// (`fresh`) para corregirlo si cambió.
fn refresh_cached(params: &Value, res: &Value) {
    if res["cached"].as_bool() != Some(true) || params["fresh"].as_bool() == Some(true) {
        return;
    }
    if let Some(rpc) = RPC.with(|r| r.borrow().clone()) {
        let mut p = params.clone();
        p["fresh"] = json!(true);
        rpc.call("doc.lsp", p);
    }
}

/// Edición local en [i, i+d) → `ins` bytes: se mueven tokens y diagnósticos.
pub fn shift(ed: &mut editor::Editor, i: usize, d: usize, ins: usize) {
    ed.rev += 1;
    let mv = |x: usize| if x >= i + d { x + ins - d } else if x > i { i } else { x };
    // El final no se estira con lo que se escribe justo detrás del nombre.
    let mv_end = |x: usize| if x > i + d { x + ins - d } else if x > i { i } else { x };
    // Los tokens tocados por la edición se quitan hasta la próxima respuesta.
    ed.sem.retain(|(a, b, _)| *b <= i || *a >= i + d);
    for t in ed.sem.iter_mut() {
        t.0 = mv(t.0);
        t.1 = mv_end(t.1);
    }
    ed.sem.retain(|(a, b, _)| a < b);
    for dg in ed.diags.iter_mut() {
        dg.start = mv(dg.start);
        dg.end = mv(dg.end).max(dg.start);
    }
}

/// Tras una edición local: cierra la info, filtra o lanza el completado.
pub fn after_edit(ui: &MainWindow, rpc: &Rpc, ins: &str, deleted: usize) {
    ui.set_hover_text("".into());
    schedule(450);
    let (path, text) = ED.with(|e| {
        let ed = e.borrow();
        (ed.path.clone(), ed.text.clone())
    });
    // Sin servidor de lenguaje: sólo los fragmentos de VS Code, si los hay para este lenguaje.
    let snippets_only = !wants_lsp(&path) && !crate::sqlassist::handles(&path);
    if snippets_only && !crate::snippets::has_for(&path) {
        return;
    }
    let caret = caret_doc(ui);
    let ws = word_start(&text, caret);
    let prefix_len = caret - ws;
    let open = COMP.with(|c| c.borrow().open);
    let one = ins.chars().count() == 1 && deleted == 0;
    let ch = ins.chars().next().unwrap_or(' ');
    if open {
        if ins.is_empty() && deleted > 0 && prefix_len == 0 {
            return close_completion(ui);
        }
        if !ins.is_empty() && !ins.chars().all(is_ident) {
            close_completion(ui);
        } else {
            COMP.with(|c| c.borrow_mut().caret = caret);
            let incomplete = COMP.with(|c| c.borrow().incomplete);
            if incomplete {
                return request_completion(ui, rpc);
            }
            return filter_completion(ui);
        }
    }
    if !one {
        return;
    }
    let before = &text[..caret.min(text.len())];
    let trigger = !snippets_only && (ch == '.' || before.ends_with("::") || before.ends_with("->"));
    if trigger || (is_ident(ch) && prefix_len == 2) {
        request_completion(ui, rpc);
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_start(text: &str, caret: usize) -> usize {
    let caret = caret.min(text.len());
    text[..caret].char_indices().rev().take_while(|(_, c)| is_ident(*c)).last().map(|(i, _)| i).unwrap_or(caret)
}

/// Abre el completado con `items` (del servidor) y los snippets de las extensiones delante.
fn show_completion(ui: &MainWindow, path: &str, items: Vec<Value>, incomplete: bool) {
    let mut all = crate::ext::snippet_items(path);
    all.extend(crate::snippets::items(ui, path)); // los de las extensiones de VS Code
    all.extend(items);
    if all.is_empty() {
        return close_completion(ui);
    }
    COMP.with(|c| {
        let mut c = c.borrow_mut();
        c.items = all;
        c.incomplete = incomplete;
        c.open = true;
        c.caret = caret_doc(ui);
    });
    ui.set_completion_index(0);
    filter_completion(ui);
}

fn request_completion(ui: &MainWindow, rpc: &Rpc) {
    let path = ED.with(|e| e.borrow().path.clone());
    if path.is_empty() || !ED.with(|e| e.borrow().write) {
        return;
    }
    if crate::sqlassist::handles(&path) {
        let text = ED.with(|e| e.borrow().text.clone());
        let items = crate::sqlassist::complete(&text, caret_doc(ui), crate::sqlassist::dialect_for(&path));
        return show_completion(ui, &path, items, false);
    }
    // Sin servidor de lenguaje ni extensiones: sólo los snippets.
    if !wants_lsp(&path) {
        return show_completion(ui, &path, Vec::new(), false);
    }
    let offset = caret_doc(ui);
    rpc.call("doc.lsp", json!({ "method": "completion", "path": path, "offset": offset }));
}

pub fn close_completion(ui: &MainWindow) {
    COMP.with(|c| *c.borrow_mut() = Completion::default());
    ui.set_completions(ModelRc::new(VecModel::<CompletionRow>::default()));
    ui.set_completion_index(0);
}

fn filter_completion(ui: &MainWindow) {
    let (text, caret) = (ED.with(|e| e.borrow().text.clone()), caret_doc(ui));
    let rows = COMP.with(|c| {
        let mut c = c.borrow_mut();
        let ws = word_start(&text, caret);
        c.word_start = ws;
        let prefix = text[ws..caret.min(text.len())].to_lowercase();
        let mut first = Vec::new();
        let mut rest = Vec::new();
        for (i, it) in c.items.iter().enumerate() {
            let f = it["filter"].as_str().or(it["label"].as_str()).unwrap_or("").to_lowercase();
            if prefix.is_empty() || f.starts_with(&prefix) {
                first.push(i);
            } else if subseq(&f, &prefix) {
                rest.push(i);
            }
        }
        first.extend(rest);
        first.truncate(200);
        c.shown = first;
        c.open = !c.shown.is_empty();
        c.shown
            .iter()
            .map(|&i| {
                let it = &c.items[i];
                CompletionRow { label: s(it, "label"), detail: s(it, "detail"), kind: s(it, "kind") }
            })
            .collect::<Vec<_>>()
    });
    if rows.is_empty() {
        return close_completion(ui);
    }
    let idx = ui.get_completion_index().clamp(0, rows.len() as i32 - 1);
    ui.set_completions(ModelRc::new(VecModel::from(rows)));
    ui.set_completion_index(idx);
}

fn subseq(hay: &str, needle: &str) -> bool {
    let mut it = hay.chars();
    needle.chars().all(|n| it.any(|h| h == n))
}

/// Enter/Tab/clic en una sugerencia.
pub fn accept(ui: &MainWindow, rpc: &Rpc, row: i32) {
    let item = COMP.with(|c| {
        let c = c.borrow();
        c.shown.get(row.max(0) as usize).and_then(|&i| c.items.get(i)).cloned()
    });
    close_completion(ui);
    let Some(item) = item else { return };
    let caret = caret_doc(ui);
    let (new_doc, at) = ED.with(|e| {
        let ed = e.borrow();
        let text = &ed.text;
        let ws = word_start(text, caret);
        // El rango del servidor es del texto de la petición: el final se estira hasta el cursor.
        let a = item["start"].as_u64().map(|a| a as usize).filter(|a| *a <= caret).unwrap_or(ws);
        let b = caret.max(item["end"].as_u64().map(|b| b as usize).unwrap_or(caret)).min(text.len());
        let ins = item["insert"].as_str().unwrap_or_default();
        let mut t = text.clone();
        if !t.is_char_boundary(a) || !t.is_char_boundary(b) {
            return (None, 0);
        }
        t.replace_range(a..b, ins);
        // Fragmentos: el cursor va a su primer marcador, no al final.
        let c = item["cursor"].as_u64().map(|c| c as usize).filter(|c| *c <= ins.len() && ins.is_char_boundary(*c)).unwrap_or(ins.len());
        (Some(t), a + c)
    });
    let Some(new_doc) = new_doc else { return };
    let view = editor::render(&new_doc);
    crate::local_edit(ui, rpc, &view);
    // Con ${1:texto}, ese texto queda seleccionado (se sustituye al escribir).
    let sel = item["sel_len"].as_u64().unwrap_or(0) as usize;
    if sel > 0 {
        select_doc_range(ui, at, sel);
    } else {
        let vc = ED.with(|e| editor::doc_to_view(&e.borrow().text, at));
        crate::vista::set_cursor(ui, vc);
    }
    close_completion(ui);
}

/// El cursor se movió (flechas, clic): fuera las ventanitas que ya no aplican.
pub fn cursor_moved(ui: &MainWindow) {
    let caret = caret_doc(ui);
    // Ctrl+clic: el clic movió el cursor a la palabra que hay bajo el ratón.
    if ui.get_ctrl_held() {
        let (line, col) = MOUSE_POS.with(|m| m.get());
        if let (Some((_, _, off)), Some(rpc)) = (word_at(line, col), RPC.with(|r| r.borrow().clone())) {
            let (a, b) = ED.with(|e| {
                let t = &e.borrow().text;
                let a = word_start(t, off);
                (a, off + t[off..].chars().take_while(|c| is_ident(*c)).map(char::len_utf8).sum::<usize>())
            });
            if caret >= a && caret <= b {
                ctrl_click(ui, &rpc, line, col);
            }
        }
    }
    let (open, expected) = COMP.with(|c| (c.borrow().open, c.borrow().caret));
    if open && caret != expected {
        close_completion(ui);
    }
}

/// Otra pestaña delante: sus marcas, y tokens si aún no tiene.
pub fn editor_shown(ui: &MainWindow) {
    close_completion(ui);
    ui.set_hover_text("".into());
    // El aviso de lenguaje era de la pestaña anterior (p. ej. «clangd» en un .txt): fuera.
    STATUS_TIMER.with(|t| t.stop());
    ui.set_lsp_status("".into());
    set_marks(ui);
    let (path, empty) = ED.with(|e| (e.borrow().path.clone(), e.borrow().sem.is_empty()));
    if has_lsp(&path) || crate::sqlassist::handles(&path) {
        schedule(if empty { 60 } else { 300 });
    }
}

// ---------------------------------------------------------------- respuestas

/// Kind de un token semántico (None = se queda el color de Tree-sitter).
pub fn sem_kind(ty: &str, mods: &str, name: &str) -> Option<Kind> {
    let has = |m: &str| mods.split(',').any(|x| x == m);
    let caps = name.len() > 1 && name.chars().all(|c| c.is_uppercase() || c.is_ascii_digit() || c == '_') && name.chars().any(char::is_alphabetic);
    Some(match ty {
        "class" | "struct" | "enum" | "interface" | "type" | "typeParameter" | "builtinType" | "typeAlias" | "union"
        | "namespace" | "module" | "selfTypeKeyword" | "trait" => Kind::Type,
        "function" | "method" | "builtinFunction" | "magicFunction" => Kind::Func,
        "macro" | "decorator" | "attribute" | "derive" | "attributeBracket" => Kind::Macro,
        "enumMember" | "constant" | "constParameter" => Kind::Const,
        "selfKeyword" | "selfParameter" | "clsParameter" => Kind::Keyword,
        "variable" | "parameter" | "property" | "field" => {
            if has("constant") || ((has("readonly") || has("static")) && caps) || (ty == "variable" && caps) {
                Kind::Const
            } else {
                Kind::Var
            }
        }
        _ => return None,
    })
}

fn parse_diags(v: &Value) -> Vec<Diag> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|d| Diag {
            start: d["start"].as_u64().unwrap_or(0) as usize,
            end: d["end"].as_u64().unwrap_or(0) as usize,
            line: d["line"].as_u64().unwrap_or(0) as usize,
            severity: d["severity"].as_u64().unwrap_or(1) as i32,
            message: d["message"].as_str().unwrap_or("").to_string(),
            source: d["source"].as_str().unwrap_or("").to_string(),
        })
        .collect()
}

pub fn on_result(ui: &MainWindow, rpc: &Rpc, params: &Value, res: &Value) {
    let path = s(params, "path").to_string();
    match params["method"].as_str().unwrap_or_default() {
        "tokens" => {
            // El servidor respondió: ya lo hay (p. ej. se instaló después).
            NO_SERVER.with(|n| n.borrow_mut().remove(&path));
            let rev = params["gen"].as_u64().unwrap_or(0);
            let diags = parse_diags(&res["diagnostics"]);
            let build = |text: &str| -> Vec<(usize, usize, Kind)> {
                let mut v: Vec<(usize, usize, Kind)> = res["tokens"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| {
                        let a = t[0].as_u64()? as usize;
                        let b = t[1].as_u64()? as usize;
                        let name = text.get(a..b)?;
                        sem_kind(t[2].as_str()?, t[3].as_str().unwrap_or(""), name).map(|k| (a, b, k))
                    })
                    .collect();
                v.sort_by_key(|t| t.0);
                v
            };
            let mine = ED.with(|e| {
                let mut ed = e.borrow_mut();
                if ed.path != path {
                    return false;
                }
                if ed.rev == rev {
                    ed.sem = build(&ed.text);
                    ed.diags = diags.clone();
                }
                true
            });
            if !mine {
                PARKED.with(|m| {
                    if let Some(ed) = m.borrow_mut().get_mut(&path).filter(|ed| ed.rev == rev) {
                        ed.sem = build(&ed.text);
                        ed.diags = diags.clone();
                    }
                });
            }
            set_problems(ui, &path, diags);
            if mine {
                highlight_now(ui);
                set_marks(ui);
            }
            refresh_cached(params, res);
        }
        // Todos los errores del proyecto (al entrar en una sala o abrir un proyecto).
        "all_diagnostics" => {
            for (path, items) in res["diagnostics"].as_object().into_iter().flatten() {
                on_diagnostics(ui, &json!({ "path": path, "items": items }));
            }
        }
        "hover" => {
            let t = s(res, "text").to_string();
            refresh_cached(params, res);
            // La respuesta fresca vacía no borra lo que enseñó el caché.
            if t.is_empty() && params["fresh"].as_bool() == Some(true) {
                return;
            }
            match params["mouse_line"].as_i64() {
                // Del ratón: sólo si sigue encima de esa palabra.
                Some(l) => {
                    let still = MOUSE_WORD.with(|m| m.get()).is_some_and(|w| w.0 as i64 == l && w.3 as u64 == params["offset"].as_u64().unwrap_or(0));
                    if !still || t.is_empty() {
                        return;
                    }
                    let diag = MOUSE_DIAG.with(|d| d.borrow().clone());
                    let t = if diag.is_empty() { t } else { format!("{diag}\n\n───\n\n{t}") };
                    ui.set_hover_line(l as i32);
                    ui.set_hover_col(params["mouse_col"].as_i64().unwrap_or(0) as i32);
                    ui.set_hover_text(t.into());
                    return;
                }
                None => {
                    if t.is_empty() {
                        ui.set_status_text("Sin información para esto".into());
                    }
                    ui.set_hover_line(-1);
                }
            }
            ui.set_hover_text(t.into());
        }
        "definition" => {
            if res["found"] != true {
                ui.set_status_text("No se encontró la definición".into());
            } else if let Some(p) = res["external"].as_str() {
                ui.set_status_text(format!("Definido fuera del proyecto: {p}:{}", res["line"].as_u64().unwrap_or(0) + 1).into());
            } else {
                let target = s(res, "path").to_string();
                let a = res["start"].as_u64().unwrap_or(0) as usize;
                let b = res["end"].as_u64().unwrap_or(0) as usize;
                goto(ui, rpc, &target, a, b.saturating_sub(a));
            }
        }
        "rename" | "format" => {
            let (files, edits) = (res["files"].as_u64().unwrap_or(0), res["edits"].as_u64().unwrap_or(0));
            let msg = match (params["method"].as_str(), edits) {
                (Some("format"), 0) => "El archivo ya estaba bien formateado".to_string(),
                (Some("format"), _) => "Formateado".to_string(),
                (_, 0) => "No había nada que renombrar".to_string(),
                _ => format!("Renombrado: {edits} cambios en {files} archivo{}", if files == 1 { "" } else { "s" }),
            };
            ui.set_status_text(msg.into());
        }
        "completion" => {
            if ED.with(|e| e.borrow().path != path) {
                return;
            }
            let items = res["items"].as_array().cloned().unwrap_or_default();
            show_completion(ui, &path, items, res["incomplete"].as_bool().unwrap_or(false));
        }
        _ => {}
    }
}

pub fn on_error(ui: &MainWindow, params: &Value, text: &str) {
    let method = params["method"].as_str().unwrap_or_default();
    if text.contains("servidor de lenguaje") && !text.contains("sala") {
        let cur = ED.with(|e| e.borrow().path.clone());
        let path = params["path"].as_str().map(str::to_string).unwrap_or_else(|| cur.clone());
        NO_SERVER.with(|n| n.borrow_mut().insert(path.clone(), text.to_string()));
        // F2 antes de saberlo: el cuadro se cierra y se dice por qué.
        if path == cur && ui.get_rename_visible() {
            ui.set_rename_visible(false);
            ui.set_status_text(no_server_msg("Renombrar símbolo", text).into());
            return;
        }
        let label = match method {
            "rename" => "Renombrar símbolo",
            "definition" => "Ir a la definición",
            "format" => "Formatear",
            // hover, tokens, etc.: sin servidor no hay nada que avisar en la barra
            _ => "",
        };
        if !label.is_empty() {
            ui.set_status_text(no_server_msg(label, text).into());
            return;
        }
        if method != "tokens" {
            return;
        }
    }
    match method {
        // Sin servidor o sin sala: se avisa en la barra, sin molestar.
        "tokens" => {
            let path = ED.with(|e| e.borrow().path.clone());
            ui.set_lsp_status(tokens_note_for(&path, text).into());
            if text.contains("servidor de lenguaje") {
                NO_SERVER.with(|n| n.borrow_mut().insert(path, text.to_string()));
            }
        }
        "completion" => close_completion(ui),
        "all_diagnostics" => {}
        _ => ui.set_status_text(text.into()),
    }
}

/// Aviso de la barra cuando el servidor de lenguaje no puede con el archivo. Nada si es que no
/// hay sala, o si el archivo no es de ningún lenguaje (texto plano, .txt…): eso no es un problema.
pub fn tokens_note(err: &str) -> &str {
    if err.contains("sala") || err.contains("no tiene servidor de lenguaje") {
        ""
    } else {
        err
    }
}

/// Como tokens_note, pero sabiendo el archivo: los que lleva el asistente de SQL interno (SQL,
/// MongoDB, Redis) no tienen servidor de lenguaje externo, pero sí ayuda (errores, autocompletado):
/// se dice eso en vez de nada.
pub fn tokens_note_for(path: &str, err: &str) -> String {
    if err.contains("no tiene servidor de lenguaje") && crate::sqlassist::handles(path) {
        let p = path.to_ascii_lowercase();
        let lang = if crate::sqlassist::is_mongo_file(&p) {
            "MongoDB"
        } else if p.ends_with(".redis") {
            "Redis"
        } else {
            "SQL"
        };
        return format!("{lang} · asistente de ColabIDE");
    }
    tokens_note(err).to_string()
}

/// Abre `path` y selecciona [off, off+len).
pub fn goto(ui: &MainWindow, rpc: &Rpc, path: &str, off: usize, len: usize) {
    if ED.with(|e| e.borrow().path == path) {
        select_doc_range(ui, off, len);
        return;
    }
    JUMP.with(|j| *j.borrow_mut() = Some((path.to_string(), off, len)));
    open_file(ui, rpc, path);
    if ED.with(|e| e.borrow().path == path) {
        if let Some((_, off, len)) = JUMP.with(|j| j.borrow_mut().take()) {
            select_doc_range(ui, off, len);
        }
    }
}

pub fn on_diagnostics(ui: &MainWindow, p: &Value) {
    let path = s(p, "path").to_string();
    let diags = parse_diags(&p["items"]);
    let mine = ED.with(|e| {
        let mut ed = e.borrow_mut();
        if ed.path == path {
            ed.diags = diags.clone();
            return true;
        }
        false
    });
    if !mine {
        PARKED.with(|m| {
            if let Some(ed) = m.borrow_mut().get_mut(&path) {
                ed.diags = diags.clone();
            }
        });
    }
    set_problems(ui, &path, diags);
    if mine {
        set_marks(ui);
    }
}

pub fn on_progress(ui: &MainWindow, p: &Value) {
    let msg = s(p, "message").to_string();
    let done = p["done"].as_bool().unwrap_or(false);
    ui.set_lsp_status(msg.into());
    if done {
        // Terminó de indexar: los colores semánticos ya están completos.
        schedule(100);
        let weak = UI.with(|u| u.borrow().clone());
        STATUS_TIMER.with(|t| {
            t.start(slint::TimerMode::SingleShot, Duration::from_secs(6), move || {
                if let Some(ui) = weak.as_ref().and_then(|w| w.upgrade()) {
                    ui.set_lsp_status("".into());
                }
            })
        });
    } else {
        STATUS_TIMER.with(|t| t.stop());
    }
}

pub fn on_status(ui: &MainWindow, res: &Value) {
    let name = |k: &str| match k {
        "rust" => "Rust",
        "python" => "Python",
        "go" => "Go",
        "typescript" => "JS/TS",
        "c" => "C/C++",
        "json" => "JSON",
        "toml" => "TOML",
        _ => "Bash",
    };
    let mut lines = Vec::new();
    for k in ["rust", "python", "go", "typescript", "c", "json", "toml", "bash"] {
        let v = &res[k];
        let line = match v["state"].as_str().unwrap_or("") {
            "running" => format!("● {}: en marcha ({})", name(k), s(v, "origin")),
            "available" => format!("○ {}: disponible ({})", name(k), s(v, "origin")),
            "failed" => format!("⨯ {}: {}", name(k), s(v, "error")),
            _ => format!("· {}: {}", name(k), s(v, "error").replace("no hay servidor de lenguaje para ", "no hay; ")),
        };
        lines.push(line);
    }
    ui.set_lsp_servers(lines.join("\n").into());
}

// ---------------------------------------------------------------- problemas

fn set_problems(ui: &MainWindow, path: &str, diags: Vec<Diag>) {
    PROBLEMS.with(|p| {
        let mut p = p.borrow_mut();
        if diags.is_empty() {
            p.remove(path);
        } else {
            p.insert(path.to_string(), diags);
        }
    });
    refresh_problems(ui);
}

/// El archivo se cerró: sus problemas se quedan (como en VS Code) salvo que se borre.
pub fn forget(ui: &MainWindow, path: &str) {
    PROBLEMS.with(|p| p.borrow_mut().remove(path));
    refresh_problems(ui);
}

fn refresh_problems(ui: &MainWindow) {
    let mut rows = Vec::new();
    let mut targets = Vec::new();
    let (mut errs, mut warns) = (0, 0);
    PROBLEMS.with(|p| {
        for (path, list) in p.borrow().iter() {
            rows.push(ProblemRow {
                header: true,
                path: path.as_str().into(),
                line: 0,
                col: 0,
                severity: 0,
                message: format!("{}", list.len()).into(),
                source: "".into(),
            });
            targets.push(None);
            for d in list.iter().take(500) {
                match d.severity {
                    1 => errs += 1,
                    2 => warns += 1,
                    _ => {}
                }
                let col = col_of(path, d);
                rows.push(ProblemRow {
                    header: false,
                    path: path.as_str().into(),
                    line: d.line as i32,
                    col: col as i32,
                    severity: d.severity,
                    message: d.message.lines().next().unwrap_or("").into(),
                    source: d.source.as_str().into(),
                });
                targets.push(Some((path.clone(), d.start, d.end - d.start)));
            }
        }
    });
    PROBLEM_ROWS.with(|t| *t.borrow_mut() = targets);
    ui.set_problem_errors(errs);
    ui.set_problem_warnings(warns);
    ui.set_problems(ModelRc::new(VecModel::from(rows)));
}

/// Columna (en caracteres) del diagnóstico, con el texto que tengamos de ese archivo.
fn col_of(path: &str, d: &Diag) -> usize {
    let f = |t: &str| {
        let a = d.start.min(t.len());
        let ls = t[..a].rfind('\n').map(|i| i + 1).unwrap_or(0);
        t.get(ls..a).map(|x| x.chars().count()).unwrap_or(0)
    };
    ED.with(|e| {
        let ed = e.borrow();
        (ed.path == path).then(|| f(&ed.text))
    })
    .or_else(|| PARKED.with(|m| m.borrow().get(path).map(|ed| f(&ed.text))))
    .unwrap_or(0)
}

pub fn open_problem(ui: &MainWindow, rpc: &Rpc, row: i32) {
    let t = PROBLEM_ROWS.with(|t| t.borrow().get(row.max(0) as usize).cloned().flatten());
    if let Some((path, off, len)) = t {
        goto(ui, rpc, &path, off, len);
    }
}

/// Subrayados del editor activo (en coordenadas de la vista).
pub fn set_marks(ui: &MainWindow) {
    let marks = ED.with(|e| {
        let ed = e.borrow();
        let mut spans: Vec<(usize, usize, i32)> = ed
            .diags
            .iter()
            .take(500)
            .map(|d| {
                let a = editor::doc_to_view(&ed.text, d.start.min(ed.text.len()));
                let b = editor::doc_to_view(&ed.text, d.end.min(ed.text.len()));
                // Sólo la primera línea; vacío → un carácter.
                let line_end = ed.view[a..].find('\n').map(|i| a + i).unwrap_or(ed.view.len());
                let b = b.min(line_end);
                (a, if b > a { b } else { (a + 1).min(line_end.max(a)) }, d.severity)
            })
            .collect();
        // positions() recorre el texto una vez: los tramos tienen que ir en orden.
        spans.sort_by_key(|s| (s.0, s.1));
        let pos = editor::positions(&ed.view, &spans.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>());
        pos.into_iter()
            .zip(spans.iter())
            .map(|((line, col, len), s)| DiagMark { line: line as i32, col: col as i32, len: len.max(1) as i32, severity: s.2 })
            .collect::<Vec<_>>()
    });
    ui.set_editor_diags(ModelRc::new(VecModel::from(marks)));
}

// ---------------------------------------------------------------- comandos

thread_local! {
    /// Archivos cuyo servidor de lenguaje no existe o falta (y por qué): F2, ir a la definición
    /// y formatear lo dicen en vez de abrir un cuadro o esperar una respuesta que no llegará.
    static NO_SERVER: std::cell::RefCell<std::collections::HashMap<String, String>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Lo que se dice al pedir `action` sin servidor de lenguaje (`err`: por qué no lo hay).
pub fn no_server_msg(action: &str, err: &str) -> String {
    if let Some(i) = err.find("(instala ") {
        format!("{action} necesita un servidor de lenguaje: {}", err[i + 1..].trim_end_matches(')'))
    } else {
        format!("{action} necesita un servidor de lenguaje y este tipo de archivo no tiene")
    }
}

pub fn command(ui: &MainWindow, rpc: &Rpc, id: &str) {
    let path = ED.with(|e| e.borrow().path.clone());
    let label = match id {
        "rename" => Some("Renombrar símbolo"),
        "definition" => Some("Ir a la definición"),
        "format" => Some("Formatear"),
        _ => None,
    };
    if let Some(label) = label
        && let Some(why) = NO_SERVER.with(|n| n.borrow().get(&path).cloned())
    {
        ui.set_status_text(no_server_msg(label, &why).into());
        return;
    }
    let at = |m: &str| json!({ "method": m, "path": path, "offset": caret_doc(ui) });
    match id {
        "hover" if !path.is_empty() => rpc.call("doc.lsp", at("hover")),
        "definition" if !path.is_empty() => rpc.call("doc.lsp", at("definition")),
        "complete" if !path.is_empty() => request_completion(ui, rpc),
        "completion-close" => close_completion(ui),
        "rename" if !path.is_empty() => {
            if !ED.with(|e| e.borrow().write) {
                ui.set_status_text("sin permiso de escritura".into());
                return;
            }
            let caret = caret_doc(ui);
            let word = ED.with(|e| {
                let ed = e.borrow();
                let a = word_start(&ed.text, caret);
                let b = caret + ed.text[caret.min(ed.text.len())..].chars().take_while(|c| is_ident(*c)).map(char::len_utf8).sum::<usize>();
                ed.text.get(a..b).unwrap_or("").to_string()
            });
            if word.is_empty() {
                ui.set_status_text("pon el cursor sobre un nombre para renombrarlo".into());
                return;
            }
            RENAME_AT.with(|r| r.set(caret));
            ui.set_rename_text(word.into());
            ui.set_rename_visible(true);
        }
        "format" if !path.is_empty() => {
            if !ED.with(|e| e.borrow().write) {
                ui.set_status_text("sin permiso de escritura".into());
                return;
            }
            let tabs = ED.with(|e| e.borrow().text.lines().any(|l| l.starts_with('\t')));
            rpc.call(
                "doc.lsp",
                json!({ "method": "format", "path": path, "tab_size": editor::tab_width(), "insert_spaces": !tabs }),
            );
        }
        "hover-close" => ui.set_hover_text("".into()),
        "problems" => {
            ui.set_show_terminal(true);
            ui.set_bottom_view("problems".into());
        }
        "lsp-status" => rpc.call("lsp.status", json!({})),
        "next-problem" | "prev-problem" if !path.is_empty() => {
            let caret = caret_doc(ui);
            let d = ED.with(|e| {
                let ed = e.borrow();
                let mut v: Vec<&Diag> = ed.diags.iter().collect();
                v.sort_by_key(|d| d.start);
                if id == "next-problem" {
                    v.iter().find(|d| d.start > caret).or(v.first()).map(|d| (*d).clone())
                } else {
                    v.iter().rev().find(|d| d.start < caret).or(v.last()).map(|d| (*d).clone())
                }
            });
            match d {
                Some(d) => {
                    select_doc_range(ui, d.start, 0);
                    let src = if d.source.is_empty() { String::new() } else { format!("  ({})", d.source) };
                    ui.set_hover_text(format!("{}{src}", d.message).into());
                }
                None => ui.set_status_text("Sin problemas en este archivo".into()),
            }
        }
        _ => {}
    }
}

/// Palabra de la vista en (línea, columna): (col inicio, col fin, offset en el documento).
fn word_at(line: i32, col: i32) -> Option<(i32, i32, usize)> {
    if line < 0 || col < 0 {
        return None;
    }
    ED.with(|e| {
        let ed = e.borrow();
        let l = ed.view.split('\n').nth(line as usize)?;
        let chars: Vec<char> = l.chars().collect();
        let c = col as usize;
        if c >= chars.len() || !is_ident(chars[c]) {
            return None;
        }
        let a = (0..=c).rev().take_while(|&i| is_ident(chars[i])).last().unwrap_or(c);
        let b = (c..chars.len()).take_while(|&i| is_ident(chars[i])).last().unwrap_or(c) + 1;
        // offset de la vista: inicio de la línea + bytes hasta la columna
        let line_start: usize = ed.view.split('\n').take(line as usize).map(|x| x.len() + 1).sum();
        let voff = line_start + chars[..c].iter().map(|ch| ch.len_utf8()).sum::<usize>();
        let doc = editor::view_to_doc(&ed.text, voff).0;
        Some((a as i32, b as i32, doc))
    })
}

/// Offset del documento en (línea, columna) de la vista, aunque no haya palabra (fin de línea incluido).
fn doc_off_at(line: i32, col: i32) -> Option<usize> {
    if line < 0 || col < 0 {
        return None;
    }
    ED.with(|e| {
        let ed = e.borrow();
        let l = ed.view.split('\n').nth(line as usize)?;
        let chars: Vec<char> = l.chars().collect();
        let c = (col as usize).min(chars.len());
        let line_start: usize = ed.view.split('\n').take(line as usize).map(|x| x.len() + 1).sum();
        let voff = line_start + chars[..c].iter().map(|ch| ch.len_utf8()).sum::<usize>();
        Some(editor::view_to_doc(&ed.text, voff).0)
    })
}

/// Texto del cartel para los problemas que tocan `off` (error/aviso/info, con su origen).
pub fn diags_text_at(diags: &[editor::Diag], off: usize) -> String {
    let mut hit: Vec<&editor::Diag> = diags.iter().filter(|d| d.start <= off && off < d.end.max(d.start + 1)).collect();
    hit.sort_by_key(|d| d.severity);
    hit.iter()
        .map(|d| {
            let kind = match d.severity {
                1 => "⛔ Error",
                2 => "⚠ Aviso",
                3 => "ℹ Info",
                _ => "💡 Sugerencia",
            };
            let src = if d.source.is_empty() { String::new() } else { format!("  ({})", d.source) };
            format!("{kind}: {}{src}", d.message)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// El ratón se movió sobre el editor (línea/columna de la vista; -1 = fuera).
pub fn mouse_at(ui: &MainWindow, line: i32, col: i32) {
    MOUSE_POS.with(|m| m.set((line, col)));
    if line >= 0 {
        LAST_IN.with(|m| m.set((line, col)));
    }
    let path = ED.with(|e| e.borrow().path.clone());
    let word = word_at(line, col);
    // Si había info del ratón y ya no está sobre esa palabra, se quita.
    if let Some((l, a, b, _)) = MOUSE_WORD.with(|m| m.get()) {
        let same = line == l && col >= a && col < b;
        if !same {
            MOUSE_WORD.with(|m| m.set(None));
            if ui.get_hover_line() >= 0 {
                ui.set_hover_text("".into());
                ui.set_hover_line(-1);
            }
        } else {
            return;
        }
    }
    MOUSE_TIMER.with(|t| t.stop());
    MOUSE_DIAG.with(|d| d.borrow_mut().clear());
    if COMP.with(|c| c.borrow().open) || ui.get_rename_visible() {
        return;
    }
    // ¿Hay un error o aviso subrayado aquí? Se enseña aunque no haya palabra ni servidor de lenguaje.
    let diag = doc_off_at(line, col).map(|off| ED.with(|e| diags_text_at(&e.borrow().diags, off))).unwrap_or_default();
    let lsp_ok = word.is_some() && wants_lsp(&path);
    if diag.is_empty() && !lsp_ok {
        return;
    }
    let (a, b, off) = match word {
        Some(w) => w,
        None => (col, col + 1, doc_off_at(line, col).unwrap_or(0)),
    };
    MOUSE_WORD.with(|m| m.set(Some((line, a, b, off))));
    MOUSE_DIAG.with(|d| *d.borrow_mut() = diag.clone());
    let weak = UI.with(|u| u.borrow().clone());
    MOUSE_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(550), move || {
            let (Some(ui), Some(rpc)) = (weak.as_ref().and_then(|w| w.upgrade()), RPC.with(|r| r.borrow().clone())) else { return };
            // Sigue encima de la misma palabra
            if MOUSE_WORD.with(|m| m.get()) != Some((line, a, b, off)) {
                return;
            }
            let path = ED.with(|e| e.borrow().path.clone());
            if !diag.is_empty() {
                ui.set_hover_line(line);
                ui.set_hover_col(a);
                ui.set_hover_text(diag.clone().into());
            }
            if lsp_ok {
                rpc.call("doc.lsp", json!({ "method": "hover", "path": path, "offset": off, "mouse_line": line, "mouse_col": a }));
            }
        })
    });
}

/// Menú del clic derecho: si no hay selección, el cursor va a la palabra bajo el ratón.
pub fn caret_to_mouse(ui: &MainWindow) {
    if crate::vista::has_selection(ui) {
        return;
    }
    let (line, col) = LAST_IN.with(|m| m.get());
    if let Some((_, _, off)) = word_at(line, col) {
        let v = ED.with(|e| editor::doc_to_view(&e.borrow().text, off));
        crate::vista::set_cursor(ui, v);
    }
}

/// Ctrl+clic: ir a la definición de lo que hay bajo el ratón.
pub fn ctrl_click(ui: &MainWindow, rpc: &Rpc, line: i32, col: i32) {
    let path = ED.with(|e| e.borrow().path.clone());
    if let Some((_, _, off)) = word_at(line, col) {
        ui.set_hover_text("".into());
        rpc.call("doc.lsp", json!({ "method": "definition", "path": path, "offset": off }));
    }
}

/// Enter en la caja de F2.
pub fn rename(ui: &MainWindow, rpc: &Rpc, name: &str) {
    let name = name.trim();
    let path = ED.with(|e| e.borrow().path.clone());
    if name.is_empty() || path.is_empty() {
        return;
    }
    let offset = RENAME_AT.with(|r| r.get());
    ui.set_rename_visible(false);
    ui.set_status_text(format!("Renombrando a «{name}»…").into());
    rpc.call("doc.lsp", json!({ "method": "rename", "path": path, "offset": offset, "new_name": name }));
}

/// Número de sugerencias visibles (para pruebas).
#[allow(dead_code)]
pub fn shown(ui: &MainWindow) -> usize {
    ui.get_completions().row_count()
}

#[cfg(test)]
mod tests {
    #[test]
    fn cartel_de_problemas() {
        let d = |start, end, severity, message: &str| crate::editor::Diag { start, end, line: 0, severity, message: message.into(), source: "ruff".into() };
        let diags = vec![d(4, 9, 2, "variable sin usar"), d(6, 7, 1, "falta «:»"), d(20, 20, 1, "fin inesperado")];
        let t = super::diags_text_at(&diags, 6);
        assert!(t.starts_with("⛔ Error: falta «:»  (ruff)"), "{t}");
        assert!(t.contains("⚠ Aviso: variable sin usar"), "{t}");
        assert_eq!(super::diags_text_at(&diags, 12), "");
        assert!(super::diags_text_at(&diags, 20).contains("fin inesperado"), "un problema de ancho 0 también");
    }

    #[test]
    fn sin_aviso_de_lenguaje_en_texto_plano() {
        assert_eq!(super::tokens_note("este tipo de archivo no tiene servidor de lenguaje"), "");
        assert_eq!(
            super::no_server_msg("Renombrar símbolo", "este tipo de archivo no tiene servidor de lenguaje"),
            "Renombrar símbolo necesita un servidor de lenguaje y este tipo de archivo no tiene"
        );
        assert_eq!(
            super::no_server_msg("Formatear", "no hay servidor de lenguaje para typescript (instala typescript-language-server)"),
            "Formatear necesita un servidor de lenguaje: instala typescript-language-server"
        );
        assert_eq!(super::tokens_note("no hay sala configurada"), "");
        let falta = "no hay servidor de lenguaje para typescript (instala typescript-language-server)";
        assert_eq!(super::tokens_note(falta), falta, "si falta el servidor de un lenguaje, sí se avisa");
        // SQL y compañía: los lleva el asistente interno, y se dice.
        let nada = "este tipo de archivo no tiene servidor de lenguaje";
        assert_eq!(super::tokens_note_for("consultas/mala.sql", nada), "SQL · asistente de ColabIDE");
        assert_eq!(super::tokens_note_for("cache.redis", nada), "Redis · asistente de ColabIDE");
        assert_eq!(super::tokens_note_for("notas.txt", nada), "");
        assert_eq!(super::tokens_note_for("app.ts", falta), falta);
    }

    use super::*;

    #[test]
    fn clases_verdes_funciones_amarillas() {
        assert_eq!(sem_kind("class", "", "Usuario"), Some(Kind::Type));
        assert_eq!(sem_kind("namespace", "", "os"), Some(Kind::Type));
        assert_eq!(sem_kind("function", "defaultLibrary", "print"), Some(Kind::Func));
        assert_eq!(sem_kind("method", "", "upper"), Some(Kind::Func));
        assert_eq!(sem_kind("variable", "readonly", "MAX_X"), Some(Kind::Const));
        assert_eq!(sem_kind("variable", "readonly", "x"), Some(Kind::Var));
        assert_eq!(sem_kind("selfParameter", "", "self"), Some(Kind::Keyword));
        assert_eq!(sem_kind("string", "", "\"a\""), None);
    }

    #[test]
    fn mover_tokens_al_editar() {
        let mut ed = editor::Editor::default();
        ed.sem = vec![(0, 3, Kind::Func), (10, 14, Kind::Type)];
        shift(&mut ed, 5, 0, 2);
        assert_eq!(ed.sem, vec![(0, 3, Kind::Func), (12, 16, Kind::Type)]);
        shift(&mut ed, 1, 1, 0);
        assert_eq!(ed.sem, vec![(11, 15, Kind::Type)]);
        assert_eq!(word_start("let abc", 7), 4);
        assert!(subseq("println", "pln"));
    }
}
