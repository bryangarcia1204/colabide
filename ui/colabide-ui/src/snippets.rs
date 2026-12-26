//! Fragmentos (snippets) de las extensiones de VS Code: se ofrecen en el autocompletado del
//! editor para su lenguaje y se expanden al aceptarlos ($1, ${1:texto}, ${1|a,b|}, $0, variables
//! como $TM_FILENAME). El cursor queda en el primer marcador (con su texto seleccionado).

use std::cell::RefCell;

use serde_json::{Value, json};

use crate::MainWindow;
use crate::editor::ED;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snip {
    pub ext: String,
    /// Id de lenguaje de VS Code; vacío = vale para todos.
    pub language: String,
    pub name: String,
    pub prefix: String,
    pub body: String,
    pub description: String,
}

impl Snip {
    pub fn from_json(v: &Value) -> Snip {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        Snip { ext: s("ext"), language: s("language"), name: s("name"), prefix: s("prefix"), body: s("body"), description: s("description") }
    }
}

thread_local! {
    static SNIPS: RefCell<Vec<Snip>> = const { RefCell::new(Vec::new()) };
}

pub fn set(list: Vec<Snip>) {
    SNIPS.with(|s| *s.borrow_mut() = list);
}

/// Cuántos hay de una extensión (para su ficha).
pub fn count_for(ext: &str) -> (usize, Vec<String>) {
    SNIPS.with(|s| {
        let s = s.borrow();
        let mine: Vec<&Snip> = s.iter().filter(|x| x.ext.eq_ignore_ascii_case(ext)).collect();
        let mut langs: Vec<String> = mine.iter().map(|x| if x.language.is_empty() { "todos".to_string() } else { x.language.clone() }).collect();
        langs.sort();
        langs.dedup();
        (mine.len(), langs)
    })
}

#[cfg(feature = "pruebas")]
pub fn count() -> usize {
    SNIPS.with(|s| s.borrow().len())
}

/// ¿Hay fragmentos para el lenguaje de este archivo? (para abrir el completado al escribir)
pub fn has_for(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let lang = crate::contrib::lang_id(path);
    SNIPS.with(|s| s.borrow().iter().any(|x| x.language == lang || x.language.is_empty()))
}

/// Lo que se sustituye en las variables del fragmento.
#[derive(Default)]
pub struct Vars<'a> {
    pub filename: &'a str,
    pub filepath: &'a str,
    pub directory: &'a str,
    pub relative: &'a str,
    /// Sangría de la línea donde se inserta (se repite tras cada salto de línea).
    pub indent: &'a str,
    /// Segundos desde 1970 (para CURRENT_YEAR y compañía, en UTC).
    pub now: u64,
}

#[derive(Debug, PartialEq)]
pub struct Expanded {
    pub text: String,
    /// Byte (dentro de text) donde queda el cursor.
    pub cursor: usize,
    /// Bytes seleccionados desde el cursor (el texto del marcador).
    pub sel_len: usize,
}

/// Expande el cuerpo de un fragmento.
pub fn expand(body: &str, v: &Vars) -> Expanded {
    let chars: Vec<char> = body.chars().filter(|c| *c != '\r').collect();
    let mut out = String::with_capacity(body.len());
    let mut stops: Vec<(u32, usize, usize)> = Vec::new();
    let mut i = 0;
    parse(&chars, &mut i, &mut out, &mut stops, v, false);
    let first = stops.iter().filter(|s| s.0 >= 1).min_by_key(|s| s.0).or_else(|| stops.iter().find(|s| s.0 == 0)).copied();
    let (cursor, sel_len) = first.map(|s| (s.1, s.2)).unwrap_or((out.len(), 0));
    Expanded { text: out, cursor, sel_len }
}

fn read_num(c: &[char], i: &mut usize) -> u32 {
    let mut n: u32 = 0;
    while let Some(d) = c.get(*i).and_then(|d| d.to_digit(10)) {
        n = n.saturating_mul(10).saturating_add(d);
        *i += 1;
    }
    n
}

fn read_name(c: &[char], i: &mut usize) -> String {
    let mut s = String::new();
    while let Some(&ch) = c.get(*i) {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            s.push(ch);
            *i += 1;
        } else {
            break;
        }
    }
    s
}

/// Salta hasta la } que cierra (transformaciones ${VAR/regex/…/} que no se aplican).
fn skip_to_close(c: &[char], i: &mut usize) {
    let mut depth = 1;
    while let Some(&ch) = c.get(*i) {
        *i += 1;
        match ch {
            '\\' => *i += 1,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
            _ => {}
        }
    }
}

fn parse(c: &[char], i: &mut usize, out: &mut String, stops: &mut Vec<(u32, usize, usize)>, v: &Vars, nested: bool) {
    while let Some(&ch) = c.get(*i) {
        if nested && ch == '}' {
            return; // lo consume quien abrió
        }
        if ch == '\\' && matches!(c.get(*i + 1), Some('$' | '}' | '\\')) {
            out.push(c[*i + 1]);
            *i += 2;
            continue;
        }
        if ch == '\n' {
            out.push('\n');
            out.push_str(v.indent);
            *i += 1;
            continue;
        }
        if ch != '$' {
            out.push(ch);
            *i += 1;
            continue;
        }
        match c.get(*i + 1).copied() {
            Some(d) if d.is_ascii_digit() => {
                *i += 1;
                let n = read_num(c, i);
                stops.push((n, out.len(), 0));
            }
            Some('{') => {
                let save = *i;
                *i += 2;
                match c.get(*i).copied() {
                    Some(d) if d.is_ascii_digit() => {
                        let n = read_num(c, i);
                        match c.get(*i).copied() {
                            Some('}') => {
                                *i += 1;
                                stops.push((n, out.len(), 0));
                            }
                            Some(':') => {
                                *i += 1;
                                let start = out.len();
                                parse(c, i, out, stops, v, true);
                                if c.get(*i) == Some(&'}') {
                                    *i += 1;
                                }
                                stops.push((n, start, out.len() - start));
                            }
                            Some('|') => {
                                // Elección: se pone la primera opción.
                                *i += 1;
                                let mut first = String::new();
                                let mut in_first = true;
                                while let Some(&x) = c.get(*i) {
                                    if x == '|' && c.get(*i + 1) == Some(&'}') {
                                        *i += 2;
                                        break;
                                    }
                                    if x == '\\' && *i + 1 < c.len() {
                                        if in_first {
                                            first.push(c[*i + 1]);
                                        }
                                        *i += 2;
                                        continue;
                                    }
                                    if x == ',' {
                                        in_first = false;
                                    } else if in_first {
                                        first.push(x);
                                    }
                                    *i += 1;
                                }
                                let start = out.len();
                                out.push_str(&first);
                                stops.push((n, start, first.len()));
                            }
                            _ => {
                                *i = save + 1;
                                out.push('$');
                            }
                        }
                    }
                    Some(a) if a.is_ascii_alphabetic() || a == '_' => {
                        let name = read_name(c, i);
                        match c.get(*i).copied() {
                            Some('}') => {
                                *i += 1;
                                push_var(out, &name, None, v);
                            }
                            Some(':') => {
                                *i += 1;
                                let mut def = String::new();
                                parse(c, i, &mut def, &mut Vec::new(), v, true);
                                if c.get(*i) == Some(&'}') {
                                    *i += 1;
                                }
                                push_var(out, &name, Some(def), v);
                            }
                            _ => {
                                skip_to_close(c, i);
                                push_var(out, &name, None, v);
                            }
                        }
                    }
                    _ => {
                        *i = save + 1;
                        out.push('$');
                    }
                }
            }
            Some(a) if a.is_ascii_alphabetic() || a == '_' => {
                *i += 1;
                let name = read_name(c, i);
                push_var(out, &name, None, v);
            }
            _ => {
                out.push('$');
                *i += 1;
            }
        }
    }
}

/// (año, mes, día, hora, minuto, segundo) en UTC de unos segundos desde 1970.
fn civil(secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Algoritmo de Howard Hinnant (civil_from_days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

fn push_var(out: &mut String, name: &str, default: Option<String>, v: &Vars) {
    let (y, mo, d, h, mi, s) = civil(v.now);
    let val: Option<String> = match name {
        "TM_FILENAME" => Some(v.filename.to_string()),
        "TM_FILENAME_BASE" => Some(v.filename.rsplit_once('.').map(|(b, _)| b).unwrap_or(v.filename).to_string()),
        "TM_FILEPATH" => Some(v.filepath.to_string()),
        "TM_DIRECTORY" => Some(v.directory.to_string()),
        "RELATIVE_FILEPATH" => Some(v.relative.to_string()),
        "CURRENT_YEAR" => Some(y.to_string()),
        "CURRENT_YEAR_SHORT" => Some(format!("{:02}", y.rem_euclid(100))),
        "CURRENT_MONTH" => Some(format!("{mo:02}")),
        "CURRENT_DATE" => Some(format!("{d:02}")),
        "CURRENT_HOUR" => Some(format!("{h:02}")),
        "CURRENT_MINUTE" => Some(format!("{mi:02}")),
        "CURRENT_SECOND" => Some(format!("{s:02}")),
        "CURRENT_SECONDS_UNIX" => Some(v.now.to_string()),
        // Conocidas pero sin valor aquí: se queda el texto por defecto (o nada).
        "TM_SELECTED_TEXT" | "TM_CURRENT_LINE" | "TM_CURRENT_WORD" | "CLIPBOARD" | "TM_LINE_INDEX" | "TM_LINE_NUMBER" | "WORKSPACE_NAME"
        | "WORKSPACE_FOLDER" => Some(String::new()),
        _ => None,
    };
    match (val, default) {
        (Some(x), _) if !x.is_empty() => out.push_str(&x),
        (Some(_), Some(d)) => out.push_str(&d),
        (Some(_), None) => {}
        // Desconocida: VS Code pone su nombre (o el texto por defecto si lo hay).
        (None, Some(d)) => out.push_str(&d),
        (None, None) => out.push_str(name),
    }
}

/// Sangría (espacios y tabuladores) de la línea de caret, hasta caret.
pub fn line_indent(text: &str, caret: usize) -> String {
    let mut caret = caret.min(text.len());
    while !text.is_char_boundary(caret) {
        caret -= 1;
    }
    let start = text[..caret].rfind('\n').map(|i| i + 1).unwrap_or(0);
    text[start..caret].chars().take_while(|c| *c == ' ' || *c == '\t').collect()
}

/// Fragmentos para el lenguaje de path como elementos de completado (ya expandidos aquí, donde
/// se sabe la sangría y el nombre del archivo; lsp::accept pone el cursor con «cursor»/«sel_len»).
pub fn items(ui: &MainWindow, path: &str) -> Vec<Value> {
    if path.is_empty() {
        return Vec::new();
    }
    let lang = crate::contrib::lang_id(path);
    let list: Vec<Snip> = SNIPS.with(|s| s.borrow().iter().filter(|x| x.language == lang || x.language.is_empty()).cloned().collect());
    if list.is_empty() {
        return Vec::new();
    }
    let caret = crate::caret_doc(ui);
    let indent = ED.with(|e| line_indent(&e.borrow().text, caret));
    let folder = ui.get_project_folder().to_string();
    let abs = if path.starts_with('/') || folder.is_empty() { path.to_string() } else { format!("{folder}/{path}") };
    let filename = abs.rsplit('/').next().unwrap_or(&abs).to_string();
    let directory = abs.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let vars = Vars { filename: &filename, filepath: &abs, directory: &directory, relative: path, indent: &indent, now };
    list.iter()
        .map(|s| {
            let e = expand(&s.body, &vars);
            let detail = if s.description.is_empty() { s.name.clone() } else { s.description.clone() };
            json!({ "label": s.prefix, "filter": s.prefix, "detail": detail, "kind": "snippet",
                    "insert": e.text, "cursor": e.cursor, "sel_len": e.sel_len })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(body: &str) -> Expanded {
        expand(body, &Vars { filename: "main.rs", filepath: "/p/src/main.rs", directory: "/p/src", relative: "src/main.rs", indent: "", now: 0 })
    }

    #[test]
    fn marcadores_basicos() {
        let e = ex("for ${1:x} in ${2:lista} {\n\t$0\n}");
        assert_eq!(e.text, "for x in lista {\n\t\n}");
        assert_eq!((e.cursor, e.sel_len), (4, 1), "el cursor en $1 con su texto seleccionado");
        let e = ex("fn $2() {$1}$0");
        assert_eq!(e.text, "fn () {}");
        assert_eq!((e.cursor, e.sel_len), (7, 0), "$1 gana a $2 aunque vaya después");
        let e = ex("solo $0 fin");
        assert_eq!((e.text.as_str(), e.cursor), ("solo  fin", 5));
        let e = ex("sin marcadores");
        assert_eq!(e.cursor, e.text.len(), "sin marcadores: al final");
    }

    #[test]
    fn anidados_elecciones_y_escapes() {
        let e = ex("${1:foo ${2:bar}} ${3|uno,dos|}");
        assert_eq!(e.text, "foo bar uno");
        assert_eq!((e.cursor, e.sel_len), (0, 7));
        assert_eq!(ex("precio: \\$5 y $ suelto").text, "precio: $5 y $ suelto");
        assert_eq!(ex("llave \\} ok").text, "llave } ok");
        assert_eq!(ex("${1:a\\}b}").text, "a}b");
    }

    #[test]
    fn variables() {
        assert_eq!(ex("// $TM_FILENAME").text, "// main.rs");
        assert_eq!(ex("mod ${TM_FILENAME_BASE};").text, "mod main;");
        assert_eq!(ex("${TM_SELECTED_TEXT:nada}").text, "nada");
        assert_eq!(ex("$DESCONOCIDA").text, "DESCONOCIDA");
        assert_eq!(ex("${TM_FILENAME/(.*)/${1:/upcase}/}").text, "main.rs", "la transformación se ignora");
        assert_eq!(ex("$CURRENT_YEAR-$CURRENT_MONTH-$CURRENT_DATE").text, "1970-01-01");
        let e = expand("$CURRENT_YEAR", &Vars { now: 1_767_225_600, ..Default::default() }); // 2026-01-01
        assert_eq!(e.text, "2026");
    }

    #[test]
    fn sangria_y_lineas() {
        let v = Vars { indent: "    ", ..Default::default() };
        let e = expand("if ${1:c} {\n\t$0\n}", &v);
        assert_eq!(e.text, "if c {\n    \t\n    }");
        assert_eq!(line_indent("a\n    b", 7), "    ");
        assert_eq!(line_indent("\tx", 2), "\t");
        assert_eq!(line_indent("", 0), "");
        assert_eq!(expand("a\r\nb", &Vars::default()).text, "a\nb");
    }

    #[test]
    fn desde_json() {
        let s = Snip::from_json(&json!({"ext": "a.b", "language": "markdown", "name": "T", "prefix": "tbl", "body": "|$1|", "description": "tabla"}));
        assert_eq!(s.prefix, "tbl");
        assert_eq!(s.language, "markdown");
    }
}
