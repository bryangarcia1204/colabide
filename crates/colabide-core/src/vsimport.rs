//! Importar lo declarativo de las extensiones de VS Code (y derivados) como extensiones de
//! ColabIDE: snippets, temas de color y gramáticas TextMate. No se ejecuta nada de la extensión:
//! se leen sus JSON una vez y se escribe un extension.toml que el instalador valida como
//! cualquier otro. Lo que el IDE ya hace por su cuenta (Docker, SQLite, rust-analyzer…) se marca
//! como cubierto y lo que no puede funcionar aquí se explica.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::ext::{Manifest, Snippet, TextMateDef, ThemeDef};

/// Snippets por extensión (las hay con miles).
const SNIPPETS_MAX: usize = 400;
const JSON_MAX: u64 = 4 << 20;

/// Lenguajes con gramática Tree-sitter propia: sus gramáticas TextMate no hacen falta.
const OWN_GRAMMARS: &[&str] = &[
    "rust", "go", "python", "javascript", "javascriptreact", "typescript", "typescriptreact", "json", "jsonc", "toml",
    "shellscript", "c", "cpp", "markdown", "sql",
];

/// Lo que el IDE ya hace solo, o lo que no se puede usar aquí (y por qué).
fn known(id: &str) -> Option<(&'static str, &'static str)> {
    let id = id.to_ascii_lowercase();
    Some(match id.as_str() {
        "rust-lang.rust-analyzer" => ("cubierta", "su servidor rust-analyzer ya lo usa el IDE directamente"),
        "ms-azuretools.vscode-docker" | "ms-azuretools.vscode-containers" => ("cubierta", "el panel de Contenedores del IDE"),
        "qwtel.sqlite-viewer" => ("cubierta", "el panel de Bases de datos abre SQLite"),
        "ms-ceintl.vscode-language-pack-es" => ("cubierta", "ColabIDE ya está en español"),
        "anthropic.claude-code" => ("cubierta", "Claude Code se usa desde la terminal y por MCP"),
        "devsense.phptools-vscode" => ("cubierta", "su servidor de PHP (devsense.php.ls) lo usa el IDE como LSP"),
        "ms-python.vscode-pylance" => ("no", "su licencia sólo permite usarlo dentro de VS Code; el IDE usa basedpyright"),
        "ms-vscode.cpptools" | "ms-vscode.cpptools-extension-pack" | "ms-vscode.cpp-devtools" => {
            ("no", "licencia sólo para VS Code; el IDE usa clangd para C/C++")
        }
        "ms-python.debugpy" => ("no", "depurador: el IDE aún no tiene depuración (DAP)"),
        "ms-mssql.mssql" | "ms-mssql.sql-bindings-vscode" => ("no", "el panel de BD aún no habla SQL Server"),
        "ms-vscode.live-server" => ("no", "necesita pintar HTML (webview): por ahora, ábrelo en el navegador"),
        "pkief.material-icon-theme" => ("no", "temas de iconos: aún no se importan"),
        _ => return None,
    })
}

/// Quita comentarios (// y /* */) y comas finales de un JSON con comentarios (JSONC).
pub fn strip_jsonc(s: &str) -> String {
    // 1) comentarios fuera de cadenas
    let b = s.as_bytes();
    let mut nc = String::with_capacity(s.len());
    let (mut i, mut in_str) = (0, false);
    while i < b.len() {
        let ch = s[i..].chars().next().unwrap_or('\0');
        if in_str {
            nc.push(ch);
            if ch == '\\' && i + 1 < b.len() {
                let n = s[i + 1..].chars().next().unwrap_or('\0');
                nc.push(n);
                i += 1 + n.len_utf8();
                continue;
            }
            if ch == '"' {
                in_str = false;
            }
        } else if ch == '"' {
            in_str = true;
            nc.push(ch);
        } else if ch == '/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        } else if ch == '/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
            continue;
        } else {
            nc.push(ch);
        }
        i += ch.len_utf8();
    }
    // 2) comas finales fuera de cadenas
    let b = nc.as_bytes();
    let mut out = String::with_capacity(nc.len());
    let (mut i, mut in_str) = (0, false);
    while i < b.len() {
        let ch = nc[i..].chars().next().unwrap_or('\0');
        if in_str {
            out.push(ch);
            if ch == '\\' && i + 1 < b.len() {
                let n = nc[i + 1..].chars().next().unwrap_or('\0');
                out.push(n);
                i += 1 + n.len_utf8();
                continue;
            }
            if ch == '"' {
                in_str = false;
            }
        } else if ch == '"' {
            in_str = true;
            out.push(ch);
        } else if ch == ',' {
            let rest = nc[i + 1..].trim_start();
            if !(rest.starts_with('}') || rest.starts_with(']')) {
                out.push(',');
            }
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

fn read_json(p: &Path) -> Result<Value, String> {
    let meta = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if meta.len() > JSON_MAX {
        return Err(format!("{}: demasiado grande", p.display()));
    }
    let t = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let t = t.trim_start_matches('\u{feff}');
    serde_json::from_str(t).or_else(|_| serde_json::from_str(&strip_jsonc(t))).map_err(|e| format!("{}: {e}", p.display()))
}

/// Ruta relativa de la extensión sin salir de ella.
fn inside(dir: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.trim_start_matches("./");
    let p = Path::new(rel);
    if p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    Some(dir.join(p))
}

fn ident(s: &str) -> String {
    let mut out: String = s
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    out.trim_matches('-').chars().take(60).collect()
}

/// Lenguaje de VS Code → el nombre que usa el IDE para sus snippets.
fn snippet_lang(vs: &str) -> String {
    match vs {
        "shellscript" => "bash",
        "javascriptreact" => "javascript",
        "typescriptreact" => "typescript",
        "cpp" => "c",
        "jsonc" => "json",
        l => l,
    }
    .to_string()
}

/// Snippets de un archivo de VS Code: {nombre: {prefix, body, description}}.
pub fn snippets_from(v: &Value, language: &str) -> Vec<Snippet> {
    let mut out = Vec::new();
    let Some(map) = v.as_object() else { return out };
    for (name, s) in map {
        let body = match &s["body"] {
            Value::String(b) => b.clone(),
            Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("\n"),
            _ => continue,
        };
        let prefixes: Vec<String> = match &s["prefix"] {
            Value::String(p) => vec![p.clone()],
            Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
            _ => continue,
        };
        let desc = s["description"].as_str().map(String::from).unwrap_or_else(|| name.clone());
        for p in prefixes.into_iter().filter(|p| !p.trim().is_empty() && p.len() <= 64) {
            out.push(Snippet { language: language.to_string(), prefix: p, body: body.clone(), description: desc.chars().take(120).collect() });
        }
    }
    out
}

/// #rgb / #rgba / #rrggbb / #rrggbbaa → #rrggbb[aa]; None si no es un color.
fn hex(c: &str) -> Option<String> {
    let h = c.trim().strip_prefix('#')?;
    if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let full = match h.len() {
        3 | 4 => h.chars().flat_map(|c| [c, c]).collect(),
        6 | 8 => h.to_string(),
        _ => return None,
    };
    Some(format!("#{}", full.to_ascii_lowercase()))
}

const UI_MAP: &[(&str, &[&str])] = &[
    ("bg", &["editor.background"]),
    ("panel", &["sideBar.background", "editorGroupHeader.tabsBackground", "panel.background"]),
    ("elevated", &["editorWidget.background", "dropdown.background", "input.background"]),
    ("border", &["panel.border", "editorGroup.border", "sideBar.border", "contrastBorder"]),
    ("text", &["editor.foreground", "foreground"]),
    ("muted", &["descriptionForeground", "editorLineNumber.foreground", "tab.inactiveForeground"]),
    ("accent", &["focusBorder", "button.background", "activityBarBadge.background", "textLink.foreground"]),
    ("ok", &["gitDecoration.addedResourceForeground", "terminal.ansiGreen"]),
    ("warn", &["editorWarning.foreground", "list.warningForeground"]),
    ("error", &["editorError.foreground", "errorForeground"]),
    ("hover", &["list.hoverBackground"]),
    ("selected", &["list.activeSelectionBackground", "list.inactiveSelectionBackground"]),
    ("selection", &["editor.selectionBackground"]),
    ("popup", &["editorSuggestWidget.background", "editorHoverWidget.background"]),
    ("find", &["editor.findMatchHighlightBackground"]),
    ("added", &["editorGutter.addedBackground"]),
    ("modified", &["editorGutter.modifiedBackground"]),
    ("removed", &["editorGutter.deletedBackground"]),
];

const SYNTAX_MAP: &[(&str, &[&str])] = &[
    ("keyword", &["keyword.control", "keyword", "storage.type", "storage"]),
    ("type", &["entity.name.type", "entity.name.class", "support.type", "support.class"]),
    ("string", &["string.quoted", "string"]),
    ("comment", &["comment.line", "comment"]),
    ("number", &["constant.numeric"]),
    ("function", &["entity.name.function", "support.function", "meta.function-call"]),
    ("macro", &["entity.name.function.macro", "support.function.macro", "entity.name.function.preprocessor"]),
    ("variable", &["variable.other", "variable", "variable.parameter"]),
    ("constant", &["variable.other.constant", "constant.language", "constant"]),
    ("interpolation", &["punctuation.definition.template-expression", "punctuation.section.embedded", "meta.embedded"]),
];

/// Tema de VS Code (ya con sus "include" resueltos) → tema de ColabIDE.
pub fn theme_from(v: &Value, id: &str, name: &str, dark: bool) -> ThemeDef {
    let colors = &v["colors"];
    let mut t = ThemeDef { id: id.into(), name: name.chars().take(40).collect(), base: if dark { "dark" } else { "light" }.into(), ..Default::default() };
    for (key, from) in UI_MAP {
        if let Some(c) = from.iter().find_map(|k| colors[*k].as_str().and_then(hex)) {
            t.colors.insert((*key).into(), c);
        }
    }
    let mut rules: Vec<(Vec<String>, String)> = Vec::new();
    for r in v["tokenColors"].as_array().into_iter().flatten() {
        let Some(fg) = r["settings"]["foreground"].as_str().and_then(hex) else { continue };
        let scopes: Vec<String> = match &r["scope"] {
            Value::String(s) => s.split(',').map(|x| x.trim().to_string()).collect(),
            Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).collect(),
            _ => continue,
        };
        rules.push((scopes, fg));
    }
    for (key, wants) in SYNTAX_MAP {
        // Exacto primero; luego una regla más general (la regla "keyword" vale para "keyword.control").
        let exact = wants.iter().find_map(|w| rules.iter().find(|(s, _)| s.iter().any(|x| x == w)).map(|r| r.1.clone()));
        let general = || {
            wants.iter().find_map(|w| {
                rules.iter().find(|(s, _)| s.iter().any(|x| !x.contains(' ') && w.starts_with(&format!("{x}.")))).map(|r| r.1.clone())
            })
        };
        if let Some(c) = exact.or_else(general) {
            t.syntax.insert((*key).into(), c);
        }
    }
    if let Some(fg) = t.colors.get("text").cloned() {
        t.syntax.insert("text".into(), fg);
    }
    t
}

/// Lee un tema siguiendo "include" (hasta 4 niveles); lo del propio archivo manda.
fn load_theme(dir: &Path, rel: &str, depth: u8) -> Result<Value, String> {
    let p = inside(dir, rel).ok_or("ruta de tema fuera de la extensión")?;
    let mut v = read_json(&p)?;
    if let (Some(inc), true) = (v["include"].as_str().map(String::from), depth < 4) {
        let base_dir = p.parent().unwrap_or(dir);
        let rel_inc = base_dir.strip_prefix(dir).unwrap_or(Path::new("")).join(&inc);
        if let Ok(mut base) = load_theme(dir, &rel_inc.to_string_lossy(), depth + 1) {
            let mut m = base["colors"].as_object().cloned().unwrap_or_default();
            m.extend(v["colors"].as_object().cloned().unwrap_or_default());
            base["colors"] = Value::Object(m);
            // Las reglas propias van delante: se buscan primero.
            let mut own = v["tokenColors"].as_array().cloned().unwrap_or_default();
            own.extend(base["tokenColors"].as_array().cloned().unwrap_or_default());
            base["tokenColors"] = Value::Array(own);
            v = base;
        }
    }
    Ok(v)
}

/// Resultado de una extensión: estado ("importada", "cubierta", "no", "nada"), motivo y, si se
/// importó, la carpeta generada.
pub struct Outcome {
    pub id: String,
    pub name: String,
    pub state: &'static str,
    pub detail: String,
    pub dir: Option<PathBuf>,
}

/// Convierte la extensión de VS Code de src en una extensión de ColabIDE en out/<id>/.
/// No instala: lo hace Extensions::install, que la valida.
pub fn convert(src: &Path, out: &Path) -> Result<Outcome, String> {
    let pkg = read_json(&src.join("package.json"))?;
    let publisher = pkg["publisher"].as_str().unwrap_or("");
    let pname = pkg["name"].as_str().unwrap_or("");
    let vsid = format!("{publisher}.{pname}");
    let display = pkg["displayName"].as_str().filter(|s| !s.starts_with('%')).unwrap_or(pname).to_string();
    let c = &pkg["contributes"];
    let id = ident(&format!("vsc-{publisher}-{pname}"));
    let mut man = Manifest {
        id: id.clone(),
        name: display.chars().take(60).collect(),
        version: pkg["version"].as_str().unwrap_or("0.0.0").chars().take(32).collect(),
        description: format!("Importada de VS Code ({vsid})"),
        ..Default::default()
    };
    let dst = out.join(&id);
    let mut copies: Vec<(PathBuf, PathBuf)> = Vec::new();
    for s in c["snippets"].as_array().into_iter().flatten() {
        let (Some(lang), Some(path)) = (s["language"].as_str(), s["path"].as_str()) else { continue };
        let Some(p) = inside(src, path) else { continue };
        if let Ok(v) = read_json(&p) {
            man.snippets.extend(snippets_from(&v, &snippet_lang(lang)));
        }
    }
    man.snippets.truncate(SNIPPETS_MAX);
    for (i, t) in c["themes"].as_array().into_iter().flatten().enumerate() {
        let (Some(label), Some(path)) = (t["label"].as_str().or(t["id"].as_str()), t["path"].as_str()) else { continue };
        let label = if label.starts_with('%') { format!("{display} {}", i + 1) } else { label.to_string() };
        let dark = !matches!(t["uiTheme"].as_str(), Some("vs") | Some("hc-light"));
        if let Ok(v) = load_theme(src, path, 0) {
            let th = theme_from(&v, &ident(&format!("{pname}-{label}")), &label, dark);
            if th.colors.len() + th.syntax.len() >= 4 {
                man.themes.push(th);
            }
        }
    }
    let langs = c["languages"].as_array().cloned().unwrap_or_default();
    for g in c["grammars"].as_array().into_iter().flatten() {
        let (Some(lang), Some(scope), Some(path)) = (g["language"].as_str(), g["scopeName"].as_str(), g["path"].as_str()) else { continue };
        if OWN_GRAMMARS.contains(&lang) || !path.to_ascii_lowercase().ends_with(".json") {
            continue;
        }
        let Some(p) = inside(src, path) else { continue };
        let Ok(v) = read_json(&p) else { continue };
        if v["scopeName"].as_str() != Some(scope) {
            continue;
        }
        let mut exts: Vec<String> = Vec::new();
        for l in langs.iter().filter(|l| l["id"].as_str() == Some(lang)) {
            for k in ["extensions", "filenames"] {
                exts.extend(l[k].as_array().into_iter().flatten().filter_map(|e| e.as_str()).filter(|e| !e.is_empty() && !e.contains('/')).map(String::from));
            }
        }
        exts.sort();
        exts.dedup();
        if exts.is_empty() {
            continue;
        }
        let file = format!("syntaxes/{}.tmLanguage.json", ident(scope));
        copies.push((p, dst.join(&file)));
        man.textmate.push(TextMateDef { scope: scope.into(), path: file, extensions: exts });
    }
    let n = (man.snippets.len(), man.themes.len(), man.textmate.len());
    if let Some((state, why)) = known(&vsid)
        && (state != "cubierta" || n == (0, 0, 0))
    {
        return Ok(Outcome { id: vsid, name: display, state, detail: why.into(), dir: None });
    }
    if n == (0, 0, 0) {
        let code = pkg["main"].is_string() || pkg["browser"].is_string();
        let why = if code {
            "sólo trae código para VS Code (comandos, vistas, depurador): nada declarativo que traer; puede instalarse en «Extensiones de VS Code» si la necesitas"
        } else {
            "no trae snippets, temas ni gramáticas que el IDE pueda usar"
        };
        return Ok(Outcome { id: vsid, name: display, state: "nada", detail: why.into(), dir: None });
    }
    std::fs::create_dir_all(dst.join("syntaxes")).map_err(|e| e.to_string())?;
    for (from, to) in copies {
        // Se guarda ya como JSON limpio (sin comentarios) para el instalador.
        let v = read_json(&from)?;
        std::fs::write(&to, serde_json::to_vec(&v).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    }
    let toml = toml::to_string(&man).map_err(|e| e.to_string())?;
    std::fs::write(dst.join("extension.toml"), toml).map_err(|e| e.to_string())?;
    let mut parts = Vec::new();
    if n.0 > 0 {
        parts.push(format!("{} snippet(s)", n.0));
    }
    if n.1 > 0 {
        parts.push(format!("{} tema(s)", n.1));
    }
    if n.2 > 0 {
        parts.push(format!("{} gramática(s)", n.2));
    }
    let extra = known(&vsid).map(|(_, w)| format!(" · {w}")).unwrap_or_default();
    Ok(Outcome { id: vsid, name: display, state: "importada", detail: parts.join(", ") + &extra, dir: Some(dst) })
}

/// Extensiones instaladas en VS Code y derivados: (editor, carpeta), la versión más nueva de cada una.
pub fn sources() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for (editor, dir) in crate::lsp::vscode_ext_dirs() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.join("package.json").is_file()).collect();
        v.sort();
        let mut seen = std::collections::BTreeMap::new();
        for p in v {
            if let Ok(pkg) = read_json(&p.join("package.json")) {
                let id = format!("{}.{}", pkg["publisher"].as_str().unwrap_or(""), pkg["name"].as_str().unwrap_or("")).to_ascii_lowercase();
                seen.insert(id, p);
            }
        }
        out.extend(seen.into_values().map(|p| (editor.to_string(), p)));
    }
    out
}

pub fn outcome_json(o: &Outcome, editor: &str) -> Value {
    json!({ "id": o.id, "name": o.name, "state": o.state, "detail": o.detail, "editor": editor })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc_sin_comentarios_ni_comas() {
        let t = "{\n // hola\n \"a\": \"x // no, es texto,\", /* b */ \"b\": [1, 2,],\n}";
        let v: Value = serde_json::from_str(&strip_jsonc(t)).unwrap();
        assert_eq!(v["a"], "x // no, es texto,");
        assert_eq!(v["b"], json!([1, 2]));
    }

    #[test]
    fn snippets_con_prefijos_y_cuerpo_en_lineas() {
        let v = json!({
            "Función": { "prefix": ["fn", "func"], "body": ["func ${1:nombre}() {", "\t$0", "}"], "description": "Nueva función" },
            "Malo": { "body": "x" }
        });
        let s = snippets_from(&v, "go");
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].body, "func ${1:nombre}() {\n\t$0\n}");
        assert_eq!((s[0].language.as_str(), s[1].prefix.as_str()), ("go", "func"));
    }

    #[test]
    fn tema_de_vscode_a_colabide() {
        let v = json!({
            "colors": { "editor.background": "#1E1E1E", "editor.foreground": "#ddd", "focusBorder": "#007acc", "sideBar.background": "#252526" },
            "tokenColors": [
                { "scope": "keyword", "settings": { "foreground": "#569CD6" } },
                { "scope": ["string", "string.quoted"], "settings": { "foreground": "#ce9178" } },
                { "scope": "comment", "settings": { "foreground": "#6A9955", "fontStyle": "italic" } },
                { "scope": "entity.name.function, support.function", "settings": { "foreground": "#DCDCAA" } },
                { "scope": "constant.numeric", "settings": { "foreground": "#b5cea8" } }
            ]
        });
        let t = theme_from(&v, "vs-dark", "VS Oscuro", true);
        assert_eq!(t.colors["bg"], "#1e1e1e");
        assert_eq!(t.colors["text"], "#dddddd");
        assert_eq!(t.colors["accent"], "#007acc");
        assert_eq!(t.syntax["keyword"], "#569cd6", "keyword.control sale de la regla general «keyword»");
        assert_eq!(t.syntax["string"], "#ce9178");
        assert_eq!(t.syntax["function"], "#dcdcaa");
        assert_eq!(t.syntax["number"], "#b5cea8");
        assert_eq!(t.base, "dark");
    }

    #[test]
    fn convierte_una_extension_y_explica_las_que_no() {
        let tmp = std::env::temp_dir().join(format!("vsimport-{}", std::process::id()));
        let src = tmp.join("acme.gd-1.0.0");
        for d in ["syntaxes", "snippets", "themes"] {
            std::fs::create_dir_all(src.join(d)).unwrap();
        }
        std::fs::write(src.join("package.json"), r##"{
            "name": "gd", "publisher": "acme", "displayName": "GD Script", "version": "1.0.0", "main": "./out/ext.js",
            "contributes": {
                "languages": [{ "id": "gdscript", "extensions": [".gd"] }, { "id": "rust", "extensions": [".rs"] }],
                "grammars": [
                    { "language": "gdscript", "scopeName": "source.gdscript", "path": "./syntaxes/GDScript.tmLanguage.json" },
                    { "language": "rust", "scopeName": "source.rust", "path": "./syntaxes/rust.tmLanguage.json" },
                    { "language": "gdscript", "scopeName": "source.otro", "path": "../fuera.json" }
                ],
                "snippets": [{ "language": "gdscript", "path": "./snippets/gd.json" }],
                "themes": [{ "label": "GD Noche", "uiTheme": "vs-dark", "path": "./themes/noche.json" }]
            }
        }"##).unwrap();
        std::fs::write(src.join("syntaxes/GDScript.tmLanguage.json"), r#"{ "scopeName": "source.gdscript", "patterns": [] }"#).unwrap();
        std::fs::write(src.join("syntaxes/rust.tmLanguage.json"), r#"{ "scopeName": "source.rust", "patterns": [] }"#).unwrap();
        std::fs::write(src.join("snippets/gd.json"), "{ // comentario\n \"func\": { \"prefix\": \"func\", \"body\": \"func $1():\\n\\t$0\" }, }").unwrap();
        std::fs::write(src.join("themes/noche.json"), r##"{ "colors": { "editor.background": "#101010", "editor.foreground": "#eeeeee" }, "tokenColors": [ { "scope": "keyword", "settings": { "foreground": "#ff8800" } }, { "scope": "string", "settings": { "foreground": "#88ff00" } } ] }"##).unwrap();
        let out = tmp.join("out");
        let o = convert(&src, &out).unwrap();
        assert_eq!(o.state, "importada");
        assert!(o.detail.contains("1 snippet(s)") && o.detail.contains("1 tema(s)") && o.detail.contains("1 gramática(s)"), "{}", o.detail);
        let dir = o.dir.unwrap();
        let man = Manifest::parse(&std::fs::read_to_string(dir.join("extension.toml")).unwrap()).unwrap();
        assert_eq!(man.id, "vsc-acme-gd");
        assert_eq!(man.textmate.len(), 1, "la de Rust no (hay Tree-sitter) ni la que sale de la carpeta");
        assert_eq!(man.textmate[0].extensions, vec![".gd"]);
        assert_eq!(man.snippets[0].language, "gdscript");
        // Instalable de verdad: pasa la validación del instalador.
        let ext = crate::ext::ExtHub::new();
        ext.set_dir(tmp.join("inst"));
        ext.install(&dir).unwrap();
        // Una conocida: se explica sin importarla.
        let pyl = tmp.join("ms-python.vscode-pylance-1");
        std::fs::create_dir_all(&pyl).unwrap();
        std::fs::write(pyl.join("package.json"), r#"{ "name": "vscode-pylance", "publisher": "ms-python", "main": "x.js", "contributes": {} }"#).unwrap();
        let o = convert(&pyl, &out).unwrap();
        assert_eq!(o.state, "no");
        assert!(o.detail.contains("licencia"));
        // Sólo código: se dice.
        let cmd = tmp.join("x.cmds-1");
        std::fs::create_dir_all(&cmd).unwrap();
        std::fs::write(cmd.join("package.json"), r#"{ "name": "cmds", "publisher": "x", "main": "x.js", "contributes": { "commands": [] } }"#).unwrap();
        assert_eq!(convert(&cmd, &out).unwrap().state, "nada");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
