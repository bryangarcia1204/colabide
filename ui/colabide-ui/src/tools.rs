//! Herramientas sueltas (Fase 10, punto 6). Las expresiones regulares se prueban aquí mismo con
//! fancy-regex (al escribir, con tope de retroceso para que una expresión catastrófica no cuelgue la
//! ventana); el resto lo calcula colabide-go en este equipo (tool.*). Nada se consulta en segundo
//! plano: sólo al pulsar o escribir.

use std::cell::RefCell;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};

use crate::{ToolDiff, ToolEnv, ToolKV, MainWindow, ToolPort, Rpc, ToolRx, Tools};

const RX_MAX_TEXT: usize = 1 << 20;
const RX_MAX_MATCHES: usize = 500;

#[derive(Default)]
struct State {
    cd_op: String,
    env_name: String,
    env: Vec<ToolEnv>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
    static CONFIRM: Timer = Timer::default();
}

fn t(ui: &MainWindow) -> Tools<'_> {
    ui.global::<Tools>()
}

fn s(v: &Value, k: &str) -> SharedString {
    match &v[k] {
        Value::String(x) => x.as_str().into(),
        Value::Null => SharedString::new(),
        x => x.to_string().into(),
    }
}

/// Resultado de probar una expresión: (información, ¿error?, coincidencias, texto reemplazado).
pub fn regex_test(pat: &str, flags: &str, text: &str, repl: &str) -> (String, bool, Vec<ToolRx>, String) {
    if pat.is_empty() {
        return ("Escribe una expresión.".into(), false, Vec::new(), String::new());
    }
    if text.len() > RX_MAX_TEXT {
        return ("El texto pasa de 1 MB.".into(), true, Vec::new(), String::new());
    }
    let full = if flags.is_empty() { pat.to_string() } else { format!("(?{flags}){pat}") };
    let re = match fancy_regex::RegexBuilder::new(&full).backtrack_limit(200_000).build() {
        Ok(r) => r,
        Err(e) => return (format!("Expresión no válida: {e}"), true, Vec::new(), String::new()),
    };
    let names: Vec<Option<String>> = re.capture_names().map(|n| n.map(String::from)).collect();
    let mut out = Vec::new();
    let mut count = 0usize;
    for (i, c) in re.captures_iter(text).enumerate() {
        let c = match c {
            Ok(c) => c,
            Err(e) => return (format!("Se ha detenido: {e} (la expresión retrocede demasiado)"), true, out, String::new()),
        };
        count += 1;
        if i >= RX_MAX_MATCHES {
            continue;
        }
        let m = c.get(0).expect("el grupo 0 siempre está");
        let line = 1 + text[..m.start()].matches('\n').count();
        let groups: Vec<String> = (1..c.len())
            .map(|g| {
                let label = names.get(g).cloned().flatten().unwrap_or_else(|| g.to_string());
                match c.get(g) {
                    Some(x) => format!("{label}=«{}»", x.as_str()),
                    None => format!("{label}=—"),
                }
            })
            .collect();
        out.push(ToolRx {
            label: format!("{} · línea {line}", i + 1).into(),
            text: format!("«{}»", m.as_str().replace('\n', "⏎")).into(),
            groups: groups.join("  ").into(),
        });
    }
    let info = match count {
        0 => "Sin coincidencias.".to_string(),
        1 => "1 coincidencia.".to_string(),
        n if n > RX_MAX_MATCHES => format!("{n} coincidencias (se muestran las {RX_MAX_MATCHES} primeras)."),
        n => format!("{n} coincidencias."),
    };
    let replaced = if repl.is_empty() { String::new() } else { re.replace_all(text, repl).into_owned() };
    (info, false, out, replaced)
}

fn rx_run(ui: &MainWindow) {
    let tl = t(ui);
    let mut flags = String::new();
    if tl.get_rx_i() {
        flags.push('i');
    }
    if tl.get_rx_m() {
        flags.push('m');
    }
    if tl.get_rx_s() {
        flags.push('s');
    }
    let (info, bad, matches, replaced) = regex_test(&tl.get_rx_pattern(), &flags, &tl.get_rx_text(), &tl.get_rx_replace());
    tl.set_rx_info(info.into());
    tl.set_rx_bad(bad);
    tl.set_rx_matches(ModelRc::new(VecModel::from(matches)));
    tl.set_rx_result(replaced.into());
}

fn env_show(ui: &MainWindow, dirty: bool) {
    let rows = ST.with(|st| st.borrow().env.clone());
    t(ui).set_env_rows(ModelRc::new(VecModel::from(rows)));
    t(ui).set_env_dirty(dirty);
}

/// Herramientas de la lista, en su orden (la primera es la que se abre si no se usó ninguna).
pub const TOOLS: [&str; 8] = ["regex", "json", "jwt", "codec", "diff", "ports", "env", "disk"];

pub fn is_tool(t: &str) -> bool {
    TOOLS.contains(&t)
}

fn secret_like(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["pass", "secret", "token", "key", "credential", "auth", "url", "uri", "dsn", "conn", "private", "cert", "salt", "session", "cookie"]
        .iter()
        .any(|w| k.contains(w))
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    crate::disk::setup(ui, rpc);
    let tl = t(ui);
    let w = ui.as_weak();
    tl.on_shown(move || {
        let Some(ui) = w.upgrade() else { return };
        t(&ui).set_guest(ui.get_joined());
        if !t(&ui).get_open() {
            let tool = t(&ui).get_tool();
            t(&ui).invoke_pick(tool);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_pick(move |tool| {
        let Some(ui) = w.upgrade() else { return };
        crate::front_view(&ui, "tools");
        let tl = t(&ui);
        // La última herramienta usada se recuerda (ui.json): el icono de Herramientas vuelve a ella.
        let changed = tl.get_tool() != tool;
        tl.set_tool(tool.clone());
        if changed && is_tool(&tool) {
            crate::save_settings(&ui);
        }
        tl.set_guest(ui.get_joined());
        match tool.as_str() {
            "ports" => r.call("tool.ports", json!({})),
            "env" if !ui.get_joined() => {
                let name = ST.with(|st| st.borrow().env_name.clone());
                r.call("tool.env.load", json!({ "name": name }));
            }
            "regex" => rx_run(&ui),
            "disk" => crate::disk::shown(&ui, &r),
            _ => {}
        }
    });
    let w = ui.as_weak();
    tl.on_copy(move |text| {
        if let Some(ui) = w.upgrade() {
            ui.invoke_copy_text(text);
        }
    });
    let w = ui.as_weak();
    tl.on_rx_changed(move || {
        if let Some(ui) = w.upgrade() {
            rx_run(&ui);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_js_run(move |op| {
        let Some(ui) = w.upgrade() else { return };
        r.call("tool.json", json!({ "text": t(&ui).get_js_in().as_str(), "op": op.as_str() }));
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_jwt_run(move || {
        let Some(ui) = w.upgrade() else { return };
        let tok = t(&ui).get_jwt_in();
        if tok.trim().is_empty() {
            for f in [Tools::set_jwt_header, Tools::set_jwt_payload, Tools::set_jwt_notes] {
                f(&t(&ui), SharedString::new());
            }
            return;
        }
        r.call("tool.jwt", json!({ "token": tok.as_str(), "secret": t(&ui).get_jwt_secret().as_str() }));
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_cd_run(move |op| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|st| st.borrow_mut().cd_op = op.to_string());
        let op = if op.is_empty() { "b64enc".into() } else { op };
        r.call("tool.codec", json!({ "text": t(&ui).get_cd_in().as_str(), "op": op.as_str() }));
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_df_run(move || {
        let Some(ui) = w.upgrade() else { return };
        let tl = t(&ui);
        r.call("tool.diff", json!({ "a": tl.get_df_a().as_str(), "b": tl.get_df_b().as_str(), "ignore_space": tl.get_df_ignore() }));
    });
    let r = rpc.clone();
    tl.on_pt_refresh(move || r.call("tool.ports", json!({})));
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_pt_kill(move |pid| {
        let Some(ui) = w.upgrade() else { return };
        // Dos clics: el primero pregunta («¿Seguro?») y caduca a los 5 s.
        if t(&ui).get_pt_confirm() == pid {
            t(&ui).set_pt_confirm(0);
            r.call("tool.kill", json!({ "pid": pid }));
            return;
        }
        t(&ui).set_pt_confirm(pid);
        let w2 = ui.as_weak();
        CONFIRM.with(|c| {
            c.start(slint::TimerMode::SingleShot, std::time::Duration::from_secs(5), move || {
                if let Some(ui) = w2.upgrade() {
                    t(&ui).set_pt_confirm(0);
                }
            })
        });
    });
    let r = rpc.clone();
    tl.on_env_load(move |name| {
        ST.with(|st| st.borrow_mut().env_name = name.to_string());
        r.call("tool.env.load", json!({ "name": name.as_str() }));
    });
    let w = ui.as_weak();
    tl.on_env_set(move |i, k, v| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|st| {
            if let Some(r) = st.borrow_mut().env.get_mut(i as usize) {
                // Marcar como secreto al escribir una clave con pinta de serlo; no al revés
                // (lo que ya estaba oculto sigue oculto).
                r.secret = r.secret || secret_like(&k);
                r.key = k;
                r.value = v;
            }
        });
        // Sin volver a pintar la lista (se perdería el foco del campo): sólo el asterisco.
        t(&ui).set_env_dirty(true);
    });
    let w = ui.as_weak();
    tl.on_env_add(move || {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|st| st.borrow_mut().env.push(ToolEnv { key: "NUEVA_VARIABLE".into(), ..Default::default() }));
        env_show(&ui, true);
    });
    let w = ui.as_weak();
    tl.on_env_del(move |i| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|st| {
            let mut st = st.borrow_mut();
            if (i as usize) < st.env.len() {
                st.env.remove(i as usize);
            }
        });
        env_show(&ui, true);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_env_save(move || {
        let Some(ui) = w.upgrade() else { return };
        let (name, rows) = ST.with(|st| {
            let st = st.borrow();
            let rows: Vec<Value> = st.env.iter().map(|r| json!({ "key": r.key.as_str(), "value": r.value.as_str(), "comment": r.comment.as_str() })).collect();
            (st.env_name.clone(), rows)
        });
        let name = if name.is_empty() { t(&ui).get_env_files().row_data(t(&ui).get_env_file_index() as usize).map(|s| s.to_string()).unwrap_or_default() } else { name };
        r.call("tool.env.save", json!({ "name": name, "rows": rows }));
    });
}

pub fn on_result(ui: &MainWindow, rpc: &Rpc, method: &str, res: &Value) -> bool {
    if crate::disk::on_result(ui, rpc, method, res) {
        return true;
    }
    let tl = t(ui);
    match method {
        "tool.json" => {
            tl.set_js_msg(s(res, "error"));
            if res["error"].is_null() {
                tl.set_js_out(s(res, "out"));
            }
        }
        "tool.jwt" => {
            if !res["error"].is_null() {
                tl.set_jwt_notes(s(res, "error"));
                tl.set_jwt_state(2);
                tl.set_jwt_header(SharedString::new());
                tl.set_jwt_payload(SharedString::new());
            } else {
                tl.set_jwt_header(s(res, "header"));
                tl.set_jwt_payload(s(res, "payload"));
                tl.set_jwt_notes(format!("{} · {}", s(res, "alg"), s(res, "notes")).into());
                let bad = res["valid"] == false || res["expired"] == true;
                tl.set_jwt_state(if bad { 2 } else if res["valid"] == true { 1 } else { 0 });
            }
        }
        "tool.codec" => {
            let op = ST.with(|st| st.borrow().cd_op.clone());
            if !op.is_empty() {
                tl.set_cd_msg(s(res, "error"));
                if res["error"].is_null() {
                    tl.set_cd_out(s(res, "out"));
                }
            }
            if let Some(h) = res["hashes"].as_object() {
                let rows: Vec<ToolKV> = ["md5", "sha1", "sha256", "sha512", "crc32"]
                    .iter()
                    .map(|k| ToolKV { k: k.to_uppercase().into(), v: h.get(*k).and_then(|v| v.as_str()).unwrap_or_default().into() })
                    .collect();
                tl.set_hashes(ModelRc::new(VecModel::from(rows)));
            }
        }
        "tool.diff" => {
            let rows: Vec<ToolDiff> = res["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| {
                    let n = |k: &str| match l[k].as_i64() {
                        Some(0) | None => SharedString::new(),
                        Some(x) => x.to_string().into(),
                    };
                    ToolDiff { kind: s(l, "kind"), text: s(l, "text"), a: n("a"), b: n("b") }
                })
                .collect();
            let (add, del) = (res["added"].as_i64().unwrap_or(0), res["removed"].as_i64().unwrap_or(0));
            tl.set_df_info(if add + del == 0 { "Iguales.".into() } else { format!("+{add} −{del} líneas").into() });
            tl.set_df_lines(ModelRc::new(VecModel::from(rows)));
        }
        "tool.ports" => {
            let rows: Vec<ToolPort> = res
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| ToolPort {
                    proto: s(p, "proto"),
                    addr: s(p, "addr"),
                    port: p["port"].as_i64().unwrap_or(0) as i32,
                    pid: p["pid"].as_i64().unwrap_or(0) as i32,
                    process: s(p, "process"),
                    mine: p["mine"] == true,
                    public: p["public"] == true,
                })
                .collect();
            tl.set_pt_msg(format!("{} puertos escuchando.", rows.len()).into());
            tl.set_ports(ModelRc::new(VecModel::from(rows)));
        }
        "tool.kill" => {
            tl.set_pt_msg("Parado (SIGTERM).".into());
            let r = rpc.clone();
            Timer::single_shot(std::time::Duration::from_millis(400), move || r.call("tool.ports", json!({})));
        }
        "tool.env.load" => {
            let rows: Vec<ToolEnv> = res["rows"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| ToolEnv { key: s(r, "key"), value: s(r, "value"), secret: r["secret"] == true, comment: s(r, "comment") })
                .collect();
            let files: Vec<SharedString> = res["files"].as_array().into_iter().flatten().filter_map(|f| f.as_str().map(SharedString::from)).collect();
            let name = res["name"].as_str().unwrap_or(".env").to_string();
            let mut files = files;
            if !files.iter().any(|f| f.as_str() == name) {
                files.insert(0, name.as_str().into());
            }
            let idx = files.iter().position(|f| f.as_str() == name).unwrap_or(0);
            tl.set_env_files(ModelRc::new(VecModel::from(files)));
            tl.set_env_file_index(idx as i32);
            ST.with(|st| {
                let mut st = st.borrow_mut();
                st.env = rows;
                st.env_name = name.clone();
            });
            tl.set_env_reveal(false);
            tl.set_env_warning(s(res, "warning"));
            tl.set_env_msg(if res["exists"] == true { SharedString::new() } else { format!("{name} no existe: se creará al guardar.").into() });
            env_show(ui, false);
        }
        "tool.env.save" => {
            tl.set_env_warning(s(res, "warning"));
            tl.set_env_msg("Guardado.".into());
            let name = ST.with(|st| st.borrow().env_name.clone());
            rpc.call("tool.env.load", json!({ "name": name }));
        }
        _ => return false,
    }
    true
}

pub fn on_error(ui: &MainWindow, method: &str, text: &str) {
    if crate::disk::on_error(ui, method, text) {
        return;
    }
    let tl = t(ui);
    match method {
        "tool.json" => tl.set_js_msg(text.into()),
        "tool.jwt" => tl.set_jwt_notes(text.into()),
        "tool.codec" => tl.set_cd_msg(text.into()),
        "tool.diff" => tl.set_df_info(text.into()),
        "tool.ports" | "tool.kill" => tl.set_pt_msg(text.into()),
        _ => tl.set_env_msg(text.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn herramienta_recordada() {
        assert_eq!(TOOLS[0], "regex", "sin ninguna usada, la primera de la lista");
        assert!(is_tool("disk") && is_tool("env"));
        assert!(!is_tool("") && !is_tool("borrar-todo"), "un ui.json raro no deja una pestaña vacía");
    }

    #[test]
    fn expresiones() {
        let (info, bad, m, rep) = regex_test(r"(?<user>\w+)@(\w+)\.com", "", "ana@x.com y luis@yy.com", "$2:${user}");
        assert!(!bad, "{info}");
        assert_eq!(m.len(), 2);
        assert!(m[0].groups.contains("user=«ana»"), "{}", m[0].groups);
        assert_eq!(rep, "x:ana y yy:luis");
        // Mirar atrás y referencias (lo que el regex de Rust no tiene).
        let (_, bad, m, _) = regex_test(r"(?<=\$)\d+|(\w)\1", "", "$42 aa", "");
        assert!(!bad);
        assert_eq!(m.len(), 2);
        let (_, bad, m, _) = regex_test("^b", "im", "a\nB", "");
        assert!(!bad && m.len() == 1 && m[0].label.contains("línea 2"));
        let (info, bad, ..) = regex_test("(", "", "x", "");
        assert!(bad && info.contains("no válida"));
        // Retroceso catastrófico: se detiene en vez de colgar la ventana.
        let t0 = std::time::Instant::now();
        let (info, bad, ..) = regex_test(r"(a+)+\1b", "", &"a".repeat(40), "");
        assert!(bad, "{info}");
        assert!(t0.elapsed().as_secs() < 3);
    }
}
