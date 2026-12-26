//! Git en la UI (Fase 7): estado en el árbol, panel de control de código, comparación lado a
//! lado (con preparar/descartar por tramos), ramas, stash, historial, blame en línea,
//! conflictos de merge y GitHub. Todo lo hace el core del anfitrión (`doc.git`); aquí sólo
//! se pide y se pinta.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use slint::{Color, ComponentHandle, Model, ModelRc, VecModel};

use crate::editor::ED;
use crate::{DiffRow, GhItem, GitBranch, GitCommit, GitMark, GitRow, GitStash, MainWindow, Rpc};

/// Líneas iguales que se enseñan alrededor de cada tramo en la comparación.
const CONTEXT: usize = 4;

#[derive(Default)]
struct State {
    /// Comparación abierta: modo ("work", "staged", "commit"), ruta, commit y tramos.
    diff: Option<(String, String, String, Vec<Value>)>,
    /// Blame del archivo activo: (ruta, líneas, vigente).
    blame: Option<(String, Vec<Value>, bool)>,
    /// Confirmación pendiente (acción + ruta) y cuándo se pidió.
    confirm: Option<(String, Instant)>,
    /// Última consulta de CI (no más de una cada 30 s).
    checks_at: Option<Instant>,
    /// Commit que falló por falta de identidad: se repite al guardarla.
    pending_commit: Option<Value>,
    /// Ya se puso el mensaje de MERGE_MSG en este merge (si el usuario lo borra, no se repone).
    merge_filled: bool,
    /// Número de remotos en el último estado (si cambia, se refresca la sección GitHub).
    remotes: Option<u64>,
    /// Ya se preguntó a GitHub (gh repo view) con la sección abierta: no se repite en cada
    /// sondeo de 4 s (gasta un proceso y red); vuelve a false al refrescar, abrir la sección
    /// o cambiar los remotos.
    gh_checked: bool,
}

thread_local! {
    /// Ruta → código (M, A, U, D, R, C, I).
    static FILES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    static ST: RefCell<State> = RefCell::new(State::default());
    static STATUS_TIMER: slint::Timer = slint::Timer::default();
    static GUTTER_TIMER: slint::Timer = slint::Timer::default();
    static BLAME_TIMER: slint::Timer = slint::Timer::default();
    static POLL_TIMER: slint::Timer = slint::Timer::default();
    static GH_TIMER: slint::Timer = slint::Timer::default();
}

/// Con el panel de git a la vista, vuelve a pedir el estado cada pocos segundos: así salen
/// también los cambios hechos fuera del IDE (otra terminal, otro programa). Cerrado, no gasta nada.
pub fn start_poll(ui: &MainWindow, rpc: &Rpc) {
    let (rpc, weak) = (rpc.clone(), ui.as_weak());
    POLL_TIMER.with(|t| {
        t.start(slint::TimerMode::Repeated, Duration::from_secs(4), move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_show_left() && ui.get_left_view() == "git" && !ui.get_room_id().is_empty() && !ui.get_git_busy() {
                    call(&rpc, "status", json!({}));
                }
            }
        })
    });
}

fn rgb(hex: u32) -> Color {
    Color::from_rgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub fn color_of(code: &str) -> Color {
    rgb(match code {
        "M" => 0xe2c08d,
        "A" | "U" | "R" => 0x73c991,
        "D" => 0xc74e39,
        "C" => 0xe4676b,
        "I" => 0x6b717d,
        _ => 0xabb2bf,
    })
}

pub fn file_code(path: &str) -> Option<String> {
    FILES.with(|f| f.borrow().get(path).cloned())
}

/// Para el árbol: letra y color de un archivo; para una carpeta, un punto si dentro hay cambios.
pub fn decorate(path: &str, dir: bool) -> (String, Color) {
    FILES.with(|f| {
        let f = f.borrow();
        if let Some(c) = f.get(path) {
            return (if c == "I" { String::new() } else { c.clone() }, color_of(c));
        }
        if f.iter().any(|(p, c)| c == "I" && path.starts_with(p.as_str()) && path.as_bytes().get(p.len()) == Some(&b'/')) {
            return (String::new(), color_of("I"));
        }
        if dir {
            let pre = format!("{path}/");
            let worst = f.iter().filter(|(p, c)| *c != "I" && p.starts_with(&pre)).map(|(_, c)| c.as_str()).min_by_key(|c| match *c {
                "C" => 0,
                "D" => 1,
                "M" => 2,
                _ => 3,
            });
            if let Some(c) = worst {
                return ("•".into(), color_of(c));
            }
        }
        (String::new(), Color::from_argb_u8(0, 0, 0, 0))
    })
}

fn call(rpc: &Rpc, method: &str, extra: Value) {
    let mut req = json!({ "method": method });
    if let (Some(o), Some(e)) = (req.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    rpc.call("doc.git", req);
}

/// Pide el estado (agrupando peticiones seguidas) y, con el panel abierto, lo demás.
pub fn refresh_soon(rpc: &Rpc) {
    let rpc = rpc.clone();
    STATUS_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(250), move || call(&rpc, "status", json!({})))
    });
}

fn refresh_panel(ui: &MainWindow, rpc: &Rpc) {
    if !(ui.get_show_left() && ui.get_left_view() == "git") || !ui.get_git_repo() {
        return;
    }
    if ui.get_git_branches_open() {
        call(rpc, "branches", json!({}));
    }
    if ui.get_git_show_stash() {
        call(rpc, "stash_list", json!({}));
    }
    if ui.get_git_show_history() {
        let path = ED.with(|e| e.borrow().path.clone());
        ui.set_git_history_path(path.as_str().into());
        call(rpc, "log", json!({ "path": path, "limit": 30 }));
    }
    if ui.get_git_show_github() && !ST.with(|s| std::mem::replace(&mut s.borrow_mut().gh_checked, true)) {
        call(rpc, "gh_status", json!({}));
    }
}

/// La próxima vez que se refresque el panel se vuelve a preguntar a GitHub.
fn gh_recheck() {
    ST.with(|s| s.borrow_mut().gh_checked = false);
}

/// Tras escribir: marcas del margen, conflictos y blame (cada uno a su ritmo).
pub fn gutter_soon(ui: &MainWindow, rpc: &Rpc, delay_ms: u64) {
    let (rpc2, weak) = (rpc.clone(), ui.as_weak());
    GUTTER_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(delay_ms), move || {
            let (path, text) = ED.with(|e| {
                let e = e.borrow();
                (e.path.clone(), e.text.clone())
            });
            if let Some(ui) = weak.upgrade() {
                // Zonas «actual» / «entrante» y marcadores, para que el editor las pinte.
                ui.set_editor_conflict_zones(ModelRc::new(VecModel::from(conflict_zones(&text))));
                ui.set_editor_conflicts(crate::textops::conflicts(&text).len() as i32);
                ui.set_editor_conflict_file(file_code(&path).as_deref() == Some("C"));
            }
            if !path.is_empty() {
                call(&rpc2, "gutter", json!({ "path": path }));
            }
        })
    });
    // El blame deja de valer hasta que se pida otra vez (más despacio: es más caro).
    ST.with(|s| {
        if let Some(b) = s.borrow_mut().blame.as_mut() {
            b.2 = false;
        }
    });
    ui.set_blame_text("".into());
    let rpc3 = rpc.clone();
    BLAME_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(delay_ms.max(1200)), move || {
            let path = ED.with(|e| e.borrow().path.clone());
            if !path.is_empty() && file_code(&path).as_deref() != Some("U") && file_code(&path).as_deref() != Some("I") {
                call(&rpc3, "blame", json!({ "path": path }));
            }
        })
    });
}

/// Zonas de cada conflicto en líneas del documento (como VS Code): "marker" (<<<<<<< ||||||| ======= >>>>>>>,
/// atenuadas), "ours" (actual, HEAD, verde), "base" (ancestro común con diff3) y "theirs" (entrante, azul).
pub fn conflict_zones(text: &str) -> Vec<GitMark> {
    let line_of = |off: usize| text[..off.min(text.len())].matches('\n').count() as i32;
    let zone = |line: i32, count: i32, kind: &str| GitMark { line, count, kind: kind.into() };
    let mut out = Vec::new();
    for c in crate::textops::conflicts(text) {
        let (start, mid, end) = (line_of(c.start), line_of(c.mid), line_of(c.end_marker));
        let base = c.base.map(line_of);
        out.push(zone(start, 1, "marker"));
        let ours_end = base.unwrap_or(mid);
        if ours_end > start + 1 {
            out.push(zone(start + 1, ours_end - start - 1, "ours"));
        }
        if let Some(b) = base {
            out.push(zone(b, 1, "marker"));
            if mid > b + 1 {
                out.push(zone(b + 1, mid - b - 1, "base"));
            }
        }
        out.push(zone(mid, 1, "marker"));
        if end > mid + 1 {
            out.push(zone(mid + 1, end - mid - 1, "theirs"));
        }
        out.push(zone(end, 1, "marker"));
    }
    out
}

/// Hace un momento / hace 5 min / ayer / hace 3 días…
pub fn ago(ts: i64, now: i64) -> String {
    let d = (now - ts).max(0);
    match d {
        0..60 => "hace un momento".into(),
        60..3600 => format!("hace {} min", d / 60),
        3600..86400 => format!("hace {} h", d / 3600),
        86400..172800 => "ayer".into(),
        172800..2592000 => format!("hace {} días", d / 86400),
        2592000..31536000 => format!("hace {} meses", (d / 2592000).max(1)),
        _ => format!("hace {} años", d / 31536000),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Blame en línea (como GitLens): autor, fecha y mensaje de la línea del cursor.
pub fn caret_moved(ui: &MainWindow) {
    let (path, view) = ED.with(|e| {
        let e = e.borrow();
        (e.path.clone(), e.view.clone())
    });
    let caret = crate::vista::caret(ui).min(view.len());
    let caret = (0..=caret).rev().find(|&i| view.is_char_boundary(i)).unwrap_or(0);
    let line = view[..caret].matches('\n').count();
    let text = ST.with(|s| {
        let s = s.borrow();
        let (p, lines, valid) = s.blame.as_ref()?;
        if p != &path || !valid {
            return None;
        }
        let l = lines.get(line)?;
        let author = l["author"].as_str().unwrap_or("");
        if l["hash"].as_str().unwrap_or("").is_empty() {
            return Some("Sin commit todavía".to_string());
        }
        Some(format!("{author}, {} · {}", ago(l["time"].as_i64().unwrap_or(0), now()), l["summary"].as_str().unwrap_or("")))
    });
    match text {
        Some(t) => {
            let col = view.split('\n').nth(line).map(|l| l.chars().count()).unwrap_or(0);
            ui.set_blame_line(line as i32);
            ui.set_blame_col(col as i32);
            ui.set_blame_text(t.into());
        }
        None => ui.set_blame_text("".into()),
    }
}

pub fn editor_shown(ui: &MainWindow, rpc: &Rpc) {
    ui.set_git_marks(ModelRc::new(VecModel::<GitMark>::default()));
    ui.set_blame_text("".into());
    gutter_soon(ui, rpc, 0);
    crate::timeline::refresh_soon(ui, rpc, 150);
    if ui.get_git_show_history() && ui.get_show_left() && ui.get_left_view() == "git" {
        let path = ED.with(|e| e.borrow().path.clone());
        ui.set_git_history_path(path.as_str().into());
        call(rpc, "log", json!({ "path": path, "limit": 30 }));
    }
}

pub fn on_result(ui: &MainWindow, rpc: &Rpc, params: &Value, res: &Value) {
    if crate::timeline::on_result(ui, rpc, params, res) {
        return;
    }
    match params["method"].as_str().unwrap_or_default() {
        "status" => on_status(ui, rpc, res),
        "gutter" => {
            if ED.with(|e| e.borrow().path != res["path"].as_str().unwrap_or_default()) {
                return;
            }
            let marks: Vec<GitMark> = res["marks"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| GitMark {
                    line: m["line"].as_i64().unwrap_or(0) as i32,
                    count: m["count"].as_i64().unwrap_or(1) as i32,
                    kind: m["kind"].as_str().unwrap_or("").into(),
                })
                .collect();
            ui.set_git_marks(ModelRc::new(VecModel::from(marks)));
        }
        "blame" => {
            let path = res["path"].as_str().unwrap_or_default().to_string();
            let lines = res["lines"].as_array().cloned().unwrap_or_default();
            ST.with(|s| s.borrow_mut().blame = Some((path, lines, true)));
            caret_moved(ui);
        }
        "diff" | "show" => show_diff(ui, params, res),
        "branches" => {
            let list: Vec<GitBranch> = res["branches"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|b| GitBranch {
                    name: b["name"].as_str().unwrap_or("").into(),
                    current: b["current"].as_bool().unwrap_or(false),
                    upstream: b["upstream"].as_str().unwrap_or("").into(),
                })
                .collect();
            ui.set_git_branches(ModelRc::new(VecModel::from(list)));
        }
        "stash_list" => {
            let list: Vec<GitStash> = res["stashes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| GitStash {
                    sref: s["ref"].as_str().unwrap_or("").into(),
                    message: s["message"].as_str().unwrap_or("").into(),
                    when: ago(s["time"].as_i64().unwrap_or(0), now()).into(),
                })
                .collect();
            ui.set_git_stashes(ModelRc::new(VecModel::from(list)));
        }
        "log" => {
            let n = now();
            let list: Vec<GitCommit> = res["commits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| {
                    let h = c["hash"].as_str().unwrap_or("");
                    GitCommit {
                        hash: h.into(),
                        short: h.get(..7).unwrap_or(h).into(),
                        author: c["author"].as_str().unwrap_or("").into(),
                        when: ago(c["time"].as_i64().unwrap_or(0), n).into(),
                        subject: c["subject"].as_str().unwrap_or("").into(),
                    }
                })
                .collect();
            ui.set_git_history(ModelRc::new(VecModel::from(list)));
        }
        "gh_status" => {
            let ok = res["available"].as_bool().unwrap_or(false);
            ui.set_gh_available(ok);
            let (reason, no_remote) = gh_reason(res["reason"].as_str().unwrap_or(""));
            ui.set_gh_no_remote(!ok && no_remote);
            ui.set_gh_repo(if ok { res["repo"].as_str().unwrap_or("").into() } else { reason.into() });
            if ok {
                call(rpc, "gh_prs", json!({}));
                call(rpc, "gh_issues", json!({}));
                checks_maybe(rpc, true);
            }
        }
        "gh_prs" => {
            let list: Vec<GhItem> = res["prs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| GhItem {
                    number: p["number"].as_i64().unwrap_or(0) as i32,
                    title: p["title"].as_str().unwrap_or("").into(),
                    detail: format!(
                        "{} · {} → {}{}{}",
                        p["author"]["login"].as_str().unwrap_or(""),
                        p["headRefName"].as_str().unwrap_or(""),
                        p["baseRefName"].as_str().unwrap_or(""),
                        if p["isDraft"].as_bool().unwrap_or(false) { " · borrador" } else { "" },
                        match p["reviewDecision"].as_str().unwrap_or("") {
                            "APPROVED" => " · aprobado",
                            "CHANGES_REQUESTED" => " · cambios pedidos",
                            "REVIEW_REQUIRED" => " · falta revisión",
                            _ => "",
                        }
                    )
                    .into(),
                    url: p["url"].as_str().unwrap_or("").into(),
                })
                .collect();
            ui.set_gh_prs(ModelRc::new(VecModel::from(list)));
        }
        "gh_issues" => {
            let list: Vec<GhItem> = res["issues"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    let labels: Vec<&str> =
                        p["labels"].as_array().into_iter().flatten().filter_map(|l| l["name"].as_str()).collect();
                    GhItem {
                        number: p["number"].as_i64().unwrap_or(0) as i32,
                        title: p["title"].as_str().unwrap_or("").into(),
                        detail: format!(
                            "{}{}",
                            p["author"]["login"].as_str().unwrap_or(""),
                            if labels.is_empty() { String::new() } else { format!(" · {}", labels.join(", ")) }
                        )
                        .into(),
                        url: p["url"].as_str().unwrap_or("").into(),
                    }
                })
                .collect();
            ui.set_gh_issues(ModelRc::new(VecModel::from(list)));
        }
        "gh_checks" => {
            let run = res["runs"].as_array().and_then(|r| r.first()).cloned().unwrap_or(Value::Null);
            let (text, color) = if run.is_null() {
                (String::new(), rgb(0x6b717d))
            } else {
                let name = run["workflowName"].as_str().or(run["name"].as_str()).unwrap_or("CI");
                match (run["status"].as_str().unwrap_or(""), run["conclusion"].as_str().unwrap_or("")) {
                    ("completed", "success") => (format!("✓ {name}"), rgb(0x73c991)),
                    ("completed", "failure" | "timed_out" | "startup_failure") => (format!("✗ {name}"), rgb(0xe06c75)),
                    ("completed", c) => (format!("• {name}: {c}"), rgb(0xabb2bf)),
                    (s, _) => (format!("◌ {name}: {}", if s == "queued" { "en cola" } else { "en marcha" }), rgb(0xe5c07b)),
                }
            };
            ui.set_gh_ci(text.into());
            ui.set_gh_ci_color(color);
            ui.set_gh_ci_url(run["url"].as_str().unwrap_or("").into());
        }
        "identity" => {}
        "gh_auth" => {
            let authed = res["authed"].as_bool().unwrap_or(false);
            ui.set_gh_can_publish(authed);
            ui.set_gh_publish_hint(
                if authed {
                    ""
                } else if res["installed"].as_bool().unwrap_or(false) {
                    "Para publicar en GitHub inicia sesión: «gh auth login» en la terminal."
                } else {
                    "Para publicar en GitHub instala gh (GitHub CLI) e inicia sesión con «gh auth login»."
                }
                .into(),
            );
        }
        "config_identity" => {
            let global = res["global"].as_bool().unwrap_or(false);
            clear_notice(ui);
            ui.set_git_info(if global { "Identidad guardada para todos los repositorios" } else { "Identidad guardada para este repositorio" }.into());
            // El commit que falló se repite solo.
            if let Some(p) = ST.with(|s| s.borrow_mut().pending_commit.take()) {
                ui.set_git_busy(true);
                call(rpc, "commit", p);
            }
        }
        "remote_add" | "gh_publish" | "clone" => {
            ui.set_git_busy(false);
            clear_notice(ui);
            let info = match params["method"].as_str().unwrap_or_default() {
                "remote_add" => {
                    ui.set_git_remote_url("".into());
                    format!("Remoto {} añadido: pulsa Push para subir la rama", res["name"].as_str().unwrap_or("origin"))
                }
                "gh_publish" => format!(
                    "Publicado en GitHub{}{}",
                    res["url"].as_str().map(|u| format!(": {u}")).unwrap_or_default(),
                    if res["pushed"].as_bool().unwrap_or(false) { "" } else { " (sin commits todavía: haz commit y Push)" }
                ),
                _ => {
                    ui.set_git_clone_url("".into());
                    let into = res["into"].as_str().unwrap_or("");
                    ui.set_git_cloned(res["dir"].as_str().filter(|_| !into.is_empty()).unwrap_or("").into());
                    if into.is_empty() { "Repositorio clonado".to_string() } else { format!("Clonado en la carpeta {into}") }
                }
            };
            ui.set_git_info(info.into());
            refresh_soon(rpc);
            // La sección GitHub deja de decir "sin remoto".
            call(rpc, "gh_status", json!({}));
        }
        "reload_file" => {
            ui.set_disk_changed("".into());
            gutter_soon(ui, rpc, 50);
        }
        m => {
            let info = match m {
                "commit" => {
                    ui.set_git_message("".into());
                    let co = res["coauthors"].as_u64().unwrap_or(0);
                    format!(
                        "Commit {} ({} archivo(s){})",
                        res["commit"].as_str().unwrap_or(""),
                        res["files"].as_u64().unwrap_or(0),
                        if co > 0 { format!(", {co} coautor(es)") } else { String::new() }
                    )
                }
                "push" => "Enviado al remoto".into(),
                "fetch" => "Remoto consultado (fetch)".into(),
                "pull" | "merge" if res["conflicts"].as_bool().unwrap_or(false) => CONFLICTS_INFO.into(),
                "pull" => format!("Actualizado ({} archivo(s) abiertos recargados)", res["reloaded"].as_u64().unwrap_or(0)),
                "merge" => "Fusionado".into(),
                "merge_abort" => "Merge abortado".into(),
                "checkout" | "gh_pr_checkout" => "Rama cambiada".into(),
                "init" => "Repositorio creado".into(),
                "stash" => "Cambios guardados en el stash".into(),
                "stash_pop" | "stash_apply" => "Stash aplicado".into(),
                "discard" => "Cambios descartados".into(),
                "gh_pr_create" => {
                    ui.set_gh_form("".into());
                    gh_lists_now_and_later(rpc);
                    format!("PR creado: {}", res["url"].as_str().unwrap_or(""))
                }
                "gh_issue_create" => {
                    ui.set_gh_form("".into());
                    gh_lists_now_and_later(rpc);
                    format!("Issue creado: {}", res["url"].as_str().unwrap_or(""))
                }
                "gh_pr_review" => {
                    ui.set_gh_form("".into());
                    "Revisión enviada".into()
                }
                _ => String::new(),
            };
            if !info.is_empty() {
                clear_notice(ui);
                ui.set_git_info(info.into());
            }
            ui.set_git_busy(false);
            refresh_soon(rpc);
            gutter_soon(ui, rpc, 50);
            // La comparación abierta se vuelve a pedir (los tramos han cambiado).
            reopen_diff(rpc);
            if m.starts_with("gh_") {
                call(rpc, "gh_status", json!({}));
            }
        }
    }
}

/// Aviso del panel tras un conflicto de pull/merge (los botones están en la barra del editor).
const CONFLICTS_INFO: &str =
    "Hay conflictos: resuélvelos en el editor (Aceptar actual / entrante / las dos) y luego «Marcar como resuelto»";

pub fn on_error(ui: &MainWindow, params: &Value, text: &str) {
    match params["method"].as_str().unwrap_or_default() {
        // Sin sala, sin repo o sin permiso de lectura: no hay nada que enseñar.
        "status" | "gutter" | "blame" | "log" | "gh_checks" => {
            if params["method"] == "status" && text.to_lowercase().contains("not a git repository") {
                // Se quitó .git: fuera decoraciones del árbol y filas del panel.
                forget_repo(ui);
            } else if params["method"] == "status" && !text.contains("sala") {
                let (_, msg) = explain(text);
                show_error(ui, &msg, text);
            }
        }
        "identity" | "gh_auth" => {}
        "gh_prs" | "gh_issues" => ui.set_gh_repo(gh_reason(text).0.into()),
        "reload_file" => {
            ui.set_disk_changed("".into());
            ui.set_status_text(text.into());
        }
        m => {
            let (kind, msg) = explain(text);
            show_error(ui, &msg, text);
            ui.set_git_busy(false);
            match kind {
                // Sólo el anfitrión puede guardar su identidad (el commit lo hace su git).
                "identity" if !ui.get_joined() => {
                    if m == "commit" {
                        ST.with(|s| s.borrow_mut().pending_commit = Some(params.clone()));
                    }
                    ui.set_git_need("identity".into());
                }
                "identity" => show_error(ui, "El anfitrión no tiene configurada su identidad de Git (nombre y correo)", text),
                "no_remote" if !ui.get_joined() => ui.set_git_need("remote".into()),
                _ => {}
            }
        }
    }
}

/// Error en español en el panel; el texto original de git queda en «ver detalle».
fn show_error(ui: &MainWindow, msg: &str, raw: &str) {
    ui.set_git_info(msg.into());
    ui.set_git_detail(if msg.trim() == raw.trim() { "".into() } else { raw.trim().into() });
    ui.set_git_detail_open(false);
}

/// Quita el mensaje anterior del panel (y su detalle y formulario).
fn clear_notice(ui: &MainWindow) {
    ui.set_git_info("".into());
    ui.set_git_detail("".into());
    ui.set_git_detail_open(false);
    ui.set_git_need("".into());
}

/// La carpeta dejó de ser un repositorio: sin decoraciones ni filas.
fn forget_repo(ui: &MainWindow) {
    FILES.with(|f| f.borrow_mut().clear());
    ui.set_git_repo(false);
    ui.set_git_merging(false);
    ui.set_git_branch("".into());
    ui.set_git_rows(ModelRc::new(VecModel::<GitRow>::default()));
    ui.set_git_marks(ModelRc::new(VecModel::<GitMark>::default()));
    crate::refresh_tree(ui);
}

/// Tras crear un PR o un issue: las listas ya y otra vez en un momento (GitHub tarda un poco
/// en devolver lo recién creado en los listados).
fn gh_lists_now_and_later(rpc: &Rpc) {
    call(rpc, "gh_prs", json!({}));
    call(rpc, "gh_issues", json!({}));
    let rpc = rpc.clone();
    GH_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(2500), move || {
            call(&rpc, "gh_prs", json!({}));
            call(&rpc, "gh_issues", json!({}));
        })
    });
}

/// Errores de git más comunes, resumidos en español: (tipo, mensaje). Tipos: identity,
/// no_remote, no_upstream, remote_missing, rejected, auth, merging, local_changes,
/// no_commits, network; "" si no se reconoce (entonces el mensaje es el texto tal cual).
pub fn explain(raw: &str) -> (&'static str, String) {
    let l = raw.to_lowercase();
    let has = |ps: &[&str]| ps.iter().any(|p| l.contains(*p));
    let (kind, msg) = if has(&["author identity unknown", "please tell me who you are", "unable to auto-detect email", "empty ident name"]) {
        ("identity", "Git no sabe quién eres: escribe tu nombre y correo para firmar los commits")
    } else if has(&["no configured push destination", "no remote repository specified"]) {
        ("no_remote", "Este repositorio no tiene remoto: publícalo en GitHub o añade uno")
    } else if has(&["there is no tracking information", "has no upstream branch"]) {
        ("no_upstream", "Esta rama aún no está en el remoto: haz Push para publicarla")
    } else if has(&["you have not concluded your merge", "merge_head exists", "unmerged files", "unresolved conflict", "resolve your current index first", "needs merge"]) {
        ("merging", "Hay un merge a medias: resuelve los conflictos y haz commit, o aborta el merge")
    } else if has(&["non-fast-forward", "[rejected]", "fetch first", "updates were rejected"]) {
        ("rejected", "El remoto tiene cambios que no tienes: haz Pull primero")
    } else if has(&["authentication failed", "permission denied (publickey)", "could not read username", "could not read password", "terminal prompts disabled", "invalid username or password", "error: 403", "returned error: 403"]) {
        ("auth", "Falló la autenticación con el remoto: revisa tus credenciales (gh auth login, tu clave SSH o un token)")
    } else if has(&["does not appear to be a git repository", "repository not found", "no such remote"]) {
        ("remote_missing", "No se encuentra el repositorio remoto: comprueba que la URL está bien y que existe")
    } else if has(&["would be overwritten by"]) {
        ("local_changes", "Tienes cambios sin commit que se perderían: haz commit o stash antes")
    } else if has(&["src refspec", "does not have any commits yet"]) {
        ("no_commits", "Todavía no hay commits: haz un commit primero")
    } else if has(&["could not resolve host", "unable to access", "connection timed out", "connection refused", "network is unreachable"]) {
        ("network", "No se pudo conectar con el remoto (¿hay conexión?)")
    } else {
        return ("", raw.trim().to_string());
    };
    (kind, msg.to_string())
}

/// Por qué no hay GitHub, en español: (texto, true si es que no hay remoto de GitHub).
pub fn gh_reason(raw: &str) -> (String, bool) {
    let l = raw.to_lowercase();
    if l.contains("no git remotes found") {
        ("Este repositorio no tiene remoto de GitHub".into(), true)
    } else if l.contains("none of the git remotes") || l.contains("not a github") {
        ("El remoto de este repositorio no es de GitHub".into(), false)
    } else if l.contains("gh auth login") || l.contains("not logged") {
        ("gh no tiene sesión iniciada: ejecuta «gh auth login» en la terminal".into(), false)
    } else if l.contains("could not resolve") || l.contains("error connecting") {
        ("No se pudo conectar con GitHub (¿hay conexión?)".into(), false)
    } else {
        (raw.lines().next().unwrap_or("").trim().to_string(), false)
    }
}

/// El core avisa de que un archivo con cambios sin guardar cambió en disco (como VS Code:
/// «Recargar / Mantener el mío»).
pub fn disk_changed(ui: &MainWindow, path: &str) {
    ui.set_disk_changed(path.into());
}

/// Comandos «Git: …» de la paleta (Ctrl+Mayús+P): abren el panel y hacen lo mismo que sus botones.
pub fn command(ui: &MainWindow, rpc: &Rpc, what: &str) {
    crate::run_command(ui, rpc, "git");
    match what {
        "commit" | "pull" | "push" | "fetch" | "stash" | "merge-abort" => action(ui, rpc, what, ""),
        "publish" => action(ui, rpc, "publish", ""),
        "remote-add" => action(ui, rpc, "need", "remote-url"),
        "clone" => action(ui, rpc, "need", "clone"),
        "branch-new" | "checkout" => {
            ui.set_git_branches_open(true);
            call(rpc, "branches", json!({}));
            clear_notice(ui);
            ui.set_git_info(
                if what == "checkout" { "Elige la rama en la lista" } else { "Escribe el nombre de la rama nueva y pulsa Intro" }.into(),
            );
        }
        _ => {}
    }
}

fn checks_maybe(rpc: &Rpc, force: bool) {
    let due = ST.with(|s| {
        let mut s = s.borrow_mut();
        let due = force || s.checks_at.is_none_or(|t| t.elapsed() > Duration::from_secs(30));
        if due {
            s.checks_at = Some(Instant::now());
        }
        due
    });
    if due {
        call(rpc, "gh_checks", json!({}));
    }
}

fn on_status(ui: &MainWindow, rpc: &Rpc, res: &Value) {
    let repo = res["repo"].as_bool().unwrap_or(false);
    ui.set_git_repo(repo);
    let merging = res["merging"].as_bool().unwrap_or(false);
    ui.set_git_merging(merging);
    // Como VS Code: con un merge en curso el mensaje del commit sale de .git/MERGE_MSG
    // (una vez por merge: si el usuario lo borra o lo cambia, no se repone).
    let fill = ST.with(|s| {
        let mut s = s.borrow_mut();
        if !merging {
            s.merge_filled = false;
            return None;
        }
        if s.merge_filled {
            return None;
        }
        let m = merge_subject(res["merge_msg"].as_str().unwrap_or(""))?;
        s.merge_filled = true;
        Some(m)
    });
    if let Some(m) = fill {
        if ui.get_git_message().trim().is_empty() {
            ui.set_git_message(m.into());
        }
    }
    // Remoto añadido o quitado (también desde la terminal): la sección GitHub se rehace.
    let remotes = res["remotes"].as_u64();
    let changed = ST.with(|s| {
        let mut s = s.borrow_mut();
        let changed = repo && s.remotes.is_some() && s.remotes != remotes;
        s.remotes = if repo { remotes } else { None };
        changed
    });
    if changed {
        gh_recheck();
    }
    let files = res["files"].as_array().cloned().unwrap_or_default();
    FILES.with(|f| {
        let mut f = f.borrow_mut();
        f.clear();
        for x in &files {
            f.insert(x["path"].as_str().unwrap_or_default().to_string(), x["code"].as_str().unwrap_or_default().to_string());
        }
    });
    let branch = res["branch"].as_str().unwrap_or_default();
    let (ahead, behind) = (res["ahead"].as_i64().unwrap_or(0), res["behind"].as_i64().unwrap_or(0));
    let mut b = if repo { branch.to_string() } else { String::new() };
    if ahead > 0 {
        b.push_str(&format!(" ↑{ahead}"));
    }
    if behind > 0 {
        b.push_str(&format!(" ↓{behind}"));
    }
    ui.set_git_branch(b.into());
    ui.set_git_rows(ModelRc::new(VecModel::from(rows(&files))));
    crate::refresh_tree(ui);
    gutter_soon(ui, rpc, 0);
    refresh_panel(ui, rpc);
    // CI en la barra de estado si hay GitHub (como mucho cada 30 s).
    if repo && ui.get_gh_available() {
        checks_maybe(rpc, false);
    }
}

/// Línea para el campo del mensaje (de una sola línea) a partir de MERGE_MSG ya limpio.
pub fn merge_subject(msg: &str) -> Option<String> {
    msg.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).map(String::from)
}

/// Filas del panel: "Cambios preparados" y "Cambios" (como VS Code).
pub fn rows(files: &[Value]) -> Vec<GitRow> {
    let mut staged = Vec::new();
    let mut changes = Vec::new();
    for f in files {
        let path = f["path"].as_str().unwrap_or_default();
        let (x, y) = (f["index"].as_str().unwrap_or("."), f["work"].as_str().unwrap_or("."));
        if x == "!" {
            continue;
        }
        let (name, dir) = match path.rsplit_once('/') {
            Some((d, n)) => (n, d),
            None => (path, ""),
        };
        let row = |staged: bool, code: &str| GitRow {
            path: path.into(),
            name: name.into(),
            dir: dir.into(),
            code: code.into(),
            color: color_of(code),
            staged,
            header: false,
            count: 0,
        };
        let code = f["code"].as_str().unwrap_or("M");
        if code == "C" {
            changes.push(row(false, "C"));
            continue;
        }
        if x != "." && x != "?" {
            staged.push(row(true, if x == "A" { "A" } else if x == "D" { "D" } else if x == "R" { "R" } else { "M" }));
        }
        if y != "." {
            changes.push(row(false, if y == "?" { "U" } else if y == "D" { "D" } else { "M" }));
        }
    }
    let header = |name: &str, staged: bool, n: usize| GitRow {
        name: name.into(),
        header: true,
        staged,
        count: n as i32,
        color: color_of(""),
        ..Default::default()
    };
    let mut out = Vec::new();
    if !staged.is_empty() {
        out.push(header("Cambios preparados", true, staged.len()));
        out.extend(staged);
    }
    if !changes.is_empty() {
        out.push(header("Cambios", false, changes.len()));
        out.extend(changes);
    }
    out
}

// ---------------- comparación lado a lado ----------------

fn split_lines(s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    s.strip_suffix('\n').unwrap_or(s).split('\n').map(|l| l.trim_end_matches('\r').replace('\t', "    ")).collect()
}

/// Filas alineadas (original | actual) con contexto alrededor de cada tramo.
pub fn diff_rows(orig: &str, cur: &str, hunks: &[Value]) -> Vec<DiffRow> {
    let (a, b) = (split_lines(orig), split_lines(cur));
    let mut out = Vec::new();
    let same = |out: &mut Vec<DiffRow>, i: usize, j: usize| {
        out.push(DiffRow {
            left_no: (i + 1).to_string().into(),
            left: a.get(i).cloned().unwrap_or_default().into(),
            right_no: (j + 1).to_string().into(),
            right: b.get(j).cloned().unwrap_or_default().into(),
            kind: "same".into(),
            hunk: -1,
        })
    };
    let fold = |out: &mut Vec<DiffRow>, n: usize| {
        out.push(DiffRow { left: format!("⋯ {n} líneas iguales").into(), kind: "fold".into(), hunk: -1, ..Default::default() })
    };
    let (mut pa, mut pb) = (0usize, 0usize);
    let n = hunks.len();
    for (k, h) in hunks.iter().enumerate() {
        let g = |s: &str| h[s].as_u64().unwrap_or(0) as usize;
        let (ha, hal, hb, hbl) = (g("a"), g("a_len"), g("b"), g("b_len"));
        let len = ha.saturating_sub(pa);
        let head = if k == 0 { 0 } else { CONTEXT };
        if len > head + CONTEXT + 1 {
            (0..head).for_each(|d| same(&mut out, pa + d, pb + d));
            fold(&mut out, len - head - CONTEXT);
            (len - CONTEXT..len).for_each(|d| same(&mut out, pa + d, pb + d));
        } else {
            (0..len).for_each(|d| same(&mut out, pa + d, pb + d));
        }
        out.push(DiffRow { kind: "hunk".into(), hunk: k as i32, left: format!("Tramo {} de {n}", k + 1).into(), ..Default::default() });
        for d in 0..hal.max(hbl) {
            let (l, r) = (d < hal, d < hbl);
            out.push(DiffRow {
                left_no: if l { (ha + d + 1).to_string().into() } else { "".into() },
                left: if l { a.get(ha + d).cloned().unwrap_or_default().into() } else { "".into() },
                right_no: if r { (hb + d + 1).to_string().into() } else { "".into() },
                right: if r { b.get(hb + d).cloned().unwrap_or_default().into() } else { "".into() },
                kind: if l && r { "mod" } else if l { "del" } else { "add" }.into(),
                hunk: k as i32,
            });
        }
        pa = ha + hal;
        pb = hb + hbl;
    }
    let rest = a.len().saturating_sub(pa);
    if n > 0 && rest > CONTEXT + 1 {
        (0..CONTEXT).for_each(|d| same(&mut out, pa + d, pb + d));
        fold(&mut out, rest - CONTEXT);
    } else {
        (0..rest).for_each(|d| same(&mut out, pa + d, pb + d));
    }
    out
}

fn show_diff(ui: &MainWindow, params: &Value, res: &Value) {
    let path = res["path"].as_str().unwrap_or_default().to_string();
    let (mode, hash) = if params["method"] == "show" {
        ("commit".to_string(), res["hash"].as_str().unwrap_or("").to_string())
    } else if res["staged"].as_bool().unwrap_or(false) {
        ("staged".to_string(), String::new())
    } else {
        ("work".to_string(), String::new())
    };
    let hunks = res["hunks"].as_array().cloned().unwrap_or_default();
    let (orig, cur) = (res["original"].as_str().unwrap_or(""), res["current"].as_str().unwrap_or(""));
    ui.set_diff_rows(ModelRc::new(VecModel::from(diff_rows(orig, cur, &hunks))));
    let title = match mode.as_str() {
        "commit" => format!("{path} · commit {}", hash.get(..7).unwrap_or(&hash)),
        "staged" => format!("{path} · último commit ↔ preparado"),
        _ => format!("{path} · preparado ↔ actual"),
    };
    ui.set_diff_title(title.into());
    ui.set_diff_mode(mode.as_str().into());
    ui.set_diff_info(
        if hunks.is_empty() {
            "Sin diferencias".to_string()
        } else {
            format!("{} tramo(s){}", hunks.len(), if res["original"].is_null() { " · archivo nuevo" } else { "" })
        }
        .into(),
    );
    ui.set_diff_visible(true);
    ST.with(|s| s.borrow_mut().diff = Some((mode, path, hash, hunks)));
}

/// Comparación de una versión cualquiera (línea de tiempo) con el texto actual, sin botones de tramo.
pub fn show_compare(ui: &MainWindow, res: &Value, title: &str) {
    let path = res["path"].as_str().unwrap_or_default().to_string();
    let hunks = res["hunks"].as_array().cloned().unwrap_or_default();
    let (orig, cur) = (res["original"].as_str().unwrap_or(""), res["current"].as_str().unwrap_or(""));
    ui.set_diff_rows(ModelRc::new(VecModel::from(diff_rows(orig, cur, &hunks))));
    ui.set_diff_title(title.into());
    ui.set_diff_mode("timeline".into());
    ui.set_diff_info(if hunks.is_empty() { "Igual que ahora".to_string() } else { format!("{} tramo(s)", hunks.len()) }.into());
    ui.set_diff_visible(true);
    ST.with(|s| s.borrow_mut().diff = Some(("timeline".into(), path, String::new(), hunks)));
}

fn reopen_diff(rpc: &Rpc) {
    let d = ST.with(|s| s.borrow().diff.clone());
    if let Some((mode, path, hash, _)) = d {
        match mode.as_str() {
            "commit" => call(rpc, "show", json!({ "path": path, "hash": hash })),
            "timeline" => {}
            m => call(rpc, "diff", json!({ "path": path, "staged": m == "staged" })),
        }
    }
}

pub fn close_diff(ui: &MainWindow) {
    ui.set_diff_visible(false);
    ST.with(|s| s.borrow_mut().diff = None);
}

// ---------------- conflictos ----------------

/// Resuelve el conflicto del cursor (o el siguiente): "ours", "theirs", "both" o "next".
pub fn conflict(ui: &MainWindow, rpc: &Rpc, choice: &str) {
    let doc = ED.with(|e| e.borrow().text.clone());
    let cs = crate::textops::conflicts(&doc);
    if cs.is_empty() {
        return;
    }
    let caret = crate::selection_doc(ui).1;
    if choice == "next" {
        let c = cs.iter().find(|c| c.start > caret).unwrap_or(&cs[0]);
        crate::select_doc(ui, c.start, c.start);
        return;
    }
    let c = cs.iter().find(|c| caret >= c.start && caret < c.end).or_else(|| cs.iter().find(|c| c.start >= caret)).unwrap_or(&cs[0]);
    crate::apply_op(ui, rpc, crate::textops::resolve(&doc, *c, choice));
    gutter_soon(ui, rpc, 0);
}

// ---------------- acciones ----------------

/// Las acciones que borran algo piden un segundo clic en 4 s.
fn confirmed(ui: &MainWindow, key: &str, question: &str) -> bool {
    let ok = ST.with(|s| {
        let mut s = s.borrow_mut();
        let ok = s.confirm.as_ref().is_some_and(|(k, t)| k == key && t.elapsed() < Duration::from_secs(4));
        s.confirm = if ok { None } else { Some((key.to_string(), Instant::now())) };
        ok
    });
    if !ok {
        ui.set_git_info(format!("{question} Pulsa otra vez para confirmar.").into());
    }
    ok
}

fn open_url(ui: &MainWindow, url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    if let Err(e) = std::process::Command::new("xdg-open").arg(url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
        ui.set_git_info(format!("no se pudo abrir el navegador: {e}").into());
    }
}

pub fn action(ui: &MainWindow, rpc: &Rpc, what: &str, arg: &str) {
    let busy = |ui: &MainWindow, info: &str| {
        ui.set_git_busy(true);
        ui.set_git_info(info.into());
    };
    if crate::timeline::action(ui, rpc, what, arg) {
        return;
    }
    match what {
        "refresh" => {
            // Refrescar empieza de cero: fuera el mensaje o error anterior.
            clear_notice(ui);
            ui.set_git_cloned("".into());
            gh_recheck();
            refresh_soon(rpc);
            ST.with(|s| s.borrow_mut().checks_at = None);
        }
        "detail-toggle" => ui.set_git_detail_open(!ui.get_git_detail_open()),
        // Formularios del panel: identity | remote | remote-url | publish | clone.
        "need" => {
            clear_notice(ui);
            ui.set_git_need(arg.into());
            if arg == "remote" || arg == "publish" {
                call(rpc, "gh_auth", json!({}));
            }
        }
        "need-cancel" => {
            ui.set_git_need("".into());
            ST.with(|s| s.borrow_mut().pending_commit = None);
        }
        "identity-save" => {
            let (name, email) = (ui.get_git_id_name().trim().to_string(), ui.get_git_id_email().trim().to_string());
            if name.is_empty() || !email.contains('@') {
                ui.set_git_info("Escribe tu nombre y un correo válido".into());
                return;
            }
            call(rpc, "config_identity", json!({ "name": name, "email": email, "global": arg == "global" }));
        }
        "publish" => action(ui, rpc, "need", "publish"),
        "publish-go" => {
            busy(ui, "Publicando en GitHub…");
            call(rpc, "gh_publish", json!({ "private": ui.get_gh_publish_private() }));
        }
        "remote-add" => {
            let url = ui.get_git_remote_url().trim().to_string();
            if url.is_empty() {
                ui.set_git_info("Escribe la URL del remoto".into());
                return;
            }
            busy(ui, "");
            call(rpc, "remote_add", json!({ "url": url, "name": "origin" }));
        }
        "clone" => {
            let url = ui.get_git_clone_url().trim().to_string();
            if url.is_empty() {
                ui.set_git_info("Escribe la URL del repositorio".into());
                return;
            }
            busy(ui, "Clonando…");
            call(rpc, "clone", json!({ "url": url }));
        }
        "open-cloned" => {
            let dir = ui.get_git_cloned().to_string();
            ui.set_git_cloned("".into());
            if !dir.is_empty() {
                crate::open_folder(ui, rpc, &dir);
            }
        }
        "disk-reload" => {
            let p = ui.get_disk_changed().to_string();
            if !p.is_empty() {
                call(rpc, "reload_file", json!({ "path": p }));
            }
        }
        "disk-keep" => ui.set_disk_changed("".into()),
        "open" => crate::open_file(ui, rpc, arg),
        "diff" => call(rpc, "diff", json!({ "path": arg })),
        "diff-staged" => call(rpc, "diff", json!({ "path": arg, "staged": true })),
        "diff-close" => close_diff(ui),
        "diff-open-file" => {
            let p = ST.with(|s| s.borrow().diff.as_ref().map(|d| d.1.clone()));
            close_diff(ui);
            if let Some(p) = p {
                crate::open_file(ui, rpc, &p);
            }
        }
        "hunk-stage" | "hunk-unstage" | "hunk-discard" => {
            let Ok(i) = arg.parse::<usize>() else { return };
            let d = ST.with(|s| s.borrow().diff.clone());
            let Some((_, path, _, hunks)) = d else { return };
            let Some(h) = hunks.get(i).cloned() else { return };
            if what == "hunk-discard" && !confirmed(ui, &format!("hunk:{path}:{i}"), "¿Descartar este tramo?") {
                return;
            }
            let m = match what {
                "hunk-stage" => "stage_hunk",
                "hunk-unstage" => "unstage_hunk",
                _ => "discard_hunk",
            };
            call(rpc, m, json!({ "path": path, "hunk": h }));
        }
        "stage" | "unstage" => call(rpc, what, json!({ "paths": [arg] })),
        "resolve" => {
            let p = ED.with(|e| e.borrow().path.clone());
            call(rpc, "stage", json!({ "paths": [p] }));
            ui.set_git_info("Marcado como resuelto (preparado)".into());
        }
        "discard" => {
            let untracked = file_code(arg).as_deref() == Some("U");
            let q = if untracked { format!("¿Borrar {arg}? (no está en Git)") } else { format!("¿Descartar los cambios de {arg}?") };
            if confirmed(ui, &format!("discard:{arg}"), &q) {
                call(rpc, "discard", json!({ "paths": [arg] }));
            }
        }
        "stage-all" | "unstage-all" | "discard-all" => {
            let want_staged = what == "unstage-all";
            let paths: Vec<String> =
                ui.get_git_rows().iter().filter(|r| !r.header && r.staged == want_staged).map(|r| r.path.to_string()).collect();
            if paths.is_empty() {
                return;
            }
            match what {
                "discard-all" => {
                    if confirmed(ui, "discard-all", &format!("¿Descartar todos los cambios ({} archivos)?", paths.len())) {
                        call(rpc, "discard", json!({ "paths": paths }));
                    }
                }
                _ => call(rpc, if want_staged { "unstage" } else { "stage" }, json!({ "paths": paths })),
            }
        }
        "commit" => {
            let msg = ui.get_git_message().to_string();
            if msg.trim().is_empty() {
                ui.set_git_info("Escribe un mensaje para el commit".into());
                return;
            }
            // Como VS Code: si no hay nada preparado, se preparan todos los cambios.
            let any_staged = ui.get_git_rows().iter().any(|r| !r.header && r.staged);
            busy(ui, "");
            call(rpc, "commit", json!({ "message": msg, "all": !any_staged }));
        }
        "push" if ui.get_git_merging() => {
            ui.set_git_info("Termina el merge (commit) o abórtalo antes de hacer Push".into());
        }
        "pull" | "push" | "fetch" | "init" | "merge-abort" => {
            busy(
                ui,
                match what {
                    "pull" => "Trayendo cambios…",
                    "push" => "Enviando…",
                    _ => "",
                },
            );
            call(rpc, if what == "merge-abort" { "merge_abort" } else { what }, json!({}));
        }
        "branches-toggle" => {
            ui.set_git_branches_open(!ui.get_git_branches_open());
            if ui.get_git_branches_open() {
                call(rpc, "branches", json!({}));
            }
        }
        "checkout" | "branch-create" => {
            if arg.trim().is_empty() {
                return;
            }
            ui.set_git_branches_open(false);
            busy(ui, "");
            call(rpc, "checkout", json!({ "branch": arg.trim(), "create": what == "branch-create" }));
        }
        "merge" => {
            ui.set_git_branches_open(false);
            busy(ui, "Fusionando…");
            call(rpc, "merge", json!({ "branch": arg }));
        }
        "branch-delete" => {
            if confirmed(ui, &format!("branch:{arg}"), &format!("¿Borrar la rama {arg}?")) {
                call(rpc, "branch_delete", json!({ "branch": arg }));
                call(rpc, "branches", json!({}));
            }
        }
        "stash" => {
            busy(ui, "");
            call(rpc, "stash", json!({ "message": ui.get_git_message().to_string() }));
            ui.set_git_message("".into());
        }
        "stash-apply" | "stash-pop" => {
            busy(ui, "");
            call(rpc, &what.replace('-', "_"), json!({ "ref": arg }));
        }
        "stash-drop" => {
            if confirmed(ui, &format!("stash:{arg}"), &format!("¿Borrar {arg}?")) {
                call(rpc, "stash_drop", json!({ "ref": arg }));
            }
        }
        "section" => {
            gh_recheck();
            refresh_panel(ui, rpc);
        }
        "show-section" => {
            gh_recheck();
            match arg {
                "stash" => ui.set_git_show_stash(true),
                "history" => ui.set_git_show_history(true),
                "github" => ui.set_git_show_github(true),
                _ => {}
            }
            refresh_panel(ui, rpc);
        }
        "history-show" => {
            let path = ui.get_git_history_path().to_string();
            if !path.is_empty() {
                call(rpc, "show", json!({ "path": path, "hash": arg }));
            }
        }
        "conflict-ours" | "conflict-theirs" | "conflict-both" | "conflict-next" => conflict(ui, rpc, &what["conflict-".len()..]),
        "gh-open" => open_url(ui, arg),
        "gh-refresh" => {
            ST.with(|s| s.borrow_mut().gh_checked = true);
            call(rpc, "gh_status", json!({}));
        }
        "gh-form" => {
            ui.set_gh_form(arg.into());
            ui.set_gh_title("".into());
            ui.set_gh_body("".into());
        }
        "gh-cancel" => ui.set_gh_form("".into()),
        "gh-pr-checkout" => {
            busy(ui, "");
            call(rpc, "gh_pr_checkout", json!({ "number": arg.parse::<u64>().unwrap_or(0) }));
        }
        "gh-submit" => {
            let form = ui.get_gh_form().to_string();
            let (title, body) = (ui.get_gh_title().to_string(), ui.get_gh_body().to_string());
            busy(ui, "Enviando a GitHub…");
            if form == "pr" {
                call(rpc, "gh_pr_create", json!({ "title": title, "body": body, "draft": arg == "draft" }));
            } else if form == "issue" {
                call(rpc, "gh_issue_create", json!({ "title": title, "body": body }));
            } else if let Some(n) = form.strip_prefix("review:") {
                call(rpc, "gh_pr_review", json!({ "number": n.parse::<u64>().unwrap_or(0), "action": arg, "body": body }));
            }
        }
        _ => {}
    }
}

/// Al entrar en una sala como invitado: comparte el nombre y email de Git (si lo permite el usuario).
pub fn share_identity(ui: &MainWindow, rpc: &Rpc) {
    if ui.get_joined() && ui.get_git_share_identity() {
        call(rpc, "identity", json!({}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filas_del_panel() {
        let files = vec![
            json!({ "path": "src/a.rs", "index": "M", "work": "M", "code": "M" }),
            json!({ "path": "b.txt", "index": "?", "work": "?", "code": "U" }),
            json!({ "path": "target", "index": "!", "work": "!", "code": "I" }),
        ];
        let r = rows(&files);
        let names: Vec<String> = r.iter().map(|r| format!("{}{}", if r.header { "#" } else { "" }, r.name)).collect();
        assert_eq!(names, ["#Cambios preparados", "a.rs", "#Cambios", "a.rs", "b.txt"]);
        assert_eq!(r[1].dir, "src");
        assert!(r[1].staged && !r[3].staged);
        assert_eq!(r[4].code, "U");
    }

    #[test]
    fn decoracion_del_arbol() {
        FILES.with(|f| {
            let mut f = f.borrow_mut();
            f.insert("src/a.rs".into(), "M".into());
            f.insert("target".into(), "I".into());
        });
        assert_eq!(decorate("src/a.rs", false).0, "M");
        assert_eq!(decorate("src", true).0, "•");
        assert_eq!(decorate("target/x", false), (String::new(), color_of("I")));
        assert_eq!(decorate("otro", false).0, "");
    }

    #[test]
    fn comparacion_lado_a_lado() {
        let orig: String = (1..=20).map(|i| format!("l{i}\n")).collect();
        let cur = orig.replace("l3\n", "L3\n").replace("l18\n", "");
        let hunks = vec![json!({ "a": 2, "a_len": 1, "b": 2, "b_len": 1 }), json!({ "a": 17, "a_len": 1, "b": 17, "b_len": 0 })];
        let rows = diff_rows(&orig, &cur, &hunks);
        let kinds: Vec<&str> = rows.iter().map(|r| r.kind.as_str()).collect();
        // 2 iguales, tramo (mod), 4 de contexto, pliegue, 4 de contexto, tramo (del), 2 iguales.
        assert_eq!(kinds[..4], ["same", "same", "hunk", "mod"]);
        assert!(kinds.contains(&"fold"));
        let del = rows.iter().find(|r| r.kind == "del").unwrap();
        assert_eq!((del.left.as_str(), del.right.as_str(), del.hunk), ("l18", "", 1));
        assert_eq!(rows.last().unwrap().left, "l20");
        assert_eq!(rows.last().unwrap().right_no, "19");
    }

    #[test]
    fn errores_de_git_en_espanol() {
        let k = |raw: &str| explain(raw).0;
        assert_eq!(k("Author identity unknown\n\n*** Please tell me who you are.\n\nRun\n\n  git config --global user.email"), "identity");
        assert_eq!(explain("fatal: unable to auto-detect email address (got 'ana@pc.(none)')").1, "Git no sabe quién eres: escribe tu nombre y correo para firmar los commits");
        assert_eq!(k("fatal: No configured push destination.\nEither specify the URL from the command-line or configure a remote repository using"), "no_remote");
        assert_eq!(
            explain(" ! [rejected]        main -> main (fetch first)\nerror: failed to push some refs to 'github.com:ana/x.git'").1,
            "El remoto tiene cambios que no tienes: haz Pull primero"
        );
        assert_eq!(k("! [rejected] main -> main (non-fast-forward)"), "rejected");
        assert_eq!(k("remote: Invalid username or password.\nfatal: Authentication failed for 'https://github.com/a/b.git/'"), "auth");
        assert_eq!(k("fatal: could not read Username for 'https://github.com': terminal prompts disabled"), "auth");
        assert_eq!(k("git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository."), "auth");
        assert_eq!(k("error: You have not concluded your merge (MERGE_HEAD exists).\nhint: Please, commit your changes before merging."), "merging");
        assert_eq!(k("error: Committing is not possible because you have unmerged files."), "merging");
        assert_eq!(k("fatal: 'origin' does not appear to be a git repository"), "remote_missing");
        assert_eq!(k("error: src refspec HEAD does not match any"), "no_commits");
        assert_eq!(k("fatal: unable to access 'https://github.com/a/b/': Could not resolve host: github.com"), "network");
        assert_eq!(k("error: Your local changes to the following files would be overwritten by merge:"), "local_changes");
        // Lo que no se reconoce (o ya está en español) pasa tal cual.
        assert_eq!(explain("no hay cambios preparados\n"), ("", "no hay cambios preparados".to_string()));
    }

    #[test]
    fn github_sin_remoto_y_mensaje_del_merge() {
        assert_eq!(gh_reason("no git remotes found"), ("Este repositorio no tiene remoto de GitHub".to_string(), true));
        assert!(!gh_reason("none of the git remotes configured for this repository point to a known GitHub host").1);
        assert!(gh_reason("To get started with GitHub CLI, please run:  gh auth login").0.contains("gh auth login"));
        assert_eq!(merge_subject("Merge branch 'rama'\n\n# Conflicts:\n#\tuno.txt"), Some("Merge branch 'rama'".into()));
        assert_eq!(merge_subject(""), None);
        assert!(CONFLICTS_INFO.contains("Aceptar actual / entrante / las dos") && CONFLICTS_INFO.contains("Marcar como resuelto"));
    }

    #[test]
    fn zonas_de_conflicto() {
        let doc = "a\n<<<<<<< HEAD\nmio 1\nmio 2\n=======\nsuyo\n>>>>>>> rama\nb\n";
        let z: Vec<(i32, i32, String)> = conflict_zones(doc).into_iter().map(|m| (m.line, m.count, m.kind.to_string())).collect();
        assert_eq!(z, vec![
            (1, 1, "marker".to_string()),
            (2, 2, "ours".to_string()),
            (4, 1, "marker".to_string()),
            (5, 1, "theirs".to_string()),
            (6, 1, "marker".to_string()),
        ]);
        assert!(conflict_zones("sin conflictos\n").is_empty());
    }

    #[test]
    fn comandos_git_en_la_paleta() {
        let ids = ["git-commit", "git-pull", "git-push", "git-fetch", "git-publish", "git-remote-add", "git-clone", "git-branch-new", "git-checkout", "git-stash", "git-merge-abort"];
        for id in ids {
            assert!(crate::COMMANDS.iter().any(|c| c.0 == id && c.1.starts_with("Git: ")), "falta {id} en la paleta");
        }
        // Con «>git» salen todos (el filtro busca en el título) además de «Control de código (Git)».
        let n = crate::COMMANDS.iter().filter(|c| c.1.to_lowercase().contains("git")).count();
        assert!(n > ids.len(), "{n}");
    }

    #[test]
    fn tiempo_relativo() {
        assert_eq!(ago(1000, 1010), "hace un momento");
        assert_eq!(ago(0, 7200), "hace 2 h");
        assert_eq!(ago(0, 90000), "ayer");
        assert_eq!(ago(0, 86400 * 5), "hace 5 días");
    }
}
