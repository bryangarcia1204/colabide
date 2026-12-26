//! Resaltado de sintaxis ligero y sin dependencias: palabras clave, tipos,
//! cadenas, comentarios (también de bloque y de varias líneas), números,
//! funciones y macros/atributos. Sólo colorea las líneas visibles; el estado
//! de bloque (comentario o cadena abierta) se arrastra desde el principio.
//! Pensado para sustituirse por Tree-sitter cuando se descargue.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Keyword,
    Type,
    Str,
    Comment,
    Number,
    Func,
    Macro,
    /// Variables, parámetros, campos.
    Var,
    /// CONSTANTES en mayúsculas.
    Const,
    /// Llaves de interpolación: f"…{x}…", plantillas de JS con ${x}.
    Interp,
}

pub struct Lang {
    pub line_comment: &'static [&'static str],
    pub block_comment: Option<(&'static str, &'static str)>,
    /// Comillas de cadena; las de `multiline` pueden cruzar líneas.
    pub quotes: &'static [char],
    pub multiline: &'static [char],
    pub keywords: &'static [&'static str],
    pub types: &'static [&'static str],
    /// Identificadores en Mayúscula = tipo.
    pub caps_are_types: bool,
    /// '#' o '@' al principio = macro/atributo/decorador.
    pub attr: Option<char>,
    /// Colorear los identificadores sueltos como variables (no en Markdown).
    pub vars: bool,
}

const RUST_KW: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static",
    "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "yield",
];
const RUST_TY: &[&str] = &[
    "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32",
    "f64", "String", "Vec", "Option", "Result", "Box", "Arc", "Rc",
];
const GO_KW: &[&str] = &[
    "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for", "func", "go", "goto",
    "if", "import", "interface", "map", "package", "range", "return", "select", "struct", "switch", "type", "var", "nil",
    "true", "false", "iota",
];
const GO_TY: &[&str] = &[
    "bool", "byte", "rune", "string", "int", "int8", "int16", "int32", "int64", "uint", "uint8", "uint16", "uint32",
    "uint64", "uintptr", "float32", "float64", "complex64", "complex128", "error", "any",
];
const JS_KW: &[&str] = &[
    "async", "await", "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do",
    "else", "export", "extends", "false", "finally", "for", "from", "function", "if", "import", "in", "instanceof", "let",
    "new", "null", "of", "return", "super", "switch", "this", "throw", "true", "try", "typeof", "undefined", "var",
    "void", "while", "yield", "interface", "type", "enum", "implements", "private", "public", "protected", "readonly",
    "as", "declare", "namespace", "abstract", "static",
];
const JS_TY: &[&str] = &["string", "number", "boolean", "any", "unknown", "never", "void", "object", "bigint", "symbol"];
const PY_KW: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except",
    "False", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "None", "nonlocal", "not", "or",
    "pass", "raise", "return", "True", "try", "while", "with", "yield", "self", "match", "case",
];
const PY_TY: &[&str] = &["int", "float", "str", "bool", "list", "dict", "set", "tuple", "bytes", "object"];
const C_KW: &[&str] = &[
    "auto", "break", "case", "const", "continue", "default", "do", "else", "enum", "extern", "for", "goto", "if",
    "inline", "register", "return", "sizeof", "static", "struct", "switch", "typedef", "union", "volatile", "while",
    "class", "namespace", "template", "typename", "public", "private", "protected", "virtual", "override", "new",
    "delete", "this", "true", "false", "nullptr", "NULL", "using", "try", "catch", "throw", "constexpr", "package",
    "import", "final", "extends", "implements", "fun", "val", "var", "when", "object",
];
const C_TY: &[&str] = &[
    "void", "char", "short", "int", "long", "float", "double", "signed", "unsigned", "bool", "size_t", "uint8_t",
    "uint16_t", "uint32_t", "uint64_t", "int8_t", "int16_t", "int32_t", "int64_t", "boolean", "byte", "String",
];
const SH_KW: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "in", "function",
    "return", "local", "export", "set", "echo", "exit", "readonly", "shift", "source",
];
const SLINT_KW: &[&str] = &[
    "import", "export", "from", "component", "inherits", "property", "in", "out", "in-out", "callback", "function",
    "public", "pure", "if", "for", "struct", "global", "root", "self", "parent", "true", "false", "return", "changed",
    "states", "transitions", "animate",
];
const SLINT_TY: &[&str] = &["int", "float", "string", "bool", "length", "color", "brush", "image", "duration", "percent"];
const SQL_KW: &[&str] = &[
    "select", "from", "where", "insert", "into", "values", "update", "set", "delete", "create", "table", "drop",
    "alter", "join", "left", "right", "inner", "outer", "on", "and", "or", "not", "null", "as", "order", "by", "group",
    "having", "limit", "primary", "key", "foreign", "references", "index", "SELECT", "FROM", "WHERE", "INSERT", "INTO",
    "VALUES", "UPDATE", "SET", "DELETE", "CREATE", "TABLE", "DROP", "JOIN", "ON", "AND", "OR", "NOT", "NULL", "AS",
    "ORDER", "BY", "GROUP", "LIMIT",
];
const NONE: &[&str] = &[];

static RUST: Lang = Lang { line_comment: &["//"], block_comment: Some(("/*", "*/")), quotes: &['"'], multiline: &['"'], keywords: RUST_KW, types: RUST_TY, caps_are_types: true, attr: Some('#'), vars: true };
static GO: Lang = Lang { line_comment: &["//"], block_comment: Some(("/*", "*/")), quotes: &['"', '\'', '\x60'], multiline: &['\x60'], keywords: GO_KW, types: GO_TY, caps_are_types: false, attr: None, vars: true };
static JS: Lang = Lang { line_comment: &["//"], block_comment: Some(("/*", "*/")), quotes: &['"', '\'', '\x60'], multiline: &['\x60'], keywords: JS_KW, types: JS_TY, caps_are_types: true, attr: Some('@'), vars: true };
static PY: Lang = Lang { line_comment: &["#"], block_comment: None, quotes: &['"', '\''], multiline: &[], keywords: PY_KW, types: PY_TY, caps_are_types: true, attr: Some('@'), vars: true };
static C: Lang = Lang { line_comment: &["//"], block_comment: Some(("/*", "*/")), quotes: &['"', '\''], multiline: &[], keywords: C_KW, types: C_TY, caps_are_types: true, attr: Some('#'), vars: true };
static SH: Lang = Lang { line_comment: &["#"], block_comment: None, quotes: &['"', '\''], multiline: &['"', '\''], keywords: SH_KW, types: NONE, caps_are_types: false, attr: None, vars: true };
static CONF: Lang = Lang { line_comment: &["#"], block_comment: None, quotes: &['"', '\''], multiline: &[], keywords: &["true", "false", "null", "yes", "no", "on", "off"], types: NONE, caps_are_types: false, attr: None, vars: true };
static JSON: Lang = Lang { line_comment: &[], block_comment: None, quotes: &['"'], multiline: &[], keywords: &["true", "false", "null"], types: NONE, caps_are_types: false, attr: None, vars: true };
static CSS: Lang = Lang { line_comment: &[], block_comment: Some(("/*", "*/")), quotes: &['"', '\''], multiline: &[], keywords: &["important", "media", "import", "keyframes"], types: NONE, caps_are_types: false, attr: Some('@'), vars: true };
static HTML: Lang = Lang { line_comment: &[], block_comment: Some(("<!--", "-->")), quotes: &['"', '\''], multiline: &[], keywords: NONE, types: NONE, caps_are_types: false, attr: None, vars: true };
static SLINT: Lang = Lang { line_comment: &["//"], block_comment: Some(("/*", "*/")), quotes: &['"'], multiline: &[], keywords: SLINT_KW, types: SLINT_TY, caps_are_types: true, attr: None, vars: true };
static SQL: Lang = Lang { line_comment: &["--"], block_comment: Some(("/*", "*/")), quotes: &['\''], multiline: &[], keywords: SQL_KW, types: NONE, caps_are_types: false, attr: None, vars: true };
static MD: Lang = Lang { line_comment: &[], block_comment: None, quotes: &['\x60'], multiline: &[], keywords: NONE, types: NONE, caps_are_types: false, attr: Some('#'), vars: false };

pub fn lang_for(path: &str) -> Option<&'static Lang> {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    if name == "makefile" || name == "dockerfile" || name.ends_with("rc") && name.starts_with('.') {
        return Some(&SH);
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    Some(match ext {
        "rs" => &RUST,
        "go" => &GO,
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" => &JS,
        "py" | "pyw" => &PY,
        "c" | "h" | "cc" | "cpp" | "hpp" | "cxx" | "java" | "kt" | "kts" | "cs" | "dart" | "swift" | "php" => &C,
        "sh" | "bash" | "zsh" | "fish" => &SH,
        "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "env" | "properties" => &CONF,
        "json" | "jsonc" | "lock" => &JSON,
        "css" | "scss" | "sass" | "less" => &CSS,
        "html" | "htm" | "xml" | "svg" | "vue" => &HTML,
        "slint" => &SLINT,
        "sql" => &SQL,
        "md" | "markdown" => &MD,
        _ => return None,
    })
}

/// Cómo se interpola dentro de una cadena.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Interp {
    No,
    /// f-string de Python: {expr} ({{ es una llave literal).
    Brace,
    /// Plantilla de JS/TS: ${expr}.
    Dollar,
}

/// Estado arrastrado entre líneas.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Normal,
    Block,
    /// Cadena abierta: comilla, triple, interpolación.
    Str(char, bool, Interp),
}

pub struct Run {
    pub line: usize,
    pub col: usize,
    pub text: String,
    pub kind: Kind,
}

fn starts(chars: &[char], i: usize, pat: &str) -> bool {
    let mut k = i;
    for p in pat.chars() {
        if chars.get(k) != Some(&p) {
            return false;
        }
        k += 1;
    }
    true
}

fn is_const(word: &str) -> bool {
    word.chars().count() >= 2
        && word.chars().any(|c| c.is_uppercase())
        && word.chars().all(|c| c.is_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Recorre una cadena desde `i` (ya pasada la comilla de apertura). Devuelve
/// dónde acaba y, si sigue abierta al final de la línea, su estado.
fn scan_str(
    lang: &Lang,
    line: &[char],
    mut i: usize,
    q: char,
    triple: bool,
    interp: Interp,
    out: &mut Vec<(usize, usize, Kind)>,
) -> (usize, Option<State>) {
    let n = line.len();
    let raw = q == '\x60' && std::ptr::eq(lang, &GO);
    let mut seg = i;
    while i < n {
        let c = line[i];
        if c == '\\' && !raw {
            i += 2;
            continue;
        }
        let closes = if triple { starts(line, i, &q.to_string().repeat(3)) } else { c == q };
        if closes {
            i += if triple { 3 } else { 1 };
            out.push((seg, i, Kind::Str));
            return (i, None);
        }
        let open = match interp {
            Interp::Brace if c == '{' => {
                if line.get(i + 1) == Some(&'{') {
                    i += 2;
                    continue;
                }
                Some(1)
            }
            Interp::Dollar if c == '$' && line.get(i + 1) == Some(&'{') => Some(2),
            _ => None,
        };
        if let Some(w) = open {
            // Busca la llave que cierra (en esta línea).
            let mut depth = 0;
            let mut close = None;
            for (k, &ch) in line.iter().enumerate().skip(i + w) {
                match ch {
                    '{' => depth += 1,
                    '}' if depth == 0 => {
                        close = Some(k);
                        break;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            if let Some(k) = close {
                out.push((seg, i, Kind::Str));
                out.push((i, i + w, Kind::Interp));
                let mut inner = Vec::new();
                line_tokens(lang, &line[i + w..k], State::Normal, &mut inner);
                out.extend(inner.into_iter().map(|(a, b, kd)| (a + i + w, b + i + w, kd)));
                out.push((k, k + 1, Kind::Interp));
                i = k + 1;
                seg = i;
                continue;
            }
        }
        i += 1;
    }
    let n2 = n.min(i);
    out.push((seg, n2, Kind::Str));
    let open = triple || lang.multiline.contains(&q);
    (n2, open.then_some(State::Str(q, triple, interp)))
}

/// Cadena que empieza en `start` (prefijo incluido) con la comilla en `qpos`.
fn string_at(
    lang: &Lang,
    line: &[char],
    start: usize,
    qpos: usize,
    interp: Interp,
    out: &mut Vec<(usize, usize, Kind)>,
) -> (usize, Option<State>) {
    let q = line[qpos];
    let triple = std::ptr::eq(lang, &PY) && starts(line, qpos, &q.to_string().repeat(3));
    let mut toks = vec![];
    let (end, open) = scan_str(lang, line, qpos + if triple { 3 } else { 1 }, q, triple, interp, &mut toks);
    if let Some(first) = toks.first_mut() {
        first.0 = start; // la comilla (y el prefijo) forman parte del primer tramo
    }
    out.extend(toks);
    (end, open)
}

/// Tokeniza una línea; devuelve el estado con el que acaba.
fn line_tokens(lang: &Lang, line: &[char], st: State, out: &mut Vec<(usize, usize, Kind)>) -> State {
    let n = line.len();
    let mut i = 0;
    match st {
        State::Block => {
            let end = lang.block_comment.map(|b| b.1).unwrap_or("*/");
            while i < n && !starts(line, i, end) {
                i += 1;
            }
            if i >= n {
                out.push((0, n, Kind::Comment));
                return State::Block;
            }
            i += end.chars().count();
            out.push((0, i, Kind::Comment));
        }
        State::Str(q, triple, interp) => {
            let (end, open) = scan_str(lang, line, 0, q, triple, interp, out);
            if let Some(s) = open {
                return s;
            }
            i = end;
        }
        State::Normal => {}
    }
    let is_py = std::ptr::eq(lang, &PY);
    while i < n {
        let start = i;
        let c = line[i];
        if lang.line_comment.iter().any(|p| starts(line, i, p)) {
            out.push((i, n, Kind::Comment));
            return State::Normal;
        }
        if let Some((open, close)) = lang.block_comment {
            if starts(line, i, open) {
                let mut j = i + open.chars().count();
                while j < n && !starts(line, j, close) {
                    j += 1;
                }
                if j >= n {
                    out.push((i, n, Kind::Comment));
                    return State::Block;
                }
                j += close.chars().count();
                out.push((i, j, Kind::Comment));
                i = j;
                continue;
            }
        }
        if lang.quotes.contains(&c) {
            // Comilla simple en Rust: lifetime ('a) salvo que sea un carácter ('x').
            if c == '\'' && std::ptr::eq(lang, &RUST) && !(i + 2 < n && (line[i + 2] == '\'' || line[i + 1] == '\\')) {
                i += 1;
                continue;
            }
            let interp = if c == '\x60' && std::ptr::eq(lang, &JS) {
                Interp::Dollar
            } else if c == '"' && std::ptr::eq(lang, &RUST) {
                Interp::Brace // format!("{x}")
            } else {
                Interp::No
            };
            let (end, open) = string_at(lang, line, i, i, interp, out);
            if let Some(s) = open {
                return s;
            }
            i = end;
            continue;
        }
        if let Some(a) = lang.attr {
            if c == a {
                // Rust: #[...] / #![...]; Python/JS: @decorador; C: #include; Markdown: # título
                if std::ptr::eq(lang, &MD) {
                    if line[..i].iter().all(|c| c.is_whitespace()) {
                        out.push((i, n, Kind::Keyword));
                        return State::Normal;
                    }
                } else {
                    let mut j = i + 1;
                    if j < n && line[j] == '!' {
                        j += 1;
                    }
                    if j < n && line[j] == '[' {
                        // #[...] completo, con corchetes anidados
                        let mut depth = 0;
                        while j < n {
                            match line[j] {
                                '[' => depth += 1,
                                ']' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        j += 1;
                                        break;
                                    }
                                }
                                _ => {}
                            }
                            j += 1;
                        }
                    } else {
                        while j < n && (line[j].is_alphanumeric() || line[j] == '_' || line[j] == '.') {
                            j += 1;
                        }
                    }
                    out.push((i, j, Kind::Macro));
                    i = j;
                    continue;
                }
            }
        }
        if c.is_ascii_digit() {
            while i < n && (line[i].is_ascii_alphanumeric() || line[i] == '.' || line[i] == '_') {
                i += 1;
            }
            out.push((start, i, Kind::Number));
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            while i < n && (line[i].is_alphanumeric() || line[i] == '_' || (std::ptr::eq(lang, &SLINT) && line[i] == '-')) {
                i += 1;
            }
            let word: String = line[start..i].iter().collect();
            // Prefijos de cadena de Python: f"…", rb'…', f"""…"""
            if is_py && i < n && (line[i] == '"' || line[i] == '\'') && word.len() <= 2 && word.chars().all(|c| "fFrRbBuU".contains(c)) {
                let interp = if word.contains(['f', 'F']) { Interp::Brace } else { Interp::No };
                let (end, open) = string_at(lang, line, start, i, interp, out);
                if let Some(s) = open {
                    return s;
                }
                i = end;
                continue;
            }
            let next = line[i..].iter().find(|c| !c.is_whitespace()).copied();
            let kind = if lang.keywords.contains(&word.as_str()) {
                Kind::Keyword
            } else if lang.types.contains(&word.as_str()) {
                Kind::Type
            } else if i < n && line[i] == '!' && std::ptr::eq(lang, &RUST) {
                i += 1;
                Kind::Macro
            } else if next == Some('(') {
                Kind::Func
            } else if is_const(&word) {
                Kind::Const
            } else if lang.caps_are_types && c.is_uppercase() {
                Kind::Type
            } else if lang.vars {
                Kind::Var
            } else {
                Kind::Text
            };
            if kind != Kind::Text {
                out.push((start, i, kind));
            }
            continue;
        }
        i += 1;
    }
    State::Normal
}

/// Tramos de la capa base por línea, en bytes relativos al inicio de la línea.
pub struct LineSpans {
    pub line: usize,
    /// Byte del documento donde empieza la línea.
    pub start: usize,
    pub text_len: usize,
    pub spans: Vec<(usize, usize, Kind)>,
}

/// Cada cuántas líneas se guarda el estado del resaltador (ver `StateCache`).
const CHECK: usize = 256;

/// Estado del resaltador al empezar las líneas 0, CHECK, 2·CHECK… de un documento: así las
/// líneas visibles sólo obligan a tokenizar desde el punto guardado anterior, no desde el
/// principio del archivo en cada tecla. Tras una edición, `invalidate_from`.
#[derive(Default, Clone, Debug)]
pub struct StateCache {
    /// Lenguaje con el que se calcularon (dirección del Lang; 0 = ninguno).
    lang: usize,
    /// (byte donde empieza la línea k·CHECK, estado al empezarla).
    marks: Vec<(usize, State)>,
}

impl StateCache {
    /// El texto cambió a partir del byte `at`: los estados de las líneas que empiezan
    /// después ya no valen (los de antes dependen sólo del texto anterior).
    pub fn invalidate_from(&mut self, at: usize) {
        let keep = self.marks.partition_point(|m| m.0 <= at);
        self.marks.truncate(keep);
    }

    /// Texto nuevo entero.
    pub fn clear(&mut self) {
        self.marks.clear();
    }
}

/// Capa base para las líneas [first, first+count) de `text` (tal cual, con tabs).
#[cfg_attr(not(test), allow(dead_code))]
pub fn line_spans(text: &str, lang: Option<&Lang>, first: usize, count: usize) -> Vec<LineSpans> {
    line_spans_cached(text, lang, first, count, &mut StateCache::default())
}

/// `line_spans` empezando por el estado guardado más cercano (y guardando los que pase).
pub fn line_spans_cached(text: &str, lang: Option<&Lang>, first: usize, count: usize, cache: &mut StateCache) -> Vec<LineSpans> {
    let id = lang.map_or(0, |l| l as *const Lang as usize);
    if cache.lang != id {
        cache.lang = id;
        cache.marks.clear();
    }
    if cache.marks.is_empty() {
        cache.marks.push((0, State::Normal));
    }
    let mut k = (first / CHECK).min(cache.marks.len() - 1);
    // Un punto guardado que ya no cae al principio de una línea (texto cambiado sin avisar):
    // se vuelve a empezar desde arriba.
    let ok = |s: usize| s == 0 || (s <= text.len() && text.as_bytes()[s - 1] == b'\n');
    if !ok(cache.marks[k].0) {
        cache.marks.truncate(1);
        k = 0;
    }
    let (mut start, mut st) = cache.marks[k];
    let mut out = Vec::new();
    for (j, line) in text[start..].split('\n').enumerate() {
        let n = k * CHECK + j;
        if n >= first + count {
            break;
        }
        if n % CHECK == 0 && n / CHECK == cache.marks.len() {
            cache.marks.push((start, st));
        }
        let line_start = start;
        start += line.len() + 1;
        let chars: Vec<char> = line.chars().collect();
        let mut toks = Vec::new();
        if let Some(lang) = lang {
            st = if chars.len() > 4000 { State::Normal } else { line_tokens(lang, &chars, st, &mut toks) };
        }
        if n < first {
            continue;
        }
        // índices de carácter → bytes
        let mut byte_at = Vec::with_capacity(chars.len() + 1);
        let mut b = 0;
        for c in &chars {
            byte_at.push(b);
            b += c.len_utf8();
        }
        byte_at.push(b);
        let spans = toks
            .into_iter()
            .filter(|(a, e, _)| a < e)
            .map(|(a, e, k)| (byte_at[a.min(chars.len())], byte_at[e.min(chars.len())], k))
            .collect();
        out.push(LineSpans { line: n, start: line_start, text_len: line.len(), spans });
    }
    out
}

pub fn narrow(c: char) -> bool {
    let u = c as u32;
    u < 0x0500 || (0x1E00..0x2000).contains(&u) || (0x2010..0x2070).contains(&u)
}

/// Tramos coloreados de las líneas [first, first+count) de la vista.
/// Lo que no es token sale como Kind::Text, así se dibuja todo el texto.
#[cfg_attr(not(test), allow(dead_code))]
pub fn highlight(view: &str, lang: Option<&Lang>, first: usize, count: usize) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut st = State::Normal;
    for (n, line) in view.split('\n').enumerate() {
        if n >= first + count {
            break;
        }
        let chars: Vec<char> = line.chars().collect();
        let mut toks = Vec::new();
        if let Some(lang) = lang {
            // Las líneas enormes (minificados) no se tokenizan: se dibujan tal cual.
            st = if chars.len() > 4000 { State::Normal } else { line_tokens(lang, &chars, st, &mut toks) };
        }
        // Los tramos se colocan por columna × ancho de carácter: con caracteres
        // anchos (CJK, emoji) eso no cuadra, y la línea se dibuja entera.
        if !chars.iter().all(|&c| narrow(c)) {
            toks.clear();
        }
        if n < first {
            continue;
        }
        let mut col = 0;
        let push = |a: usize, b: usize, kind: Kind, runs: &mut Vec<Run>| {
            if b > a {
                let text: String = chars[a..b].iter().collect();
                if !text.trim().is_empty() {
                    runs.push(Run { line: n, col: a, text, kind });
                }
            }
        };
        for (a, b, kind) in toks {
            let b = b.min(chars.len());
            if a < col || a >= b {
                continue;
            }
            push(col, a, Kind::Text, &mut runs);
            push(a, b, kind, &mut runs);
            col = b;
        }
        push(col, chars.len(), Kind::Text, &mut runs);
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str, path: &str) -> Vec<(String, Kind)> {
        highlight(src, lang_for(path), 0, 100).into_iter().filter(|r| r.kind != Kind::Text).map(|r| (r.text, r.kind)).collect()
    }

    #[test]
    fn rust_basico() {
        let k = kinds("#[derive(Debug)]\nfn main() { let s: String = \"hola\"; // fin\n}\nconst MAX_N: u32 = 3;", "a.rs");
        assert!(k.contains(&("#[derive(Debug)]".into(), Kind::Macro)), "{k:?}");
        assert!(k.contains(&("fn".into(), Kind::Keyword)));
        assert!(k.contains(&("main".into(), Kind::Func)));
        assert!(k.contains(&("s".into(), Kind::Var)));
        assert!(k.contains(&("String".into(), Kind::Type)));
        assert!(k.contains(&("MAX_N".into(), Kind::Const)));
        assert!(k.contains(&("\"hola\"".into(), Kind::Str)));
        assert!(k.contains(&("// fin".into(), Kind::Comment)));
        let k = kinds("println!(\"leído {ruta}: {}\", n);", "a.rs");
        assert!(k.contains(&("ruta".into(), Kind::Var)), "{k:?}");
        assert!(k.contains(&("{".into(), Kind::Interp)));
    }

    #[test]
    fn f_strings_y_plantillas() {
        let k = kinds("print(f\"hola {nombre.upper()}!\")", "a.py");
        assert!(k.contains(&("f\"hola ".into(), Kind::Str)), "{k:?}");
        assert!(k.contains(&("{".into(), Kind::Interp)));
        assert!(k.contains(&("nombre".into(), Kind::Var)));
        assert!(k.contains(&("upper".into(), Kind::Func)));
        assert!(k.contains(&("!\"".into(), Kind::Str)));
        // {{ es literal
        let k = kinds("x = f\"{{literal}}\"", "a.py");
        assert!(!k.iter().any(|(_, kd)| *kd == Kind::Interp));
        let k = kinds("const s = \x60a \x24{b + 1} c\x60;", "a.ts");
        assert!(k.contains(&("\x24{".into(), Kind::Interp)), "{k:?}");
        assert!(k.contains(&("b".into(), Kind::Var)));
        // Docstring de varias líneas
        let r = highlight("\"\"\"uno\ndos\"\"\"\nx = 1", lang_for("a.py"), 1, 2);
        assert_eq!((r[0].text.as_str(), r[0].kind), ("dos\"\"\"", Kind::Str));
    }

    #[test]
    fn bloques_y_cadenas_multilinea() {
        let src = "a /* uno\ndos */ b\nx := \x60raw\nsigue\x60 + 1";
        let k = kinds(src, "a.go");
        assert!(k.contains(&("/* uno".into(), Kind::Comment)));
        assert!(k.contains(&("dos */".into(), Kind::Comment)));
        assert!(k.contains(&("sigue\x60".into(), Kind::Str)));
        assert!(k.contains(&("1".into(), Kind::Number)));
        // Pedir sólo la línea 1 arrastra el estado del comentario abierto en la 0
        let r = highlight(src, lang_for("a.go"), 1, 1);
        assert_eq!((r[0].text.as_str(), r[0].kind), ("dos */", Kind::Comment));
    }

    #[test]
    fn todo_el_texto_se_dibuja() {
        let src = "let x = 1;";
        let joined: String = highlight(src, lang_for("a.rs"), 0, 1).iter().map(|r| r.text.clone()).collect::<Vec<_>>().join("|");
        assert_eq!(joined, "let|x| = |1|;");
        assert!(lang_for("LEEME.txt").is_none());
        assert_eq!(highlight("texto plano", None, 0, 1)[0].text, "texto plano");
        // Con caracteres anchos la línea sale entera, sin trocear
        let r = highlight("let 名前 = 1;", lang_for("a.rs"), 0, 1);
        assert_eq!((r.len(), r[0].kind), (1, Kind::Text));
    }
}
