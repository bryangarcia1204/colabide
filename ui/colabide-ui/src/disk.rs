//! Espacio en disco: dónde dejan los lenguajes y herramientas lo que compilan y descargan, cuánto
//! ocupa, quién lo crea, para qué sirve y qué pasa si se borra. Lo mide colabide-go en ESTE equipo
//! (tool.disk.scan) y sólo limpia lo que salió en el escaneo, tras confirmar con un segundo clic.

use std::cell::RefCell;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};

use crate::{MainWindow, Rpc, ToolDisk, Tools};

#[derive(Default)]
struct State {
    items: Vec<Value>,
    queue: Vec<String>,
    freed: i64,
    scanned: bool,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
    static CONFIRM: Timer = Timer::default();
}

fn t(ui: &MainWindow) -> Tools<'_> {
    ui.global::<Tools>()
}

pub fn human(b: i64) -> String {
    let b = b.max(0) as f64;
    if b >= (1u64 << 30) as f64 {
        format!("{:.1} GB", b / (1u64 << 30) as f64).replace('.', ",")
    } else if b >= (1u64 << 20) as f64 {
        format!("{:.0} MB", b / (1u64 << 20) as f64)
    } else {
        format!("{:.0} KB", b / 1024.0)
    }
}

pub fn age(last: i64, now: i64) -> (i64, String) {
    if last <= 0 {
        return (0, "sin fecha".into());
    }
    let d = ((now - last) / 86_400).max(0);
    let s = match d {
        0 => "usado hoy".to_string(),
        1 => "usado ayer".to_string(),
        d => format!("sin usar hace {d} días"),
    };
    (d, s)
}

const DAYS: [i64; 4] = [0, 30, 90, 365];

/// Filas visibles según los filtros: (fila, bytes, seguro).
pub fn rows(items: &[Value], safe_only: bool, days_idx: i32, now: i64) -> Vec<(ToolDisk, i64)> {
    let min_days = DAYS.get(days_idx.max(0) as usize).copied().unwrap_or(0);
    items
        .iter()
        .filter_map(|it| {
            let safe = it["safe"] == true;
            let (d, a) = age(it["last_used"].as_i64().unwrap_or(0), now);
            if (safe_only && !safe) || d < min_days {
                return None;
            }
            let bytes = it["bytes"].as_i64().unwrap_or(0);
            let s = |k: &str| SharedString::from(it[k].as_str().unwrap_or_default());
            let size = if it["whole"] == false { format!("más de {}", human(bytes)) } else { human(bytes) };
            let project = it["project"].as_str().unwrap_or_default();
            Some((
                ToolDisk {
                    id: s("id"),
                    name: s("name"),
                    kind: if project.is_empty() { "todo el equipo".into() } else { format!("proyecto {project}").into() },
                    path: s("path"),
                    size: size.into(),
                    age: a.into(),
                    who: s("who"),
                    benefit: s("benefit"),
                    risk: s("risk"),
                    how: s("how"),
                    safe,
                },
                bytes,
            ))
        })
        .collect()
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn render(ui: &MainWindow) {
    let tl = t(ui);
    let (list, scanned) = ST.with(|st| {
        let st = st.borrow();
        (rows(&st.items, tl.get_disk_safe_only(), tl.get_disk_days(), now()), st.scanned)
    });
    if !scanned {
        return;
    }
    let total: i64 = list.iter().map(|(_, b)| b).sum();
    let safe: i64 = list.iter().filter(|(r, _)| r.safe).map(|(_, b)| b).sum();
    tl.set_disk_total(format!("{} entradas · {} en total · {} se pueden borrar sin perder nada tuyo", list.len(), human(total), human(safe)).into());
    tl.set_disk_rows(ModelRc::new(VecModel::from(list.into_iter().map(|(r, _)| r).collect::<Vec<_>>())));
}

/// Carpetas que se miran además de las cachés globales: el proyecto abierto y los recientes
/// (en un invitado, la carpeta del proyecto es del anfitrión: no se mira).
fn roots(ui: &MainWindow) -> Vec<String> {
    let mut r = Vec::new();
    if !ui.get_joined() {
        let f = ui.get_project_folder().to_string();
        if !f.is_empty() {
            r.push(f);
        }
    }
    let rec = ui.get_recents();
    for i in 0..rec.row_count() {
        if let Some(p) = rec.row_data(i) {
            r.push(p.to_string());
        }
    }
    r
}

pub fn scan(ui: &MainWindow, rpc: &Rpc) {
    t(ui).set_disk_busy(true);
    t(ui).set_disk_msg("Midiendo cachés y compilaciones de este equipo… (sólo se lee, no se borra nada)".into());
    rpc.call("tool.disk.scan", json!({ "roots": roots(ui) }));
}

pub fn shown(ui: &MainWindow, rpc: &Rpc) {
    if !ST.with(|st| st.borrow().scanned) {
        scan(ui, rpc);
    }
}

fn next(ui: &MainWindow, rpc: &Rpc) -> bool {
    let id = ST.with(|st| st.borrow_mut().queue.pop());
    match id {
        Some(id) => {
            let name = ST.with(|st| st.borrow().items.iter().find(|i| i["id"] == id.as_str()).and_then(|i| i["name"].as_str().map(String::from)).unwrap_or_default());
            t(ui).set_disk_msg(format!("Limpiando {name}…").into());
            rpc.call("tool.disk.clean", json!({ "id": id }));
            true
        }
        None => false,
    }
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let tl = t(ui);
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_disk_scan(move || {
        if let Some(ui) = w.upgrade() {
            scan(&ui, &r);
        }
    });
    let w = ui.as_weak();
    tl.on_disk_filter(move || {
        if let Some(ui) = w.upgrade() {
            render(&ui);
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    tl.on_disk_clean(move |id| {
        let Some(ui) = w.upgrade() else { return };
        let tl = t(&ui);
        if tl.get_disk_busy() {
            return;
        }
        // Dos clics: el primero pregunta y caduca a los 6 s. "*" = todo lo que se ve.
        if tl.get_disk_confirm() != id {
            tl.set_disk_confirm(id);
            let w2 = ui.as_weak();
            CONFIRM.with(|c| {
                c.start(slint::TimerMode::SingleShot, std::time::Duration::from_secs(6), move || {
                    if let Some(ui) = w2.upgrade() {
                        t(&ui).set_disk_confirm(SharedString::new());
                    }
                })
            });
            return;
        }
        tl.set_disk_confirm(SharedString::new());
        let ids: Vec<String> = if id == "*" {
            let m = tl.get_disk_rows();
            (0..m.row_count()).rev().filter_map(|i| m.row_data(i).map(|r| r.id.to_string())).collect()
        } else {
            vec![id.to_string()]
        };
        ST.with(|st| {
            let mut st = st.borrow_mut();
            st.queue = ids;
            st.freed = 0;
        });
        tl.set_disk_busy(true);
        next(&ui, &r);
    });
}

pub fn on_result(ui: &MainWindow, rpc: &Rpc, method: &str, res: &Value) -> bool {
    match method {
        "tool.disk.scan" => {
            let items = res["items"].as_array().cloned().unwrap_or_default();
            let n = items.len();
            ST.with(|st| {
                let mut st = st.borrow_mut();
                st.items = items;
                st.scanned = true;
            });
            t(ui).set_disk_busy(false);
            let freed = ST.with(|st| std::mem::take(&mut st.borrow_mut().freed));
            t(ui).set_disk_msg(if freed > 0 { format!("Liberados {}.", human(freed)).into() } else if n == 0 { "No se encontró nada que ocupe espacio.".into() } else { SharedString::new() });
            render(ui);
        }
        "tool.disk.clean" => {
            ST.with(|st| st.borrow_mut().freed += res["freed"].as_i64().unwrap_or(0));
            if !next(ui, rpc) {
                let freed = ST.with(|st| st.borrow().freed);
                t(ui).set_disk_msg(format!("Liberados {} ({}). Volviendo a medir…", human(freed), res["how"].as_str().unwrap_or("")).into());
                rpc.call("tool.disk.scan", json!({ "roots": roots(ui) }));
            }
        }
        _ => return false,
    }
    true
}

pub fn on_error(ui: &MainWindow, method: &str, text: &str) -> bool {
    if !method.starts_with("tool.disk.") {
        return false;
    }
    ST.with(|st| st.borrow_mut().queue.clear());
    t(ui).set_disk_busy(false);
    t(ui).set_disk_msg(format!("No se pudo: {text}").into());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtra_y_explica() {
        let now = 100 * 86_400;
        let items = vec![
            json!({"id": "a", "name": "Rust · compilaciones (target)", "project": "demo", "bytes": 3i64 << 30, "whole": true, "safe": true, "last_used": now - 40 * 86_400, "who": "cargo"}),
            json!({"id": "b", "name": "Node · node_modules", "project": "web", "bytes": 200i64 << 20, "whole": false, "safe": false, "last_used": now}),
            json!({"id": "c", "name": "Go · caché", "project": "", "bytes": 5000, "whole": true, "safe": true, "last_used": 0}),
        ];
        let all = rows(&items, false, 0, now);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].0.size.as_str(), "3,0 GB");
        assert_eq!(all[0].0.age.as_str(), "sin usar hace 40 días");
        assert_eq!(all[0].0.kind.as_str(), "proyecto demo");
        assert_eq!(all[1].0.size.as_str(), "más de 200 MB");
        assert_eq!(all[2].0.kind.as_str(), "todo el equipo");
        assert_eq!(all[2].0.age.as_str(), "sin fecha");
        let safe: Vec<_> = rows(&items, true, 0, now).into_iter().map(|r| r.0.id.to_string()).collect();
        assert_eq!(safe, ["a", "c"]);
        let old: Vec<_> = rows(&items, false, 1, now).into_iter().map(|r| r.0.id.to_string()).collect();
        assert_eq!(old, ["a"], "sólo lo que lleva +30 días sin usarse (lo sin fecha no cuenta)");
        assert_eq!(human(1536), "2 KB");
    }
}
