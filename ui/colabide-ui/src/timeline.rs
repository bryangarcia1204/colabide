//! Línea de tiempo del archivo activo (panel bajo el explorador), como la de VS Code: versiones
//! locales (cada guardado, cambios de Git o de fuera, restauraciones) y commits del archivo, por días.
//! Clic: comparación con el texto actual. Restaurar es un cambio más del documento compartido.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use slint::{ModelRc, Timer, TimerMode, VecModel};

use crate::{ED, MainWindow, Rpc, TlRow};

#[derive(Default)]
struct State {
    items: Vec<Value>,
    path: String,
    confirm: Option<(String, Instant)>,
    editing: String,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
    static TIMER: Timer = Timer::default();
}

fn call(rpc: &Rpc, method: &str, extra: Value) {
    let mut req = json!({ "method": method });
    if let (Some(o), Some(e)) = (req.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    rpc.call("doc.git", req);
}

/// Pide la lista del archivo activo (agrupando peticiones seguidas). Sólo con la sección abierta.
pub fn refresh_soon(ui: &MainWindow, rpc: &Rpc, ms: u64) {
    if !ui.get_tl_open() {
        return;
    }
    let (rpc, weak) = (rpc.clone(), slint::ComponentHandle::as_weak(ui));
    TIMER.with(|t| {
        t.start(TimerMode::SingleShot, Duration::from_millis(ms), move || {
            let Some(ui) = weak.upgrade() else { return };
            let path = ED.with(|e| e.borrow().path.clone());
            if path.is_empty() {
                ST.with(|s| s.borrow_mut().items.clear());
                ui.set_tl_path("".into());
                ui.set_tl_rows(ModelRc::new(VecModel::<TlRow>::default()));
                return;
            }
            call(&rpc, "tl_list", json!({ "path": path }));
        })
    });
}

pub fn source_label(s: &str) -> &'static str {
    match s {
        "save" => "Guardado",
        "focus" => "Al perder el foco",
        "auto" => "Guardado automático",
        "exit" => "Al cerrar",
        "git" => "Cambio de Git",
        "external" => "Cambio fuera del IDE",
        "restore" => "Restaurado",
        "rename" => "Antes de renombrar",
        _ => "Versión",
    }
}

/// Día local (días desde 1970 en la zona del equipo) y hora "HH:MM".
fn local(ts: i64) -> (i64, String) {
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    let off = tm.tm_gmtoff;
    ((ts + off).div_euclid(86_400), format!("{:02}:{:02}", tm.tm_hour, tm.tm_min))
}

pub fn day_label(day: i64, today: i64) -> String {
    match today - day {
        ..=0 => "Hoy".into(),
        1 => "Ayer".into(),
        2..7 => "Esta semana".into(),
        7..14 => "La semana pasada".into(),
        14..31 => "Este mes".into(),
        _ => "Hace más de un mes".into(),
    }
}

fn key_of(v: &Value) -> String {
    if v["kind"] == "git" { format!("g:{}", v["hash"].as_str().unwrap_or("")) } else { format!("l:{}", v["id"].as_str().unwrap_or("")) }
}

/// Filas con cabeceras por día, según el filtro (all | local | git).
pub fn rows(items: &[Value], filter: &str, now: i64, editing: &str) -> Vec<TlRow> {
    let today = local(now).0;
    let mut out = Vec::new();
    let mut last_day = String::new();
    for v in items {
        let git = v["kind"] == "git";
        if (filter == "local" && git) || (filter == "git" && !git) {
            continue;
        }
        let (day, hm) = local(v["time"].as_i64().unwrap_or(0));
        let dl = day_label(day, today);
        if dl != last_day {
            out.push(TlRow { header: true, title: dl.clone().into(), ..Default::default() });
            last_day = dl;
        }
        let authors: Vec<&str> = v["authors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let label = v["label"].as_str().unwrap_or("");
        let (title, detail) = if git {
            let h = v["hash"].as_str().unwrap_or("");
            (label.to_string(), format!("Commit {} · {} · {hm}", h.get(..7).unwrap_or(h), authors.join(", ")))
        } else {
            let src = source_label(v["source"].as_str().unwrap_or(""));
            let title = if label.is_empty() { src.to_string() } else { label.to_string() };
            let who = if authors.is_empty() { String::new() } else { format!(" · {}", authors.join(", ")) };
            let tag = if label.is_empty() { String::new() } else { format!(" · {src}") };
            (title, format!("{hm}{tag}{who}"))
        };
        let key = key_of(v);
        out.push(TlRow {
            editing: key == editing,
            key: key.into(),
            git,
            title: title.into(),
            detail: detail.into(),
            header: false,
        });
    }
    out
}

fn render(ui: &MainWindow) {
    let filter = ui.get_tl_filter().to_string();
    let list = ST.with(|s| {
        let s = s.borrow();
        rows(&s.items, &filter, crate::git::now(), &s.editing)
    });
    ui.set_tl_empty(list.is_empty());
    ui.set_tl_rows(ModelRc::new(VecModel::from(list)));
}

/// Resultados de doc.git cuyo método empieza por tl_. Devuelve false si no es suyo.
pub fn on_result(ui: &MainWindow, rpc: &Rpc, params: &Value, res: &Value) -> bool {
    let path = res["path"].as_str().unwrap_or_default().to_string();
    match params["method"].as_str().unwrap_or_default() {
        "tl_list" => {
            if ED.with(|e| e.borrow().path != path) {
                return true;
            }
            let items = res["items"].as_array().cloned().unwrap_or_default();
            ST.with(|s| {
                let mut s = s.borrow_mut();
                s.items = items;
                s.path = path.clone();
            });
            ui.set_tl_path(path.into());
            render(ui);
        }
        "tl_show" if params["copy"] == true => {
            ui.invoke_copy_text(res["original"].as_str().unwrap_or("").into());
            ui.set_status_text("contenido de esa versión copiado".into());
        }
        "tl_show" => {
            let key = params["id"].as_str().map(|i| format!("l:{i}")).or_else(|| params["hash"].as_str().map(|h| format!("g:{h}")));
            let title = ST.with(|s| {
                s.borrow().items.iter().find(|v| Some(key_of(v)) == key).map(|v| {
                    let (_, hm) = local(v["time"].as_i64().unwrap_or(0));
                    if v["kind"] == "git" {
                        format!("commit {}", v["hash"].as_str().unwrap_or("").get(..7).unwrap_or(""))
                    } else {
                        format!("{} {hm}", source_label(v["source"].as_str().unwrap_or("")).to_lowercase())
                    }
                })
            });
            crate::git::show_compare(ui, res, &format!("{path} · {} ↔ actual", title.unwrap_or_else(|| "versión".into())));
        }
        "tl_restore" => {
            ui.set_status_text("versión restaurada (Ctrl+Z para deshacer)".into());
            refresh_soon(ui, rpc, 300);
        }
        "tl_delete" | "tl_rename" => refresh_soon(ui, rpc, 0),
        "tl_dir" => {
            let dir = res["dir"].as_str().unwrap_or("");
            let _ = std::fs::create_dir_all(dir);
            if std::process::Command::new("xdg-open").arg(dir).spawn().is_err() {
                ui.set_status_text(format!("historial en {dir}").into());
            }
        }
        _ => return false,
    }
    true
}

fn confirmed(ui: &MainWindow, key: &str, question: &str) -> bool {
    let ok = ST.with(|s| {
        let mut s = s.borrow_mut();
        let ok = s.confirm.as_ref().is_some_and(|(k, t)| k == key && t.elapsed() < Duration::from_secs(4));
        s.confirm = if ok { None } else { Some((key.to_string(), Instant::now())) };
        ok
    });
    if !ok {
        ui.set_status_text(format!("{question} Pulsa otra vez para confirmar.").into());
    }
    ok
}

/// id o hash de una clave "l:<id>" / "g:<hash>".
fn which(key: &str) -> Value {
    match key.split_once(':') {
        Some(("g", h)) => json!({ "hash": h }),
        Some((_, id)) => json!({ "id": id }),
        None => json!({}),
    }
}

fn with_path(mut v: Value, path: &str) -> Value {
    v["path"] = json!(path);
    v
}

/// Acciones de la sección (git-action con prefijo tl-). Devuelve false si no es suya.
pub fn action(ui: &MainWindow, rpc: &Rpc, what: &str, arg: &str) -> bool {
    let path = ST.with(|s| s.borrow().path.clone());
    match what {
        "tl-toggle" => {
            // GitSection ya cambió tl-open: sólo guardar el ajuste y pedir la lista.
            ui.invoke_settings_changed();
            refresh_soon(ui, rpc, 0);
        }
        "tl-filter" => {
            ui.set_tl_filter(arg.into());
            render(ui);
        }
        "tl-refresh" => refresh_soon(ui, rpc, 0),
        "tl-show" => call(rpc, "tl_show", with_path(which(arg), &path)),
        "tl-copy" => {
            let mut v = with_path(which(arg), &path);
            v["copy"] = json!(true);
            call(rpc, "tl_show", v);
        }
        "tl-restore" => {
            if confirmed(ui, &format!("restore{arg}"), "¿Restaurar esta versión? (queda como un cambio más, con Ctrl+Z).") {
                call(rpc, "tl_restore", with_path(which(arg), &path));
            }
        }
        "tl-delete" => {
            if confirmed(ui, &format!("delete{arg}"), "¿Borrar esta versión del historial?") {
                call(rpc, "tl_delete", with_path(which(arg), &path));
            }
        }
        "tl-rename" => {
            ST.with(|s| s.borrow_mut().editing = arg.to_string());
            render(ui);
        }
        "tl-rename-ok" => {
            let (key, label) = arg.split_once('|').unwrap_or((arg, ""));
            ST.with(|s| s.borrow_mut().editing.clear());
            let mut v = with_path(which(key), &path);
            v["label"] = json!(label);
            call(rpc, "tl_rename", v);
        }
        "tl-rename-cancel" => {
            ST.with(|s| s.borrow_mut().editing.clear());
            render(ui);
        }
        "tl-dir" => {
            if ui.get_joined() {
                ui.set_status_text("el historial está en el equipo del anfitrión".into());
            } else if !path.is_empty() {
                call(rpc, "tl_dir", json!({ "path": path }));
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filas_por_dia_y_filtro() {
        let now = 1_800_000_000;
        let items = vec![
            json!({"kind": "local", "id": "a1", "time": now - 60, "source": "focus", "label": "", "authors": ["Ana"]}),
            json!({"kind": "git", "hash": "abcdef1234", "time": now - 90_000, "source": "commit", "label": "Arreglo", "authors": ["Luis"]}),
            json!({"kind": "local", "id": "a0", "time": now - 90_100, "source": "save", "label": "Antes del cambio", "authors": []}),
        ];
        let all = rows(&items, "all", now, "l:a0");
        let titles: Vec<String> = all.iter().map(|r| r.title.to_string()).collect();
        assert_eq!(titles, ["Hoy", "Al perder el foco", "Ayer", "Arreglo", "Antes del cambio"]);
        assert!(all[1].detail.ends_with("· Ana"));
        assert!(all[3].git && all[3].detail.starts_with("Commit abcdef1 · Luis"));
        assert!(all[4].editing && all[4].detail.contains("· Guardado"));
        assert_eq!(rows(&items, "git", now, "").len(), 2);
        assert_eq!(rows(&items, "local", now, "").len(), 4);
        assert_eq!(day_label(10, 10), "Hoy");
        assert_eq!(day_label(1, 40), "Hace más de un mes");
    }
}
