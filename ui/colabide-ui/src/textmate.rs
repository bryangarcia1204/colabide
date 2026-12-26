//! Gramáticas TextMate (`.tmLanguage.json`) para lenguajes sin gramática Tree-sitter:
//! las de las extensiones de VS Code ya instaladas (VS Code, VSCodium, Cursor…) y las que
//! traigan las extensiones de ColabIDE (`[[textmate]]`). Motor propio sobre fancy-regex
//! (Rust puro, sin oniguruma en C).
//!
//! Rendimiento: las expresiones se compilan al primer uso; el estado al final de cada línea
//! se guarda con un hash de la línea, así que al escribir sólo se vuelve a tokenizar desde la
//! línea cambiada hasta la última visible.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use fancy_regex::Regex;
use serde_json::Value;

use crate::highlight::{Kind, LineSpans};

const MAX_LINE: usize = 4000;

// ---------------- reglas ----------------

#[derive(Default)]
struct Capture {
    name: Option<String>,
}

#[derive(Default)]
struct Rule {
    name: Option<String>,
    content_name: Option<String>,
    match_src: Option<String>,
    begin_src: Option<String>,
    end_src: Option<String>,
    while_src: Option<String>,
    captures: HashMap<usize, Capture>,
    begin_captures: HashMap<usize, Capture>,
    end_captures: HashMap<usize, Capture>,
    patterns: Vec<usize>,
    include: Option<String>,
    /// Grammar a la que pertenece (para resolver "#repo" y "$self").
    grammar: usize,
    repo: Rc<HashMap<String, usize>>,
    apply_end_last: bool,
}

struct GrammarDef {
    scope: String,
    root: usize,
}

#[derive(Default)]
struct Registry {
    rules: Vec<Rule>,
    grammars: Vec<GrammarDef>,
    /// scopeName → índice en grammars (cargadas).
    by_scope: HashMap<String, usize>,
    /// Expresiones compiladas (None = no compila con fancy-regex: se ignora la regla).
    /// Las de las reglas, por (regla, 0 = match/begin | 1 = end, \G aquí); las de "end" con
    /// \1… (dependen del begin), por texto.
    rule_regex: HashMap<(usize, u8, bool), Option<Rc<Regex>>>,
    regex: HashMap<String, Option<Rc<Regex>>>,
    /// Patrones ya aplanados (includes resueltos) de cada regla.
    flat: HashMap<usize, Rc<Vec<usize>>>,
    /// Dónde está cada gramática conocida: scope → (archivo o JSON en línea).
    sources: HashMap<String, Source>,
    /// extensión (".lua") o nombre de archivo ("Makefile") → scope.
    by_ext: HashMap<String, String>,
    scanned: bool,
    failed_regex: usize,
}

#[derive(Clone)]
#[cfg_attr(not(test), allow(dead_code))]
enum Source {
    File(PathBuf),
    Inline(Rc<String>),
}

fn caps(v: &Value) -> HashMap<usize, Capture> {
    let mut out = HashMap::new();
    for (k, c) in v.as_object().into_iter().flatten() {
        if let Ok(i) = k.parse::<usize>() {
            out.insert(i, Capture { name: c["name"].as_str().map(str::to_string) });
        }
    }
    out
}

impl Registry {
    fn add_rule(&mut self, v: &Value, grammar: usize, repo: &Rc<HashMap<String, usize>>) -> usize {
        let id = self.rules.len();
        self.rules.push(Rule::default());
        // Repositorio propio de la regla (poco usado): se suma al heredado.
        let repo = if let Some(r) = v["repository"].as_object() {
            let mut m: HashMap<String, usize> = (**repo).clone();
            let mut pending = Vec::new();
            for (k, rv) in r {
                let rid = self.rules.len();
                self.rules.push(Rule::default());
                m.insert(k.clone(), rid);
                pending.push((rid, rv.clone()));
            }
            let m = Rc::new(m);
            for (rid, rv) in pending {
                self.fill_rule(rid, &rv, grammar, &m);
            }
            m
        } else {
            repo.clone()
        };
        self.fill_rule(id, v, grammar, &repo);
        id
    }

    fn fill_rule(&mut self, id: usize, v: &Value, grammar: usize, repo: &Rc<HashMap<String, usize>>) {
        let s = |k: &str| v[k].as_str().map(str::to_string);
        let patterns: Vec<usize> =
            v["patterns"].as_array().cloned().unwrap_or_default().iter().map(|p| self.add_rule(p, grammar, repo)).collect();
        let mut r = Rule {
            name: s("name"),
            content_name: s("contentName"),
            match_src: s("match"),
            begin_src: s("begin"),
            end_src: s("end"),
            while_src: s("while"),
            captures: caps(&v["captures"]),
            begin_captures: caps(&v["beginCaptures"]),
            end_captures: caps(&v["endCaptures"]),
            patterns,
            include: s("include"),
            grammar,
            repo: repo.clone(),
            apply_end_last: v["applyEndPatternLast"].as_bool().unwrap_or(false) || v["applyEndPatternLast"].as_i64() == Some(1),
        };
        if r.begin_captures.is_empty() && r.begin_src.is_some() {
            r.begin_captures = caps(&v["captures"]);
        }
        if r.end_captures.is_empty() && r.end_src.is_some() {
            r.end_captures = caps(&v["captures"]);
        }
        self.rules[id] = r;
    }

    fn load_grammar(&mut self, json: &Value) -> Option<usize> {
        let scope = json["scopeName"].as_str()?.to_string();
        if let Some(&g) = self.by_scope.get(&scope) {
            return Some(g);
        }
        let gi = self.grammars.len();
        self.grammars.push(GrammarDef { scope: scope.clone(), root: 0 });
        self.by_scope.insert(scope, gi);
        let mut repo_ids = HashMap::new();
        let mut pending = Vec::new();
        for (k, rv) in json["repository"].as_object().into_iter().flatten() {
            let rid = self.rules.len();
            self.rules.push(Rule::default());
            repo_ids.insert(k.clone(), rid);
            pending.push((rid, rv.clone()));
        }
        let repo = Rc::new(repo_ids);
        for (rid, rv) in pending {
            self.fill_rule(rid, &rv, gi, &repo);
        }
        let root = self.rules.len();
        self.rules.push(Rule::default());
        let mut top = serde_json::Map::new();
        top.insert("patterns".into(), json["patterns"].clone());
        self.fill_rule(root, &Value::Object(top), gi, &repo);
        self.grammars[gi].root = root;
        Some(gi)
    }

    fn grammar_for_scope(&mut self, scope: &str) -> Option<usize> {
        if let Some(&g) = self.by_scope.get(scope) {
            return Some(g);
        }
        let src = self.sources.get(scope)?.clone();
        let text = match src {
            Source::File(p) => std::fs::read_to_string(p).ok()?,
            Source::Inline(t) => (*t).clone(),
        };
        let json: Value = serde_json::from_str(&text).ok()?;
        self.load_grammar(&json)
    }

    /// Patrones de una regla con los includes resueltos (sin repetir y sin bucles).
    fn flatten(&mut self, id: usize) -> Rc<Vec<usize>> {
        if let Some(f) = self.flat.get(&id) {
            return f.clone();
        }
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let pats = self.rules[id].patterns.clone();
        for p in pats {
            self.collect(p, &mut out, &mut seen, 0);
        }
        let rc = Rc::new(out);
        self.flat.insert(id, rc.clone());
        rc
    }

    fn collect(&mut self, id: usize, out: &mut Vec<usize>, seen: &mut std::collections::HashSet<usize>, depth: usize) {
        if depth > 40 || !seen.insert(id) {
            return;
        }
        let r = &self.rules[id];
        if r.match_src.is_some() || r.begin_src.is_some() {
            out.push(id);
            return;
        }
        if let Some(inc) = r.include.clone() {
            let (g, repo) = (r.grammar, r.repo.clone());
            let target = if let Some(name) = inc.strip_prefix('#') {
                repo.get(name).copied()
            } else if inc == "$self" || inc == "$base" {
                Some(self.grammars[g].root)
            } else {
                let (scope, frag) = inc.split_once('#').map(|(a, b)| (a, Some(b))).unwrap_or((&inc, None));
                self.grammar_for_scope(scope).and_then(|gi| match frag {
                    None => Some(self.grammars[gi].root),
                    Some(f) => {
                        let root = self.grammars[gi].root;
                        self.rules[root].repo.get(f).copied()
                    }
                })
            };
            if let Some(t) = target {
                self.collect(t, out, seen, depth + 1);
            }
            return;
        }
        let pats = r.patterns.clone();
        for p in pats {
            self.collect(p, out, seen, depth + 1);
        }
    }

    fn rule_regex(&mut self, rid: usize, which: u8, g_here: bool) -> Option<Rc<Regex>> {
        if let Some(r) = self.rule_regex.get(&(rid, which, g_here)) {
            return r.clone();
        }
        let r = &self.rules[rid];
        let src = if which == 0 { r.match_src.as_ref().or(r.begin_src.as_ref()) } else { r.end_src.as_ref() };
        let out = match src.cloned() {
            Some(s) => self.regex(&s, g_here),
            None => None,
        };
        self.rule_regex.insert((rid, which, g_here), out.clone());
        out
    }

    /// `g_here`: la búsqueda empieza justo donde acabó el begin de la capa (ahí casa \G).
    fn regex(&mut self, src: &str, g_here: bool) -> Option<Rc<Regex>> {
        let g_here = g_here && src.contains("\\G");
        let key = if g_here { format!("\u{1}{src}") } else { src.to_string() };
        if let Some(r) = self.regex.get(&key) {
            return r.clone();
        }
        let r = compile(src, g_here).map(Rc::new);
        if r.is_none() {
            self.failed_regex += 1;
            #[cfg(test)]
            if let Err(e) = Regex::new(&format!("(?m){}", translate(&expand_subroutines(src), true, g_here))) {
                eprintln!("NO COMPILA ({e}): {src}");
            }
        }
        self.regex.insert(key, r.clone());
        r
    }
}

/// Oniguruma → fancy-regex: \h, \H, \Z, \G y cuantificadores posesivos (si hace falta).
fn translate(src: &str, drop_possessive: bool, g_here: bool) -> String {
    let mut out = String::with_capacity(src.len() + 8);
    let mut in_class = 0usize;
    let mut chars = src.chars().peekable();
    let mut prev_quant = false;
    while let Some(c) = chars.next() {
        if c == '\\' {
            let Some(n) = chars.next() else { out.push('\\'); break };
            prev_quant = false;
            match n {
                'h' if in_class > 0 => out.push_str("0-9A-Fa-f"),
                'h' => out.push_str("[0-9A-Fa-f]"),
                'H' if in_class == 0 => out.push_str("[^0-9A-Fa-f]"),
                'Z' => out.push_str("(?=\\n?\\z)"),
                // \G: fancy-regex lo entiende como "donde empieza la búsqueda"; en TextMate es
                // "donde acabó el begin", así que fuera de ahí no puede casar.
                'G' if g_here => out.push_str("\\G"),
                'G' => out.push_str("(?!)"),
                'x' if chars.peek() == Some(&'{') => {
                    let mut hex = String::new();
                    chars.next();
                    for h in chars.by_ref() {
                        if h == '}' {
                            break;
                        }
                        hex.push(h);
                    }
                    for cp in hex.split_whitespace() {
                        out.push_str(&format!("\\x{{{cp}}}"));
                    }
                }
                'p' | 'P' if chars.peek() == Some(&'{') => {
                    let mut name = String::new();
                    chars.next();
                    for h in chars.by_ref() {
                        if h == '}' {
                            break;
                        }
                        name.push(h);
                    }
                    let mapped = match name.as_str() {
                        "Cntrl" | "cntrl" => Some("Cc"),
                        "Surrogate" => None,
                        "Alpha" | "alpha" => Some("Alphabetic"),
                        "Digit" | "digit" => Some("Nd"),
                        "Space" | "space" => Some("White_Space"),
                        "Upper" | "upper" => Some("Uppercase"),
                        "Lower" | "lower" => Some("Lowercase"),
                        "Punct" | "punct" => Some("P"),
                        "Alnum" | "alnum" => None,
                        "Word" | "word" => None,
                        other => Some(other),
                    };
                    match (mapped, name.as_str()) {
                        (Some(m), _) => out.push_str(&format!("\\{n}{{{m}}}")),
                        (None, "Alnum" | "alnum") if in_class > 0 => out.push_str(if n == 'p' { "\\p{Alphabetic}\\p{Nd}" } else { "&&[^\\p{Alphabetic}\\p{Nd}]" }),
                        (None, "Alnum" | "alnum") => out.push_str(if n == 'p' { "[\\p{Alphabetic}\\p{Nd}]" } else { "[^\\p{Alphabetic}\\p{Nd}]" }),
                        (None, "Word" | "word") => out.push_str(if n == 'p' { "\\w" } else { "\\W" }),
                        // Rust no tiene sustitutos (no caben en un &str): nunca están.
                        (None, _) if in_class > 0 => {}
                        (None, _) => out.push_str(if n == 'p' { "(?!)" } else { "(?s:.)" }),
                    }
                }
                _ => {
                    out.push('\\');
                    out.push(n);
                }
            }
            continue;
        }
        match c {
            '[' => in_class += 1,
            ']' if in_class > 0 => in_class -= 1,
            _ => {}
        }
        if drop_possessive && in_class == 0 && c == '+' && prev_quant {
            prev_quant = false;
            continue;
        }
        prev_quant = in_class == 0 && matches!(c, '*' | '+' | '?' | '}');
        out.push(c);
    }
    out
}

/// Fin del grupo que abre en `open` (índice del "(") → índice de su ")".
fn group_end(b: &[u8], open: usize) -> Option<usize> {
    let (mut depth, mut i, mut class) = (0i32, open, false);
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'[' if !class => class = true,
            b']' if class => class = false,
            b'(' if !class => depth += 1,
            b')' if !class => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Quita capturas (numeradas y con nombre) de una copia: no deben mover la numeración.
fn uncapture(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut i, mut class) = (0usize, false);
    while i < b.len() {
        let c = b[i];
        if c == b'\\' && i + 1 < b.len() {
            let ch = s[i + 1..].chars().next().unwrap_or('\\');
            out.push('\\');
            out.push(ch);
            i += 1 + ch.len_utf8();
            continue;
        }
        if c == b'[' && !class {
            class = true;
        } else if c == b']' && class {
            class = false;
        }
        if c == b'(' && !class {
            if b.get(i + 1) != Some(&b'?') {
                out.push_str("(?:");
                i += 1;
                continue;
            }
            // (?<nombre> o (?P<nombre> → (?:   (pero no (?<= ni (?<!)
            let rest = &s[i + 2..];
            let named = (rest.starts_with('<') && !rest.starts_with("<=") && !rest.starts_with("<!")) || rest.starts_with("P<");
            if named {
                if let Some(close) = rest.find('>') {
                    out.push_str("(?:");
                    i += 2 + close + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// \g<nombre> (subrutina de Oniguruma) → copia del grupo; las recursivas, hasta 3 niveles.
fn expand_subroutines(src: &str) -> String {
    if !src.contains("\\g<") {
        return src.to_string();
    }
    let b = src.as_bytes();
    let mut groups: HashMap<String, String> = HashMap::new();
    let mut i = 0;
    while let Some(off) = src[i..].find("(?<") {
        let at = i + off;
        let rest = &src[at + 3..];
        if !rest.starts_with('=') && !rest.starts_with('!') {
            if let (Some(close), Some(end)) = (rest.find('>'), group_end(b, at)) {
                let name = &rest[..close];
                let body_start = at + 3 + close + 1;
                groups.insert(name.to_string(), src[body_start..end].to_string());
            }
        }
        i = at + 3;
    }
    fn subst(s: &str, groups: &HashMap<String, String>, depth: usize) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(p) = rest.find("\\g<") {
            // no tocar "\\g<" (barra escapada)
            let escaped = rest[..p].chars().rev().take_while(|&c| c == '\\').count() % 2 == 1;
            out.push_str(&rest[..p]);
            let after = &rest[p + 3..];
            match after.find('>') {
                Some(close) if !escaped => {
                    let name = &after[..close];
                    match groups.get(name) {
                        Some(body) if depth < 3 => {
                            out.push_str("(?:");
                            out.push_str(&uncapture(&subst(body, groups, depth + 1)));
                            out.push(')');
                        }
                        _ => out.push_str("(?!)"),
                    }
                    rest = &after[close + 1..];
                }
                _ => {
                    out.push_str(&rest[p..p + 3]);
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }
    subst(src, &groups, 0)
}

fn compile(src: &str, g_here: bool) -> Option<Regex> {
    let src = &expand_subroutines(src);
    // (?m): en Oniguruma ^ y $ son de línea (la línea lleva su "\n").
    Regex::new(&format!("(?m){}", translate(src, false, g_here)))
        .or_else(|_| Regex::new(&format!("(?m){}", translate(src, true, g_here))))
        .ok()
}

// ---------------- tokenización ----------------

#[derive(Clone, PartialEq)]
struct Frame {
    rule: usize,
    /// "end" con las referencias \1… ya sustituidas (sólo si las tiene; si no, el de la regla).
    end: Option<String>,
    has_end: bool,
    while_: Option<String>,
    /// Ámbitos de esta capa (name y contentName).
    scopes: Vec<String>,
    /// Byte de la línea actual donde acabó su begin (ahí casa \G); None en líneas siguientes.
    anchor: Option<usize>,
    /// El begin no consumió nada.
    begin_empty: bool,
}

type Stack = Vec<Frame>;

fn scope_kind(scopes: &[&str]) -> Kind {
    for s in scopes.iter().rev() {
        for part in s.split(' ') {
            if let Some(k) = one_scope(part) {
                return k;
            }
        }
    }
    Kind::Text
}

fn one_scope(s: &str) -> Option<Kind> {
    let p = |x: &str| s == x || s.starts_with(&format!("{x}."));
    Some(if p("comment") || p("punctuation.definition.comment") {
        Kind::Comment
    } else if p("constant.character.escape") || p("punctuation.section.embedded") || p("punctuation.definition.template-expression") {
        Kind::Interp
    } else if p("string") || p("punctuation.definition.string") || p("markup.inline.raw") || p("markup.fenced_code") || p("markup.raw") {
        Kind::Str
    } else if p("constant.numeric") {
        Kind::Number
    } else if p("constant.language") {
        Kind::Keyword
    } else if p("constant.other") || p("variable.other.constant") || p("variable.other.enummember") {
        Kind::Const
    } else if p("keyword.control.directive") || p("meta.preprocessor") || p("invalid") || p("entity.name.function.preprocessor") {
        Kind::Macro
    } else if p("keyword.operator") || p("punctuation") {
        Kind::Text
    } else if p("keyword") || p("storage") || p("entity.name.tag") || p("markup.heading") || p("entity.name.section") {
        Kind::Keyword
    } else if p("entity.name.function") || p("support.function") || p("meta.function-call") || p("entity.other.attribute-name") || p("markup.underline.link") {
        Kind::Func
    } else if p("entity.name.type") || p("entity.name.class") || p("entity.other.inherited-class") || p("support.type") || p("support.class") || p("entity.name.namespace") {
        Kind::Type
    } else if p("variable") {
        Kind::Var
    } else {
        return None;
    })
}

fn scopes_of(stack: &Stack) -> Vec<&str> {
    stack.iter().flat_map(|f| f.scopes.iter().map(String::as_str)).collect()
}

fn has_backref(s: &str) -> bool {
    let b = s.as_bytes();
    b.windows(2).enumerate().any(|(i, w)| w[0] == b'\\' && w[1].is_ascii_digit() && (i == 0 || b[i - 1] != b'\\'))
}

/// Sustituye \1… del "end" por lo que capturó el "begin" (escapado).
fn backrefs(end: &str, caps: &fancy_regex::Captures<'_, str>, line: &str) -> String {
    let mut out = String::new();
    let mut it = end.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' {
            if let Some(d) = it.peek().copied().filter(char::is_ascii_digit) {
                it.next();
                let i = d.to_digit(10).unwrap_or(0) as usize;
                let txt = caps.get(i).map(|m| &line[m.start()..m.end()]).unwrap_or("");
                out.push_str(&fancy_regex::escape(txt));
                continue;
            }
            out.push(c);
            if let Some(n) = it.next() {
                out.push(n);
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Tokeniza una línea (con su "\n"); añade a `spans` (inicio, fin, Kind) en bytes de la línea.
fn tokenize_line<'l>(reg: &mut Registry, line: &'l str, stack: &mut Stack, spans: &mut Vec<(usize, usize, Kind)>) {
    for f in stack.iter_mut() {
        f.anchor = None;
    }
    // "while": la capa sigue sólo si su expresión casa al principio de la línea.
    if let Some(i) = stack.iter().position(|f| {
        f.while_.as_ref().is_some_and(|w| reg.regex(w, false).map(|re| !matches!(re.find(line), Ok(Some(m)) if m.start() == 0)).unwrap_or(true))
    }) {
        stack.truncate(i.max(1));
    }
    let mut pos = 0usize;
    let mut guard = 0usize;
    let mut last_push: Option<(usize, usize)> = None;
    let mut found: HashMap<*const Regex, Option<usize>> = HashMap::new();
    while pos < line.len() {
        guard += 1;
        if guard > 2000 {
            break;
        }
        let top = stack.last().cloned().expect("pila con raíz");
        let rule_end_last = reg.rules[top.rule].apply_end_last;
        // Mejor candidato: (inicio, orden, regla o END, expresión). Primero sólo dónde empieza
        // (con caché: un resultado buscado desde antes sigue valiendo mientras no lo hayamos
        // pasado); las capturas, sólo del ganador.
        let g_here = top.anchor == Some(pos);
        let end_re = match (&top.end, top.has_end) {
            (Some(e), _) => reg.regex(e, g_here),
            (None, true) => reg.rule_regex(top.rule, 1, g_here),
            _ => None,
        };
        let mut best: Option<(usize, usize, Option<usize>, Rc<Regex>)> = None;
        let mut consider = |re: &Rc<Regex>, order: usize, which: Option<usize>, best: &mut Option<(usize, usize, Option<usize>, Rc<Regex>)>| {
            let key = Rc::as_ptr(re);
            let start = match found.get(&key) {
                Some(&s) if s.is_none_or(|s| s >= pos) => s,
                _ => {
                    let s = re.find_from_pos(line, pos).ok().flatten().map(|m| m.start());
                    found.insert(key, s);
                    s
                }
            };
            if let Some(s) = start {
                if best.as_ref().is_none_or(|b| s < b.0) {
                    *best = Some((s, order, which, re.clone()));
                }
            }
        };
        if !rule_end_last {
            if let Some(re) = &end_re {
                consider(re, 0, None, &mut best);
            }
        }
        let flat = reg.flatten(top.rule);
        for (order, &rid) in flat.iter().enumerate() {
            if best.as_ref().is_some_and(|b| b.0 == pos) {
                break; // no puede haber uno antes
            }
            let Some(re) = reg.rule_regex(rid, 0, g_here) else { continue };
            consider(&re, order + 1, Some(rid), &mut best);
        }
        if rule_end_last {
            if let Some(re) = &end_re {
                consider(re, usize::MAX, None, &mut best);
            }
        }
        let best = best.and_then(|(s, o, w, re)| re.captures_from_pos(line, pos).ok().flatten().map(|c| (s, o, w, c)));
        let base_kind = scope_kind(&scopes_of(stack));
        let Some((start, _, which, c)) = best else {
            spans.push((pos, line.len(), base_kind));
            break;
        };
        let m = c.get(0).expect("grupo 0");
        if start > pos {
            spans.push((pos, start, base_kind));
        }
        let paint_caps = |spans: &mut Vec<(usize, usize, Kind)>, capsdef: &HashMap<usize, Capture>, scopes: &[&str]| {
            let mut keys: Vec<&usize> = capsdef.keys().collect();
            keys.sort();
            for k in keys {
                if let (Some(name), Some(g)) = (&capsdef[k].name, c.get(*k)) {
                    if g.end() > g.start() {
                        let mut sc: Vec<&str> = scopes.to_vec();
                        sc.push(name);
                        spans.push((g.start(), g.end(), scope_kind(&sc)));
                    }
                }
            }
        };
        match which {
            None => {
                // fin de la capa de arriba
                let scopes = scopes_of(stack);
                // el contentName no cubre el "end"
                let outer: Vec<&str> = {
                    let f = stack.last().expect("capa");
                    let n = f.scopes.len() - usize::from(reg.rules[f.rule].content_name.is_some());
                    let below: Vec<&str> = stack[..stack.len() - 1].iter().flat_map(|f| f.scopes.iter().map(String::as_str)).collect();
                    below.into_iter().chain(f.scopes[..n].iter().map(String::as_str)).collect()
                };
                let _ = scopes;
                spans.push((m.start(), m.end(), scope_kind(&outer)));
                let ec = &reg.rules[top.rule].end_captures;
                paint_caps(spans, ec, &outer);
                if stack.len() > 1 {
                    stack.pop();
                }
                // Un fin vacío no consume nada (p. ej. (?=\{) deja la "{" a la capa de abajo);
                // sólo se avanza si la capa entró y salió aquí mismo sin consumir: bucle.
                if m.end() == pos && top.anchor == Some(pos) && top.begin_empty {
                    pos += line[pos..].chars().next().map(char::len_utf8).unwrap_or(1);
                } else {
                    pos = m.end();
                }
            }
            Some(rid) => {
                let r = &reg.rules[rid];
                let mut sc: Vec<&str> = scopes_of(stack);
                if let Some(n) = &r.name {
                    sc.push(n);
                }
                spans.push((m.start(), m.end(), scope_kind(&sc)));
                if r.match_src.is_some() {
                    paint_caps(spans, &r.captures, &sc);
                    if m.end() == m.start() {
                        pos += line[pos..].chars().next().map(char::len_utf8).unwrap_or(1);
                    } else {
                        pos = m.end();
                    }
                } else {
                    paint_caps(spans, &r.begin_captures, &sc);
                    let mut scopes: Vec<String> = r.name.iter().cloned().collect();
                    scopes.extend(r.content_name.iter().cloned());
                    let has_end = r.end_src.is_some();
                    let end = r.end_src.as_ref().filter(|e| has_backref(e)).map(|e| backrefs(e, &c, line));
                    let while_ = r.while_src.as_ref().map(|w| backrefs(w, &c, line));
                    // Mismo begin en el mismo sitio sin avanzar: bucle; se corta.
                    if m.end() == m.start() && last_push == Some((rid, pos)) {
                        pos += line[pos..].chars().next().map(char::len_utf8).unwrap_or(1);
                        continue;
                    }
                    last_push = Some((rid, pos));
                    stack.push(Frame { rule: rid, end, has_end, while_, scopes, anchor: Some(m.end()), begin_empty: m.start() == m.end() });
                    if stack.len() > 100 {
                        stack.truncate(1);
                    }
                    pos = m.end();
                }
            }
        }
    }
}

// ---------------- registro y caché ----------------

struct Cache {
    path: String,
    scope: String,
    /// (hash de la línea, pila al terminarla)
    lines: Vec<(u64, Stack)>,
}

thread_local! {
    static REG: RefCell<Registry> = RefCell::new(Registry::default());
    static CACHE: RefCell<Option<Cache>> = const { RefCell::new(None) };
    /// Gramáticas de extensiones de ColabIDE: (scope, extensiones, origen).
    static EXT_GRAMMARS: RefCell<Vec<(String, Vec<String>, Source)>> = const { RefCell::new(Vec::new()) };
}

fn vscode_dirs() -> Vec<PathBuf> {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let mut v: Vec<PathBuf> = crate::migrate::detect()
        .into_iter()
        .filter(|(editor, _, _)| !editor.starts_with("Zed"))
        .map(|(_, p, _)| p)
        .collect();
    for p in [
        "/usr/share/code/resources/app/extensions",
        "/usr/lib/code/extensions",
        "/opt/visual-studio-code/resources/app/extensions",
        "/usr/share/codium/resources/app/extensions",
        "/opt/vscodium-bin/resources/app/extensions",
        "/var/lib/flatpak/app/com.visualstudio.code/current/active/files/extra/vscode/resources/app/extensions",
        "/var/lib/flatpak/app/com.visualstudio.code/x86_64/stable/active/files/extra/vscode/resources/app/extensions",
        "/var/lib/flatpak/app/com.vscodium.codium/x86_64/stable/active/files/share/codium/resources/app/extensions",
    ] {
        v.push(PathBuf::from(p));
    }
    v.push(home.join(".local/share/flatpak/app/com.visualstudio.code/current/active/files/extra/vscode/resources/app/extensions"));
    v.push(home.join(".local/share/flatpak/app/com.visualstudio.code/x86_64/stable/active/files/extra/vscode/resources/app/extensions"));
    v.into_iter().filter(|p| p.is_dir()).collect()
}

/// Lee package.json de cada extensión: lenguajes (extensiones de archivo) y gramáticas.
fn scan_dir(reg: &mut Registry, dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let ext_dir = e.path();
        let Ok(text) = std::fs::read_to_string(ext_dir.join("package.json")) else { continue };
        let Ok(pkg) = serde_json::from_str::<Value>(&text) else { continue };
        let c = &pkg["contributes"];
        let mut lang_exts: HashMap<String, Vec<String>> = HashMap::new();
        for l in c["languages"].as_array().into_iter().flatten() {
            let Some(id) = l["id"].as_str() else { continue };
            let list = lang_exts.entry(id.to_string()).or_default();
            list.extend(l["extensions"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_lowercase));
            list.extend(l["filenames"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
        }
        for g in c["grammars"].as_array().into_iter().flatten() {
            let (Some(scope), Some(rel)) = (g["scopeName"].as_str(), g["path"].as_str()) else { continue };
            if !rel.ends_with(".json") {
                continue; // .tmLanguage (plist) no
            }
            let file = ext_dir.join(rel.trim_start_matches("./"));
            reg.sources.entry(scope.to_string()).or_insert(Source::File(file));
            if let Some(lang) = g["language"].as_str() {
                for x in lang_exts.get(lang).into_iter().flatten() {
                    reg.by_ext.entry(x.clone()).or_insert_with(|| scope.to_string());
                }
            }
        }
    }
}

fn ensure_scanned(reg: &mut Registry) {
    if reg.scanned {
        return;
    }
    reg.scanned = true;
    EXT_GRAMMARS.with(|g| {
        for (scope, exts, src) in g.borrow().iter() {
            reg.sources.insert(scope.clone(), src.clone());
            for x in exts {
                reg.by_ext.insert(x.to_lowercase(), scope.clone());
            }
        }
    });
    for d in vscode_dirs() {
        scan_dir(reg, &d);
    }
}

/// Gramáticas de las extensiones de ColabIDE (ext.list): (scope, [".ext"], ruta del JSON).
/// Mandan sobre las de VS Code. Se leen al abrir el primer archivo de ese lenguaje.
pub fn set_ext_grammars(list: Vec<(String, Vec<String>, String)>) {
    set_sources(list.into_iter().map(|(s, e, p)| (s, e, Source::File(PathBuf::from(p)))).collect());
}

fn set_sources(list: Vec<(String, Vec<String>, Source)>) {
    EXT_GRAMMARS.with(|g| *g.borrow_mut() = list);
    REG.with(|r| *r.borrow_mut() = Registry::default());
    CACHE.with(|c| *c.borrow_mut() = None);
}

fn scope_for(reg: &mut Registry, path: &str) -> Option<String> {
    ensure_scanned(reg);
    let name = path.rsplit('/').next().unwrap_or(path);
    if let Some(s) = reg.by_ext.get(name) {
        return Some(s.clone());
    }
    let lower = name.to_lowercase();
    let mut i = 0;
    // ".d.ts" antes que ".ts", etc.
    while let Some(dot) = lower[i..].find('.') {
        let ext = &lower[i + dot..];
        if let Some(s) = reg.by_ext.get(ext) {
            return Some(s.clone());
        }
        i += dot + 1;
    }
    None
}

/// Ámbito TextMate de un archivo («source.php»…), si alguna gramática lo reconoce.
pub fn scope(path: &str) -> Option<String> {
    REG.with(|r| scope_for(&mut r.borrow_mut(), path))
}

/// ¿Hay gramática TextMate para este archivo?
pub fn has(path: &str) -> bool {
    REG.with(|r| scope_for(&mut r.borrow_mut(), path).is_some())
}

fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Rellena los spans de las líneas visibles (`base`, sin otra capa) con la gramática TextMate.
pub fn fill(path: &str, doc: &str, base: &mut [LineSpans]) -> bool {
    let Some(last) = base.last().map(|l| l.line) else { return false };
    let first = base.first().map(|l| l.line).unwrap_or(0);
    REG.with(|r| {
        let reg = &mut *r.borrow_mut();
        let Some(scope) = scope_for(reg, path) else { return false };
        let Some(gi) = reg.grammar_for_scope(&scope) else { return false };
        let root_scopes = vec![reg.grammars[gi].scope.clone()];
        let root = Frame { rule: reg.grammars[gi].root, end: None, has_end: false, while_: None, scopes: root_scopes, anchor: None, begin_empty: false };
        CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.as_ref().is_none_or(|c| c.path != path || c.scope != scope) {
                *c = Some(Cache { path: path.to_string(), scope: scope.clone(), lines: Vec::new() });
            }
            let cache = c.as_mut().expect("caché");
            // Muy abajo en un archivo enorme sin caché: se empieza 300 líneas antes de lo visible
            // con el estado inicial (como hace VS Code cuando se le acaba el tiempo).
            let resume = if first > 3000 && cache.lines.len() + 300 < first { first - 300 } else { 0 };
            let mut stack: Stack = vec![root];
            let mut valid = resume == 0;
            let mut spans = Vec::new();
            let mut line_buf = String::new();
            for (n, line) in doc.split('\n').enumerate() {
                if n > last {
                    break;
                }
                if n < resume {
                    continue;
                }
                let h = hash(line);
                if n < first && valid {
                    if let Some((ch, st)) = cache.lines.get(n) {
                        if *ch == h {
                            stack = st.clone();
                            continue;
                        }
                    }
                }
                valid = false;
                spans.clear();
                if line.len() <= MAX_LINE {
                    line_buf.clear();
                    line_buf.push_str(line);
                    line_buf.push('\n');
                    tokenize_line(reg, &line_buf, &mut stack, &mut spans);
                }
                if resume == 0 {
                    if n < cache.lines.len() {
                        cache.lines[n] = (h, stack.clone());
                        cache.lines.truncate(n + 1);
                    } else {
                        cache.lines.push((h, stack.clone()));
                    }
                }
                if n >= first {
                    if let Some(ls) = base.iter_mut().find(|l| l.line == n) {
                        ls.spans = spans.iter().filter(|s| s.0 < line.len()).map(|&(a, b, k)| (a, b.min(line.len()), k)).collect();
                    }
                }
            }
            true
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LUA: &str = r##"{
      "scopeName": "source.prueba",
      "patterns": [
        {"include": "#comentario"},
        {"match": "\\b(function)\\s+([a-z_]+)", "captures": {"1": {"name": "keyword.prueba"}, "2": {"name": "entity.name.function.prueba"}}},
        {"name": "keyword.control.prueba", "match": "\\b(local|function|end|if|then|return)\\b"},
        {"name": "constant.numeric.prueba", "match": "\\b\\h+\\b"},
        {"name": "string.quoted.double.prueba", "begin": "\"", "end": "\"",
         "patterns": [{"name": "constant.character.escape.prueba", "match": "\\\\."}]},
        {"name": "string.other.long.prueba", "begin": "\\[(=*)\\[", "end": "\\]\\1\\]"}
      ],
      "repository": {
        "comentario": {"name": "comment.line.prueba", "match": "--.*$"}
      }
    }"##;

    fn kinds(src: &str) -> Vec<(String, Kind)> {
        set_sources(vec![("source.prueba".into(), vec![".prueba".into()], Source::Inline(Rc::new(LUA.into())))]);
        let mut base = crate::highlight::line_spans(src, None, 0, 100);
        assert!(fill("x.prueba", src, &mut base));
        let mut out = Vec::new();
        for ls in &base {
            let line = &src[ls.start..ls.start + ls.text_len];
            // pintar por bytes (lo último manda), como syntax::runs
            let mut paint = vec![Kind::Text; line.len()];
            for &(a, b, k) in &ls.spans {
                for p in &mut paint[a..b] {
                    *p = k;
                }
            }
            let mut cur: Option<(Kind, String)> = None;
            for (i, ch) in line.char_indices() {
                match &mut cur {
                    Some((k, t)) if *k == paint[i] => t.push(ch),
                    _ => {
                        if let Some(c) = cur.take() {
                            if !c.1.trim().is_empty() {
                                out.push((c.1.trim().to_string(), c.0));
                            }
                        }
                        cur = Some((paint[i], ch.to_string()));
                    }
                }
            }
            if let Some(c) = cur {
                if !c.1.trim().is_empty() {
                    out.push((c.1.trim().to_string(), c.0));
                }
            }
        }
        out
    }

    #[test]
    fn tokeniza_con_estado_entre_lineas() {
        let k = kinds("local x = \"a\\n\" -- hola\nfunction suma ff\ny = [==[ largo\nsigue ]==] end");
        let has = |t: &str, kind: Kind| k.iter().any(|(s, kk)| s == t && *kk == kind);
        assert!(has("local", Kind::Keyword), "{k:?}");
        assert!(has("\"a", Kind::Str), "{k:?}");
        assert!(has("\\n", Kind::Interp), "{k:?}");
        assert!(has("-- hola", Kind::Comment), "{k:?}");
        assert!(has("suma", Kind::Func), "{k:?}");
        assert!(has("ff", Kind::Number), "{k:?}"); // \h traducido
        // la cadena larga sigue en la línea siguiente y termina con el mismo número de "="
        assert!(has("sigue ]==]", Kind::Str), "{k:?}");
        assert!(has("end", Kind::Keyword), "{k:?}");
    }

    #[test]
    fn traduce_oniguruma() {
        assert_eq!(translate(r"\h+[\h_]", false, false), "[0-9A-Fa-f]+[0-9A-Fa-f_]");
        assert_eq!(translate(r"a*+b", true, false), "a*b");
        assert_eq!(translate(r"[\x{85 2028}]", false, false), r"[\x{85}\x{2028}]");
        assert_eq!(translate(r"(?!\G)", false, false), "(?!(?!))");
        assert!(compile(r"(?<=\.)\w++", false).is_some());
        let re = compile(r"(?<id>[A-Za-z]+)\s+(\g<id>)(?<ta><(?:[^<>]|\g<ta>)+>)?", false).expect("subrutinas");
        let c = re.captures("string F<List<int>>").unwrap().unwrap();
        assert_eq!(c.get(2).map(|m| m.as_str()), Some("F"), "la numeración no se mueve");
        assert_eq!(c.get(3).map(|m| m.as_str()), Some("<List<int>>"));
        assert!(compile(r"[^ \p{Cntrl}\p{Surrogate}]", false).is_some());
        assert!(has_scope_kind());
    }

    /// Con las gramáticas de VS Code instalado (si lo está): se cargan, compilan y van rápido.
    #[test]
    fn gramaticas_reales_de_vscode() {
        set_ext_grammars(Vec::new());
        let muestras = [
            ("a.lua", "local function f(x) -- comentario\n  return \"hola\" .. 42\nend\n"),
            ("a.rb", "class Foo < Bar\n  def hola(x)\n    puts \"v #{x}\" # c\n  end\nend\n"),
            ("a.php", "<?php\nfunction f($x) { return \"a$x\"; } // c\n"),
            ("a.cs", "class A { string F() { return \"x\"; } } // c\n"),
            ("a.yaml", "clave: \"valor\"  # c\nlista:\n  - 3\n"),
            ("Dockerfile", "# c\nFROM rust:1 AS b\nRUN cargo build\n"),
        ];
        if !muestras.iter().any(|(p, _)| has(p)) {
            eprintln!("sin VS Code instalado: se salta");
            return;
        }
        for (p, src) in muestras {
            if !has(p) {
                continue;
            }
            let big = src.repeat(300);
            let t = std::time::Instant::now();
            let mut base = crate::highlight::line_spans(&big, None, 0, big.lines().count());
            assert!(fill(p, &big, &mut base), "{p}");
            let all = t.elapsed();
            let mut kinds: Vec<Kind> = base.iter().flat_map(|l| l.spans.iter().map(|s| s.2)).collect();
            kinds.sort_by_key(|k| *k as usize);
            kinds.dedup();
            // al editar la última línea sólo se retokeniza esa (caché por línea)
            let t = std::time::Instant::now();
            let n = big.lines().count();
            let mut tail = crate::highlight::line_spans(&big, None, n - 40, 40);
            fill(p, &big, &mut tail);
            let again = t.elapsed();
            let failed = REG.with(|r| r.borrow().failed_regex);
            eprintln!("{p}: {} líneas en {all:?}, repetir {again:?}, {:?}, regex que no compilan: {failed}", n, kinds);
            assert!(kinds.contains(&Kind::Comment) && (kinds.contains(&Kind::Str) || p == "Dockerfile"), "{p}: {kinds:?}");
        }
    }

    #[test]
    fn por_syntax_runs() {
        set_ext_grammars(Vec::new());
        if !has("a.lua") {
            return;
        }
        let src = std::fs::read_to_string("/tmp/claude-1000/s/060964363685/scratchpad/demo22/juego.lua").unwrap_or_else(|_| "local x = 1 -- c\n".into());
        let r = crate::syntax::runs(&src, "juego.lua", None, &[], 0, 40, 4);
        eprintln!("RUNS {:?}", r.iter().take(12).map(|r| (r.text.clone(), r.kind)).collect::<Vec<_>>());
        assert!(r.iter().any(|r| r.kind == Kind::Comment));
    }

    fn has_scope_kind() -> bool {
        scope_kind(&["source.x", "meta.block", "string.quoted"]) == Kind::Str
            && scope_kind(&["source.x", "string.quoted", "constant.character.escape"]) == Kind::Interp
            && scope_kind(&["source.x", "meta.function"]) == Kind::Text
    }
}
