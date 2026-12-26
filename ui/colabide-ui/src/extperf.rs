//! Sección «Rendimiento» del gestor de extensiones: CPU y RAM del host de extensiones (el proceso
//! node y sus hijos, leídos de /proc por el Go) y, por extensión, su tiempo de activación, cuántas
//! llamadas hace al IDE y lo que gastan sus propios procesos (servidores de lenguaje…).
//!
//! Rendimiento: se pide una muestra cada 2 s sólo mientras la sección está abierta y el gestor se
//! ve; si se cierra el panel, el temporizador se para (y vuelve al abrir otra vez el gestor).
//! También aquí el ajuste vscode_idle_minutes de ui.json (apagado del host por inactividad).

use std::cell::RefCell;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{Exts, MainWindow, Rpc};

/// vscode_idle_minutes (ui.json): minutos sin uso antes de parar el host; 0 = nunca.
static IDLE_MIN: AtomicI64 = AtomicI64::new(10);
/// Valores que dan los botones − y +.
const STEPS: [i64; 8] = [0, 5, 10, 15, 30, 60, 120, 240];

thread_local! {
    static TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// De la última muestra: (host en marcha, parado por inactividad).
    static LAST: RefCell<(bool, bool)> = const { RefCell::new((false, false)) };
}

pub fn idle_minutes() -> i64 {
    IDLE_MIN.load(Ordering::Relaxed)
}

/// Lee vscode_idle_minutes del ui.json ya cargado.
pub fn load_idle(v: &Value) {
    if let Some(n) = v.get("vscode_idle_minutes").and_then(Value::as_i64) {
        IDLE_MIN.store(n.clamp(0, 24 * 60), Ordering::Relaxed);
    }
}

/// Siguiente valor de la lista al pulsar − (dir < 0) o + (dir > 0).
pub fn next_step(cur: i64, dir: i32) -> i64 {
    if dir > 0 {
        STEPS.iter().copied().find(|&s| s > cur).unwrap_or(STEPS[STEPS.len() - 1])
    } else {
        STEPS.iter().rev().copied().find(|&s| s < cur).unwrap_or(0)
    }
}

pub fn idle_text(n: i64) -> String {
    if n <= 0 {
        "No parar nunca el host por inactividad (vscode_idle_minutes = 0)".into()
    } else {
        format!("Parar el host tras {n} min sin uso (vscode_idle_minutes)")
    }
}

fn visible(ui: &MainWindow) -> bool {
    ui.get_show_left() && ui.get_left_view() == "extensions" && ui.global::<Exts>().get_perf_open()
}

fn stop() {
    TIMER.with(|t| {
        if let Some(t) = t.borrow().as_ref() {
            t.stop();
        }
    });
}

fn start(ui: &MainWindow, rpc: &Rpc) {
    rpc.call("vscode.perf", json!({}));
    let running = TIMER.with(|t| t.borrow().as_ref().is_some_and(|t| t.running()));
    if running {
        return;
    }
    let (w, r) = (ui.as_weak(), rpc.clone());
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(2), move || {
        let Some(ui) = w.upgrade() else { return };
        if visible(&ui) {
            r.call("vscode.perf", json!({}));
        } else {
            stop(); // panel cerrado o sección plegada: nada de sondeos
        }
    });
    // El viejo (parado) se suelta aquí, fuera de su propia llamada.
    TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

/// El gestor se volvió a mostrar (llegó vscode.list): si la sección estaba abierta, sigue.
pub fn resume(ui: &MainWindow, rpc: &Rpc) {
    if visible(ui) {
        start(ui, rpc);
    }
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let g = ui.global::<Exts>();
    g.set_perf_idle(idle_text(idle_minutes()).into());
    let (w, r) = (ui.as_weak(), rpc.clone());
    g.on_perf_toggle(move || {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Exts>();
        let open = !g.get_perf_open();
        g.set_perf_open(open);
        if open {
            g.set_perf_summary("Midiendo…".into());
            start(&ui, &r);
        } else {
            stop();
        }
    });
    let w = ui.as_weak();
    g.on_perf_idle_step(move |dir| {
        let Some(ui) = w.upgrade() else { return };
        let n = next_step(idle_minutes(), dir);
        IDLE_MIN.store(n, Ordering::Relaxed);
        ui.global::<Exts>().set_perf_idle(idle_text(n).into());
        crate::save_settings(&ui); // el Go lo lee de ui.json en su próxima comprobación
    });
}

fn mb(v: &Value) -> String {
    format!("{:.0} MB", v.as_f64().unwrap_or(0.0))
}

fn pct(v: &Value) -> String {
    format!("{:.1} %", v.as_f64().unwrap_or(0.0))
}

/// Respuesta de vscode.perf → resumen y una línea por extensión.
pub fn format_perf(res: &Value) -> (String, Vec<String>) {
    if res["running"].as_bool() != Some(true) {
        let mut s = "El host de extensiones no está en marcha.".to_string();
        if res["idle_stopped"].as_bool() == Some(true) {
            s.push_str(" Está en pausa por inactividad: vuelve a arrancar al abrir un archivo o usar una extensión.");
        }
        return (s, Vec::new());
    }
    let first = res["first"].as_bool() == Some(true);
    let cpu = if first { "…".to_string() } else { pct(&res["cpu"]) };
    let mins = (res["uptime_s"].as_f64().unwrap_or(0.0) / 60.0).floor() as i64;
    let summary = format!(
        "Host (node, pid {}): CPU {cpu} · RAM {} · {} proceso(s) · {} llamadas en {mins} min",
        res["pid"].as_i64().unwrap_or(0),
        mb(&res["rss_mb"]),
        res["procs"].as_i64().unwrap_or(0),
        res["total_calls"].as_u64().unwrap_or(0),
    );
    let mut rows = vec![format!(
        "Host sin los procesos de las extensiones: CPU {} · RAM {}",
        if first { "…".to_string() } else { pct(&res["host_cpu"]) },
        mb(&res["host_rss_mb"])
    )];
    for e in res["exts"].as_array().into_iter().flatten() {
        let name = e["name"].as_str().filter(|s| !s.is_empty()).or(e["id"].as_str()).unwrap_or_default();
        let mut l = format!("{name} — {}", if e["active"].as_bool() == Some(true) { "activa" } else { "sin activar" });
        let ms = e["activation_ms"].as_f64().unwrap_or(0.0);
        if ms > 0.0 {
            let ev = e["event"].as_str().unwrap_or_default();
            l.push_str(&format!(" · activación {ms:.0} ms{}", if ev.is_empty() { String::new() } else { format!(" ({ev})") }));
        }
        l.push_str(&format!(" · {} llamadas", e["calls"].as_u64().unwrap_or(0)));
        let procs = e["procs"].as_i64().unwrap_or(0);
        if procs > 0 {
            l.push_str(&format!(" · {procs} proceso(s): CPU {} · RAM {}", if first { "…".to_string() } else { pct(&e["cpu"]) }, mb(&e["rss_mb"])));
        }
        rows.push(l);
    }
    (summary, rows)
}

/// Respuesta de vscode.perf.
pub fn on_perf(ui: &MainWindow, res: &Value) {
    let (summary, rows) = format_perf(res);
    LAST.with(|l| *l.borrow_mut() = (res["running"].as_bool() == Some(true), res["idle_stopped"].as_bool() == Some(true)));
    let g = ui.global::<Exts>();
    g.set_perf_summary(summary.into());
    let rows: Vec<SharedString> = rows.into_iter().map(Into::into).collect();
    g.set_perf_rows(ModelRc::new(VecModel::from(rows)));
    if let Some(n) = res["idle_minutes"].as_i64() {
        // Lo que de verdad aplica el Go (ui.json); coincide con lo de aquí salvo edición a mano.
        g.set_perf_idle(idle_text(n).into());
    }
}

/// Para el estado de pruebas.
pub fn info(ui: &MainWindow) -> Value {
    let g = ui.global::<Exts>();
    json!({
        "open": g.get_perf_open(),
        "polling": TIMER.with(|t| t.borrow().as_ref().is_some_and(|t| t.running())),
        "summary": g.get_perf_summary().to_string(),
        "rows": g.get_perf_rows().iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        "idle": g.get_perf_idle().to_string(),
        "idle_minutes": idle_minutes(),
        "host_running": LAST.with(|l| l.borrow().0),
        "idle_stopped": LAST.with(|l| l.borrow().1),
    })
}

/// Órdenes de prueba: perf:abrir | perf:cerrar | perf:menos | perf:mas.
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, c: &str) {
    let g = ui.global::<Exts>();
    match c {
        "abrir" if !g.get_perf_open() => g.invoke_perf_toggle(),
        "cerrar" if g.get_perf_open() => g.invoke_perf_toggle(),
        "menos" => g.invoke_perf_idle_step(-1),
        "mas" => g.invoke_perf_idle_step(1),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasos_del_apagado_por_inactividad() {
        assert_eq!(next_step(10, 1), 15);
        assert_eq!(next_step(10, -1), 5);
        assert_eq!(next_step(0, -1), 0);
        assert_eq!(next_step(240, 1), 240);
        assert_eq!(next_step(7, 1), 10, "un valor a mano salta al siguiente de la lista");
        assert!(idle_text(0).contains("nunca"));
        assert!(idle_text(10).contains("10 min"));
        load_idle(&json!({"vscode_idle_minutes": 99999}));
        assert_eq!(idle_minutes(), 1440);
        load_idle(&json!({"vscode_idle_minutes": 10}));
        assert_eq!(idle_minutes(), 10);
    }

    #[test]
    fn texto_del_panel() {
        let (s, rows) = format_perf(&json!({"running": false, "idle_stopped": true}));
        assert!(s.contains("pausa por inactividad") && rows.is_empty());
        let res = json!({"running": true, "pid": 42, "cpu": 12.34, "rss_mb": 300.4, "host_cpu": 2.0, "host_rss_mb": 200.0, "procs": 3, "uptime_s": 125.0, "total_calls": 900, "first": false,
            "exts": [{"id": "a.b", "name": "Python", "active": true, "activation_ms": 812.6, "event": "onLanguage:python", "calls": 700, "procs": 2, "cpu": 10.3, "rss_mb": 100.4},
                     {"id": "c.d", "name": "", "active": false, "calls": 0}]});
        let (s, rows) = format_perf(&res);
        assert!(s.contains("pid 42") && s.contains("12.3 %") && s.contains("300 MB") && s.contains("900 llamadas en 2 min"), "{s}");
        assert_eq!(rows.len(), 3);
        assert!(rows[1].starts_with("Python — activa · activación 813 ms (onLanguage:python) · 700 llamadas · 2 proceso(s): CPU 10.3 %"), "{}", rows[1]);
        assert_eq!(rows[2], "c.d — sin activar · 0 llamadas");
        // Primera muestra: la CPU aún no se sabe.
        let mut r2 = res.clone();
        r2["first"] = json!(true);
        assert!(format_perf(&r2).0.contains("CPU …"));
    }
}
