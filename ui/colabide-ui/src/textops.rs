//! Operaciones de editor sobre el texto del documento (como las de VS Code):
//! comentar, sangrar, mover/duplicar/borrar líneas, Enter con sangría…
//! Todas son funciones puras: (texto, ancla, cursor) → (texto nuevo, ancla, cursor).

#[derive(Debug, PartialEq)]
pub struct Op {
    pub doc: String,
    pub anchor: usize,
    pub caret: usize,
}

/// Cambios (posición, borrados, insertado), en orden y sin solaparse.
type Edits = Vec<(usize, usize, String)>;

fn apply(doc: &str, edits: &Edits, anchor: usize, caret: usize) -> Op {
    let mut out = String::with_capacity(doc.len() + 64);
    let mut last = 0;
    for (p, d, ins) in edits {
        out.push_str(&doc[last..*p]);
        out.push_str(ins);
        last = p + d;
    }
    out.push_str(&doc[last..]);
    let map = |off: usize| {
        let mut delta: isize = 0;
        for (p, d, ins) in edits {
            if off >= p + d {
                delta += ins.len() as isize - *d as isize;
            } else if off > *p {
                // dentro de lo borrado: al final de lo insertado
                return (*p as isize + delta + ins.len() as isize) as usize;
            } else {
                break;
            }
        }
        (off as isize + delta).max(0) as usize
    };
    Op { anchor: map(anchor), caret: map(caret), doc: out }
}

fn line_start(doc: &str, off: usize) -> usize {
    doc[..off].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end(doc: &str, off: usize) -> usize {
    doc[off..].find('\n').map_or(doc.len(), |i| off + i)
}

/// Bloque de líneas que toca la selección: [inicio de la primera, fin de la última) sin el \n.
/// Si la selección acaba al principio de una línea, esa línea no cuenta.
fn block(doc: &str, a: usize, c: usize) -> (usize, usize) {
    let (s, mut e) = (a.min(c), a.max(c));
    if e > s && doc[..e].ends_with('\n') {
        e -= 1;
    }
    (line_start(doc, s), line_end(doc, e))
}

/// Inicios de cada línea del bloque.
fn starts(doc: &str, ls: usize, le: usize) -> Vec<usize> {
    let mut v = vec![ls];
    v.extend(doc[ls..le].match_indices('\n').map(|(i, _)| ls + i + 1));
    v
}

fn leading_ws(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Unidad de sangría del archivo: tab si se usan tabs; si no, los espacios más comunes (2 o 4).
pub fn indent_unit(doc: &str) -> String {
    let (mut tabs, mut two, mut four) = (0, 0, 0);
    for l in doc.lines().take(400) {
        if l.starts_with('\t') {
            tabs += 1;
        } else {
            let n = l.len() - l.trim_start_matches(' ').len();
            if n > 0 && l.len() > n {
                if n % 4 == 0 {
                    four += 1;
                } else if n % 2 == 0 {
                    two += 1;
                }
            }
        }
    }
    if tabs > two + four {
        "\t".into()
    } else if two > four {
        "  ".into()
    } else {
        "    ".into()
    }
}

/// Prefijo de comentario de línea según la extensión.
pub fn comment_prefix(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let name = path.rsplit('/').next().unwrap_or("");
    Some(match ext.as_str() {
        "py" | "pyi" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" | "rb" | "pl" | "r" | "conf" | "ini" | "cfg" | "mk" => "#",
        "rs" | "go" | "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "c" | "h" | "cc" | "cpp" | "hpp" | "java" | "kt" | "swift"
        | "cs" | "dart" | "scala" | "php" | "jsonc" | "slint" | "zig" | "proto" => "//",
        "sql" | "lua" | "hs" => "--",
        _ if name == "Makefile" || name == "Dockerfile" || name.starts_with(".env") => "#",
        _ => return None,
    })
}

/// Ctrl+/: comenta o descomenta las líneas de la selección.
pub fn toggle_comment(doc: &str, a: usize, c: usize, prefix: &str) -> Op {
    let (ls, le) = block(doc, a, c);
    let lines: Vec<usize> = starts(doc, ls, le);
    let text_of = |s: usize| &doc[s..line_end(doc, s)];
    let filled: Vec<usize> = lines.iter().copied().filter(|&s| !text_of(s).trim().is_empty()).collect();
    if filled.is_empty() {
        return Op { doc: doc.to_string(), anchor: a, caret: c };
    }
    let all = filled.iter().all(|&s| text_of(s).trim_start().starts_with(prefix));
    let mut edits = Edits::new();
    if all {
        for s in filled {
            let l = text_of(s);
            let at = s + leading_ws(l).len();
            let mut n = prefix.len();
            if doc[at + n..].starts_with(' ') {
                n += 1;
            }
            edits.push((at, n, String::new()));
        }
    } else {
        // En la columna de la sangría menor, como VS Code.
        let col = filled.iter().map(|&s| leading_ws(text_of(s)).len()).min().unwrap_or(0);
        for s in filled {
            edits.push((s + col, 0, format!("{prefix} ")));
        }
    }
    apply(doc, &edits, a, c)
}

/// Sangra todas las líneas de la selección.
pub fn indent(doc: &str, a: usize, c: usize, unit: &str) -> Op {
    let (ls, le) = block(doc, a, c);
    let edits: Edits = starts(doc, ls, le)
        .into_iter()
        .filter(|&s| a == c || line_end(doc, s) > s)
        .map(|s| (s, 0, unit.to_string()))
        .collect();
    apply(doc, &edits, a, c)
}

/// Quita un nivel de sangría (un tab o hasta `unit` espacios) a cada línea.
pub fn outdent(doc: &str, a: usize, c: usize, unit: &str) -> Op {
    let (ls, le) = block(doc, a, c);
    let w = if unit == "\t" { 4 } else { unit.len() };
    let mut edits = Edits::new();
    for s in starts(doc, ls, le) {
        let l = &doc[s..line_end(doc, s)];
        let n = if l.starts_with('\t') { 1 } else { l.len() - l.trim_start_matches(' ').len() };
        let n = if l.starts_with('\t') { 1 } else { n.min(w) };
        if n > 0 {
            edits.push((s, n, String::new()));
        }
    }
    apply(doc, &edits, a, c)
}

/// Tab: con varias líneas seleccionadas sangra; si no, inserta la sangría
/// (hasta la siguiente parada si son espacios).
pub fn tab(doc: &str, a: usize, c: usize, unit: &str) -> Op {
    let (s, e) = (a.min(c), a.max(c));
    if doc[s..e].contains('\n') {
        return indent(doc, a, c, unit);
    }
    let ins = if unit == "\t" {
        unit.to_string()
    } else {
        let col = doc[line_start(doc, s)..s].chars().count();
        " ".repeat(unit.len() - col % unit.len())
    };
    let p = s + ins.len();
    let mut o = apply(doc, &vec![(s, e - s, ins)], s, s);
    (o.anchor, o.caret) = (p, p);
    o
}

/// Alt+↑/↓: mueve las líneas de la selección.
pub fn move_lines(doc: &str, a: usize, c: usize, up: bool) -> Option<Op> {
    let (ls, le) = block(doc, a, c);
    let blk = &doc[ls..le];
    if up {
        if ls == 0 {
            return None;
        }
        let pls = line_start(doc, ls - 1);
        let prev = &doc[pls..ls - 1];
        let mut d = doc[..pls].to_string();
        d.push_str(blk);
        d.push('\n');
        d.push_str(prev);
        d.push_str(&doc[le..]);
        let k = prev.len() + 1;
        Some(Op { doc: d, anchor: a - k, caret: c - k })
    } else {
        if le >= doc.len() {
            return None;
        }
        let nle = line_end(doc, le + 1);
        let next = &doc[le + 1..nle];
        let mut d = doc[..ls].to_string();
        d.push_str(next);
        d.push('\n');
        d.push_str(blk);
        d.push_str(&doc[nle..]);
        let k = next.len() + 1;
        Some(Op { doc: d, anchor: a + k, caret: c + k })
    }
}

/// Mayús+Alt+↑/↓: duplica las líneas de la selección (la selección va a la copia de abajo con ↓).
pub fn copy_lines(doc: &str, a: usize, c: usize, down: bool) -> Op {
    let (ls, le) = block(doc, a, c);
    let blk = doc[ls..le].to_string();
    let k = blk.len() + 1;
    let mut d = doc[..le].to_string();
    d.push('\n');
    d.push_str(&blk);
    d.push_str(&doc[le..]);
    if down { Op { doc: d, anchor: a + k, caret: c + k } } else { Op { doc: d, anchor: a, caret: c } }
}

/// Ctrl+Mayús+K: borra las líneas de la selección.
pub fn delete_lines(doc: &str, a: usize, c: usize) -> Op {
    let (ls, le) = block(doc, a, c);
    let (s, e) = if le < doc.len() { (ls, le + 1) } else if ls > 0 { (ls - 1, le) } else { (ls, le) };
    let mut d = doc[..s].to_string();
    d.push_str(&doc[e..]);
    let p = line_start(&d, s.min(d.len()));
    Op { doc: d, anchor: p, caret: p }
}

/// Enter: salto de línea con la sangría de la línea actual (y un nivel más tras `:`, `{`, `(`, `[`).
pub fn newline(doc: &str, a: usize, c: usize, unit: &str) -> Op {
    let (s, e) = (a.min(c), a.max(c));
    let ls = line_start(doc, s);
    let before = &doc[ls..s];
    let ind = leading_ws(before).to_string();
    let last = before.trim_end().chars().last();
    let opens = matches!(last, Some(':' | '{' | '(' | '['));
    let close = doc[e..].chars().next();
    let pair = matches!((last, close), (Some('{'), Some('}')) | (Some('('), Some(')')) | (Some('['), Some(']')));
    let mut ins = format!("\n{ind}");
    if opens {
        ins.push_str(unit);
    }
    let p = s + ins.len();
    if pair {
        ins.push('\n');
        ins.push_str(&ind);
    }
    let mut d = doc[..s].to_string();
    d.push_str(&ins);
    d.push_str(&doc[e..]);
    Op { doc: d, anchor: p, caret: p }
}

/// Ctrl+L: selecciona la línea entera (con su salto).
pub fn select_line(doc: &str, a: usize, c: usize) -> (usize, usize) {
    let (ls, le) = block(doc, a, c);
    (ls, (le + 1).min(doc.len()))
}

fn ident(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Ctrl+D: sin selección, la palabra del cursor; con selección, la siguiente aparición.
pub fn select_next(doc: &str, a: usize, c: usize) -> Option<(usize, usize)> {
    let (s, e) = (a.min(c), a.max(c));
    if s == e {
        let ws = doc[..s].char_indices().rev().take_while(|(_, ch)| ident(*ch)).last().map_or(s, |(i, _)| i);
        let we = s + doc[s..].chars().take_while(|ch| ident(*ch)).map(char::len_utf8).sum::<usize>();
        return (we > ws).then_some((ws, we));
    }
    let needle = &doc[s..e];
    let at = doc[e..].find(needle).map(|i| e + i).or_else(|| doc[..s].find(needle))?;
    Some((at, at + needle.len()))
}

/// Ctrl+C / Ctrl+X sin selección: la línea entera.
pub fn line_text(doc: &str, a: usize) -> (usize, usize) {
    let ls = line_start(doc, a);
    let le = line_end(doc, a);
    (ls, (le + 1).min(doc.len()))
}

/// Bloque de conflicto de un merge: offsets de las líneas `<<<<<<<`, `=======`, `>>>>>>>`
/// (comienzo de cada una) y el final del bloque (tras el salto de la última).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conflict {
    pub start: usize,
    pub base: Option<usize>,
    pub mid: usize,
    pub end_marker: usize,
    pub end: usize,
}

pub fn conflicts(doc: &str) -> Vec<Conflict> {
    let mut out = Vec::new();
    let mut off = 0;
    let (mut start, mut base, mut mid) = (None, None, None);
    for line in doc.split_inclusive('\n') {
        let t = line.trim_end_matches(['\n', '\r']);
        if t.starts_with("<<<<<<<") {
            (start, base, mid) = (Some(off), None, None);
        } else if t.starts_with("|||||||") && start.is_some() && mid.is_none() {
            base = Some(off);
        } else if t == "=======" && start.is_some() {
            mid = Some(off);
        } else if t.starts_with(">>>>>>>") {
            if let (Some(s), Some(m)) = (start, mid) {
                out.push(Conflict { start: s, base, mid: m, end_marker: off, end: off + line.len() });
            }
            (start, base, mid) = (None, None, None);
        }
        off += line.len();
    }
    out
}

fn line_after(doc: &str, at: usize) -> usize {
    doc[at..].find('\n').map(|i| at + i + 1).unwrap_or(doc.len())
}

/// Resuelve el bloque: "ours" (actual), "theirs" (entrante) o "both" (las dos, en orden).
pub fn resolve(doc: &str, c: Conflict, choice: &str) -> Op {
    let ours = &doc[line_after(doc, c.start)..c.base.unwrap_or(c.mid)];
    let theirs = &doc[line_after(doc, c.mid)..c.end_marker];
    let keep = match choice {
        "ours" => ours.to_string(),
        "theirs" => theirs.to_string(),
        _ => format!("{ours}{theirs}"),
    };
    let mut new = String::with_capacity(doc.len());
    new.push_str(&doc[..c.start]);
    new.push_str(&keep);
    new.push_str(&doc[c.end..]);
    Op { doc: new, anchor: c.start, caret: c.start }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflictos_de_merge() {
        let d = "a\n<<<<<<< HEAD\nmío\n=======\nsuyo\n>>>>>>> rama\nz\n";
        let cs = conflicts(d);
        assert_eq!(cs.len(), 1);
        assert_eq!(resolve(d, cs[0], "ours").doc, "a\nmío\nz\n");
        assert_eq!(resolve(d, cs[0], "theirs").doc, "a\nsuyo\nz\n");
        assert_eq!(resolve(d, cs[0], "both").doc, "a\nmío\nsuyo\nz\n");
        // diff3: la base no se queda con ninguna opción.
        let d3 = "<<<<<<< HEAD\nmío\n||||||| base\nviejo\n=======\nsuyo\n>>>>>>> rama\n";
        assert_eq!(resolve(d3, conflicts(d3)[0], "both").doc, "mío\nsuyo\n");
        assert!(conflicts("=======\n").is_empty());
    }

    #[test]
    fn comentar_y_descomentar() {
        let t = "def f():\n    a = 1\n\n    b = 2\n";
        let a = t.find("a =").unwrap();
        let b = t.find("b =").unwrap() + 2;
        let o = toggle_comment(t, a, b, "#");
        assert_eq!(o.doc, "def f():\n    # a = 1\n\n    # b = 2\n");
        assert_eq!(&o.doc[o.anchor..o.anchor + 3], "a =");
        let o2 = toggle_comment(&o.doc, o.anchor, o.caret, "#");
        assert_eq!(o2.doc, t);
        let r = toggle_comment("fn x() {}", 0, 0, "//");
        assert_eq!(r.doc, "// fn x() {}");
    }

    #[test]
    fn sangrar_y_mover() {
        let t = "a\nb\nc\n";
        let o = indent(t, 0, 3, "    ");
        assert_eq!(o.doc, "    a\n    b\nc\n");
        assert_eq!(outdent(&o.doc, o.anchor, o.caret, "    ").doc, t);
        assert_eq!(tab("ab", 1, 1, "    ").doc, "a   b");
        let m = move_lines(t, 2, 2, true).unwrap();
        assert_eq!((m.doc.as_str(), m.caret), ("b\na\nc\n", 0));
        let m = move_lines(t, 0, 0, false).unwrap();
        assert_eq!((m.doc.as_str(), m.caret), ("b\na\nc\n", 2));
        assert!(move_lines(t, 0, 0, true).is_none());
        let d = copy_lines(t, 2, 2, true);
        assert_eq!((d.doc.as_str(), d.caret), ("a\nb\nb\nc\n", 4));
        let x = delete_lines(t, 2, 2);
        assert_eq!((x.doc.as_str(), x.caret), ("a\nc\n", 2));
        assert_eq!(delete_lines("a\nb", 3, 3).doc, "a");
    }

    #[test]
    fn enter_con_sangria() {
        let t = "    if x:";
        let o = newline(t, t.len(), t.len(), "    ");
        assert_eq!(o.doc, "    if x:\n        ");
        let t = "fn a() {}";
        let o = newline(t, 8, 8, "    ");
        assert_eq!(o.doc, "fn a() {\n    \n}");
        assert_eq!(o.caret, 13);
        assert_eq!(indent_unit("a\n  b\n  c\n    d\n"), "  ");
        assert_eq!(indent_unit("a\n\tb\n"), "\t");
    }

    #[test]
    fn seleccionar() {
        let t = "foo bar foo";
        assert_eq!(select_next(t, 1, 1), Some((0, 3)));
        assert_eq!(select_next(t, 0, 3), Some((8, 11)));
        assert_eq!(select_line("a\nb\n", 2, 2), (2, 4));
        assert_eq!(line_text("a\nb", 3), (2, 3));
    }
}
