//! Vista previa de Markdown: el documento se parte en bloques (títulos, párrafos, listas, tareas,
//! código, citas, tablas, separadores, imágenes) y el texto de cada bloque lo pinta el
//! `StyledText` de Slint (negrita, cursiva, tachado, código, enlaces). Sin dependencias nuevas.

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Block {
    /// h · p · li · code · quote · hr · row · img
    pub kind: &'static str,
    /// Markdown en línea del bloque (para StyledText).
    pub md: String,
    /// Código tal cual (bloques de código) o texto alternativo (imágenes).
    pub code: String,
    /// Nivel del título o sangría de la lista.
    pub level: i32,
    /// Viñeta o número de la lista ("•", "3.", "☐", "☑").
    pub marker: String,
    /// Celdas de una fila de tabla (Markdown en línea) y si es la cabecera.
    pub cells: Vec<String>,
    pub header: bool,
    /// Ruta de la imagen tal como aparece en el documento.
    pub src: String,
}

fn blk(kind: &'static str) -> Block {
    Block { kind, ..Default::default() }
}

fn is_hr(t: &str) -> bool {
    let c: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
    c.len() >= 3 && (c.iter().all(|&x| x == '-') || c.iter().all(|&x| x == '*') || c.iter().all(|&x| x == '_'))
}

fn is_table_sep(t: &str) -> bool {
    let t = t.trim().trim_matches('|');
    !t.is_empty()
        && t.contains('-')
        && t.split('|').all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|x| x == '-' || x == ':') && c.contains('-')
        })
}

fn cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    let mut out = vec![String::new()];
    let mut in_code = false;
    let mut prev = ' ';
    for ch in t.chars() {
        if ch == '`' {
            in_code = !in_code;
        }
        if ch == '|' && !in_code && prev != '\\' {
            out.push(String::new());
        } else {
            out.last_mut().unwrap().push(ch);
        }
        prev = ch;
    }
    out.into_iter().map(|c| c.trim().replace("\\|", "|")).collect()
}

/// (sangría, viñeta, resto) si la línea es un elemento de lista.
fn list_item(line: &str) -> Option<(usize, String, String)> {
    let indent = line.len() - line.trim_start().len();
    let t = line.trim_start();
    for b in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(b) {
            return Some((indent, "•".into(), rest.to_string()));
        }
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() && digits.len() <= 9 {
        let rest = &t[digits.len()..];
        if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((indent, format!("{digits}."), r.to_string()));
        }
    }
    None
}

fn image_line(t: &str) -> Option<(String, String)> {
    let t = t.trim();
    let rest = t.strip_prefix("![")?;
    let close = rest.find("](")?;
    let alt = &rest[..close];
    let src = rest[close + 2..].strip_suffix(')')?;
    let src = src.split_whitespace().next().unwrap_or("");
    Some((alt.to_string(), src.to_string()))
}

fn heading(t: &str) -> Option<(i32, String)> {
    let n = t.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&n) {
        let rest = &t[n..];
        if rest.is_empty() || rest.starts_with(' ') {
            let text = rest.trim().trim_end_matches('#').trim_end();
            return Some((n as i32, text.to_string()));
        }
    }
    None
}

/// Parte el documento en bloques.
pub fn parse(src: &str) -> Vec<Block> {
    let lines: Vec<&str> = src.lines().collect();
    let mut out: Vec<Block> = Vec::new();
    let mut para: Vec<String> = Vec::new();
    let flush = |para: &mut Vec<String>, out: &mut Vec<Block>| {
        if !para.is_empty() {
            let mut b = blk("p");
            b.md = para.join("\n");
            out.push(b);
            para.clear();
        }
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim();
        // Código con vallas
        if t.starts_with("```") || t.starts_with("~~~") {
            flush(&mut para, &mut out);
            let fence = &t[..3];
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with(fence) {
                code.push(lines[i]);
                i += 1;
            }
            let mut b = blk("code");
            b.code = code.join("\n");
            out.push(b);
            i += 1;
            continue;
        }
        if t.is_empty() {
            flush(&mut para, &mut out);
            i += 1;
            continue;
        }
        // Título subrayado (=== / ---) bajo una sola línea de párrafo
        if para.len() == 1 && !t.is_empty() && (t.chars().all(|c| c == '=') || (t.chars().all(|c| c == '-') && t.len() >= 2)) {
            let mut b = blk("h");
            b.level = if t.starts_with('=') { 1 } else { 2 };
            b.md = para.pop().unwrap();
            out.push(b);
            i += 1;
            continue;
        }
        if let Some((level, text)) = heading(t) {
            flush(&mut para, &mut out);
            let mut b = blk("h");
            b.level = level;
            b.md = text;
            out.push(b);
            i += 1;
            continue;
        }
        if is_hr(t) {
            flush(&mut para, &mut out);
            out.push(blk("hr"));
            i += 1;
            continue;
        }
        if t.starts_with('>') {
            flush(&mut para, &mut out);
            let mut q = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let l = lines[i].trim_start()[1..].strip_prefix(' ').unwrap_or(&lines[i].trim_start()[1..]);
                q.push(l.to_string());
                i += 1;
            }
            let mut b = blk("quote");
            b.md = q.join("\n");
            out.push(b);
            continue;
        }
        if t.contains('|') && i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
            flush(&mut para, &mut out);
            let mut h = blk("row");
            h.cells = cells(line);
            h.header = true;
            let n = h.cells.len();
            out.push(h);
            i += 2;
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                let mut r = blk("row");
                let mut c = cells(lines[i]);
                c.resize(n, String::new());
                r.cells = c;
                out.push(r);
                i += 1;
            }
            continue;
        }
        if let Some((alt, src)) = image_line(t) {
            flush(&mut para, &mut out);
            let mut b = blk("img");
            b.code = alt;
            b.src = src;
            out.push(b);
            i += 1;
            continue;
        }
        if let Some((indent, marker, rest)) = list_item(line) {
            flush(&mut para, &mut out);
            let mut b = blk("li");
            b.level = (indent / 2).min(6) as i32;
            b.marker = marker;
            let mut text = rest;
            for (pre, mark) in [("[ ] ", "☐"), ("[x] ", "☑"), ("[X] ", "☑")] {
                if let Some(r) = text.strip_prefix(pre) {
                    b.marker = mark.into();
                    text = r.to_string();
                    break;
                }
            }
            i += 1;
            // Continuación del elemento: líneas sangradas que no son otro elemento
            while i < lines.len() && !lines[i].trim().is_empty() && list_item(lines[i]).is_none() && lines[i].starts_with("  ") {
                text.push(' ');
                text.push_str(lines[i].trim());
                i += 1;
            }
            b.md = text;
            out.push(b);
            continue;
        }
        para.push(t.to_string());
        i += 1;
    }
    flush(&mut para, &mut out);
    out
}

/// Deja el Markdown en línea en lo que StyledText entiende: fuera etiquetas HTML que no sean
/// <u>, imágenes en línea como su texto, saltos de línea blandos como espacios.
pub fn inline(md: &str) -> String {
    let mut s = String::with_capacity(md.len());
    let mut rest = md;
    while let Some(k) = rest.find('<') {
        s.push_str(&rest[..k]);
        let after = &rest[k..];
        match after.find('>') {
            Some(e) => {
                let tag = after[1..e].trim().to_lowercase();
                if tag == "u" || tag == "/u" {
                    s.push_str(&after[..=e]);
                } else if tag == "br" || tag == "br/" || tag == "br /" {
                    s.push(' ');
                } else if tag.is_empty() || !tag.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '/') {
                    // No es una etiqueta (p. ej. "a < b"): se queda como texto.
                    s.push_str("\\<");
                    rest = &after[1..];
                    continue;
                }
                rest = &after[e + 1..];
            }
            None => {
                s.push_str("\\<");
                rest = &after[1..];
            }
        }
    }
    s.push_str(rest);
    // ![alt](src) en medio de un párrafo → «alt»
    let mut out = String::with_capacity(s.len());
    let mut r = s.as_str();
    while let Some(k) = r.find("![") {
        out.push_str(&r[..k]);
        let a = &r[k + 2..];
        if let (Some(c), true) = (a.find("]("), true) {
            if let Some(e) = a[c..].find(')') {
                out.push_str("🖼 ");
                out.push_str(&a[..c]);
                r = &a[c + e + 1..];
                continue;
            }
        }
        out.push_str("![");
        r = a;
    }
    out.push_str(r);
    out.replace('\n', " ")
}

/// Escapa la puntuación (último recurso si el Markdown no se deja interpretar).
pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_ascii_punctuation() {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

// ---------------- en la ventana ----------------

use crate::MainWindow;
use slint::{ComponentHandle, ModelRc, StyledText, VecModel};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

thread_local! {
    /// Huella del último texto pintado (para no repintar si no cambió) y temporizador de refresco.
    static LAST: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };
    static TIMER: slint::Timer = slint::Timer::default();
}

fn styled(md: &str) -> StyledText {
    StyledText::from_markdown(&inline(md))
        .or_else(|_| StyledText::from_markdown(&escape(md)))
        .unwrap_or_else(|_| StyledText::from_markdown("").unwrap_or_default())
}

fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Imagen local del proyecto (nunca de fuera de él ni de internet).
fn image(root: &Path, doc: &str, src: &str) -> Option<slint::Image> {
    if src.contains("://") || src.starts_with("data:") || src.is_empty() {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let base = root.join(doc).parent()?.to_path_buf();
    let p = if let Some(abs) = src.strip_prefix('/') { root.join(abs) } else { base.join(src) };
    let p = p.canonicalize().ok()?;
    if !p.starts_with(&root) || std::fs::metadata(&p).ok()?.len() > 20 * 1024 * 1024 {
        return None;
    }
    slint::Image::load_from_path(&p).ok()
}

/// Pinta la vista previa del documento activo (si cambió).
pub fn render(ui: &MainWindow, path: &str, text: &str) {
    let h = hash(text) ^ hash(path);
    if LAST.with(|l| l.borrow().0 == h) {
        return;
    }
    LAST.with(|l| *l.borrow_mut() = (h, path.to_string()));
    let folder = ui.get_project_folder().to_string();
    let root = (!folder.is_empty()).then(|| PathBuf::from(&folder));
    ui.set_md_blocks(ModelRc::new(VecModel::from(blocks(text, root.as_deref(), path))));
}

/// Bloques listos para pintar (vista previa y README de extensiones). `root`: para las imágenes.
pub fn blocks(text: &str, root: Option<&Path>, path: &str) -> Vec<crate::MdBlock> {
    parse(text)
        .into_iter()
        .map(|b| {
            let img = if b.kind == "img" { root.and_then(|r| image(r, path, &b.src)) } else { None };
            let md = match b.kind {
                // Cabecera de tabla en negrita
                "row" => String::new(),
                _ => b.md.clone(),
            };
            crate::MdBlock {
                kind: b.kind.into(),
                text: styled(&md),
                code: b.code.into(),
                level: b.level,
                marker: b.marker.into(),
                cells: ModelRc::new(VecModel::from(
                    b.cells.iter().map(|c| styled(&if b.header && !c.is_empty() { format!("**{c}**") } else { c.clone() })).collect::<Vec<_>>(),
                )),
                header: b.header,
                has_image: img.is_some(),
                image: img.unwrap_or_default(),
                src: b.src.into(),
            }
        })
        .collect()
}

/// Abre o cierra la vista previa del documento activo.
pub fn toggle(ui: &MainWindow) {
    let on = !ui.get_md_preview() && ui.get_editor_is_md();
    ui.set_md_preview(on);
    LAST.with(|l| l.borrow_mut().0 = 0);
    if !on {
        TIMER.with(|t| t.stop());
        return;
    }
    refresh(ui);
    let weak = ui.as_weak();
    TIMER.with(|t| {
        t.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(300), move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_md_preview() && ui.get_editor_is_md() {
                    refresh(&ui);
                }
            }
        })
    });
}

fn refresh(ui: &MainWindow) {
    let path = ui.get_editor_path().to_string();
    let text = crate::editor::ED.with(|e| e.borrow().view.clone());
    render(ui, &path, &text);
}

/// ¿El archivo se previsualiza como Markdown?
pub fn is_md(path: &str) -> bool {
    let l = path.to_lowercase();
    l.ends_with(".md") || l.ends_with(".markdown") || l.ends_with(".mdx")
}

/// Un enlace pulsado en la vista previa: web en el navegador; otro .md del proyecto, en el editor.
pub fn link(ui: &MainWindow, rpc: &crate::Rpc, url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:") {
        let _ = std::process::Command::new("xdg-open").arg(url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
        return;
    }
    if url.starts_with('#') || url.contains("://") || url.starts_with("javascript:") {
        return;
    }
    let cur = ui.get_editor_path().to_string();
    let target = url.split('#').next().unwrap_or("");
    let base = Path::new(&cur).parent().unwrap_or(Path::new(""));
    let mut parts: Vec<String> = Vec::new();
    for c in base.join(target).components() {
        match c {
            std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => {
                if parts.pop().is_none() {
                    return; // fuera del proyecto
                }
            }
            _ => {}
        }
    }
    if !parts.is_empty() {
        crate::open_file(ui, rpc, &parts.join("/"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bloques() {
        let src = "# Título\n\nTexto con **negrita** y `código`.\nSigue.\n\n- uno\n  - dos\n- [x] hecho\n- [ ] por hacer\n1. primero\n\n> cita\n> larga\n\n---\n\n| a | b |\n|---|:-:|\n| 1 | 2 \\| 3 |\n\n```rust
fn main() {}
```\n\n![logo](img/logo.png)\n\nSub\n===\n";
        let b = parse(src);
        let k: Vec<&str> = b.iter().map(|x| x.kind).collect();
        assert_eq!(k, ["h", "p", "li", "li", "li", "li", "li", "quote", "hr", "row", "row", "code", "img", "h"]);
        assert_eq!((b[0].level, b[0].md.as_str()), (1, "Título"));
        assert_eq!(b[1].md, "Texto con **negrita** y `código`.\nSigue.");
        assert_eq!((b[3].level, b[3].marker.as_str()), (1, "•"));
        assert_eq!((b[4].marker.as_str(), b[4].md.as_str()), ("☑", "hecho"));
        assert_eq!(b[5].marker, "☐");
        assert_eq!(b[6].marker, "1.");
        assert_eq!(b[7].md, "cita\nlarga");
        assert!(b[9].header && b[9].cells == ["a", "b"]);
        assert_eq!(b[10].cells, ["1", "2 | 3"]);
        assert_eq!(b[11].code, "fn main() {}");
        assert_eq!((b[12].code.as_str(), b[12].src.as_str()), ("logo", "img/logo.png"));
        assert_eq!((b[13].level, b[13].md.as_str()), (1, "Sub"));
    }

    #[test]
    fn en_linea_seguro() {
        assert_eq!(inline("a <b>negrita</b> <u>sub</u> y 1 < 2"), "a negrita <u>sub</u> y 1 \\< 2");
        assert_eq!(inline("ver ![gato](g.png) aquí"), "ver 🖼 gato aquí");
        assert_eq!(inline("<script>alert(1)</script>x"), "alert(1)x");
        // Todo lo que sale debe poder pintarse.
        for s in ["**a**", "*b*", "~~c~~", "`d`", "[e](https://x.org)", &inline("<div>f</div> <u>g</u>"), &escape("<>{}[]*_")] {
            assert!(slint::StyledText::from_markdown(s).is_ok(), "{s}");
        }
    }
}
