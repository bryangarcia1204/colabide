//! Estado del editor en la UI: espejo del texto, diferencias y cursores.
//!
//! La UI manda cada cambio como (índice, borrar, insertar) en bytes UTF-8 y un
//! número de secuencia. Los cambios remotos llegan como delta (retain/insert/
//! delete) con el último número aplicado por el core: si coincide con lo que
//! hemos enviado, el delta casa con nuestro texto y se aplica; si no (cruce
//! entre una tecla nuestra y un cambio remoto), se pide el texto completo
//! cuando ya no quede nada en vuelo.

use std::cell::RefCell;

use serde_json::Value;

/// Slint dibuja el tabulador como un espacio: el editor muestra cada tab como
/// tab_width() espacios (la "vista") y el documento conserva el tab real.
static TAB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(4);

pub fn tab_width() -> usize {
    TAB.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_tab_width(n: usize) {
    TAB.store(n.clamp(1, 8), std::sync::atomic::Ordering::Relaxed);
}

#[derive(Default)]
pub struct Editor {
    pub path: String,
    /// Texto real del documento (con tabuladores).
    pub text: String,
    /// Lo que muestra el TextInput (tabs expandidos).
    pub view: String,
    pub write: bool,
    /// Último número de edición enviado al core.
    pub sent_seq: u64,
    /// El texto puede no casar con el del core: hay que pedir doc.text.
    pub stale: bool,
    pub text_requested: bool,
    pub last_cursor: Option<usize>,
    /// Cursores remotos: (huella, alias, offset en bytes).
    pub cursors: Vec<(String, String, usize)>,
    pub lines: usize,
    /// Cambios sin guardar todavía en disco (sólo en el anfitrión).
    pub dirty: bool,
    /// Cursor (offset del documento) guardado al cambiar de pestaña.
    pub caret: usize,
    /// Primera línea a la vista, guardada al cambiar de pestaña: al volver se sigue
    /// donde se estaba leyendo (antes la vista saltaba arriba, al cursor).
    pub top: usize,
    /// Tiene líneas de más de LINE_CLIP caracteres: se ve una copia recortada y en solo
    /// lectura (el documento real, en el core, no se toca).
    pub clipped: bool,
    /// Vistazo a un archivo de más de 4 MiB: su tamaño real (0 = archivo normal). Sólo lectura
    /// y sin documento en el core (cerrar la pestaña no manda doc.close).
    pub peek_of: u64,
    /// Árbol de Tree-sitter (si hay gramática para el lenguaje).
    pub ts: Option<crate::syntax::TsDoc>,
    /// Contador de cambios: las respuestas del LSP de otra versión se descartan.
    pub rev: u64,
    /// Tokens semánticos del LSP (bytes del documento, ordenados).
    pub sem: Vec<(usize, usize, crate::highlight::Kind)>,
    pub diags: Vec<Diag>,
    /// Estados del resaltador heurístico por tramos de líneas (no retokenizar desde el principio).
    pub hl: crate::highlight::StateCache,
    /// Huella de lo que hay en disco (al abrir o guardar), ver `matches_saved`.
    pub saved: Option<Saved>,
}

/// Huella (longitud y hash) del texto guardado: con ella, deshacer hasta volver a lo guardado
/// deja la pestaña limpia, como VS Code. No se guarda una copia del texto (archivos grandes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Saved {
    len: usize,
    hash: u64,
}

impl Saved {
    pub fn of(text: &str) -> Saved {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        Saved { len: text.len(), hash: h.finish() }
    }
}

impl Editor {
    /// El texto actual es lo que hay en disco (recién abierto, guardado o recargado desde disco).
    pub fn set_saved(&mut self) {
        self.saved = Some(Saved::of(&self.text));
        self.dirty = false;
    }

    /// «Coincide con lo guardado»: la única comprobación de si `text` es lo que hay en disco.
    /// Con otra longitud ni se calcula el hash (lo normal al escribir: cuesta nada por tecla).
    pub fn matches_saved(&self, text: &str) -> bool {
        self.saved.is_some_and(|s| s.len == text.len() && s == Saved::of(text))
    }

    /// Recalcula `dirty` con el texto actual; devuelve si cambió (para redibujar las pestañas).
    pub fn refresh_dirty(&mut self) -> bool {
        let dirty = !self.matches_saved(&self.text);
        std::mem::replace(&mut self.dirty, dirty) != dirty
    }
}

/// Una tecla ya aplicada al espejo por `apply_local_edit`.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalEdit {
    /// Cambio en el documento (bytes): índice, borrados, insertado.
    pub index: usize,
    pub delete: usize,
    pub insert: String,
    /// La vista no coincide con lo que escribió el TextInput (tabs): hay que redibujarla.
    pub redraw: bool,
    /// Cambio en la vista (bytes): índice, borrados, insertado y saltos de línea borrados.
    pub view_index: usize,
    pub view_delete: usize,
    pub view_insert: String,
    pub view_removed_lines: usize,
}

/// La parte pura de cada tecla (lo que hace local_edit antes de tocar la UI): diferencia
/// con la vista, traducción al documento, cursores remotos, árbol incremental de
/// Tree-sitter, tokens del LSP y caché del resaltador. `new_view` es el texto del TextInput.
/// Sin copias enteras del texto: el documento y la vista se cambian en el sitio.
pub fn apply_local_edit(ed: &mut Editor, new_view: &str) -> Option<LocalEdit> {
    let (vi, vd, vins) = diff(&ed.view, new_view)?;
    Some(apply_view_edit(ed, vi, vd, vins))
}

/// Como `apply_local_edit`, pero `new_win` es el texto del TextInput, que sólo tiene la
/// ventana [off, off+len) de la vista (editor virtualizado): la diferencia se busca ahí.
/// `caret`: el cursor del TextInput tras el cambio (offset en `new_win`), para no confundir
/// dónde se escribió cuando hay texto repetido (ver `diff_at`).
pub fn apply_window_edit(ed: &mut Editor, off: usize, len: usize, new_win: &str, caret: Option<usize>) -> Option<LocalEdit> {
    let old = ed.view.get(off..off + len)?;
    let (vi, vd, vins) = diff_at(old, new_win, caret)?;
    Some(apply_view_edit(ed, off + vi, vd, vins))
}

/// Aplica al espejo el cambio [vi, vi+vd) → `vins` de la vista (offsets de la vista entera).
pub fn apply_view_edit(ed: &mut Editor, vi: usize, vd: usize, vins: String) -> LocalEdit {
    let (i, d, ins, redraw) = view_edit_to_doc(&ed.text, vi, vd, &vins);
    ed.sent_seq += 1;
    for c in ed.cursors.iter_mut() {
        c.2 = shift_offset(c.2, i, d, ins.len());
    }
    let view_removed_lines = ed.view.as_bytes()[vi..vi + vd].iter().filter(|&&b| b == b'\n').count();
    let deleted = ed.text[i..i + d].to_string();
    ed.text.replace_range(i..i + d, &ins);
    if let Some(ts) = ed.ts.as_mut() {
        ts.edit_replaced(&ed.text, i, &deleted, i + ins.len());
    }
    ed.hl.invalidate_from(i);
    crate::lsp::shift(ed, i, d, ins.len());
    if redraw {
        ed.view = render(&ed.text);
    } else {
        // Igual que new_view (mismo prefijo y sufijo), sin copiarla entera.
        ed.view.replace_range(vi..vi + vd, &vins);
    }
    LocalEdit { index: i, delete: d, insert: ins, redraw, view_index: vi, view_delete: vd, view_insert: vins, view_removed_lines }
}

/// Con menos líneas que esto el TextInput tiene el documento entero (como siempre).
pub const WIN_MIN: usize = 400;
/// Líneas por encima y por debajo de lo visible que lleva la ventana.
pub const WIN_MARGIN: usize = 150;

/// Ventana del editor virtualizado: líneas [line, line+lines) de la vista, que ocupan los
/// bytes [off, off+len) (sin el salto de la última), de una vista de `total` líneas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Win {
    pub line: usize,
    pub lines: usize,
    pub off: usize,
    pub len: usize,
    pub total: usize,
}

impl Win {
    pub const EMPTY: Win = Win { line: 0, lines: 1, off: 0, len: 0, total: 1 };

    /// ¿Es sólo una parte del documento?
    pub fn windowed(&self) -> bool {
        self.lines < self.total
    }

    /// ¿El offset de la vista cae dentro (o en un borde) de la ventana?
    pub fn contains(&self, v: usize) -> bool {
        v >= self.off && v <= self.off + self.len
    }

    /// Offset de la vista → offset en el TextInput (lo de fuera se pega al borde).
    pub fn local(&self, v: usize) -> usize {
        v.clamp(self.off, self.off + self.len) - self.off
    }

    /// Tras una tecla dentro de la ventana (no cambia de sitio, sólo crece o mengua).
    pub fn grow(&mut self, le: &LocalEdit) {
        let added = le.view_insert.bytes().filter(|&b| b == b'\n').count();
        self.len = self.len + le.view_insert.len() - le.view_delete.min(self.len);
        self.lines = (self.lines + added).saturating_sub(le.view_removed_lines).max(1);
        self.total = (self.total + added).saturating_sub(le.view_removed_lines).max(1);
    }
}

/// Ventana para las líneas visibles [first, first+count): lo visible ± WIN_MARGIN líneas.
/// Con menos de WIN_MIN líneas, el documento entero. Una sola pasada (memchr) por la vista.
pub fn window_for(view: &str, first: usize, count: usize) -> Win {
    let total = count_lines(view);
    if total < WIN_MIN {
        return Win { line: 0, lines: total, off: 0, len: view.len(), total };
    }
    let line = first.min(total - 1).saturating_sub(WIN_MARGIN);
    let end = (first + count + WIN_MARGIN).min(total).max(line + 1);
    let (mut off, mut stop) = (0, view.len());
    for (n, (i, _)) in view.match_indices('\n').enumerate() {
        if n + 1 == line {
            off = i + 1;
        }
        if n + 1 == end {
            stop = i;
            break;
        }
    }
    Win { line, lines: end - line, off, len: stop - off, total }
}

/// Si `new` es `old` con [a, b) sustituido por otra cosa (escribir o pegar sobre una
/// selección, borrarla), esa otra cosa.
pub fn replaced_selection(old: &str, new: &str, a: usize, b: usize) -> Option<String> {
    if a > b || b > old.len() || !old.is_char_boundary(a) || !old.is_char_boundary(b) {
        return None;
    }
    let tail = old.len() - b;
    if new.len() < a + tail || !new.starts_with(&old[..a]) || !new.ends_with(&old[b..]) {
        return None;
    }
    new.get(a..new.len() - tail).map(str::to_string)
}

/// Números de las líneas [start, start+n) para el margen ("start+1\n…").
pub fn line_numbers_from(start: usize, n: usize) -> String {
    let mut s = String::with_capacity(n.max(1) * 6);
    for i in start + 1..=start + n.max(1) {
        if i > start + 1 {
            s.push('\n');
        }
        s.push_str(&i.to_string());
    }
    s
}

/// Diagnóstico del servidor de lenguaje (bytes del documento).
#[derive(Clone, Debug, PartialEq)]
pub struct Diag {
    pub start: usize,
    pub end: usize,
    pub line: usize,
    pub severity: i32,
    pub message: String,
    pub source: String,
}

thread_local! {
    pub static ED: RefCell<Editor> = RefCell::new(Editor::default());
}

/// Comparación por bloques (memcmp) antes de ir byte a byte: es lo que más pesa en cada tecla.
const BLOCK: usize = 64;

/// Bytes iguales al principio de `a` y `b`.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut p = 0;
    while p + BLOCK <= n && a[p..p + BLOCK] == b[p..p + BLOCK] {
        p += BLOCK;
    }
    p + a[p..n].iter().zip(&b[p..n]).take_while(|(x, y)| x == y).count()
}

/// Bytes iguales al final de `a` y `b`, como mucho `max`.
fn common_suffix(a: &[u8], b: &[u8], max: usize) -> usize {
    let (la, lb) = (a.len(), b.len());
    let mut s = 0;
    while s + BLOCK <= max && a[la - s - BLOCK..la - s] == b[lb - s - BLOCK..lb - s] {
        s += BLOCK;
    }
    s + a[..la - s].iter().rev().zip(b[..lb - s].iter().rev()).take(max - s).take_while(|(x, y)| x == y).count()
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Cambio mínimo de \`old\` a \`new\`: (índice, bytes borrados, texto insertado).
pub fn diff(old: &str, new: &str) -> Option<(usize, usize, String)> {
    diff_at(old, new, None)
}

/// Como `diff`, sabiendo dónde quedó el cursor del TextInput tras el cambio (offset en `new`).
/// Con texto repetido hay varias diferencias que dan el mismo resultado (un «\n» delante de
/// otro, un espacio delante de los espacios que dibujan un tab) y `diff` toma la de más a la
/// derecha; se toma la que acaba en el cursor, que es la que hizo el usuario. Si no, un espacio
/// escrito delante de un tab acababa detrás del tab en el documento (y lo siguiente, revuelto).
pub fn diff_at(old: &str, new: &str, caret: Option<usize>) -> Option<(usize, usize, String)> {
    if old == new {
        return None;
    }
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let mut p = common_prefix(a, b);
    let mut s_cap = usize::MAX;
    if let Some(c) = caret.filter(|&c| c <= b.len()) {
        // Lo insertado acaba en el cursor: empieza, como mucho, lo que creció el texto antes.
        p = p.min(c.saturating_sub(b.len().saturating_sub(a.len())));
        s_cap = b.len() - c;
    }
    p = floor_boundary(old, p).min(floor_boundary(new, p));
    let max_s = (a.len() - p).min(b.len() - p).min(s_cap);
    let mut s = common_suffix(a, b, max_s);
    // El sufijo también debe empezar en un límite de carácter en los dos textos.
    while s > 0 && !(old.is_char_boundary(a.len() - s) && new.is_char_boundary(b.len() - s)) {
        s -= 1;
    }
    Some((p, a.len() - p - s, new[p..b.len() - s].to_string()))
}

/// Aplica un delta del core. None si no casa con el texto (desfase).
pub fn apply_ops(text: &str, ops: &[Value]) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 64);
    let mut i = 0usize;
    for op in ops {
        if let Some(n) = op.get("retain").and_then(Value::as_u64) {
            let end = i.checked_add(n as usize)?;
            out.push_str(text.get(i..end)?);
            i = end;
        } else if let Some(t) = op.get("insert").and_then(Value::as_str) {
            out.push_str(t);
        } else if let Some(n) = op.get("delete").and_then(Value::as_u64) {
            let end = i.checked_add(n as usize)?;
            text.get(i..end)?;
            i = end;
        }
    }
    out.push_str(text.get(i..)?);
    Some(out)
}

/// Dónde queda una posición tras aplicar el delta.
pub fn transform_offset(off: usize, ops: &[Value]) -> usize {
    let (mut pos, mut shift) = (0usize, 0isize);
    for op in ops {
        if pos > off {
            break;
        }
        if let Some(n) = op.get("retain").and_then(Value::as_u64) {
            pos += n as usize;
        } else if let Some(t) = op.get("insert").and_then(Value::as_str) {
            if pos <= off {
                shift += t.len() as isize;
            }
        } else if let Some(n) = op.get("delete").and_then(Value::as_u64) {
            let n = n as usize;
            let gone = off.saturating_sub(pos).min(n);
            shift -= gone as isize;
            pos += n;
        }
    }
    (off as isize + shift).max(0) as usize
}

/// Dónde queda una posición tras un cambio (índice, borrados, insertados).
pub fn shift_offset(off: usize, index: usize, delete: usize, insert: usize) -> usize {
    if off <= index {
        off
    } else if off <= index + delete {
        index + insert
    } else {
        off - delete + insert
    }
}

/// Tramos (línea, columna, largo en caracteres) de la selección [a, c) de la vista,
/// sólo de las líneas visibles [first, first+count). Una línea vacía seleccionada da largo 1.
pub fn selection_spans(view: &str, a: usize, c: usize, first: usize, count: usize) -> Vec<(usize, usize, usize)> {
    let (s, e) = (floor_boundary(view, a.min(c)), floor_boundary(view, a.max(c)));
    if s == e {
        return Vec::new();
    }
    let (l0, c0) = line_col(view, s);
    let (l1, c1) = line_col(view, e);
    let mut out = Vec::new();
    for (i, line) in view.split('\n').enumerate().skip(l0.max(first)).take_while(|(i, _)| *i <= l1 && *i < first + count) {
        let n = line.chars().count();
        let a = if i == l0 { c0 } else { 0 };
        let b = if i == l1 { c1 } else { n + 1 }; // +1: el salto de línea
        if b > a {
            out.push((i, a, b - a));
        }
    }
    out
}

/// Línea y columna (en caracteres de la vista, sin tabs) de un offset de la vista.
pub fn line_col(view: &str, off: usize) -> (usize, usize) {
    let off = floor_boundary(view, off);
    let before = &view[..off];
    let line = before.bytes().filter(|&b| b == b'\n').count();
    let start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    (line, before[start..].chars().count())
}

/// Límite de una línea en el editor (el mismo que usa VS Code para dejar de pintar): una
/// línea minificada de cientos de KB volvía lentos el pintado, el resaltado y el scroll.
pub const LINE_CLIP: usize = 10_000;
const CLIP_MARK: &str = " … [línea recortada: ";

/// 338934 → «338 934» (separador de miles en español).
pub fn miles(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('\u{a0}');
        }
        out.push(c);
    }
    out
}

/// Cuántas líneas pasan de `max` caracteres.
pub fn long_lines(text: &str, max: usize) -> usize {
    text.split('\n').filter(|l| l.len() > max && l.chars().count() > max).count()
}

/// Copia del texto con las líneas de más de `max` caracteres recortadas y un aviso de cuánto
/// falta; None si ninguna pasa del límite (el caso normal: sin copia).
pub fn clip_long_lines(text: &str, max: usize) -> Option<String> {
    if !text.split('\n').any(|l| l.len() > max && l.chars().count() > max) {
        return None;
    }
    let mut out = String::with_capacity(text.len().min(16 * 1024 * 1024));
    for (i, l) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let n = l.chars().count();
        let cut = if n > max { l.char_indices().nth(max).map(|(b, _)| b).unwrap_or(l.len()) } else { l.len() };
        // Ya recortada (el texto vuelve a pasar por aquí al cambiar de pestaña o recargar).
        if n > max && l[cut..].starts_with(CLIP_MARK) {
            out.push_str(l);
        } else if n > max {
            out.push_str(&l[..cut]);
            out.push_str(&format!("{CLIP_MARK}{} caracteres más]", miles(n - max)));
        } else {
            out.push_str(l);
        }
    }
    Some(out)
}


/// Vista: cada tabulador se convierte en tab_width() espacios.
pub fn render(doc: &str) -> String {
    if !doc.contains('\t') {
        return doc.to_string();
    }
    doc.replace('\t', &" ".repeat(tab_width()))
}

/// Offset del documento → offset de la vista.
pub fn doc_to_view(doc: &str, off: usize) -> usize {
    let off = floor_boundary(doc, off);
    off + doc[..off].bytes().filter(|&b| b == b'\t').count() * (tab_width() - 1)
}

/// Offset de la vista → (offset del documento, resto dentro de un tab).
/// Si cae en mitad de la expansión de un tab, el resto es > 0 y el offset
/// apunta al propio tab.
pub fn view_to_doc(doc: &str, voff: usize) -> (usize, usize) {
    let tw = tab_width();
    let b = doc.as_bytes();
    let (mut i, mut v) = (0usize, 0usize);
    // Por bloques: un bloque que acaba antes de voff se salta contando sólo sus tabs
    // (se vectoriza); el byte a byte queda para el último bloque.
    while i + BLOCK <= b.len() {
        let w = BLOCK + b[i..i + BLOCK].iter().filter(|&&c| c == b'\t').count() * (tw - 1);
        if v + w > voff {
            break;
        }
        v += w;
        i += BLOCK;
    }
    for (j, &c) in b[i..].iter().enumerate() {
        if v >= voff {
            return (i + j, 0);
        }
        let w = if c == b'\t' { tw } else { 1 };
        if v + w > voff {
            return (i + j, voff - v); // dentro del tab
        }
        v += w;
    }
    (b.len(), 0)
}

/// Traduce un cambio en la vista a un cambio en el documento.
/// Devuelve (índice, borrados, insertado, hay_que_redibujar).
pub fn view_edit_to_doc(doc: &str, vi: usize, vd: usize, ins: &str) -> (usize, usize, String, bool) {
    let (start, in_tab_a) = view_to_doc(doc, vi);
    let (mut end, in_tab_b) = view_to_doc(doc, vi + vd);
    if in_tab_b > 0 {
        end += 1; // el borrado llega a mitad de un tab: se lleva el tab entero
    }
    let end = end.max(start);
    // Si el cambio partió un tab o mete tabs, la vista ya no coincide con render(doc).
    let redraw = in_tab_a > 0 || in_tab_b > 0 || ins.contains('\t');
    (start, end - start, ins.to_string(), redraw)
}

/// Coincidencias de `needle` en `hay` (offsets en bytes), sin solaparse.
pub fn find_all(hay: &str, needle: &str, case: bool) -> Vec<(usize, usize)> {
    const MAX: usize = 10_000;
    if needle.is_empty() {
        return Vec::new();
    }
    if case {
        return hay.match_indices(needle).take(MAX).map(|(i, m)| (i, i + m.len())).collect();
    }
    if needle.is_ascii() {
        return find_ascii_nocase(hay, needle.as_bytes(), MAX);
    }
    find_unicode_nocase(hay, needle, MAX)
}

/// Sin distinguir mayúsculas con un patrón ASCII (lo normal): se salta de candidato en
/// candidato buscando la primera letra en sus dos formas, sin pasar el texto a minúsculas.
fn find_ascii_nocase(hay: &str, pat: &[u8], max: usize) -> Vec<(usize, usize)> {
    let h = hay.as_bytes();
    let (lo, up) = (pat[0].to_ascii_lowercase(), pat[0].to_ascii_uppercase());
    let mut out = Vec::new();
    let mut i = 0;
    while i + pat.len() <= h.len() {
        let Some(p) = h[i..=h.len() - pat.len()].iter().position(|&b| b == lo || b == up) else { break };
        let at = i + p;
        if h[at..at + pat.len()].eq_ignore_ascii_case(pat) {
            out.push((at, at + pat.len()));
            if out.len() >= max {
                break;
            }
            i = at + pat.len();
        } else {
            i = at + 1;
        }
    }
    out
}

/// Patrón con letras no ASCII: se compara carácter a carácter en minúsculas.
fn find_unicode_nocase(hay: &str, needle: &str, max: usize) -> Vec<(usize, usize)> {
    let pat: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    let mut out = Vec::new();
    let mut skip_to = 0;
    for (i, _) in hay.char_indices() {
        if i < skip_to {
            continue;
        }
        let mut k = 0;
        let mut end = i;
        for (j, c) in hay[i..].char_indices() {
            let mut ok = true;
            for lc in c.to_lowercase() {
                if k < pat.len() && pat[k] == lc {
                    k += 1;
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
            end = i + j + c.len_utf8();
            if k == pat.len() {
                break;
            }
        }
        if k == pat.len() {
            out.push((i, end));
            skip_to = end;
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

/// Marca de Ctrl+F: tramo [a, b) en bytes de la vista y su (línea, columna, largo) en caracteres.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub a: usize,
    pub b: usize,
    pub line: usize,
    pub col: usize,
    pub len: usize,
    pub current: bool,
}

/// Mueve las marcas con una edición de la vista ([vi, vi+vd) → `ins`) sin volver a buscar,
/// para que no salten mientras se escribe: las tocadas por la edición se quitan y las de
/// detrás se desplazan (bytes y línea; la columna sólo si siguen en la línea editada).
/// `view` es la vista ya cambiada y `removed_lines` los saltos de línea que se borraron.
/// Las marcas van en orden; el coste es el de las marcas más el de la línea editada.
pub fn shift_marks(marks: &mut Vec<Mark>, view: &str, vi: usize, vd: usize, ins: &str, removed_lines: usize) {
    let old_end = vi + vd;
    marks.retain(|m| m.b <= vi || m.a >= old_end);
    let added = ins.bytes().filter(|&b| b == b'\n').count();
    let (grow, shrink) = (ins.len(), vd);
    let mut same_line = true;
    let mut scanned = vi + ins.len();
    for m in marks.iter_mut().filter(|m| m.a >= old_end) {
        let a = m.a + grow - shrink;
        if same_line {
            if view.as_bytes()[scanned.min(a)..a].contains(&b'\n') {
                same_line = false;
            } else {
                scanned = a;
            }
        }
        if same_line {
            let start = view[..a].rfind('\n').map(|p| p + 1).unwrap_or(0);
            m.col = view[start..a].chars().count();
        }
        m.line = (m.line + added).saturating_sub(removed_lines);
        m.a = a;
        m.b = m.b + grow - shrink;
    }
}

/// (línea, columna, largo) en caracteres de cada tramo (ordenados) de la vista.
pub fn positions(view: &str, spans: &[(usize, usize)]) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::with_capacity(spans.len());
    let (mut line, mut line_start, mut scanned) = (0usize, 0usize, 0usize);
    for &(a, b) in spans {
        for (i, ch) in view[scanned..a].char_indices() {
            if ch == '\n' {
                line += 1;
                line_start = scanned + i + 1;
            }
        }
        scanned = a;
        out.push((line, view[line_start..a].chars().count(), view[a..b].chars().count()));
    }
    out
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn line_numbers(n: usize) -> String {
    let mut s = String::with_capacity(n * 4);
    for i in 1..=n.max(1) {
        if i > 1 {
            s.push('\n');
        }
        s.push_str(&i.to_string());
    }
    s
}

pub fn count_lines(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count() + 1
}

/// Color estable por huella.
pub fn color_for(fp: &str) -> slint::Color {
    const PALETTE: [(u8, u8, u8); 6] =
        [(0xe0, 0x6c, 0x75), (0x98, 0xc3, 0x79), (0xe5, 0xc0, 0x7b), (0x61, 0xaf, 0xef), (0xc6, 0x78, 0xdd), (0x56, 0xb6, 0xc2)];
    let h = fp.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    let (r, g, b) = PALETTE[h as usize % PALETTE.len()];
    slint::Color::from_rgb_u8(r, g, b)
}

#[cfg(test)]
mod tests {
    #[test]
    fn lineas_enormes_se_recortan_sin_tocar_las_normales() {
        assert!(super::clip_long_lines("corta\nnormal\n", 10).is_none(), "sin líneas largas: sin copia");
        let larga = "x".repeat(25);
        let t = format!("a\n{larga}\nb");
        let c = super::clip_long_lines(&t, 10).unwrap();
        let ls: Vec<&str> = c.split('\n').collect();
        assert_eq!(ls.len(), 3, "mismas líneas");
        assert_eq!(ls[0], "a");
        assert_eq!(ls[1], "xxxxxxxxxx … [línea recortada: 15 caracteres más]");
        assert_eq!(ls[2], "b");
        // Multibyte: se corta en un límite de carácter.
        let enes = "ñ".repeat(12);
        let c = super::clip_long_lines(&enes, 10).unwrap();
        assert!(c.starts_with(&"ñ".repeat(10)) && c.contains("2 caracteres más"));
        // 10 ñ son 20 bytes pero 10 caracteres: no se recorta.
        assert!(super::clip_long_lines(&"ñ".repeat(10), 10).is_none());
        assert_eq!(super::long_lines(&format!("{larga}\n{larga}\ncorta"), 10), 2, "para el aviso");
        // Idempotente: recortar lo ya recortado no anida la marca.
        let una = super::clip_long_lines(&t, 10).unwrap();
        assert_eq!(super::clip_long_lines(&una, 10).unwrap(), una);
        let mucho = "y".repeat(338_944);
        assert!(super::clip_long_lines(&mucho, 10).unwrap().ends_with("338\u{a0}934 caracteres más]"));
        assert_eq!(super::miles(10_000), "10\u{a0}000");
        assert_eq!(super::miles(999), "999");
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn diferencias() {
        assert_eq!(diff("hola", "hola"), None);
        assert_eq!(diff("hola", "hoxla"), Some((2, 0, "x".into())));
        assert_eq!(diff("hola", "hla"), Some((1, 1, String::new())));
        assert_eq!(diff("aaa", "aaaa"), Some((3, 0, "a".into())));
        // Cambiar una letra acentuada por otra que comparte el primer byte
        let (i, d, ins) = diff("añb", "aéb").unwrap();
        assert_eq!((i, d, ins.as_str()), (1, 2, "é"));
        let mut s = "añb".to_string();
        s.replace_range(i..i + d, &ins);
        assert_eq!(s, "aéb");
    }

    #[test]
    fn deltas_y_offsets() {
        let ops = vec![json!({"retain": 2}), json!({"insert": "XY"}), json!({"delete": 1})];
        assert_eq!(apply_ops("abcd", &ops).as_deref(), Some("abXYd"));
        assert_eq!(apply_ops("a", &ops), None, "un delta que no casa se detecta");
        assert_eq!(transform_offset(1, &ops), 1);
        assert_eq!(transform_offset(2, &ops), 4);
        assert_eq!(transform_offset(4, &ops), 5);
        assert_eq!(shift_offset(5, 1, 2, 0), 3);
        assert_eq!(shift_offset(2, 1, 2, 3), 4);
    }

    #[test]
    fn tabuladores() {
        let doc = "a\tb\n\tc";
        let view = render(doc);
        assert_eq!(view, "a    b\n    c");
        assert_eq!(doc_to_view(doc, 2), 5); // la "b"
        assert_eq!(view_to_doc(doc, 5), (2, 0));
        assert_eq!(view_to_doc(doc, 3), (1, 2)); // dentro del primer tab
        // Escribir "x" delante de la b (vista 5) ⇒ documento 2
        assert_eq!(view_edit_to_doc(doc, 5, 0, "x"), (2, 0, "x".into(), false));
        // Retroceso en mitad del tab (borra 1 espacio de la vista) ⇒ borra el tab
        assert_eq!(view_edit_to_doc(doc, 4, 1, ""), (1, 1, String::new(), true));
        // Tab escrito por el usuario ⇒ redibujar
        assert!(view_edit_to_doc(doc, 0, 0, "\t").3);
    }

    #[test]
    fn buscar() {
        assert_eq!(find_all("Hola hola HOLA", "hola", true), vec![(5, 9)]);
        assert_eq!(find_all("Hola hola HOLA", "hola", false).len(), 3);
        assert_eq!(find_all("aaaa", "aa", true), vec![(0, 2), (2, 4)]);
        assert_eq!(find_all("Árbol y árbol", "árbol", false), vec![(0, 6), (9, 15)]);
        assert!(find_all("x", "", false).is_empty());
    }

    #[test]
    fn posiciones() {
        let v = "ab\nxñab\nab";
        let m = find_all(v, "ab", true);
        assert_eq!(positions(v, &m), vec![(0, 0, 2), (1, 2, 2), (2, 0, 2)]);
    }

    #[test]
    fn lineas() {
        assert_eq!(line_col("ab\n    ñx", 9), (1, 5));
        assert_eq!(line_col("ab", 99), (0, 2));
        assert_eq!(line_numbers(3), "1\n2\n3");
        assert_eq!(count_lines("a\nb\n"), 3);
    }

    #[test]
    fn tramos_de_seleccion() {
        let v = "abc\n\ndef";
        assert_eq!(selection_spans(v, 1, 7, 0, 10), vec![(0, 1, 3), (1, 0, 1), (2, 0, 2)]);
        assert_eq!(selection_spans(v, 7, 1, 1, 1), vec![(1, 0, 1)]);
        assert!(selection_spans(v, 2, 2, 0, 10).is_empty());
    }

    /// Versión de referencia (byte a byte) de view_to_doc.
    fn view_to_doc_lento(doc: &str, voff: usize) -> (usize, usize) {
        let mut v = 0usize;
        for (i, b) in doc.bytes().enumerate() {
            if v >= voff {
                return (i, 0);
            }
            let w = if b == b'\t' { tab_width() } else { 1 };
            if v + w > voff {
                return (i, voff - v);
            }
            v += w;
        }
        (doc.len(), 0)
    }

    #[test]
    fn vista_a_documento_por_bloques() {
        let docs = [
            String::new(),
            "\t".repeat(70),
            "fn a() {\n\tlet x = 1;\n}\n".repeat(20),
            format!("{}\t{}", "a".repeat(63), "b".repeat(130)),
            "sin tabuladores ñandú ".repeat(10),
        ];
        for doc in &docs {
            let vlen = render(doc).len();
            for voff in 0..=vlen + 3 {
                assert_eq!(view_to_doc(doc, voff), view_to_doc_lento(doc, voff), "voff {voff} en {doc:?}");
            }
        }
    }

    #[test]
    fn diferencias_largas() {
        // Más largas que un bloque: el prefijo y el sufijo se comparan por bloques.
        let base: String = (0..500).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        for at in [0, 1, 63, 64, 65, 128, 300, 499, 500] {
            let mut new = base.clone();
            new.insert_str(at, "XYZ");
            assert_eq!(diff(&base, &new), Some((at, 0, "XYZ".into())), "insertar en {at}");
            assert_eq!(diff(&new, &base), Some((at, 3, String::new())), "borrar en {at}");
        }
        // Repeticiones: el sufijo no puede comerse el prefijo.
        let a = "ab".repeat(100);
        let b = "ab".repeat(101);
        let (i, d, ins) = diff(&a, &b).unwrap();
        let mut s = a.clone();
        s.replace_range(i..i + d, &ins);
        assert_eq!(s, b);
        // Multibyte en el límite de un bloque.
        let a = format!("{}ñ{}", "x".repeat(63), "y".repeat(100));
        let b = format!("{}é{}", "x".repeat(63), "y".repeat(100));
        let (i, d, ins) = diff(&a, &b).unwrap();
        assert_eq!((i, d, ins.as_str()), (63, 2, "é"));
    }

    #[test]
    fn buscar_sin_mayusculas_ascii() {
        let casos = [
            ("Hola hola HOLA hOlA", "hola"),
            ("aaaaaaaaab", "aab"),
            ("ñandú Ñandú NANDU nandu", "nandu"),
            ("fin", "finales"),
            ("x.y.z", "."),
            ("árbol Total TOTAL total_", "total"),
        ];
        for (hay, pat) in casos {
            assert_eq!(find_ascii_nocase(hay, pat.as_bytes(), 10_000), find_unicode_nocase(hay, pat, 10_000), "{pat} en {hay}");
        }
        assert_eq!(find_all("aAaA", "aa", false), vec![(0, 2), (2, 4)]);
        // Texto grande y patrón casi coincidente (el caso malo de la búsqueda ingenua).
        let big = "a".repeat(2_000_000) + "B";
        let t = std::time::Instant::now();
        assert_eq!(find_all(&big, "aaaaaaab", false), vec![(1_999_993, 2_000_001)]);
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
        assert_eq!(find_all(&big, "A", false).len(), 10_000, "tope de coincidencias");
    }

    fn marcas(view: &str, q: &str) -> Vec<Mark> {
        let found = find_all(view, q, true);
        positions(view, &found)
            .into_iter()
            .zip(&found)
            .map(|((line, col, len), &(a, b))| Mark { a, b, line, col, len, current: false })
            .collect()
    }

    #[test]
    fn marcas_se_mueven_con_la_edicion() {
        let old = "uno dos\ndos tres dos\nfin dos\n";
        // (índice, borrados, insertado): las marcas movidas tienen que coincidir con buscar de nuevo.
        for (vi, vd, ins) in [(0, 0, "x"), (4, 0, "ñ\n"), (8, 3, ""), (12, 1, "TRES"), (0, 8, ""), (21, 0, "\n\n"), (7, 1, "")] {
            let mut view = old.to_string();
            let removed = old[vi..vi + vd].matches('\n').count();
            view.replace_range(vi..vi + vd, ins);
            let mut m = marcas(old, "dos");
            shift_marks(&mut m, &view, vi, vd, ins, removed);
            let fresh: Vec<Mark> = marcas(&view, "dos");
            // Las que la edición tocó desaparecen; las demás están donde buscaría de nuevo.
            for x in &m {
                assert!(fresh.contains(x), "{x:?} tras ({vi},{vd},{ins:?}): {fresh:?}");
            }
            let touched = marcas(old, "dos").iter().filter(|x| !(x.b <= vi || x.a >= vi + vd)).count();
            assert_eq!(m.len() + touched, marcas(old, "dos").len());
        }
    }

    #[test]
    fn tecla_aplicada_al_espejo() {
        let text = "fn main() {\n\tlet x = 1;\n}\n".to_string();
        let mut ed = Editor { path: "a.rs".into(), view: render(&text), text, ..Default::default() };
        let mut ts = crate::syntax::TsDoc::for_path("a.rs").unwrap();
        ts.reparse(&ed.text);
        ed.ts = Some(ts);
        ed.cursors.push(("fp".into(), "ana".into(), 25));
        // Pinta una vez (llena la caché) y escribe un comentario al final de la línea 1.
        crate::syntax::runs_cached(&ed.text, &ed.path, ed.ts.as_ref(), &ed.sem, 0, 10, 4, &mut ed.hl);
        let at = ed.view.find(';').unwrap() + 1;
        let mut nv = ed.view.clone();
        nv.insert_str(at, " // nota");
        let le = apply_local_edit(&mut ed, &nv).unwrap();
        assert_eq!(le.index, ed.text.find(';').unwrap() + 1);
        assert_eq!((le.delete, le.insert.as_str(), le.redraw), (0, " // nota", false));
        assert_eq!(ed.view, nv);
        assert_eq!(ed.view, render(&ed.text));
        assert_eq!(ed.sent_seq, 1);
        assert_eq!(ed.cursors[0].2, 25 + 8, "el cursor remoto de detrás se mueve");
        let r = crate::syntax::runs_cached(&ed.text, &ed.path, ed.ts.as_ref(), &ed.sem, 0, 10, 4, &mut ed.hl);
        assert!(r.iter().any(|x| x.text == "// nota" && x.kind == crate::highlight::Kind::Comment));
        // Un tab escrito en la vista: hay que redibujar, y la vista vuelve a ser render(doc).
        let mut nv = ed.view.clone();
        nv.insert(0, '\t');
        let le = apply_local_edit(&mut ed, &nv).unwrap();
        assert!(le.redraw);
        assert!(ed.text.starts_with("\tfn main"));
        assert_eq!(ed.view, render(&ed.text));
        // Sin cambios: nada.
        let same = ed.view.clone();
        assert!(apply_local_edit(&mut ed, &same).is_none());
    }

    #[test]
    fn ventana_del_editor() {
        // Archivo pequeño: el TextInput tiene todo, como siempre.
        let small = "a\n\tb\nñ".to_string();
        let w = window_for(&small, 0, 10);
        assert_eq!((w.off, w.len, w.windowed()), (0, small.len(), false));
        // 1000 líneas con tabs y multibyte (ñ y emoji).
        let view = render(&(0..1000).map(|i| format!("\tlínea ñ {i} 😀")).collect::<Vec<_>>().join("\n"));
        let w = window_for(&view, 500, 40);
        assert!(w.windowed());
        assert_eq!((w.line, w.lines, w.total), (350, 340, 1000));
        let text = &view[w.off..w.off + w.len];
        assert_eq!(text.lines().count(), w.lines);
        assert!(text.starts_with("    línea ñ 350 "), "{}", &text[..20]);
        assert!(text.ends_with("línea ñ 689 😀"));
        // Offsets de la ventana ↔ de la vista.
        let v500 = view.match_indices('\n').nth(499).unwrap().0 + 1;
        let local = w.local(v500);
        assert_eq!(w.off + local, v500);
        assert_eq!(&text[local..local + 11], &view[v500..v500 + 11]);
        // Lo de fuera se pega al borde.
        assert_eq!((w.local(0), w.local(view.len())), (0, w.len));
        assert!(!w.contains(0) && w.contains(v500));
        // Al final llega hasta el último byte; al principio empieza en 0.
        let w = window_for(&view, 990, 40);
        assert_eq!((w.off + w.len, w.line + w.lines), (view.len(), 1000));
        let w = window_for(&view, 0, 40);
        assert_eq!((w.line, w.off, w.lines), (0, 0, 190));
    }

    #[test]
    fn teclas_en_la_ventana() {
        let doc = (0..1000).map(|i| format!("\tfila {i} ñ")).collect::<Vec<_>>().join("\n");
        let mut ed = Editor { path: "a.txt".into(), view: render(&doc), text: doc.clone(), ..Default::default() };
        let mut w = window_for(&ed.view, 500, 40);
        // Escribir "😀x" detrás del tab de la línea 500, en el texto del TextInput (la ventana).
        let mut win = ed.view[w.off..w.off + w.len].to_string();
        let at = w.local(ed.view.match_indices('\n').nth(499).unwrap().0 + 1) + 4;
        win.insert_str(at, "😀x");
        let le = apply_window_edit(&mut ed, w.off, w.len, &win, Some(at + "😀x".len())).unwrap();
        w.grow(&le);
        assert_eq!(&ed.view[w.off..w.off + w.len], win, "la ventana sigue casando con la vista");
        assert!(ed.text.contains("\t😀xfila 500 ñ"));
        assert_eq!(le.index, doc.match_indices('\n').nth(499).unwrap().0 + 2, "el tab es 1 byte en el documento");
        // Intro dentro de la ventana: una línea más.
        let mut win2 = win.clone();
        win2.insert(at, '\n');
        let le = apply_window_edit(&mut ed, w.off, w.len, &win2, Some(at + 1)).unwrap();
        w.grow(&le);
        assert_eq!((w.lines, w.total), (341, 1001));
        assert_eq!(&ed.view[w.off..w.off + w.len], win2);
        assert_eq!(count_lines(&ed.text), 1001);
        // Selección que sale de la ventana (de la línea 10 a la 600) y se escribe «Z» encima:
        // el TextInput sólo sustituye su parte; se sustituye la selección entera.
        let lo = ed.view.match_indices('\n').nth(9).unwrap().0 + 1;
        let hi = ed.view.match_indices('\n').nth(599).unwrap().0 + 1;
        assert!(!w.contains(lo) && w.contains(hi));
        let old = ed.view[w.off..w.off + w.len].to_string();
        let (la, lb) = (w.local(lo), w.local(hi));
        let mut typed = old.clone();
        typed.replace_range(la..lb, "Z");
        let ins = replaced_selection(&old, &typed, la, lb).unwrap();
        assert_eq!(ins, "Z");
        let expected = format!("{}Z{}", &ed.view[..lo], &ed.view[hi..]);
        apply_view_edit(&mut ed, lo, hi - lo, ins);
        assert_eq!(ed.view, expected);
        assert_eq!(ed.view, render(&ed.text));
        // Ctrl+A y borrar: todo el documento, aunque el TextInput sólo vea su ventana.
        let n = ed.view.len();
        let w = window_for(&ed.view, 100, 40);
        let old = ed.view[w.off..w.off + w.len].to_string();
        let ins = replaced_selection(&old, "", w.local(0), w.local(n)).unwrap();
        apply_view_edit(&mut ed, 0, n, ins);
        assert!(ed.text.is_empty() && ed.view.is_empty());
        // Lo que no es sustituir la selección no se toma por ello.
        assert_eq!(replaced_selection("abcdef", "abXdef", 1, 2), None);
        assert_eq!(replaced_selection("abcdef", "aXYdef", 1, 3), Some("XY".into()));
        assert_eq!(line_numbers_from(9, 3), "10\n11\n12");
    }

    /// Simula el TextInput con la ventana (como local_edit_window y vista::reload): cada tecla
    /// (None = retroceso) va al cursor local, y el documento se compara con un String de referencia.
    fn teclear_en_ventana(ed: &mut Editor, first: usize, view_at: usize, keys: &[Option<char>]) {
        let mut w = window_for(&ed.view, first, 40);
        assert!(w.windowed() && w.contains(view_at));
        let mut win = ed.view[w.off..w.off + w.len].to_string();
        let mut caret = w.local(view_at);
        let mut reference = ed.text.clone();
        let mut dcar = view_to_doc(&ed.text, view_at).0;
        for key in keys {
            match key {
                Some(c) => {
                    win.insert(caret, *c);
                    caret += c.len_utf8();
                }
                None => {
                    let p = win[..caret].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                    win.replace_range(p..caret, "");
                    caret = p;
                }
            }
            let le = apply_window_edit(ed, w.off, w.len, &win, Some(caret)).expect("la tecla cambia el texto");
            if le.redraw {
                let c = doc_to_view(&ed.text, le.index + le.insert.len());
                w = window_for(&ed.view, first, 40);
                win = ed.view[w.off..w.off + w.len].to_string();
                caret = w.local(c);
            } else {
                w.grow(&le);
            }
            assert_eq!(&ed.view[w.off..w.off + w.len], win, "la ventana no casa tras {key:?}");
            match key {
                Some(c) => {
                    reference.insert(dcar, *c);
                    dcar += c.len_utf8();
                }
                None => {
                    let p = reference[..dcar].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                    reference.replace_range(p..dcar, "");
                    dcar = p;
                }
            }
            assert!(ed.text == reference, "el documento no quedó bien tras {key:?}");
            assert_eq!(ed.view, render(&ed.text));
        }
    }

    #[test]
    fn deshacer_hasta_lo_guardado_deja_limpio() {
        let doc = "def f():\n\treturn 1\n".to_string();
        let mut ed = Editor { path: "a.py".into(), view: render(&doc), text: doc.clone(), ..Default::default() };
        // Sin huella (nunca abierto de disco): cualquier texto cuenta como modificado.
        assert!(!ed.matches_saved(&doc));
        ed.set_saved();
        assert!(!ed.dirty && ed.matches_saved(&doc));
        // Escribir: modificado.
        let v = ed.view.replacen("1", "12", 1);
        apply_local_edit(&mut ed, &v).unwrap();
        assert!(ed.refresh_dirty() && ed.dirty);
        assert!(!ed.refresh_dirty(), "sin cambio de estado no hay que redibujar pestañas");
        // Deshacer a mano hasta lo guardado: limpio.
        let v = ed.view.replacen("12", "1", 1);
        apply_local_edit(&mut ed, &v).unwrap();
        assert!(ed.refresh_dirty() && !ed.dirty);
        // Rehacer (texto del core, como doc.redo): otra vez modificado.
        assert!(!ed.matches_saved("def f():\n\treturn 12\n"));
        // Misma longitud y otro contenido: modificado (no basta la longitud).
        assert!(!ed.matches_saved("def g():\n\treturn 1\n"));
        // Guardar con el cambio: lo nuevo es lo guardado, y volver a lo viejo ya es un cambio.
        ed.text = "def f():\n\treturn 12\n".into();
        ed.set_saved();
        assert!(!ed.dirty && !ed.matches_saved(&doc));
    }

    /// El cursor propio va en líneas y columnas (caret-row, caret-col) y sus píxeles salen de
    /// lh y cw: así se recoloca al cambiar la fuente o el tamaño. Nadie debe fijar sus píxeles.
    /// Zonas de conflicto: pasadas desde main.slint y pintadas en líneas del documento (como
    /// git-marks), con el velo que atenúa las líneas marcadoras.
    #[test]
    fn zonas_de_conflicto_pintadas() {
        let editor = include_str!("../ui/editor.slint");
        let main = include_str!("../ui/main.slint");
        assert!(main.contains("conflict-zones: root.editor-conflict-zones;"));
        assert!(editor.contains("in property <[GitMark]> conflict-zones;"));
        assert_eq!(editor.matches("for z in root.conflict-zones").count(), 2, "fondo y velo");
        assert!(editor.contains("y: root.pad + z.line * root.lh;"));
        for color in ["#2ea04326", "#2f81f726", "#8b949e1a", "#8b949e14"] {
            assert!(editor.contains(color), "{color}");
        }
    }

    #[test]
    fn cursor_propio_sigue_a_la_fuente() {
        let slint = include_str!("../ui/editor.slint");
        assert!(slint.contains("property <length> caret-x: root.caret-col * root.cw;"));
        assert!(slint.contains("property <length> caret-y: root.caret-row * root.lh;"));
        assert!(!slint.contains("root.caret-x ="), "caret-x se calcula, no se asigna");
        assert!(!slint.contains("root.caret-y ="), "caret-y se calcula, no se asigna");
        // Las demás capas también en líneas y columnas.
        for capa in ["for s in root.selection", "for d in root.diags", "for m in root.marks", "for b in root.breakpoints"] {
            let i = slint.find(capa).expect(capa);
            let cuerpo: String = slint[i..].chars().take(300).collect();
            assert!(cuerpo.contains("* root.lh"), "{capa} no usa el alto de línea");
        }
    }

    #[test]
    fn ventana_intro_tab_y_retrocesos() {
        let doc = (0..500).map(|i| format!("\tfila {i};")).collect::<Vec<_>>().join("\n");
        let mut ed = Editor { path: "a.txt".into(), view: render(&doc), text: doc, ..Default::default() };
        // Fin de la línea 250 (detrás va otro «\n» y la siguiente empieza con tab):
        // Intro, Tab, texto y dos retrocesos.
        let at = ed.view.match_indices('\n').nth(250).unwrap().0;
        let mut keys: Vec<Option<char>> = "\n\tlet x = 1;".chars().map(Some).collect();
        keys.extend([None, None]);
        teclear_en_ventana(&mut ed, 240, at, &keys);
        assert!(ed.text.contains("\tfila 250;\n\tlet x = \n\tfila 251;"));
        // Un espacio delante de los espacios que dibujan un tab: va delante del tab, no detrás.
        let at = ed.view.find("    fila 400;").unwrap();
        teclear_en_ventana(&mut ed, 390, at, &[Some(' '), Some('y'), None, Some(' ')]);
        assert!(ed.text.contains("\n  \tfila 400;"));
        // diff_at: con el cursor, la diferencia que acaba en él.
        assert_eq!(diff_at("a    b", "a     b", Some(2)), Some((1, 0, " ".into())));
        assert_eq!(diff("a    b", "a     b"), Some((5, 0, " ".into())));
        assert_eq!(diff_at("x\n\ny", "x\n\n\ny", Some(2)), Some((1, 0, "\n".into())));
        assert_eq!(diff_at("aaa", "aa", Some(0)), Some((0, 1, String::new())));
    }

    /// Como presupuesto_de_escritura, pero por el camino del editor virtualizado: lo que se
    /// manda a Slint en cada tecla es la ventana (≤ WIN_MIN líneas), no el documento entero.
    #[test]
    #[ignore = "lento sin optimizar: cargo test --profile rapido -p colabide-ui presupuesto -- --ignored"]
    fn presupuesto_con_ventana() {
        use std::time::{Duration, Instant};
        let text = rust_grande(50_000);
        let mut ed = Editor { path: "grande.rs".into(), view: render(&text), text, ..Default::default() };
        let mut ts = crate::syntax::TsDoc::for_path(&ed.path).expect("gramática de Rust");
        ts.reparse(&ed.text);
        ed.ts = Some(ts);
        let mut keys: Vec<Option<char>> = "\n\tlet valor_nuevo = calcular(10, 20) + 3;".chars().map(Some).collect();
        keys.truncate(38);
        keys.extend([None, None]);
        let mut times: Vec<Duration> = Vec::new();
        let mut max_lines = 0;
        let mut reference = ed.text.clone();
        for line in [100usize, 25_000, 49_000] {
            let first = line.saturating_sub(20);
            // Al llegar con el scroll: ventana nueva y lo visible pintado (no se mide).
            let mut w = window_for(&ed.view, first, 62);
            let mut win = ed.view[w.off..w.off + w.len].to_string();
            crate::syntax::runs_cached(&ed.text, &ed.path, ed.ts.as_ref(), &ed.sem, first, 62, 4, &mut ed.hl);
            let mut caret = w.local(ed.view.match_indices('\n').nth(line).unwrap().0);
            let mut dcar = view_to_doc(&ed.text, w.off + caret).0;
            for key in &keys {
                // Lo que hace el TextInput: cambia su texto y mueve su cursor (no se deduce
                // de la diferencia, que es ambigua con texto repetido).
                match key {
                    Some(c) => {
                        win.insert(caret, *c);
                        caret += c.len_utf8();
                    }
                    None => {
                        let p = win[..caret].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                        win.replace_range(p..caret, "");
                        caret = p;
                    }
                }
                let t = Instant::now();
                let le = apply_window_edit(&mut ed, w.off, w.len, &win, Some(caret)).expect("la tecla cambia el texto");
                if le.redraw {
                    // Tab: la vista se redibuja y la ventana se rehace con el cursor detrás (vista::reload).
                    let c = doc_to_view(&ed.text, le.index + le.insert.len());
                    w = window_for(&ed.view, first, 62);
                    win = ed.view[w.off..w.off + w.len].to_string();
                    caret = w.local(c);
                } else {
                    w.grow(&le);
                }
                let lines = count_lines(&ed.text);
                let runs = crate::syntax::runs_cached(&ed.text, &ed.path, ed.ts.as_ref(), &ed.sem, first, 62, 4, &mut ed.hl);
                times.push(t.elapsed());
                assert!(lines > 50_000 && !runs.is_empty());
                assert!(ed.view[w.off..w.off + w.len] == win, "la ventana dejó de casar con la vista");
                max_lines = max_lines.max(count_lines(&win));
                // Las mismas teclas a mano en el documento.
                match key {
                    Some(c) => {
                        reference.insert(dcar, *c);
                        dcar += c.len_utf8();
                    }
                    None => {
                        let p = reference[..dcar].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                        reference.replace_range(p..dcar, "");
                        dcar = p;
                    }
                }
                assert!(ed.text == reference, "la tecla {key:?} no quedó bien en la línea {line}");
            }
            if let Some(ts) = ed.ts.as_mut() {
                ts.parse_pending(&ed.text);
            }
        }
        assert_eq!(ed.view, render(&ed.text));
        assert_eq!(ed.text.matches("let valor_nuevo = calcular(10, 2").count(), 3);
        times.sort();
        let p95 = times[(times.len() * 95).div_ceil(100) - 1];
        eprintln!("presupuesto con ventana: p50 {:?}, p95 {:?}, texto en Slint ≤ {max_lines} líneas", times[times.len() / 2], p95);
        assert!(max_lines <= WIN_MIN, "al TextInput van {max_lines} líneas");
        assert!(p95 < Duration::from_millis(8), "p95 {p95:?} ≥ 8 ms");
    }

    /// Archivo Rust sintético de `lines` líneas (bloques de 10 con tabs, comentarios y cadenas).
    fn rust_grande(lines: usize) -> String {
        let mut s = String::with_capacity(lines * 36);
        // Cabecera de 3 líneas: así las líneas 100, 25.000 y 49.000 caen dentro de una función.
        s.push_str("//! Archivo grande de prueba.\nuse std::fmt::Write;\n\n");
        for k in 0..lines / 10 {
            s.push_str(&format!(
                "/// Función número {k}.\npub fn funcion_{k}(x: i32, nombre: &str) -> i32 {{\n\tlet mut total = x * 2 + {k};\n\tif nombre.len() > 3 {{\n\t\ttotal += nombre.len() as i32; // suma\n\t}}\n\tlet texto = format!(\"{{}} {{}}\", nombre, total);\n\tprintln!(\"{{texto}}\");\n\ttotal\n}}\n"
            ));
        }
        s
    }

    /// Presupuesto de escritura (idea de rscode): 40 teclas en las líneas 100, 25.000 y 49.000
    /// de un archivo de 50.000 líneas, por las mismas funciones que local_edit + el resaltado
    /// de lo visible + mover las marcas de Ctrl+F. p95 < 16 ms (un fotograma a 60 Hz).
    #[test]
    #[ignore = "lento sin optimizar: cargo test --profile rapido -p colabide-ui presupuesto -- --ignored"]
    fn presupuesto_de_escritura() {
        use std::time::{Duration, Instant};
        let text = rust_grande(50_000);
        assert!(count_lines(&text) > 50_000);
        let mut ed = Editor { path: "grande.rs".into(), view: render(&text), text, ..Default::default() };
        let mut ts = crate::syntax::TsDoc::for_path(&ed.path).expect("gramática de Rust");
        ts.reparse(&ed.text);
        ed.ts = Some(ts);
        let mut marks = marcas(&ed.view, "total");
        marks.truncate(2000);
        let mut keys: Vec<Option<char>> = "\n\tlet valor_nuevo = calcular(10, 20) + 3;".chars().map(Some).collect();
        keys.truncate(38);
        keys.extend([None, None]); // dos retrocesos
        assert_eq!(keys.len(), 40);
        let mut times: Vec<Duration> = Vec::new();
        // Texto de referencia: las mismas teclas aplicadas a mano en el documento.
        let mut reference = ed.text.clone();
        for line in [100usize, 25_000, 49_000] {
            // Fin de la línea `line` en la vista; el cursor se sigue en el documento
            // (como la UI), no se deduce de la diferencia (que es ambigua con «\n» delante de «\n»).
            let mut caret = ed.view.match_indices('\n').nth(line).unwrap().0;
            let mut dcar = view_to_doc(&ed.text, caret).0;
            let first = line.saturating_sub(20);
            // Como al llegar con el scroll (no se mide): se pinta lo visible una vez.
            crate::syntax::runs_cached(&ed.text, &ed.path, ed.ts.as_ref(), &ed.sem, first, 62, 4, &mut ed.hl);
            for key in &keys {
                let mut nv = ed.view.clone();
                match key {
                    Some(c) => nv.insert(caret, *c),
                    None => {
                        let p = nv[..caret].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                        nv.replace_range(p..caret, "");
                    }
                }
                let t = Instant::now();
                let le = apply_local_edit(&mut ed, &nv).expect("la tecla cambia el texto");
                let lines = count_lines(&ed.text); // update_lines
                if le.redraw {
                    marks = marcas(&ed.view, "total");
                    marks.truncate(2000);
                } else {
                    shift_marks(&mut marks, &ed.view, le.view_index, le.view_delete, &le.view_insert, le.view_removed_lines);
                }
                let runs = crate::syntax::runs_cached(&ed.text, &ed.path, ed.ts.as_ref(), &ed.sem, first, 62, 4, &mut ed.hl);
                times.push(t.elapsed());
                assert!(lines > 50_000 && !runs.is_empty());
                match key {
                    Some(c) => {
                        reference.insert(dcar, *c);
                        dcar += c.len_utf8();
                    }
                    None => {
                        let p = reference[..dcar].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                        reference.replace_range(p..dcar, "");
                        dcar = p;
                    }
                }
                assert!(ed.text == reference, "el editor no aplicó bien la tecla {key:?} en la línea {line}");
                caret = doc_to_view(&ed.text, dcar);
            }
            // Lo que hace el temporizador de main.rs (ts_parse_soon) fuera de la tecla.
            let t = Instant::now();
            if let Some(ts) = ed.ts.as_mut() {
                ts.parse_pending(&ed.text);
            }
            eprintln!("presupuesto: reanálisis aplazado en la línea {line}: {:?}", t.elapsed());
        }
        assert_eq!(ed.view, render(&ed.text));
        assert_eq!(ed.text.matches("let valor_nuevo = calcular(10, 2").count(), 3);
        times.sort();
        let p95 = times[(times.len() * 95).div_ceil(100) - 1];
        let p50 = times[times.len() / 2];
        eprintln!("presupuesto: {} teclas, p50 {:?}, p95 {:?}, máx {:?}", times.len(), p50, p95, times[times.len() - 1]);
        assert!(p95 < Duration::from_millis(16), "p95 {p95:?} ≥ 16 ms");
    }
}
