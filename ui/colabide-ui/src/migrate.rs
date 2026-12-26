//! Primera vez: ofrecer traer las extensiones de otros editores. La importación
//! de verdad llega con las extensiones (fase 9); aquí sólo se detecta qué hay y
//! se guarda la respuesta en ~/.colabide/extensions-migration.json.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::MainWindow;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn answer_path() -> PathBuf {
    home().join(".colabide").join("extensions-migration.json")
}

/// Carpetas que cuentan (sin ocultas ni archivos sueltos).
fn count_dirs(p: &Path, skip: &[&str]) -> usize {
    std::fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    !n.starts_with('.') && !skip.contains(&n.as_str())
                })
                .count()
        })
        .unwrap_or(0)
}

/// (editor, carpeta, nº de extensiones) de lo que haya instalado.
pub fn detect() -> Vec<(String, PathBuf, usize)> {
    let h = home();
    let mut out = Vec::new();
    let mut add = |name: &str, p: PathBuf, skip: &[&str]| {
        let n = count_dirs(&p, skip);
        if n > 0 {
            out.push((name.to_string(), p, n));
        }
    };
    for (name, rel) in [
        ("VS Code", ".vscode/extensions"),
        ("VS Code (Flatpak)", ".var/app/com.visualstudio.code/data/vscode/extensions"),
        ("VS Code Insiders", ".vscode-insiders/extensions"),
        ("VSCodium", ".vscode-oss/extensions"),
        ("VSCodium (Flatpak)", ".var/app/com.vscodium.codium/data/codium/extensions"),
        ("Cursor", ".cursor/extensions"),
        ("Windsurf", ".windsurf/extensions"),
        ("Zed", ".local/share/zed/extensions/installed"),
        ("Zed (Flatpak)", ".var/app/dev.zed.Zed/data/zed/extensions/installed"),
        ("Neovim", ".local/share/nvim/lazy"),
        ("Neovim", ".local/share/nvim/site/pack/packer/start"),
        ("Sublime Text", ".config/sublime-text/Packages"),
    ] {
        add(name, h.join(rel), &["User"]);
    }
    // JetBrains: un directorio de plugins por producto y versión.
    for base in [h.join(".local/share/JetBrains"), h.join(".config/JetBrains")] {
        if let Ok(rd) = std::fs::read_dir(&base) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let plugins = e.path().join(if base.ends_with(".config/JetBrains") { "plugins" } else { "" });
                if !name.starts_with('.') && name != "consentOptions" {
                    add(&format!("JetBrains {name}"), plugins, &[]);
                }
            }
        }
    }
    out
}

pub fn maybe_ask(ui: &MainWindow) {
    let forced = crate::pruebas::var("COLABIDE_ASK_MIGRATE").is_ok();
    if !forced && (answer_path().exists() || crate::pruebas::var("COLABIDE_SNAPSHOT").is_ok()) {
        return;
    }
    let found = detect();
    if found.is_empty() {
        return;
    }
    let list: Vec<String> = found.iter().map(|(n, _, c)| format!("{n} · {c}")).collect();
    ui.set_migrate_text(
        format!(
            "Encontré extensiones de otros editores:\n  {}\n\nColabIDE aún no carga extensiones: llegan en la fase 9. Si dices que sí, \
             entonces importará las compatibles (temas, fragmentos, gramáticas y ajustes) sin que tengas que buscarlas.\n\n\
             Mientras tanto ya aprovecha lo que esos editores traen instalado, como los servidores de lenguaje \
             (rust-analyzer, basedpyright…), sin descargar nada.",
            list.join("\n  ")
        )
        .into(),
    );
    ui.set_migrate_visible(true);
}

pub fn answer(ui: &MainWindow, a: &str) {
    ui.set_migrate_visible(false);
    if a == "later" {
        return; // se vuelve a preguntar en el próximo arranque
    }
    let sources: Vec<Value> =
        detect().into_iter().map(|(n, p, c)| json!({ "editor": n, "path": p.to_string_lossy(), "extensions": c })).collect();
    let v = json!({
        "answer": if a == "yes" { "yes" } else { "never" },
        "sources": sources,
        "asked_unix": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
    });
    let p = answer_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&p, serde_json::to_string_pretty(&v).unwrap_or_default());
    ui.set_status_text(
        if a == "yes" { "Anotado: tus extensiones se importarán cuando llegue la fase 9" } else { "No se volverá a preguntar" }.into(),
    );
}
