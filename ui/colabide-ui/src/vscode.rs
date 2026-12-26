//! Extensiones de VS Code (el host de Node vive en colabide-go): sus comandos en la paleta, sus
//! preguntas (showQuickPick, showInputBox, mensajes con botones) en la misma paleta, su salida en
//! la pestaña SALIDA y en Ajustes la lista para instalarlas desde VS Code o quitarlas.

use std::cell::RefCell;

use serde_json::{Value, json};
use slint::{ModelRc, VecModel};

use crate::{MainWindow, PaletteItem, Rpc, VsRow, VsStatus};

#[derive(Clone)]
pub struct Cmd {
    pub command: String,
    pub title: String,
    pub category: String,
}

struct Prompt {
    request: String,
    kind: String,
    items: Vec<String>,
}

thread_local! {
    static CMDS: RefCell<Vec<Cmd>> = const { RefCell::new(Vec::new()) };
    static PROMPT: RefCell<Option<Prompt>> = const { RefCell::new(None) };
    static OUTPUT: RefCell<String> = const { RefCell::new(String::new()) };
}

const OUTPUT_MAX: usize = 64 << 10;

pub fn load(rpc: &Rpc) {
    rpc.call("vscode.list", json!({}));
}

pub fn on_list(ui: &MainWindow, res: &Value) {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let cmds: Vec<Cmd> = res["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Cmd { command: s(c, "command"), title: s(c, "title"), category: s(c, "category") })
        .collect();
    CMDS.with(|c| *c.borrow_mut() = cmds);
    let mut rows: Vec<VsRow> = Vec::new();
    let installed: Vec<&Value> = res["installed"].as_array().into_iter().flatten().collect();
    for e in &installed {
        rows.push(VsRow {
            id: s(e, "id").into(),
            name: format!("{} {}", s(e, "name"), s(e, "version")).into(),
            detail: format!("{} · instalada{}", s(e, "id"), if e["main"].as_bool() == Some(true) { "" } else { " (sin código)" }).into(),
            installed: true,
        });
    }
    for e in res["available"].as_array().into_iter().flatten() {
        if installed.iter().any(|i| i["id"] == e["id"]) {
            continue;
        }
        rows.push(VsRow {
            id: s(e, "dir").into(), // se instala copiando su carpeta
            name: format!("{} {}", if s(e, "name").is_empty() || s(e, "name").starts_with('%') { s(e, "id") } else { s(e, "name") }, s(e, "version")).into(),
            detail: format!("{} · en VS Code", s(e, "id")).into(),
            installed: false,
        });
    }
    ui.set_vs_rows(ModelRc::new(VecModel::from(rows)));
    // Host real (REH) y alguna extensión con código: hover/completado/diagnósticos también de ellas.
    crate::lsp::set_vsx(res["real"].as_bool() == Some(true) && installed.iter().any(|e| e["main"].as_bool() == Some(true)));
    if res["node"].as_bool() == Some(false) {
        ui.set_vs_msg("⚠ Falta Node.js: las extensiones con código no pueden arrancar.".into());
    }
}

pub fn action(ui: &MainWindow, rpc: &Rpc, action: &str, id: &str) {
    match action {
        "install" => {
            ui.set_vs_msg("instalando…".into());
            rpc.call("vscode.install", json!({ "path": id }));
        }
        "remove" => rpc.call("vscode.remove", json!({ "id": id })),
        _ => load(rpc),
    }
}

/// Comandos para la paleta (con "> ").
pub fn palette_items(q: &str) -> Vec<PaletteItem> {
    CMDS.with(|c| {
        c.borrow()
            .iter()
            // Sin título (o con un «%clave%» sin traducir) no se enseña: sería su id en crudo.
            .filter(|c| !c.title.trim().is_empty() && !(c.title.starts_with('%') && c.title.ends_with('%')))
            .map(|c| (c, if c.category.is_empty() { c.title.clone() } else { format!("{}: {}", c.category, c.title) }))
            .filter(|(_, l)| q.is_empty() || l.to_lowercase().contains(q))
            .map(|(c, label)| PaletteItem { id: format!("vsc:{}", c.command).into(), label: label.into(), detail: "VS Code".into() })
            .collect()
    })
}

pub fn run(ui: &MainWindow, rpc: &Rpc, command: &str) {
    ui.set_status_text(format!("ejecutando {command}…").into());
    rpc.call("vscode.run", json!({ "command": command }));
}

pub fn on_run(ui: &MainWindow) {
    // Si la extensión ya dijo algo (showInformationMessage), se queda a la vista.
    if ui.get_status_text().starts_with("ejecutando ") {
        ui.set_status_text("".into());
    }
}

pub fn on_error(ui: &MainWindow, method: &str, msg: &str) {
    match method {
        "vscode.run" => ui.set_status_text(format!("⚠ extensión: {msg}").into()),
        // Vista web lateral que la extensión no pudo dar, y enlaces command: rechazados o fallidos.
        "vscode.resolve_view" => crate::webview::side_error(ui, msg),
        "vscode.webview_command" | "vscode.webview_visible" => ui.set_status_text(format!("⚠ extensión: {msg}").into()),
        _ => ui.set_vs_msg(format!("⚠ {msg}").into()),
    }
}

// ---------------- preguntas ----------------

pub fn prompt_active() -> bool {
    PROMPT.with(|p| p.borrow().is_some())
}

/// Lo que se ve en la paleta mientras hay una pregunta.
pub fn prompt_items(text: &str) -> Vec<PaletteItem> {
    PROMPT.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return Vec::new() };
        if p.kind == "input" {
            return vec![PaletteItem { id: "vans:input".into(), label: format!("Aceptar: {text}").into(), detail: "Intro".into() }];
        }
        let q = text.trim().to_lowercase();
        p.items
            .iter()
            .enumerate()
            .filter(|(_, i)| q.is_empty() || i.to_lowercase().contains(&q))
            .map(|(n, i)| PaletteItem { id: format!("vans:{n}").into(), label: i.as_str().into(), detail: "".into() })
            .collect()
    })
}

pub fn on_prompt(ui: &MainWindow, p: &Value) {
    let s = |k: &str| p[k].as_str().unwrap_or_default().to_string();
    let items: Vec<String> = p["items"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
    let kind = s("kind");
    let placeholder = match kind.as_str() {
        "message" => s("text"),
        "input" => {
            let t = s("prompt");
            if t.is_empty() { s("placeHolder") } else { t }
        }
        _ => s("placeHolder"),
    };
    PROMPT.with(|pr| *pr.borrow_mut() = Some(Prompt { request: s("request"), kind: kind.clone(), items }));
    ui.set_palette_mode("prompt".into());
    ui.set_palette_placeholder(placeholder.into());
    ui.set_palette_value(if kind == "input" { s("value") } else { String::new() }.into());
    ui.set_palette_index(0);
    // Por palette_filter: así la lista con la que se resuelve el clic (PALETTE) es la de la pregunta;
    // si sólo se pintaban las opciones, el clic cerraba la paleta sin responder.
    crate::palette_filter(ui, p["value"].as_str().unwrap_or_default());
    ui.set_palette_visible(true);
}

/// Respuesta elegida en la paleta (id "vans:…"); text: lo escrito (para showInputBox).
pub fn answer(ui: &MainWindow, rpc: &Rpc, id: &str, text: &str) {
    let Some(p) = PROMPT.with(|p| p.borrow_mut().take()) else { return };
    let value = match id.strip_prefix("vans:") {
        Some("input") => json!(text),
        Some(n) => n.parse::<usize>().ok().and_then(|n| p.items.get(n)).map_or(Value::Null, |s| json!(s)),
        None => Value::Null,
    };
    rpc.call("vscode.answer", json!({ "request": p.request, "value": value }));
    ui.set_palette_mode("commands".into());
}

pub fn cancel(ui: &MainWindow, rpc: &Rpc) {
    if let Some(p) = PROMPT.with(|p| p.borrow_mut().take()) {
        rpc.call("vscode.answer", json!({ "request": p.request, "value": null }));
        ui.set_palette_mode("commands".into());
    }
}

// ---------------- avisos ----------------

pub fn on_notify(ui: &MainWindow, rpc: &Rpc, method: &str, p: &Value) {
    match method {
        "vscode_message" => {
            let icon = match p["level"].as_str() {
                Some("error") => "⛔",
                Some("warning") => "⚠",
                _ => "ℹ",
            };
            ui.set_status_text(format!("{icon} {}", p["text"].as_str().unwrap_or_default()).into());
            append(ui, &format!("{icon} {}\n", p["text"].as_str().unwrap_or_default()));
        }
        "vscode_prompt" => on_prompt(ui, p),
        "vscode_output" => {
            let ch = p["channel"].as_str().unwrap_or_default();
            append(ui, &format!("[{ch}] {}", p["text"].as_str().unwrap_or_default()));
        }
        // Barra de estado de las extensiones (StatusBarItem, progreso, estado del lenguaje).
        "vscode_status" => {
            let rows: Vec<VsStatus> = p["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| VsStatus {
                    id: e["id"].as_str().unwrap_or_default().into(),
                    text: e["text"].as_str().unwrap_or_default().into(),
                    tooltip: e["tooltip"].as_str().unwrap_or_default().into(),
                    command: e["command"].as_str().unwrap_or_default().into(),
                })
                .take(12)
                .collect();
            ui.set_vs_status(ModelRc::new(VecModel::from(rows)));
        }
        "vscode_changed" => {
            ui.set_vs_msg("".into());
            load(rpc);
        }
        _ => {}
    }
}

fn append(ui: &MainWindow, text: &str) {
    OUTPUT.with(|o| {
        let mut o = o.borrow_mut();
        o.push_str(text);
        if o.len() > OUTPUT_MAX {
            let cut = o.len() - OUTPUT_MAX / 2;
            let cut = (cut..o.len()).find(|&i| o.is_char_boundary(i)).unwrap_or(o.len());
            o.drain(..cut);
        }
        ui.set_output_text(o.as_str().into());
    });
}
