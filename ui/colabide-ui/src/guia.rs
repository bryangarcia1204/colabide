//! Modo guía de pruebas: COLABIDE_GUIA=<pasos.json> abre una tarjeta con cada paso y un anillo
//! que señala dónde pulsar. Cada respuesta (funciona / falla / saltar) se apunta en
//! <pasos.json>.resultados.jsonl junto con el estado de la app que importa para comprobarla
//! (nada de capturas de pantalla).

use std::cell::RefCell;
use std::io::Write;

use serde_json::{Value, json};
use slint::{ComponentHandle, Model};

use crate::editor::ED;
use crate::{Api, Ctr, Db, Guia, MainWindow, Ssh, Tools};

#[derive(Default)]
struct State {
    steps: Vec<Value>,
    at: usize,
    out: String,
    calib: Vec<(f32, f32)>,
    pointer: (f32, f32, u64),
    geo: std::collections::BTreeMap<String, [f32; 4]>,
    timer: Option<slint::Timer>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

pub fn setup(ui: &MainWindow) {
    let Ok(path) = crate::pruebas::var("COLABIDE_GUIA") else { return };
    let steps: Vec<Value> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if steps.is_empty() {
        return;
    }
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.steps = steps;
        s.out = format!("{path}.resultados.jsonl");
    });
    let g = ui.global::<Guia>();
    g.set_active(true);
    let w = ui.as_weak();
    g.on_answer(move |n| {
        if let Some(ui) = w.upgrade() {
            answer(&ui, n);
        }
    });
    show(ui);
}

fn show(ui: &MainWindow) {
    let g = ui.global::<Guia>();
    let (step, n, total) = ST.with(|s| {
        let s = s.borrow();
        (s.steps.get(s.at).cloned(), s.at, s.steps.len())
    });
    let Some(st) = step else {
        g.set_finished(true);
        g.set_text("Gracias. Los resultados están guardados; ya puedes cerrar el IDE.".into());
        return;
    };
    g.set_finished(false);
    g.set_step(n as i32 + 1);
    g.set_total(total as i32);
    g.set_title(st["title"].as_str().unwrap_or("").into());
    g.set_text(st["text"].as_str().unwrap_or("").into());
    g.set_note("".into());
    match st["card"].as_str() {
        Some("left") => g.set_card_left(true),
        Some("right") => g.set_card_left(false),
        _ => {}
    }
    match st["at"].as_array() {
        Some(a) if a.len() >= 2 => {
            let anchor = st["anchor"].as_str().unwrap_or("tl");
            g.set_off_x(a[0].as_f64().unwrap_or(0.0) as f32);
            g.set_off_y(a[1].as_f64().unwrap_or(0.0) as f32);
            g.set_from_right(anchor.contains('r'));
            g.set_from_bottom(anchor.contains('b'));
            g.set_radius(st["r"].as_f64().unwrap_or(20.0) as f32);
            g.set_ring(true);
        }
        _ => g.set_ring(false),
    }
}

fn answer(ui: &MainWindow, n: i32) {
    if n == 3 {
        ST.with(|s| {
            let mut s = s.borrow_mut();
            s.at = s.at.saturating_sub(1);
        });
        return show(ui);
    }
    let (id, out) = ST.with(|s| {
        let s = s.borrow();
        (s.steps.get(s.at).and_then(|x| x["id"].as_str().map(String::from)).unwrap_or_default(), s.out.clone())
    });
    let result = match n {
        1 => "funciona",
        0 => "falla",
        _ => "saltado",
    };
    let line = json!({
        "id": id,
        "result": result,
        "note": ui.global::<Guia>().get_note().to_string(),
        "t": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "state": state(ui),
    });
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&out) {
        let _ = writeln!(f, "{line}");
    }
    ST.with(|s| s.borrow_mut().at += 1);
    show(ui);
}

/// Lo que hace falta para comprobar cada paso sin mirar la pantalla.
pub fn state(ui: &MainWindow) -> Value {
    let d = ui.global::<Db>();
    let strs = |m: slint::ModelRc<slint::SharedString>, last: usize| -> Vec<String> {
        let v: Vec<String> = m.iter().map(|x| x.to_string()).collect();
        v[v.len().saturating_sub(last)..].to_vec()
    };
    let rows: Vec<Vec<Value>> = d
        .get_rows()
        .iter()
        .take(12)
        .map(|r| {
            let mut v: Vec<Value> = r.cells.iter().map(|c| if c.null { Value::Null } else { json!(c.text.to_string()) }).collect();
            v.push(json!(format!("estado={}", r.state)));
            v
        })
        .collect();
    let (path, text) = ED.with(|e| {
        let e = e.borrow();
        (e.path.clone(), e.text.clone())
    });
    let tail: String = text.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
    let a = ui.global::<Api>();
    let tl = ui.global::<Tools>();
    let cr = ui.global::<Ctr>();
    let sh = ui.global::<Ssh>();
    let ext_import_rows: Vec<String> = {
        let m = ui.get_ext_import_rows();
        (0..slint::Model::row_count(&m)).filter_map(|i| slint::Model::row_data(&m, i)).map(|r| format!("{} {} — {}", r.state, r.name, r.detail)).collect()
    };
    let disk_rows: Vec<String> = {
        let m = ui.global::<crate::Tools>().get_disk_rows();
        (0..slint::Model::row_count(&m)).filter_map(|i| slint::Model::row_data(&m, i)).map(|r| format!("{} | {} | {} | {}", r.name, r.size, r.path, r.kind)).collect()
    };
    let mut v = json!({
        "ssh": { "rows": sh.get_rows().iter().map(|r| format!("{} {}", r.name, if r.connected { "(conectada)" } else { "" })).collect::<Vec<_>>(),
                 "msg": sh.get_msg().as_str(), "bad": sh.get_msg_bad(), "confirm": sh.get_confirm().as_str(), "form": sh.get_form(),
                 "cur": sh.get_cur().as_str(), "busy": sh.get_busy(), "path": sh.get_path().as_str(), "ask": sh.get_ask().as_str(),
                 "entries": sh.get_entries().iter().take(30).map(|e| format!("{}{}", e.name, if e.dir { "/" } else { "" })).collect::<Vec<_>>() },
        "ctr": { "rows": cr.get_rows().iter().map(|r| format!("{} {}", r.name, r.state)).collect::<Vec<_>>(), "sel": cr.get_sel().name.as_str(),
                 "msg": cr.get_msg().as_str(), "confirm": cr.get_confirm().as_str(), "busy": cr.get_busy(),
                 "logs": cr.get_logs().chars().rev().take(300).collect::<String>().chars().rev().collect::<String>() },
        "tools": { "tool": tl.get_tool().as_str(), "rx_info": tl.get_rx_info().as_str(), "rx_result": tl.get_rx_result().as_str(),
                   "js_out": tl.get_js_out().chars().take(300).collect::<String>(), "js_msg": tl.get_js_msg().as_str(),
                   "cd_out": tl.get_cd_out().chars().take(300).collect::<String>(), "cd_msg": tl.get_cd_msg().as_str(),
                   "jwt_payload": tl.get_jwt_payload().chars().take(300).collect::<String>(), "jwt_notes": tl.get_jwt_notes().as_str() },
        "left_view": ui.get_left_view().to_string(),
        // Vistas de árbol de las extensiones (contenedor, vista, filas) y sección «Rendimiento»
        // del gestor (CPU/RAM mostradas, si sondea, apagado por inactividad).
        "tree_views": crate::treeview::info(ui),
        "ext_perf": crate::extperf::info(ui),
        // Overlay de Ajustes: abierto, categoría, búsqueda, ajustes visibles y primeras filas.
        "ajustes": (crate::settings::test_state(ui)),
        "status": ui.get_status_text().to_string(),
        "vs_status": ui.get_vs_status().iter().map(|s| format!("{}|{}", s.text, s.command)).collect::<Vec<_>>(),
        "output_tail": ui.get_output_text().chars().rev().take(1500).collect::<String>().chars().rev().collect::<String>(),
        "hover_text": ui.get_hover_text().to_string(),
        "db": {
            "open": d.get_open(), "tab": d.get_tab().to_string(), "cur": d.get_cur().to_string(), "kind": d.get_cur_kind().to_string(),
            "read_only": d.get_read_only(), "msg": d.get_msg().to_string(), "ask": d.get_ask(), "form": d.get_form(),
            "ask_input": d.get_ask_input().len(), "f_name": d.get_f_name().to_string(), "f_kind": d.get_f_kind(), "f_file": d.get_f_file().to_string(),
            "where": d.get_where_text().to_string(), "edit_text": d.get_edit_text().to_string(), "edit_col": d.get_edit_col(), "sel_row": d.get_sel_row(),
            "tree": d.get_tree().iter().map(|t| t.label.to_string()).collect::<Vec<_>>(),
            "conns": d.get_conns().iter().map(|c| format!("{}{}", c.name, if c.connected { " (conectada)" } else { "" })).collect::<Vec<_>>(),
            "table": d.get_table_label().to_string(), "pending": d.get_pending(), "grid_msg": d.get_grid_msg().to_string(),
            "edit_row": d.get_edit_row(), "big_edit": d.get_big_edit(), "rows": rows,
            "blocks": d.get_blocks().iter().map(|b| format!("{} → {}", b.title, b.status)).collect::<Vec<_>>(),
            "rmsg": d.get_rmsg().to_string(), "confirm": d.get_confirm_text().to_string(), "running": d.get_running(), "loading_side": d.get_loading_side().to_string(), "loading_grid": d.get_loading_grid(), "rrows_total": d.get_rrows_total(), "rrows_shown": slint::Model::row_count(&d.get_rrows()),
            "input": d.get_input().to_string(), "console": strs(d.get_console(), 14),
            "boxes": d.get_boxes().iter().map(|b| format!("{} @ {:.0},{:.0}", b.name, b.x, b.y)).collect::<Vec<_>>(),
            "guide": { "query": d.get_query().to_string(), "cards": d.get_cards().row_count(), "card": d.get_card() },
            // MongoDB: formulario, catálogo, documentos y árbol (db.rs, sólo con «pruebas»)
            "mongo": crate::db::test_state(ui),
        },
        "editor": { "path": path, "len": text.len(), "tail": tail, "caret": crate::vista::sel(ui).1, "anchor": crate::vista::sel(ui).0, "win": format!("{:?}", crate::vista::win()), "viewport": crate::viewport_now(), "find_info": ui.get_find_info().to_string(), "find_marks": ui.get_find_marks().iter().take(50).map(|m| [m.line, m.col, m.len]).collect::<Vec<_>>(), "find_marks_total": ui.get_find_marks().row_count(), "metrics": [ui.get_editor_dbg_caret_y(), ui.get_editor_dbg_lh(), ui.get_editor_dbg_cw(), ui.get_editor_dbg_input_h()], "lines": text.lines().count(), "webviews": crate::webview::list(), "wv_probe": crate::webview::probe_result(), "wv_cond": format!("activa={} center_back={} paleta={} confirm={} abrir={} detalle={} dentro={} lateral=[{}]", ui.get_webview_active(), ui.get_center_back(), ui.get_palette_visible(), ui.get_confirm_visible(), ui.get_show_open_dialog(), ui.get_ext_detail_open(), ui.get_webview_embedded(), crate::webview::side_info()),
            "diags": ui.get_editor_diags().iter().map(|d| format!("{}:{} sev{}", d.line + 1, d.col + 1, d.severity)).collect::<Vec<_>>() },
        "ide": {
            "show_left": ui.get_show_left(), "show_right": ui.get_show_right(), "show_terminal": ui.get_show_terminal(),
        "left_view": ui.get_left_view().to_string(),
        "term_tabs": ui.get_term_tabs().iter().map(|t| format!("{}{}{}", if t.active { "*" } else { "" }, t.title, if t.dead { " (cerrada)" } else { "" })).collect::<Vec<_>>(),
        "confirm": if ui.get_confirm_visible() { ui.get_confirm_title().to_string() } else { String::new() },
        "center_back": ui.get_center_back(),
        "ext_msg": ui.get_ext_msg().to_string(),
        "ext_import": ext_import_rows,
        "disk": {
            "tool": ui.global::<crate::Tools>().get_tool().to_string(),
            "busy": ui.global::<crate::Tools>().get_disk_busy(),
            "msg": ui.global::<crate::Tools>().get_disk_msg().to_string(),
            "total": ui.global::<crate::Tools>().get_disk_total().to_string(),
            "confirm": ui.global::<crate::Tools>().get_disk_confirm().to_string(),
            "rows": disk_rows,
        },
        "rust_ask": if ui.get_rust_ask_open() { ui.get_rust_ask_rec().to_string() } else { String::new() },
        "rust_body": ui.get_rust_ask_body().chars().take(900).collect::<String>(),
        "db_json": ui.global::<Db>().get_json_text().chars().take(400).collect::<String>(),
        "db_rjson": ui.global::<Db>().get_rjson_text().chars().take(400).collect::<String>(),
        "image": if ui.get_image_open() { ui.get_image_info().to_string() } else { String::new() },
        "tl": ui.get_tl_rows().iter().map(|r| format!("{}{} | {}", if r.header { "# " } else { "" }, r.title, r.detail)).collect::<Vec<_>>(),
        "ai": crate::ai_admin::state_json(ui),
        "api": json!({ "open": a.get_open(), "json": crate::api::test_state(ui), "url": a.get_url().as_str(), "method": a.get_method_index(), "tab": a.get_tab().as_str(),
                    "body_kind": a.get_body_index(), "auth": a.get_auth_index(), "status": a.get_status().as_str(),
                    "info": a.get_resp_info().as_str(), "resp": a.get_resp_body().chars().take(600).collect::<String>(),
                    "name": a.get_name().as_str(), "msg": a.get_msg().as_str(), "rows": a.get_rows().iter().map(|r| format!("{} {}", r.method, r.name)).collect::<Vec<_>>(),
                    "disc_open": a.get_disc_open(), "disc_url": a.get_disc_url().as_str(), "disc_busy": a.get_disc_busy(), "disc_msg": a.get_disc_msg().as_str(),
                    "disc_count": a.get_disc_count(), "disc_rows": a.get_disc_rows().iter().map(|r| format!("{} {}", r.method, r.path)).collect::<Vec<_>>() }),
        "md": {
            "preview": ui.get_md_preview(),
            "is_md": ui.get_editor_is_md(),
            "blocks": ui.get_md_blocks().iter().map(|b| json!({
                "kind": b.kind.as_str(), "level": b.level, "marker": b.marker.as_str(),
                "code": b.code.as_str(), "img": b.has_image, "src": b.src.as_str(),
                "cells": b.cells.row_count(), "header": b.header,
            })).collect::<Vec<_>>(),
        },
            "tabs": ui.get_tabs().iter().map(|t| format!("{}{}{}", t.path, if t.active { " *" } else { "" }, if t.dirty { " (sin guardar)" } else { "" })).collect::<Vec<_>>(),
            "tree": ui.get_tree_rows().iter().map(|r| format!("{}{}{}{}", "  ".repeat(r.depth.max(0) as usize), r.name, if r.dir { if r.open { "/ ▾" } else { "/" } } else { "" }, if r.git.is_empty() { String::new() } else { format!(" [{}]", r.git) })).collect::<Vec<_>>(),
            // Filas con icono de un tema de iconos (y tamaño del icono, para ver que de verdad cargó).
            "tree_icons": ui.get_tree_rows().iter().filter(|r| r.has_icon).map(|r| format!("{} {}x{}", r.name, r.icon.size().width, r.icon.size().height)).collect::<Vec<_>>(),
            "icon_theme": ui.get_icon_theme_names().iter().nth(ui.get_icon_theme_index().max(0) as usize).map(|s| s.to_string()).unwrap_or_default(),
            "icon_theme_msg": ui.get_icon_theme_msg().to_string(),
            "exts": ui.global::<crate::Exts>().get_rows().iter().map(|r| format!("{}|{}|{}|{}{}", r.section, r.id, r.name, if r.disabled { "off" } else { "" }, if r.busy { "…" } else { "" })).collect::<Vec<_>>(),
            "exts_msg": ui.global::<crate::Exts>().get_msg().to_string(),
            "exts_note": ui.global::<crate::Exts>().get_restart_note().to_string(),
            "exts_can_restart": ui.global::<crate::Exts>().get_can_restart(),
            "ext_detail": if ui.get_ext_detail_open() { json!({"id": ui.get_ext_detail().id.to_string(), "supports": ui.get_ext_detail().supports.to_string(), "md_blocks": ui.get_ext_md().row_count(), "msg": ui.get_ext_detail_msg().to_string(), "icon_theme": ui.get_ext_detail().icon_theme.to_string(), "icon_theme_on": ui.get_ext_detail().icon_theme_on}) } else { json!(null) },
            "palette": { "visible": ui.get_palette_visible(), "mode": ui.get_palette_mode().to_string(), "items": ui.get_palette_items().iter().take(8).map(|p| p.label.to_string()).collect::<Vec<_>>() },
            "search": ui.get_search_results().iter().take(12).map(|r| if r.header { format!("# {}", r.path) } else { format!("{}:{} {}", r.path, r.line, r.text.trim()) }).collect::<Vec<_>>(),
            "git": ui.get_git_rows().iter().take(16).map(|r| if r.header { format!("# {} ({})", r.name, r.count) } else { format!("{} {}{}", r.code, r.path, if r.staged { " (preparado)" } else { "" }) }).collect::<Vec<_>>(),
            "term": ui.get_term_lines().iter().map(|l| l.spans.iter().map(|s| s.text.to_string()).collect::<String>().trim_end().to_string()).filter(|l| !l.is_empty()).collect::<Vec<_>>().into_iter().rev().take(10).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>(),
        },
        "completions": ui.get_completions().iter().take(8).map(|c| c.label.to_string()).collect::<Vec<_>>(),
        // Chat: tarjetas de permiso (las de MCP de terceros llevan req «mcp:N»).
        "chat": crate::chat::test_state(ui),
    });
    // Depurador: sesión, dónde está parado, variables visibles, puntos y consola.
    v["debug"] = crate::debug::test_state(ui);
    // Vistas JSON (Datos, Resultados y respuesta de APIs): líneas visibles, plegadas, tema y fuente.
    v["jsonview"] = crate::jsontree::test_state(ui);
    // Atajos, menús, botones, fragmentos y tareas de las extensiones de VS Code (contrib.rs).
    v["contrib"] = crate::contrib::state();
    v
}

/// Modo de pruebas automáticas (sólo con estas variables; nunca en uso normal):
/// COLABIDE_FULLSCREEN=1 (ventana en (0,0)), COLABIDE_CALIBRAR=1 (los 2 primeros clics se
/// apuntan para calibrar el ratón), COLABIDE_ESTADO=<archivo> (estado cada 300 ms) y
/// COLABIDE_ORDENES=<archivo> (órdenes de prueba, una por línea, que se ejecutan y se borran).
pub fn test_mode(ui: &MainWindow, rpc: &crate::Rpc) {
    if crate::pruebas::var_os("COLABIDE_ESTADO").is_some() {
        // Para saber quién cierra la ventana en las pruebas (el gestor de ventanas, alguien…).
        ui.window().on_close_requested(|| {
            eprintln!("[pruebas] cierre pedido por el gestor de ventanas o el usuario ({:?})", std::time::SystemTime::now());
            crate::vigia::note("cierre pedido (botón cerrar, Alt+F4 o el gestor de ventanas) [pruebas]");
            slint::CloseRequestResponse::HideWindow
        });
    }
    if crate::pruebas::var_os("COLABIDE_FULLSCREEN").is_some() {
        ui.window().set_fullscreen(true);
    }
    if crate::pruebas::var_os("COLABIDE_ESTADO").is_some() {
        let geo = ui.global::<crate::Geo>();
        geo.set_on(true);
        geo.on_place(|name, x, y, w, h| {
            ST.with(|s| {
                s.borrow_mut().geo.insert(name.to_string(), [x, y, w, h]);
            })
        });
    }
    {
        let g = ui.global::<Guia>();
        g.on_track(|x, y| {
            ST.with(|s| {
                let mut s = s.borrow_mut();
                s.pointer = (x, y, s.pointer.2 + 1);
            })
        });
    }
    if crate::pruebas::var_os("COLABIDE_CALIBRAR").is_some() {
        let g = ui.global::<Guia>();
        g.set_active(true);
        g.set_calibrate(true);
        let w = ui.as_weak();
        g.on_calib(move |x, y| {
            let n = ST.with(|s| {
                let mut s = s.borrow_mut();
                s.calib.push((x, y));
                s.calib.len()
            });
            let _ = (n, &w);
        });
    }
    let estado = crate::pruebas::var("COLABIDE_ESTADO").ok();
    let ordenes = crate::pruebas::var("COLABIDE_ORDENES").ok();
    if estado.is_none() && ordenes.is_none() {
        return;
    }
    let (w, rpc) = (ui.as_weak(), rpc.clone());
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(120), move || {
        let Some(ui) = w.upgrade() else { return };
        if let Some(p) = &ordenes
            && let Ok(txt) = std::fs::read_to_string(p)
            && !txt.trim().is_empty()
        {
            let _ = std::fs::write(p, "");
            for l in txt.lines().map(str::trim).filter(|l| !l.is_empty()) {
                crate::test_cmd(&ui, &rpc, l);
            }
        }
        if let Some(p) = &estado {
            let mut v = state(&ui);
            let size = ui.window().size();
            let scale = ui.window().scale_factor();
            v["window"] = json!({ "w": size.width as f32 / scale, "h": size.height as f32 / scale, "scale": scale, "fullscreen": ui.window().is_fullscreen() });
            v["calib"] = json!(ST.with(|s| s.borrow().calib.clone()));
            v["pointer"] = json!(ST.with(|s| s.borrow().pointer));
            v["geo"] = json!(ST.with(|s| s.borrow().geo.clone()));
            v["calibrating"] = json!(ui.global::<Guia>().get_calibrate());
            let tmp = format!("{p}.tmp");
            if std::fs::write(&tmp, v.to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, p);
            }
        }
    });
    ST.with(|s| s.borrow_mut().timer = Some(t));
}

/// Órdenes de prueba: guia:next | guia:go=<n>
pub fn snapshot(ui: &MainWindow, c: &str) {
    if c == "geo" {
        // Solo lo que está en pantalla ahora: se borra y cada elemento visible se vuelve a apuntar.
        ST.with(|s| s.borrow_mut().geo.clear());
        ST.with(|s| s.borrow_mut().geo.clear());
        let g = ui.global::<crate::Geo>();
        g.set_tick(g.get_tick() + 1);
        return;
    }
    if c == "calib=on" || c == "calib=off" {
        let on = c == "calib=on";
        let g = ui.global::<Guia>();
        g.set_calibrate(on);
        g.set_active(on || ST.with(|s| !s.borrow().steps.is_empty()));
        return;
    }
    if c == "next" {
        ST.with(|s| s.borrow_mut().at += 1);
    } else if let Some(n) = c.strip_prefix("go=") {
        ST.with(|s| s.borrow_mut().at = n.parse::<usize>().unwrap_or(1).saturating_sub(1));
    }
    show(ui);
}
