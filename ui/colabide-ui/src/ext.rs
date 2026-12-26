//! Extensiones en la UI: sus comandos en la paleta, sus snippets en el
//! autocompletado y sus consultas Tree-sitter en el resaltado. El código de las
//! extensiones corre en el core (wasmi); aquí sólo se aplican sus respuestas.

use std::cell::RefCell;

use serde_json::{Value, json};

use crate::editor::ED;
use crate::{MainWindow, Rpc};

thread_local! {
    static LIST: RefCell<Value> = RefCell::new(json!({}));
}

pub fn load(rpc: &Rpc) {
    rpc.call("ext.list", json!({}));
}

/// Respuesta de ext.list.
pub fn on_list(ui: &MainWindow, res: &Value) {
    LIST.with(|l| *l.borrow_mut() = res.clone());
    // Consultas extra para el resaltado (se recompilan las gramáticas afectadas).
    let mut extra: Vec<(String, String)> = Vec::new();
    for e in exts(res) {
        for g in e["grammars"].as_array().into_iter().flatten() {
            if let (Some(l), Some(q)) = (g["language"].as_str(), g["highlights"].as_str()) {
                extra.push((l.to_string(), q.to_string()));
            }
        }
    }
    crate::syntax::set_extra_queries(extra);
    let tm: Vec<(String, Vec<String>, String)> = exts(res)
        .iter()
        .flat_map(|e| e["textmate"].as_array().cloned().unwrap_or_default())
        .filter_map(|t| {
            let exts = t["extensions"].as_array()?.iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
            Some((t["scope"].as_str()?.to_string(), exts, t["path"].as_str()?.to_string()))
        })
        .collect();
    crate::textmate::set_ext_grammars(tm);
    let themes: Vec<Value> = exts(res).iter().flat_map(|e| e["themes"].as_array().cloned().unwrap_or_default()).collect();
    crate::theme::set_ext_themes(ui, &themes);
    // El tema guardado puede ser de esta extensión (al arrancar llega después de leer los ajustes).
    let wanted = crate::THEME_WANTED.with(|w| w.borrow().clone());
    if crate::theme::current_id() != wanted && crate::theme::select(ui, &wanted) {
        crate::highlight_now(ui);
    }
    ui.set_ext_summary(summary(res).into());
}

fn exts(res: &Value) -> Vec<Value> {
    res["extensions"].as_array().cloned().unwrap_or_default()
}

/// Texto de Ajustes → Extensiones.
pub fn summary(res: &Value) -> String {
    let mut out = Vec::new();
    for e in exts(res) {
        let perms: Vec<&str> = e["permissions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let n = |k: &str| e[k].as_array().map(|a| a.len()).unwrap_or(0);
        let mut parts = Vec::new();
        if n("commands") > 0 {
            parts.push(format!("{} comando(s)", n("commands")));
        }
        if n("snippets") > 0 {
            parts.push(format!("{} snippet(s)", n("snippets")));
        }
        if n("grammars") > 0 {
            parts.push("resaltado".to_string());
        }
        if n("textmate") > 0 {
            parts.push(format!("{} gramática(s) TextMate", n("textmate")));
        }
        if n("themes") > 0 {
            parts.push(format!("{} tema(s)", n("themes")));
        }
        if e["lsp"].as_object().is_some_and(|m| !m.is_empty()) {
            parts.push("servidor de lenguaje".to_string());
        }
        out.push(format!(
            "{} {} — {}{}",
            e["name"].as_str().unwrap_or(""),
            e["version"].as_str().unwrap_or(""),
            if parts.is_empty() { "nada que aportar".into() } else { parts.join(", ") },
            if perms.is_empty() { String::new() } else { format!(" · permisos: {}", perms.join(", ")) },
        ));
    }
    for b in res["broken"].as_array().into_iter().flatten() {
        out.push(format!("⚠ {}: {}", b["dir"].as_str().unwrap_or(""), b["error"].as_str().unwrap_or("")));
    }
    if out.is_empty() {
        return "No hay extensiones instaladas.".into();
    }
    out.join("\n")
}

/// Comandos para la paleta: (id para run_command, título, extensión).
pub fn commands() -> Vec<(String, String, String)> {
    LIST.with(|l| {
        exts(&l.borrow())
            .iter()
            .flat_map(|e| {
                let name = e["name"].as_str().unwrap_or("").to_string();
                e["commands"].as_array().cloned().unwrap_or_default().into_iter().map(move |c| {
                    (format!("ext:{}", c["id"].as_str().unwrap_or("")), c["title"].as_str().unwrap_or("").to_string(), name.clone())
                })
            })
            .collect()
    })
}

/// Ejecuta un comando de extensión sobre el editor activo.
pub fn run(ui: &MainWindow, rpc: &Rpc, command: &str) {
    let path = ED.with(|e| e.borrow().path.clone());
    let (a, c) = crate::selection_doc(ui);
    ui.set_status_text(format!("ejecutando {command}…").into());
    rpc.call("ext.run", json!({ "command": command, "path": path, "selection": [a.min(c), a.max(c)] }));
}

/// Respuesta de ext.run: cambios propuestos, selección y mensaje.
pub fn on_run(ui: &MainWindow, rpc: &Rpc, params: &Value, res: &Value) {
    let path = params["path"].as_str().unwrap_or_default();
    if let Some(m) = res["message"].as_str() {
        ui.set_status_text(m.into());
    } else {
        ui.set_status_text("".into());
    }
    let (doc, cur) = ED.with(|e| {
        let ed = e.borrow();
        (ed.text.clone(), ed.path.clone())
    });
    if cur != path {
        return;
    }
    let edits = res["edits"].as_array().cloned().unwrap_or_default();
    let mut new = String::with_capacity(doc.len());
    let mut last = 0usize;
    let mut end = None;
    for e in &edits {
        let (Some(a), Some(b), Some(t)) = (e[0].as_u64(), e[1].as_u64(), e[2].as_str()) else { return };
        let (a, b) = (a as usize, b as usize);
        // El texto pudo cambiar mientras corría la extensión: si no cuadra, no se toca.
        if a < last || b > doc.len() || !doc.is_char_boundary(a) || !doc.is_char_boundary(b) {
            ui.set_status_text("el texto cambió mientras corría la extensión; vuelve a intentarlo".into());
            return;
        }
        new.push_str(&doc[last..a]);
        new.push_str(t);
        last = b;
        end = Some(new.len());
    }
    new.push_str(&doc[last..]);
    let (sa, sc) = match res["select"].as_array() {
        Some(s) if s.len() == 2 => (s[0].as_u64().unwrap_or(0) as usize, s[1].as_u64().unwrap_or(0) as usize),
        _ => {
            let p = end.unwrap_or_else(|| crate::selection_doc(ui).1);
            (p, p)
        }
    };
    let (sa, sc) = (sa.min(new.len()), sc.min(new.len()));
    crate::apply_op(ui, rpc, crate::textops::Op { doc: new, anchor: sa, caret: sc });
}

/// Snippets de las extensiones para el lenguaje de `path`, como elementos de completado.
pub fn snippet_items(path: &str) -> Vec<Value> {
    let Some(lang) = snippet_lang(path, crate::textmate::scope(path).as_deref()) else { return Vec::new() };
    let lang = lang.as_str();
    LIST.with(|l| {
        exts(&l.borrow())
            .iter()
            .flat_map(|e| e["snippets"].as_array().cloned().unwrap_or_default())
            .filter(|s| s["language"].as_str() == Some(lang))
            .map(|s| {
                let prefix = s["prefix"].as_str().unwrap_or("");
                let d = s["description"].as_str().filter(|d| !d.is_empty()).unwrap_or("snippet");
                json!({ "label": prefix, "filter": prefix, "detail": d, "kind": "snippet", "insert": strip_placeholders(s["body"].as_str().unwrap_or("")) })
            })
            .collect()
    })
}

/// Lenguaje (id de VS Code) de los snippets que valen para `path`: el de Tree-sitter; si no hay,
/// el de su gramática TextMate («source.php» → php, «text.html.php» → php); si tampoco, la extensión.
pub fn snippet_lang(path: &str, tm_scope: Option<&str>) -> Option<String> {
    if let Some(l) = crate::syntax::language_of(path) {
        return Some(if l == "tsx" { "typescript".into() } else { l.into() });
    }
    if let Some(s) = tm_scope.and_then(|s| s.rsplit('.').next()).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).filter(|e| !e.is_empty())
}

/// Resumen del informe de ext.import: (texto, filas).
pub fn import_report(res: &Value) -> (String, Vec<crate::ExtImportRow>) {
    let mut rows = Vec::new();
    let (mut imp, mut cov, mut no, mut none) = (0, 0, 0, 0);
    for r in res["report"].as_array().into_iter().flatten() {
        let state = r["state"].as_str().unwrap_or("");
        let label = match state {
            "importada" => { imp += 1; "✓ importada" }
            "cubierta" => { cov += 1; "= ya la hace el IDE" }
            "no" => { no += 1; "✗ no se puede usar" }
            _ => { none += 1; "· nada que traer" }
        };
        let name = r["name"].as_str().filter(|n| !n.is_empty()).or(r["id"].as_str()).unwrap_or("?");
        rows.push(crate::ExtImportRow {
            name: format!("{name}  · {}", r["editor"].as_str().unwrap_or("")).into(),
            state: label.into(),
            detail: r["detail"].as_str().unwrap_or("").into(),
            ok: state == "importada" || state == "cubierta",
        });
    }
    // Primero lo útil.
    rows.sort_by_key(|r| !r.ok);
    let text = if rows.is_empty() {
        "No se encontraron extensiones de VS Code en este equipo.".to_string()
    } else {
        format!("{imp} importadas · {cov} ya cubiertas por el IDE · {no} no se pueden usar aquí · {none} sin nada que traer. Lo importado es declarativo (snippets, temas, gramáticas): no arranca ningún programa.")
    };
    (text, rows)
}

/// ${1:texto} → texto; $1, $0 → nada (el cursor queda al final).
pub fn strip_placeholders(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut it = body.chars().peekable();
    while let Some(c) = it.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some(d) if d.is_ascii_digit() => {
                while it.peek().is_some_and(|d| d.is_ascii_digit()) {
                    it.next();
                }
            }
            Some('{') => {
                it.next();
                while it.peek().is_some_and(|d| d.is_ascii_digit()) {
                    it.next();
                }
                if it.peek() == Some(&':') {
                    it.next();
                }
                let mut depth = 1;
                for c in it.by_ref() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenguaje_de_snippets_e_informe() {
        assert_eq!(snippet_lang("a/b.rs", None).as_deref(), Some("rust"));
        assert_eq!(snippet_lang("x.tsx", None).as_deref(), Some("typescript"));
        assert_eq!(snippet_lang("index.php", Some("source.php")).as_deref(), Some("php"));
        assert_eq!(snippet_lang("v.phtml", Some("text.html.php")).as_deref(), Some("php"));
        assert_eq!(snippet_lang("player.gd", None).as_deref(), Some("gd"));
        assert_eq!(snippet_lang("Makefile", None), None);
        let (txt, rows) = import_report(&json!({"report": [
            {"id": "a.no", "name": "", "state": "no", "detail": "licencia", "editor": "VS Code"},
            {"id": "b.tema", "name": "Tema B", "state": "importada", "detail": "1 tema", "editor": "VS Code"},
            {"id": "c", "name": "C", "state": "cubierta", "detail": "LSP propio", "editor": "VS Code"},
        ]}));
        assert!(txt.starts_with("1 importadas · 1 ya cubiertas por el IDE · 1 no se pueden usar"), "{txt}");
        assert!(rows[0].ok && rows[1].ok && !rows[2].ok, "lo útil primero");
        assert_eq!(rows[2].name.as_str(), "a.no  · VS Code");
    }

    #[test]
    fn marcadores_de_snippet() {
        assert_eq!(strip_placeholders("for ${1:x} in ${2:lista}:\n    $0"), "for x in lista:\n    ");
        assert_eq!(strip_placeholders("precio: $ 5"), "precio: $ 5");
    }

    #[test]
    fn resumen() {
        let v = json!({ "extensions": [{ "name": "Mayúsculas", "version": "0.1.0", "permissions": ["read", "write"],
            "commands": [{ "id": "m.upper", "title": "Upper" }], "snippets": [], "grammars": [], "lsp": {} }],
            "broken": [{ "dir": "rota", "error": "extension.toml: falta" }] });
        let s = summary(&v);
        assert!(s.contains("Mayúsculas 0.1.0 — 1 comando(s) · permisos: read, write"), "{s}");
        assert!(s.contains("⚠ rota"), "{s}");
    }
}
