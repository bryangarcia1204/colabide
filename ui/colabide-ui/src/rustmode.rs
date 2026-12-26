//! Proyectos Rust: antes de poner nada a trabajar, explicar con detalle qué procesos arrancará el
//! IDE en segundo plano (rust-analyzer y, según el modo, cargo/rustc), cuánta RAM, CPU y disco
//! gastarán en esta PC y dónde quedará lo compilado; y dejar elegir cuánto trabajan.
//! La elección se guarda por proyecto en <datos>/rust-modos.json.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::{MainWindow, Rpc};

fn store() -> PathBuf {
    crate::data_dir().join("rust-modos.json")
}

fn load() -> serde_json::Map<String, Value> {
    std::fs::read_to_string(store()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn saved(folder: &str) -> Option<String> {
    load().get(folder).and_then(|v| v.as_str()).map(String::from)
}

fn save(folder: &str, mode: &str) {
    let mut m = load();
    m.insert(folder.into(), json!(mode));
    let _ = std::fs::create_dir_all(crate::data_dir());
    let _ = std::fs::write(store(), serde_json::to_vec_pretty(&Value::Object(m)).unwrap_or_default());
}

thread_local! {
    static FOLDER: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Al abrir un proyecto (sólo el anfitrión: el analizador corre donde están los archivos).
pub fn on_project_open(ui: &MainWindow, rpc: &Rpc, folder: &str) {
    if folder.is_empty() || ui.get_joined() || !Path::new(folder).join("Cargo.toml").is_file() {
        return;
    }
    match saved(folder) {
        Some(m) => rpc.call("doc.lsp_rust_mode", json!({ "mode": m })),
        None => ask(rpc, folder),
    }
}

/// Pide los datos de la PC y del proyecto para enseñar el aviso.
pub fn ask(rpc: &Rpc, folder: &str) {
    FOLDER.with(|f| *f.borrow_mut() = folder.to_string());
    rpc.call("doc.rust_info", json!({ "root": folder }));
}

fn human(b: u64) -> String {
    let gb = b as f64 / (1u64 << 30) as f64;
    if gb >= 1.0 { format!("{gb:.1} GB") } else { format!("{} MB", b >> 20) }
}

/// Los textos del aviso: (título, explicación, Ligero, Equilibrado, Completo).
pub fn explain(info: &Value) -> (String, String, String, String, String) {
    let deps = info["deps"].as_u64().unwrap_or(0);
    let target = info["target"].as_str().unwrap_or("target");
    let now = if !info["target_exists"].as_bool().unwrap_or(false) {
        "todavía no existe".to_string()
    } else {
        let b = info["target_bytes"].as_u64().unwrap_or(0);
        if info["target_whole"].as_bool().unwrap_or(true) { format!("ahora ocupa {}", human(b)) } else { format!("ahora ocupa más de {}", human(b)) }
    };
    let (lo, hi) = (deps.max(20) * 3 << 20, deps.max(20) * 10 << 20);
    let deps_txt = if deps == 0 {
        "las dependencias de este proyecto (aún no hay Cargo.lock; con pocas, la primera vez son segundos".to_string()
    } else {
        let t = if deps < 30 { "unos segundos" } else if deps < 200 { "uno o dos minutos" } else { "varios minutos y usa mucha CPU" };
        format!("las {deps} dependencias de este proyecto (la primera vez tarda {t}")
    };
    let mut body = format!(
        "Para marcarte los errores mientras escribes, el IDE (no tú) pondrá a trabajar en segundo plano estos programas:\n\n\
         • rust-analyzer: el analizador oficial de Rust. Lee el código del proyecto y lo mantiene en la memoria RAM (entre 0,3 y 2 GB según el tamaño). Se cierra solo tras 10 minutos sin usarlo y se vuelve a abrir al volver.\n\n\
         • cargo y rustc (sólo en Equilibrado y Completo): los lanza rust-analyzer para compilar las macros y los build.rs de {deps_txt}) y para revisar tu código cada vez que se guarda. En el monitor del sistema aparecerán como «cargo» y «rustc».\n\n\
         Lo que compilan se guarda en {target} ({now}). Comparte con «cargo build» la parte más pesada (macros y build.rs), pero las revisiones guardan además sus propios resultados, así que la carpeta crece. Puedes borrarla cuando quieras: se vuelve a crear y la siguiente vez vuelve a tardar.\n\n\
         Esta PC: {} hilos y {} GB de RAM.",
        info["cpus"].as_u64().unwrap_or(1),
        info["ram_gb"].as_f64().map(|g| format!("{g:.1}").replace('.', ",")).unwrap_or_else(|| "?".into()),
    );
    if let Some(p) = info["profile"].as_str() {
        body.push_str(&format!(
            "

Compilas con el perfil «{p}»: la revisión usará ese mismo perfil para aprovechar lo que ya tienes compilado en vez de hacer otra copia entera."
        ));
    }
    if info["analyzer"].is_null() {
        body.push_str("\n\nrust-analyzer no está instalado: no habrá análisis hasta instalarlo (rustup component add rust-analyzer).");
    }
    (
        "Proyecto Rust: qué hará el IDE en segundo plano".into(),
        body,
        "No compila nada: 0 MB en disco y casi sin CPU. Marca errores de sintaxis y muchos de tipos; lo que generan las macros (#[derive], etc.) lo entiende peor y algunos errores sólo saldrán cuando compiles tú.".into(),
        format!(
            "Los errores completos del compilador al guardar. cargo usa como máximo 2 trabajos y prioridad baja: la PC sigue respondiendo. Disco: aprox. {}–{} en target/ (según las dependencias).",
            human(lo),
            human(hi)
        ),
        "Como VS Code: todos los núcleos. Termina antes, pero mientras compila la PC puede ir muy lenta o quedarse sin responder.".into(),
    )
}

pub fn on_info(ui: &MainWindow, info: &Value) {
    if !info["cargo"].as_bool().unwrap_or(false) {
        return;
    }
    let (title, body, l, e, c) = explain(info);
    ui.set_rust_ask_title(title.into());
    ui.set_rust_ask_body(body.into());
    ui.set_rust_ask_ligero(l.into());
    ui.set_rust_ask_equilibrado(e.into());
    ui.set_rust_ask_completo(c.into());
    let folder = FOLDER.with(|f| f.borrow().clone());
    let rec = saved(&folder).unwrap_or_else(|| info["recommended"].as_str().unwrap_or("equilibrado").to_string());
    ui.set_rust_ask_rec(rec.into());
    ui.set_rust_ask_open(true);
}

/// El usuario elige ("ligero", "equilibrado", "completo") o "despues" (Ligero sólo esta vez).
pub fn pick(ui: &MainWindow, rpc: &Rpc, mode: &str) {
    ui.set_rust_ask_open(false);
    let folder = FOLDER.with(|f| f.borrow().clone());
    let m = if mode == "despues" { "ligero" } else { mode };
    if mode != "despues" && !folder.is_empty() {
        save(&folder, m);
    }
    rpc.call("doc.lsp_rust_mode", json!({ "mode": m }));
    // Con un .rs a la vista, que el analizador arranque ya con el modo nuevo (si no, esperaría
    // a la siguiente tecla).
    if crate::ED.with(|e| e.borrow().path.ends_with(".rs")) {
        crate::lsp::schedule(400);
    }
    let txt = match mode {
        "despues" => "Rust en modo Ligero por ahora; te lo volveré a preguntar.".to_string(),
        m => format!("Análisis de Rust: modo {}. Puedes cambiarlo en la paleta: «Rust: modo de análisis».", capital(m)),
    };
    ui.set_status_text(txt.into());
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_aviso_dice_quien_que_procesos_y_donde() {
        let info = json!({ "cargo": true, "deps": 100, "target": "/p/target", "target_exists": true, "target_bytes": 3u64 << 30,
            "target_whole": true, "ram_gb": 9.6, "cpus": 4, "recommended": "equilibrado", "analyzer": "VS Code" });
        let (_, body, l, e, c) = explain(&info);
        assert!(body.contains("el IDE (no tú)"));
        assert!(body.contains("«cargo» y «rustc»"));
        assert!(body.contains("/p/target (ahora ocupa 3.0 GB)"));
        assert!(body.contains("100 dependencias") && body.contains("uno o dos minutos"));
        assert!(body.contains("4 hilos y 9,6 GB de RAM"));
        assert!(body.contains("las revisiones guardan además sus propios resultados"));
        assert!(!body.contains("no está instalado"));
        assert!(!body.contains("perfil"));
        let mut i2 = info.clone();
        i2["profile"] = json!("rapido");
        assert!(explain(&i2).1.contains("perfil «rapido»"));
        assert!(l.contains("0 MB"));
        assert!(e.contains("300 MB–1000 MB") || e.contains("aprox."), "{e}");
        assert!(c.contains("todos los núcleos"));
        let (_, body, ..) = explain(&json!({ "cargo": true, "deps": 5, "target_exists": false, "analyzer": null }));
        assert!(body.contains("todavía no existe") && body.contains("no está instalado"));
        let (_, body, ..) = explain(&json!({ "cargo": true, "deps": 0, "target_exists": false, "analyzer": "PATH" }));
        assert!(body.contains("aún no hay Cargo.lock") && !body.contains("varios minutos"));
    }
}
