//! Contenedores (Fase 10): Podman/Docker por la API de su socket y Kubernetes con kubectl, todo en
//! colabide-go (ctr.*, k8s.*). Sólo se pregunta con el panel abierto y la ventana visible: la
//! lista cada 3 s; el consumo y los registros nuevos del elegido cada 2 s.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::{Ctr, CtrRow, MainWindow, Rpc};

/// Lo que se muestra de los registros (el resto, con Copiar en la terminal: podman logs).
const LOG_CAP: usize = 60_000;

#[derive(Default)]
struct State {
    rows: Vec<CtrRow>,
    sel: Option<CtrRow>,
    logs: String,
    last: String,
    cli: String,
    contexts: Vec<String>,
    confirm: Option<(String, Instant)>,
    /// Peticiones en curso (no se repiten mientras tanto).
    inflight: HashSet<String>,
    tick: u64,
    /// Familias plegadas en la lista.
    collapsed: HashSet<String>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
    static TIMER: Timer = Timer::default();
}

fn ctr(ui: &MainWindow) -> Ctr<'_> {
    ui.global::<Ctr>()
}

fn visible(ui: &MainWindow) -> bool {
    ui.window().is_visible() && ui.get_show_left() && ui.get_left_view() == "ctr"
}

/// Una petición sin repetir la misma mientras no vuelva.
fn ask(rpc: &Rpc, method: &str, params: Value) {
    let key = method.to_string();
    let fresh = ST.with(|s| s.borrow_mut().inflight.insert(key));
    if fresh || matches!(method, "ctr.action" | "k8s.delete" | "ctr.inspect") {
        rpc.call(method, params);
    }
}

fn context(ui: &MainWindow) -> String {
    let i = ctr(ui).get_context_index();
    ST.with(|s| s.borrow().contexts.get(i.max(0) as usize).cloned().unwrap_or_default())
}

fn refresh_list(ui: &MainWindow, rpc: &Rpc) {
    match ctr(ui).get_tab().as_str() {
        "img" => ask(rpc, "ctr.images", json!({})),
        "vol" => ask(rpc, "ctr.volumes", json!({})),
        "k8s" => {
            let has = ST.with(|s| !s.borrow().contexts.is_empty());
            if has {
                ask(rpc, "k8s.pods", json!({ "context": context(ui) }));
            }
        }
        _ => ask(rpc, "ctr.list", json!({})),
    }
}

fn refresh_sel(ui: &MainWindow, rpc: &Rpc) {
    let Some(sel) = ST.with(|s| s.borrow().sel.clone()) else { return };
    match sel.kind.as_str() {
        "ctr" => {
            let since = ST.with(|s| s.borrow().last.clone());
            ask(rpc, "ctr.logs", json!({ "id": sel.id.as_str(), "since": since }));
            if sel.state == "running" {
                ask(rpc, "ctr.stats", json!({ "id": sel.id.as_str() }));
            } else {
                ctr(ui).set_stats("".into());
            }
        }
        "pod" => ask(rpc, "k8s.logs", json!({ "context": context(ui), "namespace": sel.ns.as_str(), "pod": sel.name.as_str() })),
        _ => {}
    }
}

fn start_timer(ui: &MainWindow, rpc: &Rpc) {
    let (w, rpc) = (ui.as_weak(), rpc.clone());
    TIMER.with(|t| {
        if t.running() {
            return;
        }
        t.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = w.upgrade() else { return };
            let open = ctr(&ui).get_open() && !ui.get_center_back() && ui.window().is_visible();
            let side = visible(&ui);
            if !open && !side {
                TIMER.with(|t| t.stop()); // nada a la vista: ni una consulta más
                return;
            }
            let n = ST.with(|s| {
                let mut s = s.borrow_mut();
                s.tick += 1;
                s.tick
            });
            if side && n % 3 == 0 {
                refresh_list(&ui, &rpc);
            }
            if open && n % 2 == 0 {
                refresh_sel(&ui, &rpc);
            }
        });
    });
}

fn set_rows(ui: &MainWindow) {
    ST.with(|s| {
        let s = s.borrow();
        let sel = s.sel.as_ref().map(|x| x.id.clone()).unwrap_or_default();
        let open = ctr(ui).get_open();
        // Contenedores con familia (compose, pod, prefijo): una cabecera plegable por familia.
        let grouped = s.rows.iter().any(|r| r.kind == "ctr" && !r.ns.is_empty());
        let mut rows: Vec<CtrRow> = Vec::new();
        let mut i = 0;
        while i < s.rows.len() {
            let r = &s.rows[i];
            if grouped && r.kind == "ctr" {
                let fam = r.ns.to_string();
                let n = s.rows[i..].iter().take_while(|x| x.kind == "ctr" && x.ns == fam).count();
                let up = s.rows[i..i + n].iter().filter(|x| x.state == "running").count();
                let shut = s.collapsed.contains(&fam);
                let title = if fam.is_empty() { "Sin familia".to_string() } else { fam.clone() };
                let mut h = row("grp", &format!("grp:{fam}"), &title, "", if shut { "cerrado" } else { "abierto" }, String::new(), &fam);
                h.detail = format!("{} · {n} contenedor(es), {up} en marcha", r.ginfo).trim_start_matches(" · ").into();
                rows.push(h);
                if !shut {
                    for x in &s.rows[i..i + n] {
                        let mut x = x.clone();
                        x.active = x.id == sel && open;
                        rows.push(x);
                    }
                }
                i += n;
                continue;
            }
            let mut x = r.clone();
            x.active = x.id == sel && open;
            rows.push(x);
            i += 1;
        }
        ctr(ui).set_rows(ModelRc::new(VecModel::from(rows)));
    });
}

fn human(n: f64) -> String {
    match n {
        n if n < 1024.0 => format!("{n:.0} B"),
        n if n < 1_048_576.0 => format!("{:.1} KB", n / 1024.0),
        n if n < 1_073_741_824.0 => format!("{:.1} MB", n / 1_048_576.0),
        n => format!("{:.2} GB", n / 1_073_741_824.0),
    }
    .replace('.', ",")
}

/// Nombres que van tal cual en una orden de shell: sólo los caracteres que permiten Docker y Kubernetes.
fn shell_safe(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let c = ctr(ui);
    let (w, r) = (ui.as_weak(), rpc.clone());
    c.on_shown(move || {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|s| s.borrow_mut().inflight.clear());
        r.call("ctr.info", json!({}));
        r.call("k8s.contexts", json!({}));
        refresh_list(&ui, &r);
        start_timer(&ui, &r);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    c.on_tab_changed(move |_| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|s| s.borrow_mut().rows.clear());
        set_rows(&ui);
        ctr(&ui).set_msg("".into());
        refresh_list(&ui, &r);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    c.on_context_picked(move |_| {
        let Some(ui) = w.upgrade() else { return };
        refresh_list(&ui, &r);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    c.on_pick(move |row| {
        let Some(ui) = w.upgrade() else { return };
        if row.kind == "grp" {
            ST.with(|s| {
                let mut s = s.borrow_mut();
                let fam = row.ns.to_string();
                if !s.collapsed.remove(&fam) {
                    s.collapsed.insert(fam);
                }
            });
            set_rows(&ui);
            return;
        }
        ST.with(|s| {
            let mut s = s.borrow_mut();
            s.sel = Some(row.clone());
            s.logs.clear();
            s.last.clear();
            s.confirm = None;
            s.inflight.retain(|m| !matches!(m.as_str(), "ctr.logs" | "ctr.stats" | "k8s.logs"));
        });
        let c = ctr(&ui);
        c.set_sel(row.clone());
        c.set_logs("".into());
        c.set_stats("".into());
        c.set_confirm("".into());
        c.set_reveal(false);
        crate::front_view(&ui, "ctr");
        match row.kind.as_str() {
            "ctr" => {
                c.set_view("logs".into());
                c.set_detail("".into());
                r.call("ctr.logs", json!({ "id": row.id.as_str(), "tail": 300 }));
                r.call("ctr.inspect", json!({ "id": row.id.as_str() }));
                if row.state == "running" {
                    r.call("ctr.stats", json!({ "id": row.id.as_str() }));
                }
            }
            "pod" => {
                c.set_view("logs".into());
                r.call("k8s.logs", json!({ "context": context(&ui), "namespace": row.ns.as_str(), "pod": row.name.as_str() }));
            }
            _ => {
                c.set_view("detail".into());
                c.set_detail(format!("{}\n{}", row.name, row.detail).into());
            }
        }
        set_rows(&ui);
        start_timer(&ui, &r);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    c.on_act(move |row, op| {
        let Some(ui) = w.upgrade() else { return };
        let c = ctr(&ui);
        if op == "remove" {
            // Borrar pide dos clics (5 s para confirmar).
            let ok = ST.with(|s| {
                let mut s = s.borrow_mut();
                let ok = s.confirm.as_ref().is_some_and(|(id, t)| *id == row.id.as_str() && t.elapsed() < Duration::from_secs(5));
                s.confirm = if ok { None } else { Some((row.id.to_string(), Instant::now())) };
                ok
            });
            if !ok {
                c.set_confirm(row.id.clone());
                return;
            }
            c.set_confirm("".into());
        }
        c.set_busy(true);
        c.set_msg("".into());
        match (row.kind.as_str(), op.as_str()) {
            ("pod", "remove") => r.call("k8s.delete", json!({ "context": context(&ui), "namespace": row.ns.as_str(), "pod": row.name.as_str() })),
            ("img", "remove") => r.call("ctr.action", json!({ "id": row.id.as_str(), "op": "image_remove" })),
            ("vol", "remove") => r.call("ctr.action", json!({ "id": row.id.as_str(), "op": "volume_remove" })),
            (_, op) => r.call("ctr.action", json!({ "id": row.id.as_str(), "op": op })),
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    c.on_terminal(move |row| {
        let Some(ui) = w.upgrade() else { return };
        let cmd = match row.kind.as_str() {
            "ctr" if shell_safe(&row.name) => {
                let cli = ST.with(|s| s.borrow().cli.clone());
                let cli = if cli.is_empty() { "podman".to_string() } else { cli };
                format!("{cli} exec -it {} sh -c 'command -v bash >/dev/null && exec bash || exec sh'", row.name)
            }
            "pod" if shell_safe(&row.name) && shell_safe(&row.ns) => {
                let cx = context(&ui);
                let cx = if shell_safe(&cx) { format!(" --context={cx}") } else { String::new() };
                format!("kubectl{cx} -n {} exec -it {} -- sh", row.ns, row.name)
            }
            _ => {
                ctr(&ui).set_msg("Ese nombre no se puede usar en una orden de terminal.".into());
                return;
            }
        };
        // Su propia pestaña (como SSH): tus terminales no se tocan y al salir (exit) termina.
        ui.set_show_terminal(true);
        ui.set_bottom_view("terminal".into());
        crate::terminal::open_own(&ui, &r, &row.name, &cmd);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    c.on_reveal_changed(move |on| {
        let Some(ui) = w.upgrade() else { return };
        if let Some(sel) = ST.with(|s| s.borrow().sel.clone()) {
            r.call("ctr.inspect", json!({ "id": sel.id.as_str(), "reveal": on }));
        }
        let _ = ui;
    });
    let r = rpc.clone();
    c.on_share(move |row, on| {
        r.call("ctr.share", json!({ "name": row.name.as_str(), "on": on }));
    });
    let w = ui.as_weak();
    c.on_copy(move |t| {
        if let Some(ui) = w.upgrade() {
            ui.invoke_copy_text(t);
        }
    });
}

fn row(kind: &str, id: &str, name: &str, image: &str, state: &str, detail: String, ns: &str) -> CtrRow {
    CtrRow {
        kind: kind.into(),
        id: id.into(),
        name: name.into(),
        image: image.into(),
        state: state.into(),
        detail: detail.into(),
        ns: ns.into(),
        active: false,
        project: SharedString::new(),
        ginfo: SharedString::new(),
    }
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn put_rows(ui: &MainWindow, rows: Vec<CtrRow>) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        // El elegido sigue el estado real (p. ej. tras pararlo).
        if let Some(sel) = st.sel.as_mut()
            && let Some(fresh) = rows.iter().find(|r| r.id == sel.id && r.kind == sel.kind)
            && (fresh.state != sel.state || fresh.detail != sel.detail || fresh.project != sel.project)
        {
            *sel = fresh.clone();
            ctr(ui).set_sel(fresh.clone());
        }
        st.rows = rows;
    });
    set_rows(ui);
}

/// true si era una respuesta de contenedores.
pub fn on_result(ui: &MainWindow, rpc: &Rpc, method: &str, params: &Value, res: &Value) -> bool {
    if !method.starts_with("ctr.") && !method.starts_with("k8s.") {
        return false;
    }
    ST.with(|s| s.borrow_mut().inflight.remove(method));
    let c = ctr(ui);
    match method {
        "ctr.info" => {
            if s(res, "engine").is_empty() {
                c.set_engine("".into());
                c.set_msg(s(res, "error").into());
            } else {
                let name = if s(res, "engine") == "podman" { "Podman" } else { "Docker" };
                c.set_engine(format!("{name} {} · {}", s(res, "version"), s(res, "sock")).into());
                ST.with(|st| st.borrow_mut().cli = s(res, "cli").to_string());
            }
            c.set_guest(ui.get_joined());
            if ui.get_joined() {
                c.set_msg("Ves sólo los contenedores de este proyecto (los que el anfitrión usa aquí o te comparte). Puedes arrancarlos y pararlos, no borrarlos.".into());
            }
        }
        "ctr.list" => {
            let rows = res.as_array().into_iter().flatten().map(|x| {
                let mut d = format!("{} · {}", s(x, "image").rsplit('/').next().unwrap_or(""), s(x, "status"));
                if !s(x, "ports").is_empty() {
                    d.push_str(&format!(" · {}", s(x, "ports")));
                }
                // La familia va en ns (los contenedores no lo usan).
                let mut r = row("ctr", s(x, "id"), s(x, "name"), s(x, "image"), s(x, "state"), d, s(x, "group"));
                r.ginfo = s(x, "group_info").into();
                r.project = s(x, "project").into();
                if !r.project.is_empty() && !ui.get_joined() {
                    r.detail = format!("◆ proyecto · {}", r.detail).into();
                }
                r
            });
            put_rows(ui, rows.collect());
        }
        "ctr.images" => {
            let rows = res.as_array().into_iter().flatten().map(|x| {
                let id = s(x, "id");
                let d = format!("{} · {}", human(x["size"].as_f64().unwrap_or(0.0)), &id[..id.len().min(12)]);
                row("img", id, s(x, "tag"), s(x, "tag"), "", d, "")
            });
            put_rows(ui, rows.collect());
        }
        "ctr.volumes" => {
            let rows = res.as_array().into_iter().flatten().map(|x| row("vol", s(x, "name"), s(x, "name"), "", "", format!("{} · {}", s(x, "driver"), s(x, "mount")), ""));
            put_rows(ui, rows.collect());
        }
        "k8s.contexts" => {
            let list: Vec<String> = res["contexts"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
            let cur = s(res, "current");
            c.set_context_index(list.iter().position(|x| x == cur).unwrap_or(0) as i32);
            c.set_contexts(ModelRc::new(VecModel::from(list.iter().map(SharedString::from).collect::<Vec<_>>())));
            if c.get_tab() == "k8s" {
                if res["guest"] == true {
                    c.set_msg("Kubernetes no se comparte con los invitados.".into());
                } else if res["installed"] == false {
                    c.set_msg("kubectl no está instalado.".into());
                } else if list.is_empty() {
                    c.set_msg("kubectl no tiene contextos (~/.kube/config).".into());
                }
            }
            ST.with(|st| st.borrow_mut().contexts = list);
            if c.get_tab() == "k8s" {
                refresh_list(ui, rpc);
            }
        }
        "k8s.pods" => {
            let rows = res.as_array().into_iter().flatten().map(|x| {
                let d = format!("{} · {} listos · {} reinicios", s(x, "namespace"), s(x, "ready"), x["restarts"].as_i64().unwrap_or(0));
                row("pod", &format!("{}/{}", s(x, "namespace"), s(x, "name")), s(x, "name"), s(x, "node"), s(x, "phase"), d, s(x, "namespace"))
            });
            put_rows(ui, rows.collect());
        }
        "ctr.logs" => {
            let same = ST.with(|st| st.borrow().sel.as_ref().is_some_and(|x| x.id.as_str() == s(params, "id")));
            if !same {
                return true;
            }
            let text = s(res, "text");
            ST.with(|st| {
                let mut st = st.borrow_mut();
                if !s(res, "last").is_empty() {
                    st.last = s(res, "last").to_string();
                }
                if !text.is_empty() {
                    st.logs.push_str(text);
                    if st.logs.len() > LOG_CAP {
                        let cut = st.logs.len() - LOG_CAP;
                        let cut = st.logs[cut..].find('\n').map(|i| cut + i + 1).unwrap_or(cut);
                        st.logs.drain(..cut);
                    }
                    c.set_logs(st.logs.as_str().into());
                } else if st.logs.is_empty() {
                    c.set_logs("(sin registros)".into());
                }
            });
        }
        "k8s.logs" => c.set_logs(if s(res, "text").is_empty() { "(sin registros)".into() } else { s(res, "text").into() }),
        "ctr.stats" => {
            let cpu = res["cpu"].as_f64().unwrap_or(-1.0);
            let cpu = if cpu < 0.0 { "CPU midiendo…".to_string() } else { format!("CPU {:.1} %", cpu).replace('.', ",") };
            let lim = res["mem_limit"].as_f64().unwrap_or(0.0);
            let mem = res["mem"].as_f64().unwrap_or(0.0);
            let mem = if lim > 0.0 { format!("RAM {} / {}", human(mem), human(lim)) } else { format!("RAM {}", human(mem)) };
            c.set_stats(
                format!("{cpu} · {mem} · red ↓ {} ↑ {} · {} procesos", human(res["rx"].as_f64().unwrap_or(0.0)), human(res["tx"].as_f64().unwrap_or(0.0)), res["pids"].as_u64().unwrap_or(0))
                    .into(),
            );
        }
        "ctr.inspect" => {
            let list = |k: &str| {
                let l = res[k].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(|x| format!("  {x}")).collect::<Vec<_>>();
                if l.is_empty() { "  (ninguno)".to_string() } else { l.join("\n") }
            };
            let mut t = format!(
                "Id: {}\nImagen: {}\nEstado: {}{}\nOrden: {}\nCreado: {}\nArrancado: {}\n",
                s(res, "id"),
                s(res, "image"),
                s(res, "state"),
                if s(res, "health").is_empty() { String::new() } else { format!(" (salud: {})", s(res, "health")) },
                s(res, "command"),
                s(res, "created"),
                s(res, "started"),
            );
            if !s(res, "workdir").is_empty() {
                t.push_str(&format!("Carpeta de trabajo: {}\n", s(res, "workdir")));
            }
            if !s(res, "restart").is_empty() {
                t.push_str(&format!("Reinicio: {}\n", s(res, "restart")));
            }
            t.push_str(&format!("\nPuertos:\n{}\n\nMontajes:\n{}\n\nVariables de entorno:\n{}\n", list("ports"), list("mounts"), list("env")));
            c.set_detail(t.into());
        }
        "ctr.share" => {
            ST.with(|st| st.borrow_mut().inflight.remove("ctr.list"));
            rpc.call("ctr.list", json!({}));
        }
        "ctr.action" | "k8s.delete" => {
            c.set_busy(false);
            let removed = s(params, "op").ends_with("remove") || method == "k8s.delete";
            if removed {
                c.set_open(false);
                ST.with(|st| st.borrow_mut().sel = None);
            }
            ST.with(|st| st.borrow_mut().inflight.clear());
            refresh_list(ui, rpc);
            if !removed {
                refresh_sel(ui, rpc);
            }
        }
        _ => {}
    }
    true
}

pub fn on_error(ui: &MainWindow, method: &str, text: &str) {
    ST.with(|s| s.borrow_mut().inflight.remove(method));
    let c = ctr(ui);
    c.set_busy(false);
    match method {
        // Medida de un contenedor que se acaba de parar: nada que avisar.
        "ctr.stats" => c.set_stats("".into()),
        "ctr.logs" | "k8s.logs" => c.set_stats(format!("⚠ {text}").into()),
        _ => c.set_msg(format!("⚠ {text}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombres_para_la_terminal() {
        assert!(shell_safe("sqlquest-pg") && shell_safe("web_1.x"));
        for bad in ["", "-it", "a b", "a;rm", "a'b", "$(x)", "a/b"] {
            assert!(!shell_safe(bad), "{bad}");
        }
        assert_eq!(human(1536.0), "1,5 KB");
        assert_eq!(human(3.0 * 1_073_741_824.0), "3,00 GB");
    }
}
