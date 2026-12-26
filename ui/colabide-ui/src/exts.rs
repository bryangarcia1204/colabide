//! Gestor de extensiones (vista «Extensiones» y ficha con su README), al estilo VS Code.
//! Datos: vscode.list (instaladas y las de tu VS Code) y vscode.search (Open VSX).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{ExtRow, Exts, MainWindow, Rpc};

#[derive(Default)]
struct State {
    installed: Vec<Value>,
    available: Vec<Value>,
    market: Vec<Value>,
    busy: HashSet<String>,
    query: String,
    icons: HashMap<String, Option<slint::Image>>,
    detail: Option<String>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_string()
}

fn icon(st: &mut State, path: &str) -> Option<slint::Image> {
    if path.is_empty() {
        return None;
    }
    st.icons.entry(path.to_string()).or_insert_with(|| slint::Image::load_from_path(std::path::Path::new(path)).ok()).clone()
}

fn display_name(v: &Value) -> String {
    let n = s(v, "name");
    if n.is_empty() || n.starts_with('%') { s(v, "id") } else { n }
}

fn downloads(n: i64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1} M descargas", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.1} k descargas", n as f64 / 1e3),
        n => format!("{n} descargas"),
    }
}

/// ¿Encaja con lo buscado? (id, nombre, descripción, editor)
pub fn matches(v: &Value, q: &str) -> bool {
    let q = q.trim().to_lowercase();
    q.is_empty() || ["id", "name", "description", "publisher"].iter().any(|k| s(v, k).to_lowercase().contains(&q))
}

fn row(st: &mut State, v: &Value, section: &str) -> ExtRow {
    let id = s(v, "id");
    let name = display_name(v);
    let ic = icon(st, &s(v, "icon"));
    let extra = match section {
        "market" => downloads(v["downloads"].as_i64().unwrap_or(0)),
        _ if v["main"].as_bool() == Some(false) => "sin código (temas, gramáticas…)".into(),
        _ => match v["commands"].as_i64().unwrap_or(0) {
            0 => String::new(),
            1 => "1 comando".into(),
            n => format!("{n} comandos"),
        },
    };
    ExtRow {
        letter: name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
        busy: st.busy.contains(&id),
        id: id.into(),
        name: name.into(),
        publisher: s(v, "publisher").into(),
        version: s(v, "version").into(),
        description: s(v, "description").into(),
        section: section.into(),
        installed: section == "installed" || v["installed"].as_bool() == Some(true),
        disabled: v["disabled"].as_bool() == Some(true),
        main: v["main"].as_bool() != Some(false),
        has_icon: ic.is_some(),
        icon: ic.unwrap_or_default(),
        extra: extra.into(),
        icon_theme: v["icon_themes"][0]["id"].as_str().unwrap_or_default().into(),
        icon_theme_on: v["icon_themes"].as_array().into_iter().flatten().any(|t| t["id"].as_str() == Some(crate::icontheme::wanted().as_str()) && !crate::icontheme::wanted().is_empty()),
        supports: supports(v, section).into(),
    }
}

/// Patrón de archivo de VS Code (filenamePattern): *, ?, {a,b} y **/; sin «/» casa con el nombre.
pub fn glob_match(pat: &str, path: &str) -> bool {
    let pat = pat.trim_start_matches("**/");
    let target = if pat.contains('/') { path } else { path.rsplit('/').next().unwrap_or(path) };
    // Expandir {a,b} (un nivel basta para los patrones de las extensiones).
    if let (Some(a), Some(b)) = (pat.find('{'), pat.find('}'))
        && a < b
    {
        return pat[a + 1..b].split(',').any(|alt| glob_match(&format!("{}{}{}", &pat[..a], alt, &pat[b + 1..]), target));
    }
    fn m(p: &[u8], t: &[u8]) -> bool {
        match (p.first(), t.first()) {
            (None, None) => true,
            (Some(b'*'), _) => m(&p[1..], t) || (!t.is_empty() && m(p, &t[1..])),
            (Some(b'?'), Some(_)) => m(&p[1..], &t[1..]),
            (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => m(&p[1..], &t[1..]),
            _ => false,
        }
    }
    m(pat.as_bytes(), target.as_bytes())
}

/// Editor propio (prioridad «default») de una extensión instalada y activada para este archivo.
pub fn custom_editor_for(path: &str) -> Option<(String, String)> {
    ST.with(|st| {
        let st = st.borrow();
        for e in st.installed.iter().filter(|e| e["disabled"].as_bool() != Some(true)) {
            for c in e["custom_editors"].as_array().into_iter().flatten() {
                if c["priority"].as_str() == Some("option") {
                    continue;
                }
                if c["patterns"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|p| glob_match(p, path)) {
                    return Some((s(c, "view_type"), format!("{} ({})", s(c, "label"), display_name(e))));
                }
            }
        }
        None
    })
}

/// Qué de lo que aporta una extensión funciona aquí y qué todavía no (para que no falle en silencio).
pub fn supports(v: &Value, section: &str) -> String {
    const OK: &[(&str, &str)] = &[
        ("commands", "comandos (F1)"),
        ("languages", "lenguajes"),
        ("grammars", "gramáticas"),
        ("snippets", "fragmentos"),
        ("themes", "temas de color"),
        ("iconThemes", "tema de iconos"),
        ("customEditors", "editores propios (vista web)"),
        ("keybindings", "atajos"),
        ("menus", "menús"),
        ("taskDefinitions", "tareas"),
        ("walkthroughs", "guías"),
    ];
    const NOT_YET: &[(&str, &str)] = &[
        ("views", "vistas laterales"),
        ("viewsContainers", "vistas laterales"),
        ("debuggers", "depuración"),
        ("configuration", "sus ajustes"),
        ("notebookRenderer", "cuadernos"),
    ];
    let keys: Vec<&str> = v["contributes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let pick = |list: &[(&str, &'static str)]| {
        let mut out: Vec<&'static str> = Vec::new();
        for (k, label) in list {
            if keys.contains(k) && !out.contains(label) {
                out.push(label);
            }
        }
        out
    };
    let (mut ok, mut not) = (pick(OK), pick(NOT_YET));
    // Vistas web en la barra lateral: esas sí (las de árbol, todavía no).
    if v["web_views"].as_array().is_some_and(|w| !w.is_empty()) {
        ok.push("vistas web laterales");
        if let Some(i) = not.iter().position(|l| *l == "vistas laterales") {
            not[i] = "vistas laterales de árbol";
        }
    }
    let mut s = String::new();
    if section == "installed" && v["main"].as_bool() == Some(true) {
        s.push_str("Su código corre en el host de extensiones (diagnósticos, completado, barra de estado, terminales). ");
    }
    if !ok.is_empty() {
        s.push_str(&format!("Funciona aquí: {}.", ok.join(", ")));
    }
    if !not.is_empty() {
        s.push_str(&format!(" Aún no: {}.", not.join(", ")));
    }
    s.trim().to_string()
}

fn header(title: String) -> ExtRow {
    ExtRow { section: "header".into(), name: title.into(), ..Default::default() }
}

/// Filas de la vista: secciones con lo que encaja con la búsqueda.
fn rebuild(ui: &MainWindow) {
    let rows = ST.with(|st| {
        let mut st = st.borrow_mut();
        let q = st.query.clone();
        let inst: Vec<Value> = st.installed.iter().filter(|v| matches(v, &q)).cloned().collect();
        let have: HashSet<String> = st.installed.iter().map(|v| s(v, "id").to_lowercase()).collect();
        let avail: Vec<Value> = st.available.iter().filter(|v| !have.contains(&s(v, "id").to_lowercase()) && matches(v, &q)).cloned().collect();
        let market = st.market.clone();
        let mut out = vec![header(format!("INSTALADAS ({})", inst.len()))];
        out.extend(inst.iter().map(|v| row(&mut st, v, "installed")));
        if !avail.is_empty() {
            out.push(header(format!("EN TU VS CODE ({})", avail.len())));
            out.extend(avail.iter().map(|v| row(&mut st, v, "vscode")));
        }
        if !market.is_empty() {
            out.push(header(format!("OPEN VSX ({})", market.len())));
            out.extend(market.iter().map(|v| row(&mut st, v, "market")));
        }
        out
    });
    ui.global::<Exts>().set_rows(ModelRc::new(VecModel::from(rows)));
    refresh_detail(ui);
}

/// Aviso del gestor sobre el host de extensiones: la última caída y las extensiones cuya
/// versión nueva espera a «Reiniciar extensiones» (VS Code no reemplaza una activa en marcha).
pub fn restart_note(res: &Value) -> String {
    let mut out = Vec::new();
    let crashed = s(res, "crashed");
    if !crashed.is_empty() {
        out.push(format!("⚠ {crashed}"));
    }
    let ids: Vec<&str> = res["restart_needed"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !ids.is_empty() {
        out.push(format!("Hace falta reiniciar las extensiones para usar la versión nueva de: {}.", ids.join(", ")));
    }
    out.join("\n")
}

pub fn on_list(ui: &MainWindow, res: &Value) {
    let g = ui.global::<Exts>();
    g.set_restart_note(restart_note(res).into());
    g.set_can_restart(res["real"].as_bool() == Some(true));
    ST.with(|st| {
        let mut st = st.borrow_mut();
        st.installed = res["installed"].as_array().cloned().unwrap_or_default();
        crate::icontheme::set_available(crate::icontheme::available_from(&st.installed));
        st.available = res["available"].as_array().cloned().unwrap_or_default();
        st.busy.clear();
        // Lo instalado desde la tienda ya no sale como «Instalar».
        let have: HashSet<String> = st.installed.iter().map(|v| s(v, "id").to_lowercase()).collect();
        for m in st.market.iter_mut() {
            m["installed"] = json!(have.contains(&s(m, "id").to_lowercase()));
        }
    });
    rebuild(ui);
}

fn find(id: &str) -> Option<(Value, &'static str)> {
    ST.with(|st| {
        let st = st.borrow();
        let eq = |v: &&Value| s(v, "id").eq_ignore_ascii_case(id);
        st.installed.iter().find(eq).map(|v| (v.clone(), "installed"))
            .or_else(|| st.available.iter().find(eq).map(|v| (v.clone(), "vscode")))
            .or_else(|| st.market.iter().find(eq).map(|v| (v.clone(), "market")))
    })
}

/// La ficha abierta sigue al estado (activar/desactivar, instalar…).
fn refresh_detail(ui: &MainWindow) {
    let Some(id) = ST.with(|st| st.borrow().detail.clone()) else { return };
    if let Some((v, sec)) = find(&id) {
        let r = ST.with(|st| row(&mut st.borrow_mut(), &v, sec));
        ui.set_ext_detail(r);
    }
}

fn set_busy(ui: &MainWindow, id: &str, on: bool) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        if on { st.busy.insert(id.to_string()); } else { st.busy.remove(id); }
    });
    rebuild(ui);
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let g = ui.global::<Exts>();
    let r = rpc.clone();
    g.on_shown(move || r.call("vscode.list", json!({})));
    let w = ui.as_weak();
    g.on_filter(move |q| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|st| {
            let mut st = st.borrow_mut();
            st.query = q.to_string();
            if q.trim().is_empty() {
                st.market.clear();
            }
        });
        ui.global::<Exts>().set_msg("".into());
        rebuild(&ui);
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_search(move |q| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|st| st.borrow_mut().query = q.to_string());
        rebuild(&ui);
        if q.trim().len() >= 2 {
            ui.global::<Exts>().set_searching(true);
            r.call("vscode.search", json!({ "query": q.trim() }));
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_act(move |action, id| {
        let Some(ui) = w.upgrade() else { return };
        act(&ui, &r, &action, &id);
    });
}

fn act(ui: &MainWindow, rpc: &Rpc, action: &str, id: &str) {
    let g = ui.global::<Exts>();
    match action {
        "details" => {
            g.set_selected(id.into());
            ST.with(|st| st.borrow_mut().detail = Some(id.to_string()));
            if let Some((v, sec)) = find(id) {
                let r = ST.with(|st| row(&mut st.borrow_mut(), &v, sec));
                ui.set_ext_detail(r);
            }
            ui.set_ext_md(ModelRc::new(VecModel::from(Vec::new())));
            ui.set_ext_detail_msg("cargando…".into());
            ui.set_ext_detail_open(true);
            rpc.call("vscode.details", json!({ "id": id }));
        }
        "icon-theme" => {
            let tid = find(id).and_then(|(v, _)| v["icon_themes"][0]["id"].as_str().map(str::to_string)).unwrap_or_default();
            let on = crate::icontheme::wanted() == tid;
            crate::set_icon_theme(ui, if on { "" } else { &tid });
            rebuild(ui);
        }
        "close-details" => {
            ST.with(|st| st.borrow_mut().detail = None);
            g.set_selected("".into());
            ui.set_ext_detail_open(false);
        }
        "enable" | "disable" => {
            set_busy(ui, id, true);
            rpc.call("vscode.enable", json!({ "id": id, "on": action == "enable" }));
        }
        "remove" => {
            set_busy(ui, id, true);
            rpc.call("vscode.remove", json!({ "id": id }));
        }
        "install" => {
            let dir = find(id).map(|(v, _)| s(&v, "dir")).unwrap_or_default();
            if dir.is_empty() {
                return;
            }
            set_busy(ui, id, true);
            g.set_msg(format!("Instalando {id}…").into());
            rpc.call("vscode.install", json!({ "path": dir, "ext_id": id }));
        }
        "restart" => {
            g.set_msg("Reiniciando las extensiones…".into());
            rpc.call("vscode.restart", json!({}));
        }
        "market-install" => {
            set_busy(ui, id, true);
            g.set_msg(format!("Descargando {id} de Open VSX…").into());
            ui.set_ext_detail_msg("descargando…".into());
            rpc.call("vscode.market_install", json!({ "id": id }));
        }
        _ => rpc.call("vscode.list", json!({})),
    }
}

/// Respuestas de vscode.search / details / enable / install / market_install. true si era suya.
pub fn on_result(ui: &MainWindow, rpc: &Rpc, method: &str, params: &Value, res: &Value) -> bool {
    let g = ui.global::<Exts>();
    match method {
        "vscode.search" => {
            g.set_searching(false);
            let list = res["results"].as_array().cloned().unwrap_or_default();
            g.set_msg(if list.is_empty() { "Open VSX no encontró nada con eso.".into() } else { "".into() });
            ST.with(|st| st.borrow_mut().market = list);
            rebuild(ui);
        }
        "vscode.details" => {
            if ST.with(|st| st.borrow().detail.as_deref() != params["id"].as_str()) {
                return true; // ya se abrió otra
            }
            // Delante del README: lo que aporta aquí (atajos y sus conflictos, menús, guías…).
            let readme = format!("{}{}", crate::contrib::detail_md(params["id"].as_str().unwrap_or_default()), s(res, "readme"));
            let dir = s(&res["ext"], "dir");
            let root = (!dir.is_empty()).then(|| std::path::PathBuf::from(&dir));
            ui.set_ext_md(ModelRc::new(VecModel::from(crate::md::blocks(&readme, root.as_deref(), "README.md"))));
            ui.set_ext_detail_msg("".into());
        }
        "vscode.enable" => {
            let id = s(params, "id");
            let on = params["on"].as_bool() == Some(true);
            g.set_msg(if on { format!("{id} activada: sus temas ya se ven y su código arranca al abrir un archivo.") } else { format!("{id} desactivada: ya no se carga.") }.into());
            rpc.call("vscode.list", json!({}));
        }
        "vscode.remove" => {
            g.set_msg(format!("{} desinstalada.", s(params, "id")).into());
            rpc.call("vscode.list", json!({}));
        }
        "vscode.install" | "vscode.market_install" => {
            let id = if s(res, "id").is_empty() { s(params, "id") } else { s(res, "id") };
            if res["restart_needed"].as_bool() == Some(true) {
                g.set_msg(format!("{id} actualizada: la versión anterior sigue activa hasta que pulses «Reiniciar extensiones».").into());
                ui.set_ext_detail_msg("hace falta reiniciar las extensiones".into());
            } else {
                g.set_msg(format!("{id} instalada.").into());
                ui.set_ext_detail_msg("instalada".into());
            }
            rpc.call("vscode.list", json!({}));
        }
        "vscode.restart" => {
            let updated: Vec<&str> = res["updated"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let mut m = if res["restarted"].as_bool() == Some(true) {
                "Extensiones reiniciadas.".to_string()
            } else {
                "Host de extensiones parado: arrancará al abrir un archivo de un proyecto.".to_string()
            };
            if !updated.is_empty() {
                m.push_str(&format!(" Actualizadas: {}.", updated.join(", ")));
            }
            g.set_msg(m.into());
            rpc.call("vscode.list", json!({}));
        }
        _ => return false,
    }
    true
}

pub fn on_error(ui: &MainWindow, method: &str, params: &Value, msg: &str) -> bool {
    let g = ui.global::<Exts>();
    let id = s(params, "id");
    let id = if id.is_empty() { s(params, "ext_id") } else { id };
    match method {
        "vscode.search" => {
            g.set_searching(false);
            g.set_msg(format!("⚠ {msg}").into());
        }
        "vscode.open_custom" => ui.set_status_text(format!("⚠ No pude abrirlo con el editor de la extensión: {msg}").into()),
        "vscode.details" => ui.set_ext_detail_msg(format!("⚠ {msg}").into()),
        "vscode.restart" => g.set_msg(format!("⚠ No pude reiniciar las extensiones: {msg}").into()),
        "vscode.enable" | "vscode.remove" | "vscode.install" | "vscode.market_install" => {
            set_busy(ui, &id, false);
            g.set_msg(format!("⚠ {id}: {msg}").into());
            ui.set_ext_detail_msg(format!("⚠ {msg}").into());
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busqueda_local() {
        let m = json!({"main": true, "contributes": ["commands", "iconThemes", "customEditors", "views", "viewsContainers"]});
        let t = supports(&m, "installed");
        assert!(t.contains("comandos (F1), tema de iconos, editores propios (vista web)"), "{t}");
        assert!(t.contains("Aún no: vistas laterales."), "{t}");
        // Atajos, menús y guías ya se aplican leyendo el package.json (contrib.rs).
        let k = supports(&json!({"main": false, "contributes": ["keybindings", "menus", "walkthroughs"]}), "installed");
        assert_eq!(k, "Funciona aquí: atajos, menús, guías.");
        // Con vistas web en la barra: esas funcionan; las de árbol aún no.
        let m = json!({"main": true, "contributes": ["views", "viewsContainers"], "web_views": [{"id": "chat", "name": "Chat", "container": "c"}]});
        let t = supports(&m, "installed");
        assert!(t.contains("Funciona aquí: vistas web laterales.") && t.contains("Aún no: vistas laterales de árbol."), "{t}");
        assert!(glob_match("*.{db,sqlite,sqlite3}", "datos/app.SQLITE"));
        assert!(glob_match("**/*.db", "a/b/c.db"));
        assert!(!glob_match("*.db", "a/b/c.dbx"));
        let v = json!({"id": "ms-python.python", "name": "Python", "description": "Linting, depuración", "publisher": "ms-python"});
        assert!(matches(&v, "pyth"));
        assert!(matches(&v, "LINTING"));
        assert!(matches(&v, ""));
        assert!(!matches(&v, "rust"));
        assert_eq!(downloads(12_345), "12.3 k descargas");
        assert_eq!(display_name(&json!({"id": "a.b", "name": "%displayName%"})), "a.b");
    }

    #[test]
    fn aviso_de_reiniciar() {
        assert_eq!(restart_note(&json!({"restart_needed": [], "crashed": ""})), "");
        let t = restart_note(&json!({"restart_needed": ["a.b", "c.d"]}));
        assert!(t.contains("reiniciar las extensiones") && t.contains("a.b, c.d"), "{t}");
        let t = restart_note(&json!({"crashed": "El host se cerró", "restart_needed": ["a.b"]}));
        assert!(t.starts_with("⚠ El host se cerró") && t.contains("a.b"), "{t}");
    }
}
