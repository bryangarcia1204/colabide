//! Medidor de la barra superior: CPU, RAM, disco (de la carpeta del proyecto) y red, leídos de
//! /proc una vez por segundo y sólo con la ventana visible. Al hacer clic, los procesos que más
//! gastan (los de ColabIDE, destacados); esa lista sólo se calcula mientras está abierta.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{MainWindow, ProcRow};

#[derive(Default)]
struct State {
    cpu: Option<(u64, u64)>,
    net: Option<(u64, u64, Instant)>,
    procs: HashMap<u32, u64>,
    procs_total: u64,
}

/// (total, ocioso) en ticks de todas las CPU.
fn cpu_ticks() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let v: Vec<u64> = s.lines().next()?.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let idle = v.get(3)? + v.get(4).unwrap_or(&0);
    Some((v.iter().take(8).sum(), idle))
}

/// (total, disponible) en bytes.
fn memory() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let get = |k: &str| s.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse::<u64>().ok()).map(|kb| kb * 1024);
    Some((get("MemTotal:")?, get("MemAvailable:")?))
}

/// (total, libre) en bytes del sistema de archivos de esa carpeta.
fn disk(path: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let f = st.f_frsize as u64;
    Some((st.f_blocks as u64 * f, st.f_bavail as u64 * f))
}

/// (recibidos, enviados) en bytes por todas las interfaces menos lo.
fn net_bytes() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/net/dev").ok()?;
    let mut rx = 0;
    let mut tx = 0;
    for l in s.lines().skip(2) {
        let (name, rest) = l.split_once(':')?;
        if name.trim() == "lo" {
            continue;
        }
        let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        rx += v.first().copied().unwrap_or(0);
        tx += v.get(8).copied().unwrap_or(0);
    }
    Some((rx, tx))
}

pub fn gb(b: u64) -> String {
    format!("{:.1}", b as f64 / 1e9).replace('.', ",")
}

pub fn rate(bps: f64) -> String {
    if bps >= 1e6 {
        format!("{} MB/s", format!("{:.1}", bps / 1e6).replace('.', ","))
    } else {
        format!("{} kB/s", (bps / 1e3).round() as u64)
    }
}

/// (pid, nombre, ticks de CPU, RSS en bytes) de todos los procesos.
fn processes() -> Vec<(u32, String, u64, u64)> {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else { continue };
        let (Some(a), Some(b)) = (stat.find('('), stat.rfind(')')) else { continue };
        let mut name = stat[a + 1..b].to_string();
        // El kernel corta el nombre a 15 letras: entonces, el del ejecutable.
        if name.len() >= 15 {
            if let Ok(cmd) = std::fs::read(e.path().join("cmdline")) {
                let first = cmd.split(|c| *c == 0).next().unwrap_or_default();
                let base = String::from_utf8_lossy(first).rsplit('/').next().unwrap_or_default().to_string();
                if base.starts_with(name.as_str()) || (!base.is_empty() && !base.contains(' ')) {
                    name = base;
                }
            }
        }
        let f: Vec<&str> = stat[b + 1..].split_whitespace().collect();
        let ticks = f.get(11).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) + f.get(12).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let rss = f.get(21).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) * page;
        out.push((pid, name, ticks, rss));
    }
    out
}

fn tick(ui: &MainWindow, st: &mut State, rows: &VecModel<ProcRow>) {
    if !ui.window().is_visible() {
        return;
    }
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    if let Some((t, i)) = cpu_ticks() {
        if let Some((pt, pi)) = st.cpu {
            let dt = t.saturating_sub(pt).max(1) as f64;
            let busy = 1.0 - i.saturating_sub(pi) as f64 / dt;
            ui.set_sys_cpu(busy.clamp(0.0, 1.0) as f32);
            ui.set_sys_cpu_text(format!("{}%", (busy * 100.0).round().clamp(0.0, 100.0) as u32).into());
        }
        st.cpu = Some((t, i));
    }
    if let Some((total, avail)) = memory() {
        let used = total.saturating_sub(avail);
        ui.set_sys_mem(used as f32 / total.max(1) as f32);
        ui.set_sys_mem_text(format!("{}/{} GB", gb(used), gb(total)).into());
    }
    let folder = ui.get_project_folder().to_string();
    let path = if folder.is_empty() { std::env::var("HOME").unwrap_or_else(|_| "/".into()) } else { folder };
    if let Some((total, free)) = disk(&path) {
        let used = total.saturating_sub(free);
        ui.set_sys_disk(used as f32 / total.max(1) as f32);
        ui.set_sys_disk_text(format!("{} GB libres", gb(free)).into());
    }
    if let Some((rx, tx)) = net_bytes() {
        let now = Instant::now();
        if let Some((prx, ptx, pt)) = st.net {
            let dt = now.duration_since(pt).as_secs_f64().max(0.1);
            ui.set_sys_net_text(format!("↓{} ↑{}", rate(rx.saturating_sub(prx) as f64 / dt), rate(tx.saturating_sub(ptx) as f64 / dt)).into());
        }
        st.net = Some((rx, tx, now));
    }
    // Procesos: sólo con la lista abierta.
    if !ui.get_show_procs() {
        st.procs.clear();
        return;
    }
    let total = cpu_ticks().map(|c| c.0).unwrap_or(0);
    let dt = total.saturating_sub(st.procs_total).max(1) as f64;
    let list = processes();
    let mut shown: Vec<(f64, u32, String, u64)> = list
        .iter()
        .map(|(pid, name, ticks, rss)| {
            let prev = st.procs.get(pid).copied();
            // % de un núcleo, como top.
            let cpu = prev.map(|p| ticks.saturating_sub(p) as f64 / dt * cpus * 100.0).unwrap_or(0.0);
            (cpu, *pid, name.clone(), *rss)
        })
        .collect();
    let first = st.procs.is_empty();
    st.procs = list.iter().map(|(p, _, t, _)| (*p, *t)).collect();
    st.procs_total = total;
    // Por CPU; la primera vez (sin medida aún), por memoria.
    shown.sort_by(|a, b| if first { b.3.cmp(&a.3) } else { b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then(b.3.cmp(&a.3)) });
    let ours: f64 = shown.iter().filter(|p| p.2.starts_with("colabide")).map(|p| p.0).sum();
    let ours_mem: u64 = shown.iter().filter(|p| p.2.starts_with("colabide")).map(|p| p.3).sum();
    ui.set_procs_summary(format!("{} procesos · ColabIDE: {}% CPU, {} MB", list.len(), ours.round() as u64, ours_mem / 1_000_000).into());
    rows.set_vec(
        shown
            .into_iter()
            .take(14)
            .map(|(cpu, pid, name, rss)| ProcRow {
                pid: pid as i32,
                ours: name.starts_with("colabide"),
                name: name.into(),
                cpu: if first { "…".into() } else { format!("{}", format!("{cpu:.1}").replace('.', ",")).into() },
                mem: format!("{} MB", rss / 1_000_000).into(),
            })
            .collect::<Vec<_>>(),
    );
}

/// Arranca el medidor (vive lo que viva el temporizador devuelto).
pub fn start(ui: &MainWindow) -> slint::Timer {
    let rows = Rc::new(VecModel::<ProcRow>::default());
    ui.set_procs(ModelRc::from(rows.clone()));
    let weak = ui.as_weak();
    let mut st = State::default();
    let timer = slint::Timer::default();
    if let Some(ui) = weak.upgrade() {
        tick(&ui, &mut st, &rows);
    }
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        if let Some(ui) = weak.upgrade() {
            tick(&ui, &mut st, &rows);
        }
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lee_proc_y_formatea() {
        let (t, i) = cpu_ticks().expect("/proc/stat");
        assert!(t > 0 && i <= t);
        let (total, avail) = memory().expect("/proc/meminfo");
        assert!(total > 0 && avail <= total);
        let (dt, df) = disk("/").expect("statvfs");
        assert!(dt > 0 && df <= dt);
        assert!(net_bytes().is_some());
        let ps = processes();
        assert!(ps.iter().any(|p| p.0 == std::process::id()), "me veo en la lista");
        assert_eq!(gb(5_100_000_000), "5,1");
        assert_eq!(rate(1_500.0), "2 kB/s");
        assert_eq!(rate(2_500_000.0), "2,5 MB/s");
    }
}
