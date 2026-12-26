//! Resaltado por capas: la base heurística (highlight.rs) colorea todo y
//! Tree-sitter corrige encima con el árbol real (cadenas, comentarios, tipos,
//! funciones…). Más adelante el LSP añadirá una tercera capa (semantic tokens).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use tree_sitter::{InputEdit, Language, Parser, Point, Query, QueryCursor, StreamingIterator, Tree};

use crate::highlight::{self, Kind, Run};

pub struct Grammar {
    language: Language,
    query: Query,
    /// Kind de cada captura de la consulta (None = no colorea).
    kinds: Vec<Option<Kind>>,
    /// Captura genérica "@variable": pierde ante cualquier otra y no tapa palabras clave.
    generic: Vec<bool>,
}

thread_local! {
    static GRAMMARS: RefCell<HashMap<&'static str, Option<Rc<Grammar>>>> = RefCell::new(HashMap::new());
    /// Consultas highlights.scm que aportan las extensiones, por lenguaje.
    static EXTRA: RefCell<HashMap<String, Vec<String>>> = RefCell::new(HashMap::new());
}

/// Consultas de las extensiones: (lenguaje, consulta). Las gramáticas se vuelven a construir.
pub fn set_extra_queries(list: Vec<(String, String)>) {
    let mut m: HashMap<String, Vec<String>> = HashMap::new();
    for (l, q) in list {
        m.entry(l).or_default().push(q);
    }
    EXTRA.with(|e| *e.borrow_mut() = m);
    GRAMMARS.with(|g| g.borrow_mut().clear());
}

/// Lenguaje (nombre de gramática) de un archivo.
pub fn language_of(path: &str) -> Option<&'static str> {
    grammar_name(path)
}

fn grammar_name(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    Some(match ext {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyw" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "json" | "jsonc" => "json",
        "toml" => "toml",
        "sh" | "bash" => "bash",
        "c" | "h" => "c",
        _ => return None,
    })
}

/// Nombre de captura de las consultas highlights.scm → color.
pub fn kind_for(capture: &str) -> Option<Kind> {
    let head = capture.split('.').next().unwrap_or(capture);
    Some(match capture {
        "punctuation.special" => Kind::Interp,
        "variable.builtin" => Kind::Keyword, // self, this
        "constant.builtin" | "boolean" => Kind::Keyword,
        "function.macro" | "attribute" => Kind::Macro,
        "string.special.key" => Kind::Var,
        _ => match head {
            "comment" => Kind::Comment,
            "string" | "escape" | "char" | "character" => Kind::Str,
            "number" | "float" => Kind::Number,
            "keyword" | "conditional" | "repeat" | "include" | "exception" | "storageclass" | "tag" => Kind::Keyword,
            "type" | "constructor" | "module" | "namespace" => Kind::Type,
            "function" | "method" => Kind::Func,
            "constant" => Kind::Const,
            "variable" | "property" | "field" | "parameter" | "label" => Kind::Var,
            _ => return None,
        },
    })
}

fn build(name: &str) -> Option<Grammar> {
    let (lang, queries): (Language, Vec<&str>) = match name {
        "rust" => (tree_sitter_rust::LANGUAGE.into(), vec![tree_sitter_rust::HIGHLIGHTS_QUERY]),
        "go" => (tree_sitter_go::LANGUAGE.into(), vec![tree_sitter_go::HIGHLIGHTS_QUERY]),
        "python" => (tree_sitter_python::LANGUAGE.into(), vec![tree_sitter_python::HIGHLIGHTS_QUERY]),
        "javascript" => (tree_sitter_javascript::LANGUAGE.into(), vec![tree_sitter_javascript::HIGHLIGHT_QUERY]),
        // TypeScript hereda la consulta de JavaScript (como hacen Neovim y Helix).
        "typescript" => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            vec![tree_sitter_typescript::HIGHLIGHTS_QUERY, tree_sitter_javascript::HIGHLIGHT_QUERY],
        ),
        "tsx" => (
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            vec![tree_sitter_typescript::HIGHLIGHTS_QUERY, tree_sitter_javascript::HIGHLIGHT_QUERY],
        ),
        "json" => (tree_sitter_json::LANGUAGE.into(), vec![tree_sitter_json::HIGHLIGHTS_QUERY]),
        "toml" => (tree_sitter_toml_ng::LANGUAGE.into(), vec![tree_sitter_toml_ng::HIGHLIGHTS_QUERY]),
        "bash" => (tree_sitter_bash::LANGUAGE.into(), vec![tree_sitter_bash::HIGHLIGHT_QUERY]),
        "c" => (tree_sitter_c::LANGUAGE.into(), vec![tree_sitter_c::HIGHLIGHT_QUERY]),
        _ => return None,
    };
    // Las de las extensiones van delante: en Tree-sitter, a igualdad, gana el primer patrón.
    // Si una no compila con esta gramática, se ignora (y se avisa en la consola).
    let mut all: Vec<String> = Vec::new();
    for q in EXTRA.with(|e| e.borrow().get(name).cloned().unwrap_or_default()) {
        match Query::new(&lang, &q) {
            Ok(_) => all.push(q),
            Err(e) => eprintln!("consulta de extensión para {name} no válida: {e}"),
        }
    }
    all.extend(queries.iter().map(|q| q.to_string()));
    let builtin = queries.join("\n");
    // Si la combinación no compila (nodos que no existen en la gramática), sólo la primera.
    let query = Query::new(&lang, &all.join("\n"))
        .or_else(|_| Query::new(&lang, &builtin))
        .or_else(|_| Query::new(&lang, queries[0]))
        .ok()?;
    let kinds = query.capture_names().iter().map(|c| kind_for(c)).collect();
    let generic = query.capture_names().iter().map(|c| *c == "variable").collect();
    Some(Grammar { language: lang, query, kinds, generic })
}

fn grammar(name: &'static str) -> Option<Rc<Grammar>> {
    GRAMMARS.with(|g| g.borrow_mut().entry(name).or_insert_with(|| build(name).map(Rc::new)).clone())
}

/// Árbol de un documento abierto (se actualiza en cada edición).
pub struct TsDoc {
    parser: Parser,
    tree: Option<Tree>,
    grammar: Rc<Grammar>,
    /// El árbol está ajustado a las ediciones pero falta reanalizarlo (ver `parse_pending`).
    pending: bool,
}

/// Hasta este tamaño el árbol se reanaliza en cada tecla. En archivos más grandes con miles
/// de nodos en la raíz (50.000 líneas: ~20 ms por tecla, medido) sólo se ajusta con la
/// edición y se reanaliza poco después, fuera de la tecla: los colores de lo recién escrito
/// tardan un momento en corregirse, el resto sigue en su sitio.
const SYNC_PARSE_MAX: usize = 256 * 1024;

fn point(text: &str, byte: usize) -> Point {
    let before = &text.as_bytes()[..byte.min(text.len())];
    let row = before.iter().filter(|&&b| b == b'\n').count();
    let col = before.iter().rposition(|&b| b == b'\n').map(|i| before.len() - i - 1).unwrap_or(before.len());
    Point { row, column: col }
}

/// Dónde acaba `s` si empieza en `p` (sin recorrer el texto desde el principio).
fn advance(p: Point, s: &str) -> Point {
    let b = s.as_bytes();
    match b.iter().rposition(|&c| c == b'\n') {
        Some(last) => Point { row: p.row + b.iter().filter(|&&c| c == b'\n').count(), column: b.len() - last - 1 },
        None => Point { row: p.row, column: p.column + b.len() },
    }
}

impl TsDoc {
    pub fn for_path(path: &str) -> Option<Self> {
        let g = grammar(grammar_name(path)?)?;
        let mut parser = Parser::new();
        parser.set_language(&g.language).ok()?;
        Some(Self { parser, tree: None, grammar: g, pending: false })
    }

    /// Texto nuevo entero (abrir, cambio remoto).
    pub fn reparse(&mut self, text: &str) {
        self.tree = self.parser.parse(text, None);
        self.pending = false;
    }

    /// Hay ediciones sin reanalizar (archivo grande).
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// Reanaliza (incremental) si quedaron ediciones pendientes; `text` es el documento actual.
    pub fn parse_pending(&mut self, text: &str) {
        if self.pending {
            self.tree = self.parser.parse(text, self.tree.as_ref());
            self.pending = false;
        }
    }

    /// Edición local: árbol incremental (sólo se reanaliza lo que cambió).
    pub fn edit(&mut self, old: &str, new: &str, start: usize, old_end: usize, new_end: usize) {
        self.edit_replaced(new, start, &old[start..old_end], new_end);
    }

    /// Como `edit`, pero con el documento ya cambiado en el sitio: `deleted` es lo que se
    /// quitó en `start` y lo insertado acaba en `new_end`. Sólo se cuenta una vez el texto
    /// hasta `start` (lo de antes no cambia), así no hace falta una copia del documento viejo.
    pub fn edit_replaced(&mut self, new: &str, start: usize, deleted: &str, new_end: usize) {
        if let Some(t) = self.tree.as_mut() {
            let start_position = point(new, start);
            t.edit(&InputEdit {
                start_byte: start,
                old_end_byte: start + deleted.len(),
                new_end_byte: new_end,
                start_position,
                old_end_position: advance(start_position, deleted),
                new_end_position: advance(start_position, &new[start..new_end]),
            });
        }
        if self.tree.is_some() && new.len() > SYNC_PARSE_MAX {
            self.pending = true;
        } else {
            self.tree = self.parser.parse(new, self.tree.as_ref());
            self.pending = false;
        }
    }

    /// Capturas que tocan `range`: (inicio, fin, kind, patrón, genérica).
    pub fn captures(&self, text: &str, range: Range<usize>) -> Vec<(usize, usize, Kind, usize, bool)> {
        let Some(tree) = self.tree.as_ref() else { return Vec::new() };
        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(range);
        let mut out = Vec::new();
        let mut caps = cursor.captures(&self.grammar.query, tree.root_node(), text.as_bytes());
        while let Some((m, idx)) = caps.next() {
            let c = m.captures()[*idx];
            let i = c.index as usize;
            if let Some(Some(k)) = self.grammar.kinds.get(i) {
                let generic = self.grammar.generic.get(i).copied().unwrap_or(false);
                out.push((c.node.start_byte(), c.node.end_byte(), *k, m.pattern_index, generic));
                // f-strings y plantillas: lo de dentro de {…} no es cadena.
                if *k == Kind::Str {
                    let mut w = c.node.walk();
                    for ch in c.node.children(&mut w) {
                        if matches!(ch.kind(), "interpolation" | "template_substitution") {
                            let (a, b) = (ch.start_byte(), ch.end_byte());
                            let open = if text.get(a..a + 2) == Some("${") { 2 } else { 1 };
                            if b > a + open {
                                out.push((a, a + open, Kind::Interp, 0, false));
                                out.push((b - 1, b, Kind::Interp, 0, false));
                                out.push((a + open, b - 1, Kind::Text, usize::MAX, false));
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

/// Tramos a dibujar de las líneas [first, first+count) del documento.
/// Las columnas son de la vista (tabs expandidos a `tab` espacios).
/// `sem`: tokens semánticos del LSP (bytes, ordenados), la capa de arriba.
#[cfg_attr(not(test), allow(dead_code))]
pub fn runs(doc: &str, path: &str, ts: Option<&TsDoc>, sem: &[(usize, usize, Kind)], first: usize, count: usize, tab: usize) -> Vec<Run> {
    runs_cached(doc, path, ts, sem, first, count, tab, &mut highlight::StateCache::default())
}

/// `runs` con la caché de estados del documento (Editor::hl): las líneas visibles no
/// obligan a tokenizar el archivo desde el principio en cada tecla.
#[allow(clippy::too_many_arguments)]
pub fn runs_cached(
    doc: &str,
    path: &str,
    ts: Option<&TsDoc>,
    sem: &[(usize, usize, Kind)],
    first: usize,
    count: usize,
    tab: usize,
    cache: &mut highlight::StateCache,
) -> Vec<Run> {
    let lang = highlight::lang_for(path);
    let mut base = highlight::line_spans_cached(doc, lang, first, count, cache);
    // Sin Tree-sitter: la gramática TextMate (si la hay) manda sobre la base heurística.
    if ts.is_none() {
        crate::textmate::fill(path, doc, &mut base);
    }
    let caps = match (ts, base.first(), base.last()) {
        (Some(ts), Some(a), Some(b)) => ts.captures(doc, a.start..b.start + b.text_len),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for ls in &base {
        let line = &doc[ls.start..ls.start + ls.text_len];
        if line.is_empty() {
            continue;
        }
        // (kind, capa, ancho del nodo, (genérica, patrón)) por byte; capa 0 = base, 1 = Tree-sitter.
        let mut paint: Vec<(Kind, u8, usize, (bool, usize))> = vec![(Kind::Text, 0, usize::MAX, (true, usize::MAX)); line.len()];
        for &(a, b, k) in &ls.spans {
            for p in &mut paint[a.min(line.len())..b.min(line.len())] {
                *p = (k, 0, usize::MAX, (true, usize::MAX));
            }
        }
        let (l0, l1) = (ls.start, ls.start + line.len());
        for &(a, b, k, pat, generic) in &caps {
            if b <= l0 || a >= l1 {
                continue;
            }
            let w = b - a;
            let rank = (generic, pat);
            for p in &mut paint[a.max(l0) - l0..b.min(l1) - l0] {
                if p.1 == 0 {
                    // "@variable" no tapa palabras clave (self, this) de la base, y una
                    // cadena no tapa lo que la base vio dentro ({ruta} en println!).
                    let keep = (generic && p.0 == Kind::Keyword)
                        || (k == Kind::Str && matches!(p.0, Kind::Interp | Kind::Var | Kind::Func | Kind::Const | Kind::Macro));
                    if !keep {
                        *p = (k, 1, w, rank);
                    }
                    continue;
                }
                // El nodo más pequeño manda (la variable dentro de la f-string); a igualdad,
                // la captura concreta antes que la genérica y luego el patrón que va antes.
                if w < p.2 || (w == p.2 && rank < p.3) {
                    *p = (k, 1, w, rank);
                }
            }
        }
        // Capa 2: el LSP sabe qué es cada nombre (clase, función, constante…).
        let from = sem.partition_point(|t| t.1 <= l0);
        for &(a, b, k) in sem[from..].iter().take_while(|t| t.0 < l1) {
            for p in &mut paint[a.max(l0) - l0..b.min(l1) - l0] {
                // Dentro de cadenas y comentarios manda el árbol (salvo f-strings: Interp/Var).
                if !matches!(p.0, Kind::Str | Kind::Comment) {
                    *p = (k, 2, 0, (false, 0));
                }
            }
        }
        let wide = !line.chars().all(highlight::narrow);
        let mut col = 0usize;
        let mut cur: Option<(Kind, usize, String)> = None;
        for (i, ch) in line.char_indices() {
            let k = if wide { Kind::Text } else { paint[i].0 };
            let piece: String = if ch == '\t' { " ".repeat(tab - col % tab) } else { ch.to_string() };
            let w = piece.chars().count();
            match &mut cur {
                Some((ck, _, text)) if *ck == k => text.push_str(&piece),
                _ => {
                    if let Some((ck, c0, text)) = cur.take() {
                        if !text.trim().is_empty() {
                            out.push(Run { line: ls.line, col: c0, text, kind: ck });
                        }
                    }
                    cur = Some((k, col, piece));
                }
            }
            col += w;
        }
        if let Some((ck, c0, text)) = cur {
            if !text.trim().is_empty() {
                out.push(Run { line: ls.line, col: c0, text, kind: ck });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str, path: &str) -> Vec<(String, Kind)> {
        let mut ts = TsDoc::for_path(path).expect("gramática");
        ts.reparse(src);
        runs(src, path, Some(&ts), &[], 0, 200, 4).into_iter().map(|r| (r.text, r.kind)).collect()
    }

    #[test]
    fn gramaticas_cargan() {
        for p in ["a.rs", "a.go", "a.py", "a.js", "a.ts", "a.tsx", "a.json", "a.toml", "a.sh", "a.c"] {
            assert!(TsDoc::for_path(p).is_some(), "{p}");
        }
        assert!(TsDoc::for_path("LEEME.md").is_none());
    }

    #[test]
    fn python_con_arbol() {
        let src = "\"\"\"doc\nstring\"\"\"\nimport os\nclass Usuario:\n    def hola(self, n):\n        return f\"hola {n.upper()}\"\n";
        let k = kinds(src, "a.py");
        assert!(k.contains(&("string\"\"\"".into(), Kind::Str)), "{k:?}");
        assert!(k.contains(&("Usuario".into(), Kind::Type)), "{k:?}");
        assert!(k.contains(&("hola".into(), Kind::Func)));
        assert!(k.contains(&("self".into(), Kind::Keyword)));
        assert!(k.contains(&("upper".into(), Kind::Func)));
        assert!(k.iter().any(|(t, kd)| t == "n" && *kd == Kind::Var));
        assert!(k.iter().any(|(t, kd)| t.starts_with('{') && *kd == Kind::Interp) || k.contains(&("{".into(), Kind::Interp)));
    }

    #[test]
    fn rust_con_arbol_e_incremental() {
        let old = "fn main() {\n\tlet x = 1;\n}\n";
        let mut ts = TsDoc::for_path("a.rs").unwrap();
        ts.reparse(old);
        // Insertar "// nota" al final de la línea 1
        let at = old.find(";").unwrap() + 1;
        let new = format!("{} // nota{}", &old[..at], &old[at..]);
        ts.edit(old, &new, at, at, at + 8);
        let r = runs(&new, "a.rs", Some(&ts), &[], 1, 1, 4);
        assert_eq!(r[0].col, 4, "el tab ocupa 4 columnas");
        assert!(r.iter().any(|x| x.text == "// nota" && x.kind == Kind::Comment), "{:?}", r.iter().map(|x| (&x.text, x.kind)).collect::<Vec<_>>());
        assert!(r.iter().any(|x| x.text == "x" && x.kind == Kind::Var));
    }

    #[test]
    fn archivo_grande_reanaliza_despues() {
        let mut text = "fn a(x: i32) -> i32 {\n\tx + 1\n}\n".repeat(12_000);
        assert!(text.len() > SYNC_PARSE_MAX);
        let mut ts = TsDoc::for_path("a.rs").unwrap();
        ts.reparse(&text);
        // Dos teclas seguidas: el árbol sólo se ajusta (sin reanalizar) y se reanaliza una vez.
        for (at, ins) in [(text.len() / 2, "// x\n"), (10, "// y\n")] {
            let at = text[..at].rfind('\n').map_or(0, |p| p + 1);
            text.insert_str(at, ins);
            ts.edit_replaced(&text, at, "", at + ins.len());
            assert!(ts.pending());
        }
        // Mientras tanto se puede pintar con el árbol ajustado.
        let r = runs(&text, "a.rs", Some(&ts), &[], 0, 5, 4);
        assert!(!r.is_empty());
        ts.parse_pending(&text);
        assert!(!ts.pending());
        let mut fresh = TsDoc::for_path("a.rs").unwrap();
        fresh.reparse(&text);
        assert_eq!(ts.tree.as_ref().unwrap().root_node().to_sexp(), fresh.tree.as_ref().unwrap().root_node().to_sexp());
    }

    #[test]
    fn edicion_en_el_sitio_igual_que_reanalizar() {
        let mut text = "fn a() {\n\tlet s = \"hola\";\n}\n/* bloque\nlargo */\nfn b() {}\n".repeat(3);
        let mut ts = TsDoc::for_path("a.rs").unwrap();
        ts.reparse(&text);
        // (dónde, desplazamiento, borrados, insertado): el código sigue siendo válido, con saltos
        // de línea y multibyte (con errores, el árbol incremental podría recuperarse distinto).
        let pasos = [
            ("hola", 1, 0, "ñ"),
            ("fn a", 0, 0, "\n\n// c\n"),
            ("let s", 4, 0, "mut "),
            ("/* bloque", 0, "/* bloque\nlargo */\n".len(), ""),
            ("bloque", 2, 0, "x\ny"),
            ("ñ", 0, "ñ".len(), "é"),
        ];
        for (anchor, off, d, ins) in pasos {
            let i = text.find(anchor).unwrap() + off;
            let deleted = text[i..i + d].to_string();
            text.replace_range(i..i + d, ins);
            ts.edit_replaced(&text, i, &deleted, i + ins.len());
            let mut fresh = TsDoc::for_path("a.rs").unwrap();
            fresh.reparse(&text);
            let (a, b) = (ts.tree.as_ref().unwrap().root_node(), fresh.tree.as_ref().unwrap().root_node());
            assert_eq!(a.to_sexp(), b.to_sexp(), "tras ({i},{d},{ins:?})");
            assert_eq!(a.end_position(), b.end_position());
        }
    }

    #[test]
    fn cache_de_estados_igual_que_sin_cache() {
        // Un comentario de bloque que cruza varios puntos guardados (cada 256 líneas).
        let mut text = String::new();
        for n in 0..1200 {
            text.push_str(&match n {
                10 => "/* empieza\n".to_string(),
                700 => "acaba */ let y = 2;\n".to_string(),
                _ => format!("let x{n} = \"cadena\"; // nota\n"),
            });
        }
        fn pick(r: &[Run]) -> Vec<(usize, usize, String, Kind)> {
            r.iter().map(|x| (x.line, x.col, x.text.clone(), x.kind)).collect()
        }
        let mut cache = highlight::StateCache::default();
        for first in [0, 300, 650, 690, 1000, 20] {
            let a = runs_cached(&text, "a.rs", None, &[], first, 40, 4, &mut cache);
            assert_eq!(pick(&a), pick(&runs(&text, "a.rs", None, &[], first, 40, 4)), "líneas {first}");
        }
        // Quitar el "/*": lo de después cambia; con invalidate_from la caché lo sabe.
        let at = text.find("/* empieza").unwrap();
        text.replace_range(at..at + 2, "//");
        cache.invalidate_from(at);
        for first in [650, 300, 1000] {
            let a = runs_cached(&text, "a.rs", None, &[], first, 40, 4, &mut cache);
            assert_eq!(pick(&a), pick(&runs(&text, "a.rs", None, &[], first, 40, 4)), "líneas {first} tras editar");
        }
        // Otro lenguaje con la misma caché: se rehace sola.
        let a = runs_cached(&text, "a.py", None, &[], 650, 40, 4, &mut cache);
        assert_eq!(pick(&a), pick(&runs(&text, "a.py", None, &[], 650, 40, 4)));
    }
}
