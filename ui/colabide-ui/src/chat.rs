//! Panel del asistente: la conversación vive en colabide-go (chat.send); aquí sólo se pinta
//! lo que llega (chat_delta, chat_tool, chat_done). El texto en curso se actualiza en la última
//! fila del modelo, sin rehacer la lista.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{ChatItem, MainWindow, MdBlock, Rpc};

thread_local! {
    static ITEMS: RefCell<Option<Rc<VecModel<ChatItem>>>> = const { RefCell::new(None) };
    /// Reanálisis del Markdown de la respuesta en curso (como mucho cada 80 ms).
    static REPARSE: slint::Timer = slint::Timer::default();
}

/// El Markdown de una respuesta, en bloques para MdBlockView (el mismo analizador que la vista
/// previa, md.rs). Sin carpeta: las imágenes se quedan en su texto, nunca se leen del disco.
fn md_blocks(text: &str) -> ModelRc<MdBlock> {
    ModelRc::new(VecModel::from(crate::md::blocks(text, None, "")))
}

/// Vuelve a analizar la última respuesta del asistente (durante el streaming y al terminar).
fn refresh_last(ui: &MainWindow) {
    REPARSE.with(|t| t.stop());
    let m = model(ui);
    if let Some(i) = (0..m.row_count()).rev().find(|&i| m.row_data(i).is_some_and(|it| it.role == "assistant")) {
        if let Some(mut it) = m.row_data(i) {
            it.blocks = md_blocks(&it.text);
            m.set_row_data(i, it);
        }
    }
}

fn schedule_refresh(ui: &MainWindow) {
    REPARSE.with(|t| {
        if !t.running() {
            let w = ui.as_weak();
            t.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(80), move || {
                if let Some(ui) = w.upgrade() {
                    refresh_last(&ui);
                }
            });
        }
    });
}

fn model(ui: &MainWindow) -> Rc<VecModel<ChatItem>> {
    ITEMS.with(|m| {
        m.borrow_mut()
            .get_or_insert_with(|| {
                let v = Rc::new(VecModel::<ChatItem>::default());
                ui.set_chat_items(ModelRc::from(v.clone()));
                v
            })
            .clone()
    })
}

fn push(ui: &MainWindow, role: &str, text: &str) {
    let blocks = if role == "assistant" { md_blocks(text) } else { ModelRc::default() };
    model(ui).push(ChatItem { role: role.into(), text: text.into(), req: "".into(), pending: false, lines: ModelRc::default(), blocks });
}

pub fn send(ui: &MainWindow, rpc: &Rpc, text: &str) {
    let text = text.trim();
    if text.is_empty() || ui.get_chat_busy() {
        return;
    }
    push(ui, "user", text);
    ui.set_chat_draft("".into());
    ui.set_chat_busy(true);
    let provider = provider_name(ui.get_chat_provider());
    // Contexto (archivo, selección, terminal) según los permisos de Gestionar IA.
    rpc.call("chat.send", json!({ "provider": provider, "text": text, "context": crate::ai_admin::context(ui) }));
}

pub fn provider_name(i: i32) -> &'static str {
    match i {
        1 => "claude-api",
        2 => "opencode",
        _ => "claude-code",
    }
}

/// Modo del chat guardado en ui.json («chat_provider»); None si no está o no se reconoce (se
/// queda el que hubiera, en vez de caer en silencio a Claude Code).
pub fn mode_from_settings(v: &Value) -> Option<i32> {
    v.get("chat_provider").and_then(Value::as_str).filter(|s| matches!(*s, "claude-code" | "claude-api" | "opencode")).map(provider_index)
}

pub fn provider_index(s: &str) -> i32 {
    match s {
        "claude-api" => 1,
        "opencode" => 2,
        _ => 0,
    }
}

/// Respuesta a una petición de permiso: se marca como contestada.
pub fn permission(ui: &MainWindow, rpc: &Rpc, req: &str, allow: bool) {
    answer(ui, rpc, req, allow, false);
}

/// «Aprobar siempre para esta herramienta» (sólo herramientas MCP de terceros): se guarda en
/// colabide-go, por proyecto.
pub fn permission_always(ui: &MainWindow, rpc: &Rpc, req: &str) {
    answer(ui, rpc, req, true, true);
}

fn answer(ui: &MainWindow, rpc: &Rpc, req: &str, allow: bool, always: bool) {
    let m = model(ui);
    for i in 0..m.row_count() {
        if let Some(mut it) = m.row_data(i) {
            if it.role == "permission" && it.req == req && it.pending {
                it.pending = false;
                it.req = answered_label(is_mcp_request(req), allow, always).into();
                m.set_row_data(i, it);
            }
        }
    }
    rpc.call("chat.permission", json!({ "request": req, "allow": allow, "always": always }));
}

/// Las peticiones de herramientas MCP de terceros llevan este prefijo (chatmcp.go).
pub fn is_mcp_request(req: &str) -> bool {
    req.starts_with("mcp:")
}

/// Lo que queda escrito en la tarjeta tras contestar.
pub fn answered_label(mcp: bool, allow: bool, always: bool) -> &'static str {
    match (mcp, allow, always) {
        (true, true, true) => "✓ aprobada siempre en este proyecto",
        (true, true, false) => "✓ aprobada una vez",
        (true, false, _) => "✗ rechazada",
        (false, true, _) => "✓ permitido",
        (false, false, _) => "✗ denegado",
    }
}

/// Texto de la tarjeta de permiso. Las de MCP de terceros dicen servidor, herramienta y argumentos.
pub fn permission_text(tool: &str, server: &str, detail: &str, mcp: bool) -> String {
    if mcp {
        format!("Servidor MCP: {server}\nHerramienta: {tool}\nArgumentos:\n{}", detail.trim_end())
    } else {
        format!("{}: {}", tool.trim_start_matches("mcp__colabide__"), detail.trim_end())
    }
}

/// Conversación recuperada del historial (Gestionar IA → Continuar en el chat).
pub fn load(ui: &MainWindow, msgs: &[(String, String)]) {
    let m = model(ui);
    m.clear();
    for (role, text) in msgs {
        push(ui, if role == "user" { "user" } else { "assistant" }, text);
    }
    ui.set_chat_busy(false);
}

pub fn reset(ui: &MainWindow, rpc: &Rpc) {
    model(ui).clear();
    ui.set_chat_busy(false);
    rpc.call("chat.reset", json!({}));
}

pub fn stop(rpc: &Rpc) {
    rpc.call("chat.stop", json!({}));
}

/// Fallo de chat.send (p. ej. ya había una respuesta en curso).
pub fn on_error(ui: &MainWindow, text: &str) {
    push(ui, "error", text);
    ui.set_chat_busy(false);
}

pub fn on_notify(ui: &MainWindow, method: &str, p: &Value) -> bool {
    match method {
        "chat_delta" => {
            let t = p["text"].as_str().unwrap_or_default();
            let m = model(ui);
            let n = m.row_count();
            match m.row_data(n.wrapping_sub(1)) {
                Some(mut last) if last.role == "assistant" => {
                    last.text = format!("{}{}", last.text, t).into();
                    m.set_row_data(n - 1, last);
                    schedule_refresh(ui);
                }
                _ => push(ui, "assistant", t.trim_start()),
            }
        }
        "chat_tool" => {
            let name = p["name"].as_str().unwrap_or_default();
            let input = p["input"].as_str().unwrap_or_default();
            let short: String = input.chars().take(120).collect();
            // La respuesta anterior queda completa antes de la herramienta.
            refresh_last(ui);
            push(ui, "tool", &format!("{name} {short}"));
        }
        "chat_permission" => {
            let text = permission_text(
                p["tool"].as_str().unwrap_or_default(),
                p["server"].as_str().unwrap_or_default(),
                p["detail"].as_str().unwrap_or_default(),
                p["mcp"].as_bool().unwrap_or(false),
            );
            let lines: Vec<slint::SharedString> = text.trim_end().lines().map(Into::into).collect();
            model(ui).push(ChatItem {
                role: "permission".into(),
                text: text.trim_end().into(),
                req: p["request"].as_str().unwrap_or_default().into(),
                pending: true,
                lines: ModelRc::new(VecModel::from(lines)),
                blocks: ModelRc::default(),
            });
        }
        "chat_done" => {
            // Lo que quedase sin contestar ya no sirve.
            let m = model(ui);
            for i in 0..m.row_count() {
                if let Some(mut it) = m.row_data(i) {
                    if it.pending {
                        it.pending = false;
                        it.req = "sin respuesta".into();
                        m.set_row_data(i, it);
                    }
                }
            }
            refresh_last(ui);
            ui.set_chat_busy(false);
            if let Some(e) = p["error"].as_str() {
                push(ui, "error", e);
            }
        }
        _ => return false,
    }
    true
}

/// Órdenes de prueba (sólo con la feature pruebas): ver main.rs, test_cmd.
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, rpc: &Rpc, c: &str) {
    if let Some(what) = c.strip_prefix("perm=") {
        let m = model(ui);
        let req = (0..m.row_count()).rev().filter_map(|i| m.row_data(i)).find(|it| it.role == "permission" && it.pending).map(|it| it.req.to_string());
        let Some(req) = req else { return };
        match what {
            "siempre" => permission_always(ui, rpc, &req),
            "rechazar" => permission(ui, rpc, &req, false),
            _ => permission(ui, rpc, &req, true),
        }
    } else if let Some(v) = c.strip_prefix("simular-mcp=") {
        let mut it = v.splitn(3, '|');
        let (server, tool, args) = (it.next().unwrap_or("github"), it.next().unwrap_or("create_issue"), it.next().unwrap_or("{}"));
        on_notify(ui, "chat_permission", &json!({ "id": 0, "request": "mcp:prueba", "tool": tool, "server": server, "mcp": true, "detail": args }));
    }
}

/// Estado del chat para las pruebas (guia.rs): rol, primera línea y si espera respuesta.
#[cfg(feature = "pruebas")]
pub fn test_state(ui: &MainWindow) -> Value {
    let m = model(ui);
    let rows: Vec<String> = (0..m.row_count())
        .filter_map(|i| m.row_data(i))
        .map(|it| {
            let first: String = it.text.lines().next().unwrap_or("").chars().take(80).collect();
            format!("{}{} | {} | {}", it.role, if it.pending { " (pendiente)" } else { "" }, first, it.req)
        })
        .collect();
    // Tipos de bloque de la última respuesta (formato Markdown en el chat).
    let blocks: Vec<String> = (0..m.row_count())
        .rev()
        .filter_map(|i| m.row_data(i))
        .find(|it| it.role == "assistant")
        .map(|it| it.blocks.iter().map(|b| b.kind.to_string()).collect())
        .unwrap_or_default();
    json!({ "busy": ui.get_chat_busy(), "mode": provider_name(ui.get_chat_provider()), "items": rows, "blocks": blocks })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tarjeta_de_herramienta_mcp_de_terceros() {
        let t = permission_text("create_issue", "github", "{\n  \"title\": \"Hola\"\n}\n", true);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "Servidor MCP: github");
        assert_eq!(lines[1], "Herramienta: create_issue");
        assert_eq!(lines[2], "Argumentos:");
        assert!(lines.contains(&"  \"title\": \"Hola\""), "{t}");
        assert!(!t.ends_with('\n'));
        // Las del IDE (Claude Code) siguen como antes.
        assert_eq!(permission_text("mcp__colabide__edit_file", "", "a.rs\n- x\n+ y\n", false), "edit_file: a.rs\n- x\n+ y");
    }

    fn kinds(text: &str) -> Vec<&'static str> {
        crate::md::parse(text).iter().map(|b| b.kind).collect()
    }

    #[test]
    fn markdown_de_las_respuestas() {
        let full = "## Resumen\nEsto es **falso** y `x`.\n\n- uno\n- dos\n\n```rust\nfn a() {}\n```\nFin con [enlace](https://example.com).";
        assert_eq!(kinds(full), vec!["h", "p", "li", "li", "code", "p"]);
        let b = crate::md::parse(full);
        assert_eq!(b[4].code, "fn a() {}");
        assert_eq!(b[2].marker, "•");
        // Streaming: cada trozo intermedio se analiza sin fallar (cortes en mitad de un carácter no,
        // porque llegan cadenas UTF-8 enteras).
        let con_tildes = format!("{full}\n\nAcción **ñandú** ```");
        for (i, _) in con_tildes.char_indices() {
            let _ = crate::md::parse(&con_tildes[..i]);
            let _ = crate::md::inline(&con_tildes[..i]);
        }
    }

    #[test]
    fn bloque_de_codigo_sin_cerrar_mientras_llega() {
        // A mitad del streaming el ``` aún no se ha cerrado: lo que va llegando ya es código.
        let b = crate::md::parse("Mira:\n```go\nfunc main() {\n\tfmt.Println(1)");
        assert_eq!(b.iter().map(|b| b.kind).collect::<Vec<_>>(), vec!["p", "code"]);
        assert_eq!(b[1].code, "func main() {\n\tfmt.Println(1)");
        // Negrita sin cerrar: queda como texto, sin romper el párrafo.
        assert_eq!(kinds("Esto es **fal"), vec!["p"]);
        assert_eq!(crate::md::inline("Esto es **fal"), "Esto es **fal");
    }

    #[test]
    fn modo_del_chat_se_recuerda() {
        // Lo que escribe save_settings (main.rs) se recupera tal cual al arrancar.
        for i in 0..3 {
            let saved = json!({ "chat_provider": provider_name(i), "font_size": 13 });
            assert_eq!(mode_from_settings(&saved), Some(i));
        }
        assert_eq!(mode_from_settings(&json!({ "chat_provider": "claude-api" })), Some(1));
        // Sin dato o con uno desconocido no se toca el modo (no se vuelve a Claude Code a escondidas).
        assert_eq!(mode_from_settings(&json!({})), None);
        assert_eq!(mode_from_settings(&json!({ "chat_provider": "otro" })), None);
        assert_eq!(mode_from_settings(&json!({ "chat_provider": 1 })), None);
    }

    #[test]
    fn respuestas_y_prefijo() {
        assert!(is_mcp_request("mcp:3"));
        assert!(!is_mcp_request("req-abc"));
        assert_eq!(answered_label(true, true, true), "✓ aprobada siempre en este proyecto");
        assert_eq!(answered_label(true, true, false), "✓ aprobada una vez");
        assert_eq!(answered_label(true, false, true), "✗ rechazada");
        assert_eq!(answered_label(false, true, false), "✓ permitido");
        assert_eq!(answered_label(false, false, false), "✗ denegado");
    }
}
