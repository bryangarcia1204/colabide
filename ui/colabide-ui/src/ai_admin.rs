//! Gestionar IA: proveedores y claves, modelos y parámetros, uso y límites, historial y permisos.
//! La UI sólo edita y muestra; colabide-go lo guarda en <datos>/ia/ (claves aparte, 0600) y hace
//! las peticiones (ai.*). La clave nunca vuelve entera: sólo «…» y los 4 últimos caracteres.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{AiAdmin, AiConvRow, AiModelRow, AiMsgRow, AiProvRow, MainWindow, Rpc};

const KINDS: [&str; 3] = ["anthropic", "openai", "ollama"];
const EFFORTS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];
/// Id de las credenciales del entorno en colabide-go (ANTHROPIC_API_KEY / ant auth login).
const ENV_ID: &str = "env";
/// Lo que se manda de la terminal como mucho (líneas).
const TERM_LINES: usize = 60;

#[derive(Default)]
struct State {
    /// Último ai.state.
    st: Value,
    /// Id de cada entrada de «prov-names» (Modelos) y de «chat-prov-names» (cuenta del chat).
    model_provs: Vec<String>,
    chat_provs: Vec<String>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn g(ui: &MainWindow) -> AiAdmin<'_> {
    ui.global::<AiAdmin>()
}

fn strs(v: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

// ---------------- funciones puras (con test) ----------------

/// 1234567 → "1.234.567".
pub fn group(n: i64) -> String {
    let s = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('.');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// {"in":..,"out":..} → "entrada 1.234 · salida 56 tokens".
pub fn tokens_text(v: &Value) -> String {
    let i = v["in"].as_i64().unwrap_or(0);
    let o = v["out"].as_i64().unwrap_or(0);
    format!("entrada {} · salida {} · total {} tokens", group(i), group(o), group(i + o))
}

/// Cabeceras de límite por proveedor, con el nombre del proveedor delante.
pub fn rate_lines(usage: &Value, providers: &Value) -> Vec<String> {
    let name_of = |id: &str| -> String {
        if id == ENV_ID {
            return "API de Claude (entorno)".into();
        }
        providers
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["id"] == id)
            .and_then(|p| p["name"].as_str())
            .unwrap_or(id)
            .to_string()
    };
    let mut out = Vec::new();
    if let Some(m) = usage["rate"].as_object() {
        let mut ids: Vec<&String> = m.keys().collect();
        ids.sort();
        for id in ids {
            let r = &m[id.as_str()];
            out.push(format!("# {} · {}", name_of(id), r["at"].as_str().unwrap_or("")));
            out.extend(r["headers"].as_array().into_iter().flatten().filter_map(|h| h.as_str().map(str::to_string)));
        }
    }
    out
}

pub fn provider_rows(st: &Value) -> Vec<AiProvRow> {
    let active = st["chat_provider"].as_str().unwrap_or("");
    st["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
            let key = s("key");
            let mut detail = vec![if s("base_url").is_empty() { "URL por defecto".to_string() } else { s("base_url") }];
            detail.push(if p["has_key"].as_bool() == Some(true) { format!("clave {key}") } else { "sin clave".into() });
            AiProvRow {
                id: s("id").into(),
                name: s("name").into(),
                kind: s("kind").into(),
                detail: detail.join(" · ").into(),
                key: key.into(),
                active: s("id") == active,
            }
        })
        .collect()
}

pub fn conv_rows(st: &Value) -> Vec<AiConvRow> {
    st["convs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let s = |k: &str| c[k].as_str().unwrap_or("").to_string();
            let model = if s("model").is_empty() { String::new() } else { format!(" · {}", s("model")) };
            let toks = c["in"].as_i64().unwrap_or(0) + c["out"].as_i64().unwrap_or(0);
            AiConvRow {
                id: s("id").into(),
                title: s("title").into(),
                detail: format!("{} · {}{} · {} mensajes · {} tokens", s("updated"), s("provider"), model, c["n"].as_i64().unwrap_or(0), group(toks))
                    .into(),
            }
        })
        .collect()
}

/// Nombre legible del tipo de proveedor.
fn kind_name(kind: &str) -> &'static str {
    match kind {
        "openai" => "compatible con OpenAI",
        "ollama" => "Ollama",
        _ => "Anthropic",
    }
}

/// Opciones de «Proveedor del chat por API»: (id, nombre, tipo); el tipo vacío = Claude.
pub fn chat_choices(st: &Value) -> Vec<(String, String, String)> {
    let mut out = vec![(String::new(), "Automático: Claude (el primero con clave, o el entorno)".to_string(), String::new())];
    for p in st["providers"].as_array().into_iter().flatten() {
        let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
        let kind = s("kind");
        let name = if kind == "anthropic" { s("name") } else { format!("{} ({})", s("name"), kind_name(&kind)) };
        out.push((s("id"), name, if kind == "anthropic" { String::new() } else { kind }));
    }
    out
}

/// Lo que se ve en la cabecera del chat «API · …» según la configuración guardada.
pub fn chat_label(st: &Value) -> String {
    let cfg = &st["config"];
    let model = cfg["model_chat"].as_str().unwrap_or("").trim();
    let chosen = cfg["provider"].as_str().unwrap_or("");
    let prov = st["providers"].as_array().into_iter().flatten().find(|p| p["id"] == chosen && p["kind"] != "anthropic");
    match prov {
        Some(p) => format!(
            "{} · {}",
            p["name"].as_str().unwrap_or(""),
            if model.is_empty() { "elige modelo en Gestionar IA" } else { model }
        ),
        None if !model.is_empty() => model.to_string(),
        None => st["default_model"].as_str().unwrap_or("claude-opus-5-5").to_string(),
    }
}

/// Campos del formulario de parámetros, uso y permisos.
#[derive(Default, Clone)]
pub struct Fields {
    pub provider: String,
    pub model_chat: String,
    pub model_oc: String,
    pub effort: usize,
    pub max_tokens: String,
    pub limit_day: String,
    pub limit_month: String,
    pub limit_block: bool,
    pub perms: [bool; 4],
    /// Temperatura (sólo con proveedores compatibles con OpenAI u Ollama); None = no se toca.
    pub temperature: Option<String>,
}

fn num(s: &str, what: &str) -> Result<i64, String> {
    let t: String = s.chars().filter(|c| !matches!(c, '.' | ' ' | '_')).collect();
    if t.is_empty() {
        return Ok(0);
    }
    t.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(|| format!("{what}: «{s}» no es un número"))
}

/// Configuración para ai.config.save (lo que no está en el formulario se conserva de la anterior).
pub fn config_value(base: &Value, f: &Fields) -> Result<Value, String> {
    let max = num(&f.max_tokens, "máximo de tokens")?;
    if max > 128_000 {
        return Err("máximo de tokens de salida: hasta 128000".into());
    }
    let mut c = if base.is_object() { base.clone() } else { json!({}) };
    c["provider"] = json!(f.provider);
    c["model_chat"] = json!(f.model_chat.trim());
    c["model_opencode"] = json!(f.model_oc.trim());
    c["effort"] = json!(EFFORTS.get(f.effort).copied().unwrap_or(""));
    c["max_tokens"] = json!(max);
    c["limit_day"] = json!(num(&f.limit_day, "tope diario")?);
    c["limit_month"] = json!(num(&f.limit_month, "tope mensual")?);
    c["limit_block"] = json!(f.limit_block);
    c["perms"] = json!({ "file": f.perms[0], "selection": f.perms[1], "project": f.perms[2], "terminal": f.perms[3] });
    if let Some(t) = &f.temperature {
        let t = t.trim().replace(',', ".");
        c["temperature"] = if t.is_empty() {
            Value::Null
        } else {
            match t.parse::<f64>() {
                Ok(v) if (0.0..=2.0).contains(&v) => json!(v),
                _ => return Err(format!("temperatura: «{t}» debe ir de 0 a 2 (vacío = la del modelo)")),
            }
        };
    }
    Ok(c)
}

/// Contexto que acompaña al mensaje según los permisos (colabide-go vuelve a filtrarlo).
/// perms: archivo, selección, proyecto, terminal.
pub fn context_value(perms: [bool; 4], path: &str, text: &str, selection: &str, terminal: &str) -> Value {
    let mut c = json!({});
    if perms[0] && !path.is_empty() {
        c["file"] = json!(path);
        // Con el proyecto permitido lo lee con read_file si le hace falta: no se manda entero.
        if !perms[2] {
            let cut: String = text.chars().take(60_000).collect();
            c["file_text"] = json!(cut);
        }
    }
    if perms[1] && !selection.trim().is_empty() {
        c["selection"] = json!(selection.chars().take(20_000).collect::<String>());
    }
    if perms[3] && !terminal.trim().is_empty() {
        c["terminal"] = json!(terminal);
    }
    c
}

// ---------------- UI ----------------

fn fields(ui: &MainWindow) -> Fields {
    let a = g(ui);
    let provider = ST.with(|s| s.borrow().chat_provs.get(a.get_chat_prov_index().max(0) as usize).cloned().unwrap_or_default());
    Fields {
        provider,
        model_chat: a.get_model_chat().to_string(),
        model_oc: a.get_model_oc().to_string(),
        effort: a.get_effort_index().max(0) as usize,
        max_tokens: a.get_max_tokens().to_string(),
        limit_day: a.get_limit_day().to_string(),
        limit_month: a.get_limit_month().to_string(),
        limit_block: a.get_limit_block(),
        perms: [a.get_perm_file(), a.get_perm_sel(), a.get_perm_project(), a.get_perm_term()],
        temperature: (!a.get_chat_kind().is_empty()).then(|| a.get_temperature().to_string()),
    }
}

fn save_config(ui: &MainWindow, rpc: &Rpc) {
    let base = ST.with(|s| s.borrow().st["config"].clone());
    match config_value(&base, &fields(ui)) {
        Ok(c) => rpc.call("ai.config.save", c),
        Err(e) => g(ui).set_msg(format!("⚠ {e}").into()),
    }
}

/// Contexto del mensaje que se va a mandar al chat (chat.rs lo añade a chat.send).
pub fn context(ui: &MainWindow) -> Value {
    let a = g(ui);
    let perms = [a.get_perm_file(), a.get_perm_sel(), a.get_perm_project(), a.get_perm_term()];
    let (path, text) = crate::editor::ED.with(|e| {
        let e = e.borrow();
        (e.path.clone(), if perms[0] && !perms[2] { e.text.clone() } else { String::new() })
    });
    let selection = if perms[1] && !path.is_empty() {
        let (an, ca) = crate::selection_doc(ui);
        let (lo, hi) = (an.min(ca), an.max(ca));
        crate::editor::ED.with(|e| e.borrow().text.get(lo..hi).unwrap_or("").to_string())
    } else {
        String::new()
    };
    let terminal = if perms[3] {
        let lines: Vec<String> = ui
            .get_term_lines()
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.to_string()).collect::<String>().trim_end().to_string())
            .collect();
        let start = lines.len().saturating_sub(TERM_LINES);
        lines[start..].join("\n").trim().to_string()
    } else {
        String::new()
    };
    context_value(perms, &path, &text, &selection, &terminal)
}

fn apply_usage(ui: &MainWindow, usage: &Value) {
    let a = g(ui);
    a.set_use_today(tokens_text(&usage["today"]).into());
    a.set_use_month(tokens_text(&usage["month"]).into());
    a.set_use_conv(tokens_text(&usage["conv"]).into());
    let provs = ST.with(|s| s.borrow().st["providers"].clone());
    a.set_rate_lines(strs(rate_lines(usage, &provs)));
}

fn apply_state(ui: &MainWindow, st: &Value) {
    let a = g(ui);
    let rows = provider_rows(st);
    // Modelos: el entorno y cada proveedor; proveedor del chat por API: automático (Claude) y todos.
    let mut model_ids = vec![ENV_ID.to_string()];
    let mut model_names = vec!["Entorno (ANTHROPIC_API_KEY / ant auth login)".to_string()];
    for r in &rows {
        model_ids.push(r.id.to_string());
        model_names.push(format!("{} ({})", r.name, r.kind));
    }
    let choices = chat_choices(st);
    let chat_ids: Vec<String> = choices.iter().map(|c| c.0.clone()).collect();
    let chat_names: Vec<String> = choices.iter().map(|c| c.1.clone()).collect();
    a.set_chat_prov_kinds(strs(choices.iter().map(|c| c.2.clone()).collect()));
    a.set_chat_label(chat_label(st).into());
    let cfg = &st["config"];
    let chosen = cfg["provider"].as_str().unwrap_or("");
    let prev_model = ST.with(|s| s.borrow().model_provs.get(a.get_prov_index().max(0) as usize).cloned().unwrap_or_default());
    a.set_prov_names(strs(model_names));
    a.set_prov_index(model_ids.iter().position(|i| *i == prev_model).unwrap_or(0) as i32);
    a.set_chat_prov_names(strs(chat_names));
    a.set_chat_prov_index(chat_ids.iter().position(|i| i == chosen).unwrap_or(0) as i32);
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.st = st.clone();
        s.model_provs = model_ids;
        s.chat_provs = chat_ids;
    });
    a.set_providers(ModelRc::new(VecModel::from(rows)));
    a.set_env_key(st["env_key"].as_str().unwrap_or("").into());
    let cs = |k: &str| SharedString::from(cfg[k].as_str().unwrap_or(""));
    let n = |k: &str| match cfg[k].as_i64().unwrap_or(0) {
        0 => SharedString::default(),
        v => v.to_string().into(),
    };
    a.set_model_chat(cs("model_chat"));
    a.set_model_oc(cs("model_opencode"));
    let eff = cfg["effort"].as_str().unwrap_or("");
    a.set_effort_index(EFFORTS.iter().position(|e| *e == eff).unwrap_or(0) as i32);
    a.set_max_tokens(n("max_tokens"));
    a.set_limit_day(n("limit_day"));
    a.set_limit_month(n("limit_month"));
    a.set_limit_block(cfg["limit_block"].as_bool().unwrap_or(false));
    a.set_temperature(cfg["temperature"].as_f64().map(|t| t.to_string()).unwrap_or_default().into());
    let p = &cfg["perms"];
    if p.is_object() {
        a.set_perm_file(p["file"].as_bool().unwrap_or(false));
        a.set_perm_sel(p["selection"].as_bool().unwrap_or(false));
        a.set_perm_project(p["project"].as_bool().unwrap_or(false));
        a.set_perm_term(p["terminal"].as_bool().unwrap_or(false));
    }
    let convs = conv_rows(st);
    let sel = a.get_conv_sel().to_string();
    if !sel.is_empty() && !convs.iter().any(|c| c.id == sel) {
        a.set_conv_sel("".into());
        a.set_conv_msgs(ModelRc::default());
    }
    a.set_convs(ModelRc::new(VecModel::from(convs)));
    // El formulario del proveedor que se edita, al día (p. ej. la clave guardada).
    let pid = a.get_p_id().to_string();
    if !pid.is_empty() {
        match st["providers"].as_array().into_iter().flatten().find(|p| p["id"] == pid.as_str()) {
            Some(p) => a.set_p_key_saved(p["key"].as_str().unwrap_or("").into()),
            None => clear_form(ui),
        }
    }
    apply_usage(ui, &st["usage"]);
}

fn clear_form(ui: &MainWindow) {
    let a = g(ui);
    a.set_p_id("".into());
    a.set_p_name("".into());
    a.set_p_kind(0);
    a.set_p_url("".into());
    a.set_p_key("".into());
    a.set_p_key_saved("".into());
}

fn pick(ui: &MainWindow, id: &str) {
    let p = ST.with(|s| s.borrow().st["providers"].as_array().into_iter().flatten().find(|p| p["id"] == id).cloned());
    let Some(p) = p else { return };
    let a = g(ui);
    let s = |k: &str| SharedString::from(p[k].as_str().unwrap_or(""));
    a.set_p_id(s("id"));
    a.set_p_name(s("name"));
    let kind = p["kind"].as_str().unwrap_or("");
    a.set_p_kind(KINDS.iter().position(|k| *k == kind).unwrap_or(0) as i32);
    a.set_p_url(s("base_url"));
    a.set_p_key("".into());
    a.set_p_key_saved(s("key"));
    a.set_test_msg("".into());
}

fn save_provider(ui: &MainWindow, rpc: &Rpc, clear_key: bool) {
    let a = g(ui);
    let mut p = json!({
        "id": a.get_p_id().as_str(),
        "name": a.get_p_name().trim(),
        "kind": KINDS.get(a.get_p_kind().max(0) as usize).copied().unwrap_or("anthropic"),
        "base_url": a.get_p_url().trim(),
    });
    if clear_key {
        p["clear_key"] = json!(true);
    } else if !a.get_p_key().is_empty() {
        p["key"] = json!(a.get_p_key().trim());
    }
    // La clave no se queda en la UI más de lo necesario.
    a.set_p_key("".into());
    rpc.call("ai.provider.save", p);
}

fn use_model(ui: &MainWindow, rpc: &Rpc, id: &str, opencode: bool) {
    let a = g(ui);
    if opencode {
        // opencode quiere «proveedor/modelo».
        let idx = a.get_prov_index().max(0) as usize;
        let kind = ST.with(|s| {
            let s = s.borrow();
            let pid = s.model_provs.get(idx).cloned().unwrap_or_default();
            s.st["providers"].as_array().into_iter().flatten().find(|p| p["id"] == pid.as_str()).and_then(|p| p["kind"].as_str()).unwrap_or("anthropic").to_string()
        });
        a.set_model_oc(if id.contains('/') { id.into() } else { format!("{kind}/{id}").into() });
    } else {
        a.set_model_chat(id.into());
        // El modelo es de ese proveedor: el chat por API pasa a usarlo (el entorno = automático).
        let pid = ST.with(|s| s.borrow().model_provs.get(a.get_prov_index().max(0) as usize).cloned().unwrap_or_default());
        let pos = ST.with(|s| s.borrow().chat_provs.iter().position(|c| *c == pid).unwrap_or(0));
        a.set_chat_prov_index(pos as i32);
    }
    save_config(ui, rpc);
}

/// Primera carga al conectar (permisos y modelo para el chat); luego se pide al abrir el panel,
/// para no pisar lo que se esté editando ni leer el historial a cada refresco.
pub fn initial(rpc: &Rpc) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if !DONE.swap(true, Ordering::Relaxed) {
        rpc.call("ai.state", json!({}));
    }
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let a = g(ui);
    let w = ui.as_weak();
    let r = rpc.clone();
    a.on_shown(move || {
        if let Some(ui) = w.upgrade() {
            g(&ui).set_msg("".into());
        }
        r.call("ai.state", json!({}));
    });
    let w = ui.as_weak();
    a.on_prov_new(move || {
        if let Some(ui) = w.upgrade() {
            clear_form(&ui);
        }
    });
    let w = ui.as_weak();
    a.on_prov_pick(move |id| {
        if let Some(ui) = w.upgrade() {
            pick(&ui, &id);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_prov_save(move || {
        if let Some(ui) = w.upgrade() {
            save_provider(&ui, &r, false);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_prov_clear_key(move || {
        if let Some(ui) = w.upgrade() {
            save_provider(&ui, &r, true);
        }
    });
    let r = rpc.clone();
    a.on_prov_remove(move |id| r.call("ai.provider.remove", json!({ "id": id.as_str() })));
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_prov_test(move |id| {
        if let Some(ui) = w.upgrade() {
            g(&ui).set_test_msg("Probando la conexión…".into());
            g(&ui).set_msg("Probando la conexión…".into());
        }
        r.call("ai.provider.test", json!({ "id": id.as_str() }));
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_list_models(move || {
        let Some(ui) = w.upgrade() else { return };
        let a = g(&ui);
        let id = ST.with(|s| s.borrow().model_provs.get(a.get_prov_index().max(0) as usize).cloned().unwrap_or_else(|| ENV_ID.into()));
        a.set_busy(true);
        a.set_models(ModelRc::default());
        r.call("ai.models", json!({ "id": id }));
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_use_model(move |id, oc| {
        if let Some(ui) = w.upgrade() {
            use_model(&ui, &r, &id, oc);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_cfg_save(move || {
        if let Some(ui) = w.upgrade() {
            save_config(&ui, &r);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_perms_changed(move || {
        if let Some(ui) = w.upgrade() {
            save_config(&ui, &r);
        }
    });
    let r = rpc.clone();
    a.on_conv_open(move |id| r.call("ai.conv.open", json!({ "id": id.as_str() })));
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_conv_rename(move || {
        if let Some(ui) = w.upgrade() {
            let a = g(&ui);
            r.call("ai.conv.rename", json!({ "id": a.get_conv_sel().as_str(), "title": a.get_rename_text().trim() }));
        }
    });
    let r = rpc.clone();
    a.on_conv_delete(move |id| r.call("ai.conv.delete", json!({ "id": id.as_str() })));
    let r = rpc.clone();
    a.on_conv_export(move |id| r.call("ai.conv.export", json!({ "id": id.as_str() })));
    let r = rpc.clone();
    a.on_conv_resume(move |id| r.call("ai.conv.resume", json!({ "id": id.as_str() })));
}

fn conv_messages(res: &Value) -> Vec<(String, String)> {
    res["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| (m["role"].as_str().unwrap_or("").to_string(), m["text"].as_str().unwrap_or("").to_string()))
        .collect()
}

/// Respuestas de ai.*; true si era de este módulo.
pub fn on_result(ui: &MainWindow, _rpc: &Rpc, method: &str, res: &Value) -> bool {
    let a = g(ui);
    match method {
        "ai.state" | "ai.provider.save" | "ai.provider.remove" | "ai.config.save" | "ai.conv.rename" | "ai.conv.delete" => {
            if method == "ai.provider.save" {
                if let Some(id) = res["saved"].as_str() {
                    a.set_p_id(id.into());
                }
            }
            apply_state(ui, res);
            let msg = match method {
                "ai.provider.save" => "Proveedor guardado",
                "ai.provider.remove" => "Proveedor quitado",
                "ai.config.save" => "Guardado",
                "ai.conv.rename" => "Conversación renombrada",
                "ai.conv.delete" => "Conversación borrada",
                _ => "",
            };
            a.set_msg(msg.into());
            if method == "ai.conv.rename" {
                a.set_conv_title(a.get_rename_text());
            }
        }
        "ai.provider.test" => {
            // Arriba (siempre a la vista) y bajo la lista de proveedores.
            let m = res["msg"].as_str().unwrap_or("");
            a.set_test_msg(m.into());
            a.set_msg(m.into());
            apply_usage(ui, &res["usage"]);
        }
        "ai.models" => {
            a.set_busy(false);
            let rows: Vec<AiModelRow> = res["models"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| {
                    let s = |k: &str| SharedString::from(m[k].as_str().unwrap_or(""));
                    AiModelRow { id: s("id"), name: s("name"), detail: s("detail") }
                })
                .collect();
            a.set_msg(format!("{} modelos", rows.len()).into());
            a.set_models(ModelRc::new(VecModel::from(rows)));
            apply_usage(ui, &res["usage"]);
        }
        "ai.conv.open" => {
            let title = res["title"].as_str().unwrap_or("");
            a.set_conv_sel(res["id"].as_str().unwrap_or("").into());
            a.set_conv_title(title.into());
            a.set_rename_text(title.into());
            let msgs: Vec<AiMsgRow> = conv_messages(res).into_iter().map(|(role, text)| AiMsgRow { role: role.into(), text: text.into() }).collect();
            a.set_conv_msgs(ModelRc::new(VecModel::from(msgs)));
        }
        "ai.conv.export" => a.set_msg(format!("Exportada en {}", res["path"].as_str().unwrap_or("")).into()),
        "ai.conv.resume" => {
            crate::chat::load(ui, &conv_messages(res));
            a.set_open(false);
            ui.set_left_view("ai".into());
            ui.set_show_left(true);
            ui.set_status_text("conversación recuperada: sigue escribiendo en el chat (con la API de Claude conserva lo hablado)".into());
        }
        _ => return false,
    }
    true
}

pub fn on_error(ui: &MainWindow, method: &str, text: &str) {
    let a = g(ui);
    a.set_busy(false);
    if method == "ai.provider.test" {
        a.set_test_msg(format!("✗ {text}").into());
        a.set_msg(format!("✗ {text}").into());
    } else {
        a.set_msg(format!("⚠ {text}").into());
    }
}

/// Aviso ai_usage (tras cada respuesta de la API).
pub fn on_usage(ui: &MainWindow, p: &Value) {
    apply_usage(ui, p);
}

/// Estado para las pruebas e2e (guia.rs).
#[cfg(feature = "pruebas")]
pub fn state_json(ui: &MainWindow) -> Value {
    let a = g(ui);
    json!({
        "open": a.get_open(), "tab": a.get_tab().as_str(), "msg": a.get_msg().as_str(), "busy": a.get_busy(),
        "providers": a.get_providers().iter().map(|p| format!("{}|{}|{}|{}{}", p.id, p.name, p.kind, p.detail, if p.active { "|chat" } else { "" })).collect::<Vec<_>>(),
        "env_key": a.get_env_key().as_str(),
        "form": { "id": a.get_p_id().as_str(), "name": a.get_p_name().as_str(), "kind": a.get_p_kind(), "url": a.get_p_url().as_str(),
                  "key_len": a.get_p_key().chars().count(), "key_saved": a.get_p_key_saved().as_str() },
        "test": a.get_test_msg().as_str(), "confirm_remove": a.get_confirm_remove().as_str(),
        "prov_names": a.get_prov_names().iter().map(|s| s.to_string()).collect::<Vec<_>>(), "prov_index": a.get_prov_index(),
        "models": a.get_models().iter().take(20).map(|m| m.id.to_string()).collect::<Vec<_>>(),
        "chat_prov": a.get_chat_prov_names().iter().nth(a.get_chat_prov_index().max(0) as usize).map(|s| s.to_string()).unwrap_or_default(),
        "model_chat": a.get_model_chat().as_str(), "model_oc": a.get_model_oc().as_str(),
        "chat_kind": a.get_chat_kind().as_str(), "chat_label": a.get_chat_label().as_str(), "temperature": a.get_temperature().as_str(),
        "effort": EFFORTS.get(a.get_effort_index().max(0) as usize).copied().unwrap_or(""), "max_tokens": a.get_max_tokens().as_str(),
        "usage": [a.get_use_today().as_str(), a.get_use_month().as_str(), a.get_use_conv().as_str()],
        "rate": a.get_rate_lines().iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        "limits": [a.get_limit_day().as_str(), a.get_limit_month().as_str()], "limit_block": a.get_limit_block(),
        "convs": a.get_convs().iter().map(|c| format!("{}|{}", c.id, c.title)).collect::<Vec<_>>(),
        "conv_sel": a.get_conv_sel().as_str(), "conv_msgs": a.get_conv_msgs().row_count(),
        "perms": { "file": a.get_perm_file(), "selection": a.get_perm_sel(), "project": a.get_perm_project(), "terminal": a.get_perm_term() },
        "context": context(ui),
    })
}

/// Órdenes de prueba «ai:…» (main.rs test_cmd): hacen lo mismo que los controles del panel.
/// open | close | tab=<prov|models|usage|hist|perms> | new | pick=<n> | set=<campo>=<valor> |
/// save-prov | clear-key | test=<n> | remove=<n> (pide confirmar) | remove-ok=<n> | remove-no | models=<n> | use=<i> | use-oc=<i> | save |
/// perm=<file|sel|project|term>=<0|1> | conv-open=<n> | rename=<texto> | conv-export | conv-delete | conv-resume
/// (<n> = índice de la lista, desde 0).
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, _rpc: &Rpc, c: &str) {
    let a = g(ui);
    let (cmd, arg) = c.split_once('=').unwrap_or((c, ""));
    let idx = arg.parse::<usize>().unwrap_or(0);
    let prov_id = |i: usize| a.get_providers().row_data(i).map(|p| p.id).unwrap_or_default();
    match cmd {
        "open" => {
            a.set_open(true);
            a.invoke_shown();
        }
        "close" => a.set_open(false),
        "tab" => a.set_tab(arg.into()),
        "new" => a.invoke_prov_new(),
        "pick" => a.invoke_prov_pick(prov_id(idx)),
        "set" => {
            let (k, v) = arg.split_once('=').unwrap_or((arg, ""));
            match k {
                "name" => a.set_p_name(v.into()),
                "kind" => a.set_p_kind(KINDS.iter().position(|x| *x == v).unwrap_or(0) as i32),
                "url" => a.set_p_url(v.into()),
                "key" => a.set_p_key(v.into()),
                "model" => a.set_model_chat(v.into()),
                "model-oc" => a.set_model_oc(v.into()),
                "effort" => a.set_effort_index(EFFORTS.iter().position(|x| *x == v).unwrap_or(0) as i32),
                "max-tokens" => a.set_max_tokens(v.into()),
                "limit-day" => a.set_limit_day(v.into()),
                "limit-month" => a.set_limit_month(v.into()),
                "limit-block" => a.set_limit_block(v == "1"),
                "prov-index" => a.set_prov_index(v.parse().unwrap_or(0)),
                "chat-prov" => a.set_chat_prov_index(v.parse().unwrap_or(0)),
                "temperature" => a.set_temperature(v.into()),
                _ => {}
            }
        }
        "save-prov" => a.invoke_prov_save(),
        "clear-key" => a.invoke_prov_clear_key(),
        "test" => a.invoke_prov_test(prov_id(idx)),
        // Como en la fila: «Quitar» pide confirmación; «remove-ok» la acepta y «remove-no» la cancela.
        "remove" => a.set_confirm_remove(prov_id(idx)),
        "remove-ok" => {
            a.set_confirm_remove("".into());
            a.invoke_prov_remove(prov_id(idx));
        }
        "remove-no" => a.set_confirm_remove("".into()),
        "models" => {
            a.set_prov_index(idx as i32);
            a.invoke_list_models();
        }
        "use" | "use-oc" => {
            if let Some(m) = a.get_models().row_data(idx) {
                a.invoke_use_model(m.id, cmd == "use-oc");
            }
        }
        "save" => a.invoke_cfg_save(),
        "perm" => {
            let (k, v) = arg.split_once('=').unwrap_or((arg, "1"));
            let on = v == "1";
            match k {
                "file" => a.set_perm_file(on),
                "sel" => a.set_perm_sel(on),
                "project" => a.set_perm_project(on),
                "term" => a.set_perm_term(on),
                _ => return,
            }
            a.invoke_perms_changed();
        }
        "conv-open" => {
            if let Some(cv) = a.get_convs().row_data(idx) {
                a.invoke_conv_open(cv.id);
            }
        }
        "rename" => {
            a.set_rename_text(arg.into());
            a.invoke_conv_rename();
        }
        "conv-export" => a.invoke_conv_export(a.get_conv_sel()),
        "conv-delete" => a.invoke_conv_delete(a.get_conv_sel()),
        "conv-resume" => a.invoke_conv_resume(a.get_conv_sel()),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeros_y_tokens() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1234567), "1.234.567");
        assert_eq!(group(-1000), "-1.000");
        assert_eq!(tokens_text(&json!({"in": 1200, "out": 34})), "entrada 1.200 · salida 34 · total 1.234 tokens");
        assert_eq!(tokens_text(&Value::Null), "entrada 0 · salida 0 · total 0 tokens");
    }

    #[test]
    fn filas_de_proveedores_sin_clave_entera() {
        let st = json!({
            "chat_provider": "p1",
            "providers": [
                {"id": "p1", "name": "Trabajo", "kind": "anthropic", "base_url": "", "key": "…abcd", "has_key": true},
                {"id": "p2", "name": "Local", "kind": "ollama", "base_url": "http://localhost:11434", "key": "", "has_key": false}
            ]
        });
        let rows = provider_rows(&st);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].active && !rows[1].active);
        assert_eq!(rows[0].detail, "URL por defecto · clave …abcd");
        assert_eq!(rows[1].detail, "http://localhost:11434 · sin clave");
    }

    #[test]
    fn cabeceras_de_limite_con_nombre() {
        let usage = json!({"rate": {
            "p1": {"at": "10:00:00", "headers": ["anthropic-ratelimit-requests-remaining: 49"]},
            "env": {"at": "09:00:00", "headers": ["retry-after: 3"]}
        }});
        let provs = json!([{"id": "p1", "name": "Trabajo"}]);
        assert_eq!(
            rate_lines(&usage, &provs),
            vec!["# API de Claude (entorno) · 09:00:00", "retry-after: 3", "# Trabajo · 10:00:00", "anthropic-ratelimit-requests-remaining: 49"]
        );
        assert!(rate_lines(&json!({}), &provs).is_empty());
    }

    #[test]
    fn configuracion_desde_el_formulario() {
        let base = json!({"provider": "", "temperature": 0.5, "perms": {}});
        let f = Fields {
            provider: "p1".into(),
            model_chat: " claude-opus-5-5 ".into(),
            effort: 3,
            max_tokens: "8.000".into(),
            limit_day: "".into(),
            limit_month: "1000000".into(),
            limit_block: true,
            perms: [true, false, false, true],
            ..Default::default()
        };
        let c = config_value(&base, &f).unwrap();
        assert_eq!(c["provider"], "p1");
        assert_eq!(c["model_chat"], "claude-opus-5-5");
        assert_eq!(c["effort"], "high");
        assert_eq!(c["max_tokens"], 8000);
        assert_eq!(c["limit_day"], 0);
        assert_eq!(c["limit_month"], 1_000_000);
        assert_eq!(c["temperature"], 0.5, "lo que no está en el formulario se conserva");
        assert_eq!(c["perms"], json!({"file": true, "selection": false, "project": false, "terminal": true}));
        let mut bad = f.clone();
        bad.max_tokens = "200000".into();
        assert!(config_value(&base, &bad).is_err());
        bad.max_tokens = "mucho".into();
        assert!(config_value(&base, &bad).unwrap_err().contains("no es un número"));
        // Temperatura: sólo se toca si el formulario la muestra (OpenAI/Ollama).
        let mut t = f.clone();
        t.temperature = Some("0,7".into());
        assert_eq!(config_value(&base, &t).unwrap()["temperature"], 0.7);
        t.temperature = Some(" ".into());
        assert!(config_value(&base, &t).unwrap()["temperature"].is_null(), "vacío = la del modelo");
        t.temperature = Some("3".into());
        assert!(config_value(&base, &t).is_err());
    }

    #[test]
    fn proveedor_del_chat_y_cabecera() {
        let mut st = json!({
            "default_model": "claude-opus-5-5",
            "config": {"provider": "", "model_chat": ""},
            "providers": [
                {"id": "p1", "name": "Trabajo", "kind": "anthropic"},
                {"id": "p2", "name": "Local", "kind": "ollama"},
                {"id": "p3", "name": "Groq", "kind": "openai"}
            ]
        });
        let c = chat_choices(&st);
        assert_eq!(c.len(), 4, "automático y todos los proveedores");
        assert_eq!(c[1], (String::from("p1"), String::from("Trabajo"), String::new()));
        assert_eq!(c[2], ("p2".into(), "Local (Ollama)".into(), "ollama".into()));
        assert_eq!(c[3].1, "Groq (compatible con OpenAI)");
        assert_eq!(chat_label(&st), "claude-opus-5-5");
        st["config"] = json!({"provider": "p2", "model_chat": ""});
        assert_eq!(chat_label(&st), "Local · elige modelo en Gestionar IA");
        st["config"] = json!({"provider": "p2", "model_chat": "llama3.1:8b"});
        assert_eq!(chat_label(&st), "Local · llama3.1:8b");
        st["config"] = json!({"provider": "p1", "model_chat": "claude-sonnet-5"});
        assert_eq!(chat_label(&st), "claude-sonnet-5");
    }

    #[test]
    fn contexto_segun_permisos() {
        let all = context_value([true, true, true, true], "src/a.rs", "fn a() {}", "a()", "$ cargo\nok");
        assert_eq!(all["file"], "src/a.rs");
        assert!(all.get("file_text").is_none(), "con el proyecto no se manda el archivo entero");
        assert_eq!(all["selection"], "a()");
        assert_eq!(all["terminal"], "$ cargo\nok");
        let solo = context_value([true, false, false, false], "src/a.rs", "fn a() {}", "a()", "$ cargo");
        assert_eq!(solo["file_text"], "fn a() {}");
        assert!(solo.get("selection").is_none() && solo.get("terminal").is_none());
        assert_eq!(context_value([false; 4], "src/a.rs", "x", "y", "z"), json!({}));
    }

    #[test]
    fn conversaciones_en_lista() {
        let st = json!({"convs": [{"id": "20261226-101010-abcd", "title": "Hola", "updated": "2026-12-26 10:10", "provider": "claude-api", "model": "claude-opus-5-5", "in": 1000, "out": 500, "n": 4}]});
        let rows = conv_rows(&st);
        assert_eq!(rows[0].detail, "2026-12-26 10:10 · claude-api · claude-opus-5-5 · 4 mensajes · 1.500 tokens");
        assert_eq!(conv_messages(&json!({"messages": [{"role": "user", "text": "a"}]})), vec![("user".to_string(), "a".to_string())]);
    }
}
