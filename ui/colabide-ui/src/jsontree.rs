//! JSON troceado en nodos en su orden (sin serde_json, que podría reordenar las claves) con dos
//! formas de verlo:
//! - el árbol de filas (Tree::rows), con tope de filas;
//! - la vista de código (Doc + ui/jsonview.slint) con el aspecto del editor de VS Code: texto
//!   sangrado a 2 espacios, números de línea, flechas de plegado, colores Dark+/Light+, pares de
//!   corchetes por nivel y guías de sangría. Se usa en el gestor de BD (Datos y Resultados) y en la
//!   respuesta del cliente de APIs. Sólo se generan las líneas de la ventana visible (Rust da
//!   [first, first + count) al desplazar) y lo plegado ni se recorre (cada nodo sabe dónde acaba).

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Obj,
    Arr,
    Str,
    Num,
    Lit,
}

impl Kind {
    pub fn container(self) -> bool {
        matches!(self, Kind::Obj | Kind::Arr)
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub depth: usize,
    /// Clave en su objeto (sin comillas) o índice en su array; vacía en la raíz.
    pub key: String,
    /// La clave es un índice de array.
    pub index: bool,
    pub kind: Kind,
    /// Valor de los escalares, tal cual (recortado a MAX_TEXT caracteres).
    #[allow(dead_code)]
    pub text: String,
    /// Hijos de objetos y arrays.
    pub count: usize,
    /// Primer nodo después de su subárbol.
    pub end: usize,
    /// Nodo padre (usize::MAX en la raíz).
    pub parent: usize,
    /// Es el último de su objeto o array (no lleva coma detrás).
    pub last: bool,
    /// Trozo del texto original: [a, b) (los escalares, tal cual; los contenedores, de llave a llave).
    pub a: usize,
    pub b: usize,
}

/// Una fila visible (árbol de filas: hoy sólo lo usan las pruebas; la vista es Doc).
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub node: usize,
    pub depth: usize,
    pub key: String,
    pub index: bool,
    pub kind: Kind,
    pub text: String,
    pub open: bool,
}

pub struct Tree {
    pub nodes: Vec<Node>,
    closed: Vec<bool>,
}

/// Más nodos que esto: se queda en la vista de texto (la respuesta ya viene cortada a 2 MB).
pub const MAX_NODES: usize = 200_000;
/// Anidamiento máximo (el troceado es recursivo).
pub const MAX_DEPTH: usize = 256;
/// Caracteres de cada valor en la fila (el valor entero está en la vista de texto).
pub const MAX_TEXT: usize = 300;
/// Filas visibles como mucho (el resto se resume en una fila «… y N más»).
#[allow(dead_code)]
pub const MAX_ROWS: usize = 5_000;
/// Con más nodos que esto, al abrir sólo se despliegan los dos primeros niveles.
const OPEN_ALL_UNDER: usize = 2_000;

fn clip(s: &str) -> String {
    match s.char_indices().nth(MAX_TEXT) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    nodes: Vec<Node>,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    /// Cadena entre comillas: devuelve su contenido tal cual (con los escapes).
    fn string(&mut self) -> Option<&'a str> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        let start = self.i + 1;
        let mut i = start;
        while i < self.b.len() {
            match self.b[i] {
                b'"' => {
                    self.i = i + 1;
                    return Some(&self.s[start..i]);
                }
                b'\\' => i += 2,
                c if c < 0x20 => return None,
                _ => i += 1,
            }
        }
        None
    }

    fn scalar(&mut self, depth: usize, key: String, index: bool, parent: usize, kind: Kind, a: usize) {
        let text = clip(&self.s[a..self.i]);
        self.nodes.push(Node { depth, key, index, kind, text, count: 0, end: 0, parent, last: false, a, b: self.i });
    }

    fn value(&mut self, depth: usize, key: String, index: bool, parent: usize) -> Option<()> {
        if depth > MAX_DEPTH || self.nodes.len() >= MAX_NODES {
            return None;
        }
        self.ws();
        let at = self.nodes.len();
        match *self.b.get(self.i)? {
            c @ (b'{' | b'[') => {
                let obj = c == b'{';
                let close = if obj { b'}' } else { b']' };
                let kind = if obj { Kind::Obj } else { Kind::Arr };
                self.nodes.push(Node { depth, key, index, kind, text: String::new(), count: 0, end: 0, parent, last: false, a: self.i, b: 0 });
                self.i += 1;
                self.ws();
                let mut n = 0;
                let mut last = None;
                if self.b.get(self.i) == Some(&close) {
                    self.i += 1;
                } else {
                    loop {
                        self.ws();
                        if obj {
                            let k = self.string()?.to_string();
                            self.ws();
                            if self.b.get(self.i) != Some(&b':') {
                                return None;
                            }
                            self.i += 1;
                            last = Some(self.nodes.len());
                            self.value(depth + 1, k, false, at)?;
                        } else {
                            last = Some(self.nodes.len());
                            self.value(depth + 1, n.to_string(), true, at)?;
                        }
                        n += 1;
                        self.ws();
                        match self.b.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(x) if *x == close => {
                                self.i += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                if let Some(l) = last {
                    self.nodes[l].last = true;
                }
                self.nodes[at].count = n;
                self.nodes[at].b = self.i;
            }
            b'"' => {
                let start = self.i;
                self.string()?;
                self.scalar(depth, key, index, parent, Kind::Str, start);
            }
            b'-' | b'0'..=b'9' => {
                let start = self.i;
                while self.i < self.b.len() && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                    self.i += 1;
                }
                self.s[start..self.i].parse::<f64>().ok()?;
                self.scalar(depth, key, index, parent, Kind::Num, start);
            }
            _ => {
                let lit = ["true", "false", "null"].into_iter().find(|l| self.s[self.i..].starts_with(l))?;
                let start = self.i;
                self.i += lit.len();
                self.scalar(depth, key, index, parent, Kind::Lit, start);
            }
        }
        self.nodes[at].end = self.nodes.len();
        Some(())
    }
}

/// Trocea un objeto o array JSON. None si no lo es, no es válido o es demasiado grande/profundo
/// (entonces se queda la vista de texto).
pub fn parse(text: &str) -> Option<Tree> {
    let t = text.trim_start();
    if !(t.starts_with('{') || t.starts_with('[')) {
        return None;
    }
    let mut p = Parser { s: text, b: text.as_bytes(), i: 0, nodes: Vec::new() };
    p.value(0, String::new(), false, usize::MAX)?;
    p.ws();
    if p.i != p.b.len() {
        return None;
    }
    p.nodes[0].last = true;
    let big = p.nodes.len() > OPEN_ALL_UNDER;
    let closed = p.nodes.iter().map(|n| big && n.depth >= 2 && n.kind.container()).collect();
    Some(Tree { nodes: p.nodes, closed })
}

/// Lo que se ve de un objeto o array: abierto, el número entre llaves; plegado, cuántos tiene.
#[allow(dead_code)]
pub fn summary(kind: Kind, count: usize, open: bool) -> String {
    match (kind, open) {
        (Kind::Obj, true) => format!("{{{count}}}"),
        (Kind::Arr, true) => format!("[{count}]"),
        (Kind::Obj, false) => format!("{{…}} {count} {}", if count == 1 { "clave" } else { "claves" }),
        (Kind::Arr, false) => format!("[…] {count} {}", if count == 1 { "elemento" } else { "elementos" }),
        _ => String::new(),
    }
}

impl Tree {
    /// Filas visibles (como mucho max) y cuántas más habría.
    #[allow(dead_code)]
    pub fn rows(&self, max: usize) -> (Vec<Row>, usize) {
        let mut out = Vec::new();
        let mut extra = 0;
        let mut i = 0;
        while i < self.nodes.len() {
            let n = &self.nodes[i];
            let open = n.kind.container() && !self.closed[i];
            if out.len() < max {
                let text = if n.kind.container() { summary(n.kind, n.count, open) } else { n.text.clone() };
                out.push(Row { node: i, depth: n.depth, key: n.key.clone(), index: n.index, kind: n.kind, text, open });
            } else {
                extra += 1;
            }
            i = if n.kind.container() && !open { n.end } else { i + 1 };
        }
        (out, extra)
    }

    /// Pliega o despliega un objeto o array.
    pub fn toggle(&mut self, node: usize) {
        if self.nodes.get(node).is_some_and(|n| n.kind.container()) {
            self.closed[node] = !self.closed[node];
        }
    }

    /// Desplegar todo, o plegar todo salvo la raíz.
    pub fn set_all(&mut self, open: bool) {
        for (c, n) in self.closed.iter_mut().zip(&self.nodes) {
            *c = !open && n.kind.container() && n.depth >= 1;
        }
    }
}

// ---------------- Vista de código (como el editor de VS Code) ----------------

/// Clase de cada trozo de una línea; el número es su índice en la paleta (JsonUi.colors).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tok {
    Punct = 0,
    Key = 1,
    Str = 2,
    Num = 3,
    Lit = 4,
    /// Corchetes y llaves por nivel (coloreado de pares como VS Code: 1, 2, 3 y vuelta a empezar).
    B1 = 5,
    B2 = 6,
    B3 = 7,
    /// El «…» de lo plegado.
    Fold = 8,
}

/// Resto de la paleta (detrás de los Tok; los usa ui/jsonview.slint por su número).
#[allow(dead_code)]
pub const PAL_GUIDE: usize = 9;
#[allow(dead_code)]
pub const PAL_LINE_NUM: usize = 10;
#[allow(dead_code)]
pub const PAL_ARROW: usize = 11;
#[allow(dead_code)]
pub const PAL_HOVER: usize = 12;
pub const PAL_LEN: usize = 13;

/// Caracteres de cada trozo en pantalla (lo entero sale con «Copiar»).
pub const LINE_MAX: usize = 10_000;

/// Color del corchete de un contenedor de esa profundidad (0 = el de fuera).
pub fn bracket(depth: usize) -> Tok {
    [Tok::B1, Tok::B2, Tok::B3][depth % 3]
}

/// Colores de VS Code Dark+ (oscuro) o Light+ (claro), 0xRRGGBBAA, en el orden de Tok y PAL_*.
pub fn palette(light: bool) -> [u32; PAL_LEN] {
    if light {
        [
            0x000000ff, 0x0451a5ff, 0xa31515ff, 0x098658ff, 0x0000ffff, 0x0431faff, 0x319331ff, 0x7b3814ff, 0x6e6e6eff,
            0xd3d3d3ff, 0x237893ff, 0x424242ff, 0x0000000a,
        ]
    } else {
        [
            0xd4d4d4ff, 0x9cdcfeff, 0xce9178ff, 0xb5cea8ff, 0x569cd6ff, 0xffd700ff, 0xda70d6ff, 0x179fffff, 0x8c8c8cff,
            0x404040ff, 0x858585ff, 0xc5c5c5ff, 0xffffff0a,
        ]
    }
}

fn cap(s: &str, cut: bool) -> String {
    if !cut {
        return s.to_string();
    }
    match s.char_indices().nth(LINE_MAX) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Clave que se puede escribir con punto en una ruta ($.a.b); si no, va entre corchetes.
fn ident(k: &str) -> bool {
    let mut c = k.chars();
    c.next().is_some_and(|f| f.is_alphabetic() || f == '_' || f == '$') && c.all(|x| x.is_alphanumeric() || x == '_' || x == '$')
}

/// Una línea visible ya troceada.
#[derive(Clone, Debug, PartialEq)]
pub struct LineOut {
    /// Número de línea en el texto entero (1 = la primera); salta sobre lo plegado.
    pub num: usize,
    /// Nivel de sangría (cada uno, 2 espacios y una guía).
    pub depth: usize,
    /// 0 nada, 1 abre un objeto/array desplegado (⌄), 2 plegado (›).
    pub fold: u8,
    /// Cadena con un objeto o array JSON dentro (se puede ver como JSON).
    pub nested: bool,
    pub spans: Vec<(String, Tok)>,
}

pub struct Doc {
    src: String,
    tree: Tree,
    /// Líneas del texto formateado entero: nodo * 2 (+ 1 si es la línea que lo cierra).
    lines: Vec<u32>,
    /// Por nodo: línea que lo abre y, si tiene hijos, la que lo cierra.
    open_at: Vec<u32>,
    close_at: Vec<u32>,
    /// Líneas visibles (índices en lines).
    vis: Vec<u32>,
    /// Ancho de la línea más larga, en caracteres (para el desplazamiento horizontal).
    pub cols: usize,
}

impl Doc {
    /// None si no es un objeto o array JSON válido (o pasa los topes de parse).
    pub fn new(text: &str) -> Option<Doc> {
        let mut tree = parse(text)?;
        tree.set_all(true);
        let n = tree.nodes.len();
        let mut lines = Vec::with_capacity(n * 2);
        let mut open_at = vec![0u32; n];
        let mut close_at = vec![u32::MAX; n];
        let mut stack: Vec<usize> = Vec::new();
        for i in 0..n {
            while let Some(&top) = stack.last() {
                if tree.nodes[top].end > i {
                    break;
                }
                close_at[top] = lines.len() as u32;
                lines.push((top * 2 + 1) as u32);
                stack.pop();
            }
            open_at[i] = lines.len() as u32;
            lines.push((i * 2) as u32);
            if tree.nodes[i].kind.container() && tree.nodes[i].count > 0 {
                stack.push(i);
            }
        }
        while let Some(top) = stack.pop() {
            close_at[top] = lines.len() as u32;
            lines.push((top * 2 + 1) as u32);
        }
        // Ancho sin crear las líneas: sangría + clave + valor + coma (+2 por si se pliega).
        let cols = tree
            .nodes
            .iter()
            .map(|nd| {
                let key = if nd.depth > 0 && !nd.index { nd.key.chars().count().min(LINE_MAX + 1) + 4 } else { 0 };
                let val = if nd.kind.container() { 4 } else { text[nd.a..nd.b].chars().count().min(LINE_MAX + 1) };
                nd.depth * 2 + key + val + 1
            })
            .max()
            .unwrap_or(0);
        let mut d = Doc { src: text.to_string(), tree, lines, open_at, close_at, vis: Vec::new(), cols };
        d.rebuild();
        Some(d)
    }

    fn decode(&self, li: usize) -> (usize, bool) {
        let v = self.lines[li] as usize;
        (v / 2, v % 2 == 1)
    }

    fn has_children(&self, n: usize) -> bool {
        let nd = &self.tree.nodes[n];
        nd.kind.container() && nd.count > 0
    }

    fn folded(&self, n: usize) -> bool {
        self.has_children(n) && self.tree.closed[n]
    }

    fn rebuild(&mut self) {
        self.vis.clear();
        let mut li = 0;
        while li < self.lines.len() {
            self.vis.push(li as u32);
            let (n, close) = self.decode(li);
            li = if !close && self.folded(n) { self.close_at[n] as usize + 1 } else { li + 1 };
        }
    }

    /// Líneas visibles.
    pub fn visible(&self) -> usize {
        self.vis.len()
    }

    /// Líneas del texto entero (sin plegar nada).
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Cuántos objetos/arrays están plegados (estado de las pruebas).
    #[allow(dead_code)]
    pub fn folded_count(&self) -> usize {
        (0..self.tree.nodes.len()).filter(|&n| self.folded(n)).count()
    }

    /// Trozos de una línea (sin la sangría). fold: respetar lo plegado; cut: recortar a LINE_MAX;
    /// key: poner la clave delante.
    fn spans(&self, li: usize, fold: bool, cut: bool, key: bool) -> Vec<(String, Tok)> {
        let (n, close) = self.decode(li);
        let nd = &self.tree.nodes[n];
        let obj = nd.kind == Kind::Obj;
        let (o, c) = if obj { ("{", "}") } else { ("[", "]") };
        let b = bracket(nd.depth);
        let mut out = Vec::new();
        if close {
            out.push((c.to_string(), b));
        } else {
            if key && nd.depth > 0 && !nd.index {
                out.push((format!("\"{}\"", cap(&nd.key, cut)), Tok::Key));
                out.push((": ".to_string(), Tok::Punct));
            }
            match nd.kind {
                Kind::Obj | Kind::Arr if nd.count == 0 => out.push((format!("{o}{c}"), b)),
                Kind::Obj | Kind::Arr if fold && self.tree.closed[n] => {
                    out.push((o.to_string(), b));
                    out.push(("…".to_string(), Tok::Fold));
                    out.push((c.to_string(), b));
                }
                Kind::Obj | Kind::Arr => {
                    out.push((o.to_string(), b));
                    return out;
                }
                Kind::Str => out.push((cap(&self.src[nd.a..nd.b], cut), Tok::Str)),
                Kind::Num => out.push((cap(&self.src[nd.a..nd.b], cut), Tok::Num)),
                Kind::Lit => out.push((self.src[nd.a..nd.b].to_string(), Tok::Lit)),
            }
        }
        if !nd.last {
            out.push((",".to_string(), Tok::Punct));
        }
        out
    }

    fn join(sp: Vec<(String, Tok)>) -> String {
        sp.into_iter().map(|(t, _)| t).collect()
    }

    /// Cadena cuyo contenido parece un objeto o array JSON (se comprueba de verdad al abrirla).
    fn nested_raw(&self, n: usize) -> bool {
        let nd = &self.tree.nodes[n];
        if nd.kind != Kind::Str || nd.b - nd.a < 4 {
            return false;
        }
        let t = self.src[nd.a + 1..nd.b - 1].trim();
        (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'))
    }

    /// La línea visible vi, lista para pintar.
    pub fn line(&self, vi: usize) -> Option<LineOut> {
        let li = *self.vis.get(vi)? as usize;
        let (n, close) = self.decode(li);
        let fold = if close || !self.has_children(n) {
            0
        } else if self.tree.closed[n] {
            2
        } else {
            1
        };
        Some(LineOut {
            num: li + 1,
            depth: self.tree.nodes[n].depth,
            fold,
            nested: !close && self.nested_raw(n),
            spans: self.spans(li, true, true, true),
        })
    }

    /// Pliega o despliega el objeto/array de la línea visible vi (la que lo abre).
    pub fn toggle_row(&mut self, vi: usize) {
        let Some(&li) = self.vis.get(vi) else { return };
        let (n, close) = self.decode(li as usize);
        if !close && self.has_children(n) {
            self.tree.toggle(n);
            self.rebuild();
        }
    }

    /// Desplegar todo, o plegar todo salvo la raíz.
    pub fn set_all(&mut self, open: bool) {
        self.tree.set_all(open);
        self.rebuild();
    }

    /// Texto formateado de un nodo y todo lo suyo (sin su clave ni la coma de detrás).
    fn subtree(&self, n: usize) -> String {
        let base = self.tree.nodes[n].depth;
        let from = self.open_at[n] as usize;
        let to = if self.has_children(n) { self.close_at[n] as usize } else { from };
        let mut s = String::new();
        for li in from..=to {
            let (m, _) = self.decode(li);
            if li > from {
                s.push('\n');
            }
            s.push_str(&"  ".repeat(self.tree.nodes[m].depth - base));
            s.push_str(&Self::join(self.spans(li, false, false, li > from)));
        }
        if !self.tree.nodes[n].last && s.ends_with(',') {
            s.pop();
        }
        s
    }

    /// Todo el JSON formateado (2 espacios), sin plegar nada.
    pub fn pretty(&self) -> String {
        self.subtree(0)
    }

    fn node_of(&self, vi: usize) -> Option<usize> {
        self.vis.get(vi).map(|&li| self.decode(li as usize).0)
    }

    /// Texto de la línea visible tal cual se ve (sin la sangría ni recortes).
    pub fn line_text(&self, vi: usize) -> String {
        self.vis.get(vi).map(|&li| Self::join(self.spans(li as usize, true, false, true))).unwrap_or_default()
    }

    /// Valor de la línea: una cadena, sin comillas ni escapes; un objeto/array, formateado.
    pub fn value_text(&self, vi: usize) -> String {
        let Some(n) = self.node_of(vi) else { return String::new() };
        let nd = &self.tree.nodes[n];
        match nd.kind {
            Kind::Str => {
                let raw = &self.src[nd.a..nd.b];
                serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_string())
            }
            Kind::Num | Kind::Lit => self.src[nd.a..nd.b].to_string(),
            Kind::Obj | Kind::Arr => self.subtree(n),
        }
    }

    /// Ruta del valor de la línea: $, $.datos[3].nombre, $["con espacio"].
    pub fn path(&self, vi: usize) -> String {
        let Some(mut n) = self.node_of(vi) else { return String::new() };
        let mut parts = Vec::new();
        while self.tree.nodes[n].depth > 0 {
            let nd = &self.tree.nodes[n];
            parts.push(if nd.index {
                format!("[{}]", nd.key)
            } else if ident(&nd.key) {
                format!(".{}", nd.key)
            } else {
                format!("[\"{}\"]", nd.key)
            });
            n = nd.parent;
        }
        parts.reverse();
        format!("${}", parts.concat())
    }

    /// La cadena de la línea, si dentro lleva un objeto o array JSON válido.
    pub fn nested_text(&self, vi: usize) -> Option<String> {
        let n = self.node_of(vi)?;
        if !self.nested_raw(n) {
            return None;
        }
        let t = self.value_text(vi);
        parse(&t).map(|_| t)
    }
}

// ---------------- Unión con la interfaz (JsonUi en ui/jsonview.slint) ----------------

use std::cell::RefCell;
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{JsonCodeLine, JsonCodeView, JsonTok, JsonUi, MainWindow};

/// Vistas que hay: cada una con su documento y su pila de «JSON dentro de cadena».
pub const SLOT_DATOS: usize = 0;
pub const SLOT_RESULTADOS: usize = 1;
pub const SLOT_API: usize = 2;
const SLOTS: usize = 3;

struct Level {
    doc: Option<Doc>,
    title: String,
    msg: String,
}

struct Slot {
    /// Texto de la base (para no volver a trocear lo mismo).
    base: String,
    stack: Vec<Level>,
    first: usize,
    count: usize,
    rev: i32,
}

thread_local! {
    static SLOTS_ST: RefCell<Vec<Slot>> =
        RefCell::new((0..SLOTS).map(|_| Slot { base: String::new(), stack: Vec::new(), first: 0, count: 60, rev: 0 }).collect());
    static VIEWS: Rc<VecModel<JsonCodeView>> = Rc::new(VecModel::from(vec![JsonCodeView::default(); SLOTS]));
}

fn level_of(text: &str, title: String) -> Level {
    let doc = Doc::new(text);
    let msg = if doc.is_some() {
        String::new()
    } else if text.trim().is_empty() {
        "Sin datos".into()
    } else {
        "No es un objeto o array JSON válido, o es demasiado grande para verlo así (usa «Copiar»).".into()
    };
    Level { doc, title, msg }
}

/// Pone el texto de una vista (si cambió); true si es JSON que se puede ver.
pub fn show(ui: &MainWindow, slot: usize, text: &str) -> bool {
    let ok = SLOTS_ST.with(|s| {
        let mut s = s.borrow_mut();
        let Some(st) = s.get_mut(slot) else { return false };
        if st.base == text && !st.stack.is_empty() {
            return st.stack[0].doc.is_some();
        }
        st.base = text.to_string();
        st.stack = vec![level_of(text, String::new())];
        st.first = 0;
        st.rev = st.rev.wrapping_add(1);
        st.stack[0].doc.is_some()
    });
    refresh(ui, slot);
    ok
}

/// Texto que enseña cada vista de serie (para no perderlo al abrir un JSON anidado).
fn base_source(ui: &MainWindow, slot: usize) -> String {
    match slot {
        SLOT_DATOS => ui.global::<crate::Db>().get_json_text().to_string(),
        SLOT_RESULTADOS => ui.global::<crate::Db>().get_rjson_text().to_string(),
        SLOT_API => ui.global::<crate::Api>().get_resp_body().to_string(),
        _ => String::new(),
    }
}

/// Abre un JSON encima del que se ve (con «← Volver»).
fn push(ui: &MainWindow, slot: usize, text: &str, title: String) {
    let lv = level_of(text, title);
    if lv.doc.is_none() {
        ui.set_status_text("Eso no es un objeto o array JSON válido".into());
        return;
    }
    show(ui, slot, &base_source(ui, slot));
    SLOTS_ST.with(|s| {
        if let Some(st) = s.borrow_mut().get_mut(slot) {
            st.stack.push(lv);
            st.first = 0;
            st.rev = st.rev.wrapping_add(1);
        }
    });
    refresh(ui, slot);
}

/// Con el documento de arriba de la pila (si lo hay).
fn with_doc<R>(slot: usize, f: impl FnOnce(&mut Doc) -> R) -> Option<R> {
    SLOTS_ST.with(|s| s.borrow_mut().get_mut(slot).and_then(|st| st.stack.last_mut()).and_then(|l| l.doc.as_mut()).map(f))
}

fn to_ui(l: LineOut) -> JsonCodeLine {
    let spans: Vec<JsonTok> = l.spans.into_iter().map(|(t, k)| JsonTok { text: t.into(), kind: k as i32 }).collect();
    JsonCodeLine { num: l.num as i32, depth: l.depth as i32, fold: l.fold as i32, nested: l.nested, spans: ModelRc::new(VecModel::from(spans)) }
}

/// Rehace lo que se ve de una vista: sólo las líneas de la ventana [first, first + count].
fn refresh(_ui: &MainWindow, slot: usize) {
    let view = SLOTS_ST.with(|s| {
        let mut s = s.borrow_mut();
        let st = s.get_mut(slot)?;
        let back = st.stack.len() > 1;
        let rev = st.rev;
        let Some(top) = st.stack.last() else { return Some(JsonCodeView { rev, msg: "Sin datos".into(), ..Default::default() }) };
        let Some(doc) = top.doc.as_ref() else {
            return Some(JsonCodeView { rev, back, title: top.title.clone().into(), msg: top.msg.clone().into(), ..Default::default() });
        };
        let total = doc.visible();
        let count = st.count.clamp(1, 400);
        let first = st.first.min(total.saturating_sub(count));
        let lines: Vec<JsonCodeLine> = (first..(first + count + 1).min(total)).filter_map(|vi| doc.line(vi)).map(to_ui).collect();
        Some(JsonCodeView {
            lines: ModelRc::new(VecModel::from(lines)),
            first: first as i32,
            total: total as i32,
            cols: doc.cols as i32,
            digits: doc.line_count().to_string().len() as i32,
            title: top.title.clone().into(),
            back,
            ok: true,
            msg: Default::default(),
            rev,
        })
    });
    if let Some(v) = view {
        VIEWS.with(|m| {
            if slot < m.row_count() {
                m.set_row_data(slot, v);
            }
        });
    }
}

/// Paleta del tema (theme.rs la pone al cambiar de tema).
pub fn apply_theme(ui: &MainWindow, light: bool) {
    let colors: Vec<slint::Color> = palette(light)
        .iter()
        .map(|&v| slint::Color::from_argb_u8(v as u8, (v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8))
        .collect();
    ui.global::<JsonUi>().set_colors(ModelRc::new(VecModel::from(colors)));
}

fn copy(ui: &MainWindow, text: String, what: &str) {
    if text.is_empty() {
        return;
    }
    ui.invoke_copy_text(text.into());
    ui.set_status_text(what.into());
}

/// Clic derecho en una línea: linea | valor | ruta | anidado.
fn action(ui: &MainWindow, slot: usize, vi: usize, what: &str) {
    match what {
        "linea" => {
            let t = with_doc(slot, |d| d.line_text(vi)).unwrap_or_default();
            copy(ui, t, "Línea copiada");
        }
        "valor" => {
            let t = with_doc(slot, |d| d.value_text(vi)).unwrap_or_default();
            copy(ui, t, "Valor copiado");
        }
        "ruta" => {
            let p = with_doc(slot, |d| d.path(vi)).unwrap_or_default();
            let msg = format!("Ruta copiada: {p}");
            copy(ui, p, &msg);
        }
        "anidado" => match with_doc(slot, |d| d.nested_text(vi).map(|t| (t, d.path(vi)))).flatten() {
            Some((t, p)) => push(ui, slot, &t, format!("{p} (JSON dentro de una cadena)")),
            None => ui.set_status_text("Esa cadena no lleva un objeto o array JSON válido".into()),
        },
        _ => {}
    }
}

pub fn setup(ui: &MainWindow) {
    let j = ui.global::<JsonUi>();
    j.set_views(VIEWS.with(|m| ModelRc::from(m.clone())));
    apply_theme(ui, ui.global::<crate::Theme>().get_light());
    macro_rules! cb {
        ($on:ident, |$u:ident $(, $a:ident)*| $body:expr) => {{
            let w = ui.as_weak();
            j.$on(move |$($a),*| {
                if let Some($u) = w.upgrade() {
                    let $u = &$u;
                    $body
                }
            });
        }};
    }
    cb!(on_set_text, |u, slot, text| {
        show(u, slot.max(0) as usize, &text);
    });
    cb!(on_window, |u, slot, first, count| {
        let slot = slot.max(0) as usize;
        let changed = SLOTS_ST.with(|s| {
            let mut s = s.borrow_mut();
            let Some(st) = s.get_mut(slot) else { return false };
            let (f, c) = (first.max(0) as usize, count.clamp(1, 400) as usize);
            let ch = st.first != f || st.count != c;
            st.first = f;
            st.count = c;
            ch
        });
        if changed {
            refresh(u, slot);
        }
    });
    cb!(on_toggle, |u, slot, row| {
        with_doc(slot.max(0) as usize, |d| d.toggle_row(row.max(0) as usize));
        refresh(u, slot.max(0) as usize);
    });
    cb!(on_fold_all, |u, slot, open| {
        with_doc(slot.max(0) as usize, |d| d.set_all(open));
        refresh(u, slot.max(0) as usize);
    });
    cb!(on_copy_all, |u, slot| {
        let t = with_doc(slot.max(0) as usize, |d| d.pretty()).unwrap_or_default();
        copy(u, t, "JSON copiado (formateado)");
    });
    cb!(on_action, |u, slot, row, what| {
        action(u, slot.max(0) as usize, row.max(0) as usize, what.as_str());
    });
    cb!(on_back, |u, slot| {
        let slot = slot.max(0) as usize;
        SLOTS_ST.with(|s| {
            if let Some(st) = s.borrow_mut().get_mut(slot)
                && st.stack.len() > 1
            {
                st.stack.pop();
                st.first = 0;
                st.rev = st.rev.wrapping_add(1);
            }
        });
        refresh(u, slot);
    });
    cb!(on_open_text, |u, slot, text, title| {
        push(u, slot.max(0) as usize, &text, title.to_string());
    });
}

/// Órdenes de prueba (main.rs, test_cmd): json:<vista>:<orden>, vista = datos | resultados | api.
/// Órdenes: texto=<json> | fila=<n> (como pulsar la flecha de la línea visible n) | todo=on|off |
/// accion=<n>:<linea|valor|ruta|anidado> | volver | copiar.
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, c: &str) {
    let (v, cmd) = c.split_once(':').unwrap_or((c, ""));
    let slot = match v {
        "datos" | "0" => SLOT_DATOS,
        "resultados" | "1" => SLOT_RESULTADOS,
        _ => SLOT_API,
    };
    let j = ui.global::<JsonUi>();
    if let Some(t) = cmd.strip_prefix("texto=") {
        match slot {
            SLOT_API => {
                crate::api::test_cmd(ui, &format!("resp={t}"));
            }
            _ => {
                crate::front_view(ui, "db");
                let d = ui.global::<crate::Db>();
                if slot == SLOT_DATOS {
                    d.set_tab("datos".into());
                    d.set_json_text(t.into());
                    d.set_json_view(true);
                } else {
                    d.set_tab("resultados".into());
                    d.set_rjson_text(t.into());
                    d.set_rjson_view(true);
                }
                show(ui, slot, t);
            }
        }
    } else if let Some(n) = cmd.strip_prefix("fila=").and_then(|n| n.parse::<i32>().ok()) {
        j.invoke_toggle(slot as i32, n);
    } else if let Some(o) = cmd.strip_prefix("todo=") {
        j.invoke_fold_all(slot as i32, o == "on");
    } else if let Some((n, what)) = cmd.strip_prefix("accion=").and_then(|x| x.split_once(':')) {
        j.invoke_action(slot as i32, n.parse().unwrap_or(0), what.into());
    } else if cmd == "volver" {
        j.invoke_back(slot as i32);
    } else if cmd == "copiar" {
        j.invoke_copy_all(slot as i32);
    }
}

/// Estado de las vistas JSON para las pruebas (guia.rs): por vista, líneas visibles (las 40
/// primeras: «número flecha sangría texto»), plegados, pila de anidados; y tema y fuente.
#[cfg(feature = "pruebas")]
pub fn test_state(ui: &MainWindow) -> serde_json::Value {
    let j = ui.global::<JsonUi>();
    let slots: Vec<serde_json::Value> = SLOTS_ST.with(|s| {
        s.borrow()
            .iter()
            .map(|st| {
                let top = st.stack.last();
                let doc = top.and_then(|l| l.doc.as_ref());
                let shown: Vec<String> = doc
                    .map(|d| {
                        (0..d.visible().min(40))
                            .filter_map(|vi| d.line(vi))
                            .map(|l| {
                                let mark = ["", "⌄ ", "› "][l.fold as usize];
                                let text: String = l.spans.iter().map(|(t, _)| t.as_str()).collect();
                                format!("{} {mark}{}{}", l.num, "  ".repeat(l.depth), text)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                serde_json::json!({
                    "ok": doc.is_some(),
                    "msg": top.map(|l| l.msg.clone()).unwrap_or_default(),
                    "title": top.map(|l| l.title.clone()).unwrap_or_default(),
                    "stack": st.stack.len(),
                    "visible": doc.map(|d| d.visible()).unwrap_or(0),
                    "lines": doc.map(|d| d.line_count()).unwrap_or(0),
                    "folded": doc.map(|d| d.folded_count()).unwrap_or(0),
                    "first": st.first,
                    "count": st.count,
                    "nested": doc.map(|d| (0..d.visible().min(2000)).filter(|&vi| d.line(vi).is_some_and(|l| l.nested)).count()).unwrap_or(0),
                    "shown": shown,
                })
            })
            .collect()
    });
    let pal0 = j.get_colors().row_data(Tok::Key as usize).map(|c| format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue())).unwrap_or_default();
    serde_json::json!({
        "light": ui.global::<crate::Theme>().get_light(),
        "key_color": pal0,
        "font": j.get_font().as_str(),
        "font_px": j.get_font_px(),
        "datos": slots[SLOT_DATOS],
        "resultados": slots[SLOT_RESULTADOS],
        "api": slots[SLOT_API],
        "status": ui.get_status_text().as_str(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| format!("{}{}={}", "  ".repeat(r.depth), r.key, r.text)).collect()
    }

    #[test]
    fn conserva_el_orden_y_cuenta_hijos() {
        let t = parse(r#"{"z": 1, "a": [true, null, "x\"y"], "m": {"k": -2.5e3}, "e": {}}"#).unwrap();
        let (rows, extra) = t.rows(MAX_ROWS);
        assert_eq!(extra, 0);
        assert_eq!(
            keys(&rows),
            vec!["={4}", "  z=1", "  a=[3]", "    0=true", "    1=null", "    2=\"x\\\"y\"", "  m={1}", "    k=-2.5e3", "  e={0}"]
        );
        assert!(rows[3].index && !rows[1].index);
        assert_eq!(rows[1].kind, Kind::Num);
        assert_eq!(rows[5].kind, Kind::Str);
    }

    #[test]
    fn plegar_y_desplegar() {
        let mut t = parse(r#"[{"a": 1, "b": 2}, {"a": 3}]"#).unwrap();
        assert_eq!(t.rows(MAX_ROWS).0.len(), 6);
        t.toggle(1);
        let (rows, _) = t.rows(MAX_ROWS);
        assert_eq!(keys(&rows), vec!["=[2]", "  0={…} 2 claves", "  1={1}", "    a=3"]);
        assert!(!rows[1].open && rows[2].open);
        t.toggle(2); // un escalar no se pliega
        t.toggle(1);
        assert_eq!(t.rows(MAX_ROWS).0.len(), 6);
        t.set_all(false);
        assert_eq!(keys(&t.rows(MAX_ROWS).0), vec!["=[2]", "  0={…} 2 claves", "  1={…} 1 clave"]);
        t.set_all(true);
        assert_eq!(t.rows(MAX_ROWS).0.len(), 6);
        t.toggle(0);
        assert_eq!(keys(&t.rows(MAX_ROWS).0), vec!["=[…] 2 elementos"]);
    }

    #[test]
    fn grande_con_tope_de_filas() {
        let mut s = String::from("[");
        for i in 0..20_000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(r#"{{"id": {i}, "n": "fila {i}"}}"#));
        }
        s.push(']');
        let t = parse(&s).unwrap();
        // Grande: el tercer nivel empieza plegado; hay 20 000 filas de primer nivel.
        let (rows, extra) = t.rows(MAX_ROWS);
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows.len() + extra, 1 + 20_000 * 3);
        assert_eq!(rows[1].text, "{2}");
        let mut t = t;
        t.set_all(false);
        let (rows, extra) = t.rows(MAX_ROWS);
        assert_eq!((rows.len(), extra), (MAX_ROWS, 20_001 - MAX_ROWS));
    }

    #[test]
    fn no_json_o_demasiado() {
        assert!(parse("hola").is_none());
        assert!(parse("42").is_none(), "un escalar suelto se ve como texto");
        assert!(parse(r#"{"a": }"#).is_none());
        assert!(parse(r#"{"a": 1} basura"#).is_none());
        assert!(parse(r#"[1, 2"#).is_none());
        assert!(parse(r#"[tru]"#).is_none());
        assert!(parse(&format!("{}{}", "[".repeat(MAX_DEPTH + 5), "]".repeat(MAX_DEPTH + 5))).is_none());
        let huge = format!("[{}0]", "0,".repeat(MAX_NODES + 10));
        assert!(parse(&huge).is_none());
        assert!(parse("  [ ]  \n").is_some());
    }

    #[test]
    fn recorta_textos_largos_y_respeta_utf8() {
        let long = "ñ".repeat(MAX_TEXT + 50);
        let t = parse(&format!(r#"["{long}"]"#)).unwrap();
        let (rows, _) = t.rows(10);
        assert!(rows[1].text.ends_with('…'));
        assert_eq!(rows[1].text.chars().count(), MAX_TEXT + 1);
        assert_eq!(summary(Kind::Arr, 1, false), "[…] 1 elemento");
    }

    // ---------------- vista de código ----------------

    fn texts(d: &Doc) -> Vec<String> {
        (0..d.visible())
            .map(|vi| {
                let l = d.line(vi).unwrap();
                let t: String = l.spans.iter().map(|(s, _)| s.as_str()).collect();
                format!("{}{}{}", l.num, ["  ", " ⌄", " ›"][l.fold as usize], format!(" {}{}", "  ".repeat(l.depth), t))
            })
            .collect()
    }

    #[test]
    fn formatea_con_dos_espacios_y_conserva_el_orden() {
        let d = Doc::new(r#"{"z":1,"a":[true,null],"c":{},"d":"x\"y","e":[]}"#).unwrap();
        assert_eq!(d.pretty(), "{\n  \"z\": 1,\n  \"a\": [\n    true,\n    null\n  ],\n  \"c\": {},\n  \"d\": \"x\\\"y\",\n  \"e\": []\n}");
        assert_eq!(d.line_count(), 10);
        assert_eq!(d.visible(), 10);
        let v: serde_json::Value = serde_json::from_str(&d.pretty()).unwrap();
        assert_eq!(v["d"], "x\"y");
        // Un array en la raíz.
        assert_eq!(Doc::new("[1, [2]]").unwrap().pretty(), "[\n  1,\n  [\n    2\n  ]\n]");
        assert!(Doc::new("hola").is_none());
        assert!(Doc::new("").is_none());
        assert!(d.cols >= "  \"d\": \"x\\\"y\",".len());
    }

    #[test]
    fn colores_por_token() {
        use Tok::*;
        let d = Doc::new(r#"{"s": "t", "n": -1.5e3, "b": true, "x": null, "o": {"k": 1}}"#).unwrap();
        let kinds = |vi: usize| d.line(vi).unwrap().spans.iter().map(|(_, k)| *k).collect::<Vec<_>>();
        assert_eq!(kinds(0), vec![B1]);
        assert_eq!(kinds(1), vec![Key, Punct, Str, Punct]);
        assert_eq!(kinds(2), vec![Key, Punct, Num, Punct]);
        assert_eq!(kinds(3), vec![Key, Punct, Lit, Punct]);
        assert_eq!(kinds(4), vec![Key, Punct, Lit, Punct]);
        assert_eq!(kinds(5), vec![Key, Punct, B2]);
        assert_eq!(kinds(6), vec![Key, Punct, Num]);
        assert_eq!(kinds(7), vec![B2]);
        assert_eq!(kinds(8), vec![B1]);
        assert_eq!(d.line(1).unwrap().spans[0].0, "\"s\"");
        assert_eq!(d.line(1).unwrap().spans[1].0, ": ");
        // Paleta de VS Code: Dark+ y Light+.
        let dark = palette(false);
        assert_eq!(dark[Key as usize], 0x9cdcfeff);
        assert_eq!(dark[Str as usize], 0xce9178ff);
        assert_eq!(dark[Num as usize], 0xb5cea8ff);
        assert_eq!(dark[Lit as usize], 0x569cd6ff);
        assert_eq!(dark[Punct as usize], 0xd4d4d4ff);
        assert_eq!([dark[B1 as usize], dark[B2 as usize], dark[B3 as usize]], [0xffd700ff, 0xda70d6ff, 0x179fffff]);
        let light = palette(true);
        assert_eq!(
            [light[Key as usize], light[Str as usize], light[Num as usize], light[Lit as usize], light[Punct as usize]],
            [0x0451a5ff, 0xa31515ff, 0x098658ff, 0x0000ffff, 0x000000ff]
        );
        assert_eq!([light[B1 as usize], light[B2 as usize], light[B3 as usize]], [0x0431faff, 0x319331ff, 0x7b3814ff]);
        assert_eq!(dark.len(), PAL_LEN);
        assert!(PAL_GUIDE < PAL_LEN && PAL_LINE_NUM < PAL_LEN && PAL_ARROW < PAL_LEN && PAL_HOVER < PAL_LEN);
    }

    #[test]
    fn plegado_y_numeros_de_linea() {
        let mut d = Doc::new(r#"{"a": [1, 2], "b": {"c": {"d": 1}}, "e": 3}"#).unwrap();
        assert_eq!(
            texts(&d),
            vec![
                "1 ⌄ {", "2 ⌄   \"a\": [", "3       1,", "4       2", "5     ],", "6 ⌄   \"b\": {", "7 ⌄     \"c\": {",
                "8         \"d\": 1", "9       }", "10     },", "11     \"e\": 3", "12   }",
            ]
        );
        d.toggle_row(1); // pliega "a"
        let t = texts(&d);
        assert_eq!(t[1], "2 ›   \"a\": […],");
        assert_eq!(t[2], "6 ⌄   \"b\": {", "los números saltan sobre lo plegado");
        assert_eq!(d.visible(), 9);
        assert_eq!(d.folded_count(), 1);
        let fold: Vec<_> = d.line(1).unwrap().spans.iter().map(|(_, k)| *k).collect();
        assert_eq!(fold, vec![Tok::Key, Tok::Punct, Tok::B2, Tok::Fold, Tok::B2, Tok::Punct]);
        d.toggle_row(2); // pliega "b" (su línea visible ahora es la 2)
        assert_eq!(texts(&d), vec!["1 ⌄ {", "2 ›   \"a\": […],", "6 ›   \"b\": {…},", "11     \"e\": 3", "12   }"]);
        d.toggle_row(3); // un escalar no se pliega
        d.toggle_row(4); // la línea que cierra tampoco
        assert_eq!(d.visible(), 5);
        d.set_all(true);
        assert_eq!(d.visible(), 12);
        d.set_all(false);
        assert_eq!(texts(&d), vec!["1 ⌄ {", "2 ›   \"a\": […],", "6 ›   \"b\": {…},", "11     \"e\": 3", "12   }"]);
        d.toggle_row(0);
        assert_eq!(texts(&d), vec!["1 › {…}"]);
        assert!(d.line(1).is_none());
        // Copiar todo da el texto entero aunque haya cosas plegadas.
        assert_eq!(d.pretty().lines().count(), 12);
    }

    #[test]
    fn corchetes_por_nivel() {
        let d = Doc::new("[[[[1]]], {}]").unwrap();
        let first: Vec<(String, Tok)> = (0..d.visible()).map(|vi| d.line(vi).unwrap().spans[0].clone()).collect();
        let b: Vec<String> = first.iter().map(|(t, k)| format!("{t}{}", *k as i32)).collect();
        assert_eq!(b, vec!["[5", "[6", "[7", "[5", "13", "]5", "]7", "]6", "{}6", "]5"]);
        assert_eq!(bracket(0), Tok::B1);
        assert_eq!(bracket(3), Tok::B1);
        assert_eq!(bracket(4), Tok::B2);
        // Las guías: cada línea sabe su nivel de sangría.
        let depths: Vec<usize> = (0..d.visible()).map(|vi| d.line(vi).unwrap().depth).collect();
        assert_eq!(depths, vec![0, 1, 2, 3, 4, 3, 2, 1, 1, 0]);
    }

    #[test]
    fn ruta_valor_y_linea() {
        let d = Doc::new(r#"{"datos": [{"id": 1}, {"nombre": "Ana \"A\"", "con espacio": [true]}], "$x": null}"#).unwrap();
        let find = |t: &str| (0..d.visible()).find(|&vi| d.line_text(vi).contains(t)).unwrap();
        let nombre = find("\"nombre\"");
        assert_eq!(d.path(nombre), "$.datos[1].nombre");
        assert_eq!(d.value_text(nombre), "Ana \"A\"", "la cadena sin comillas ni escapes");
        assert_eq!(d.line_text(nombre), r#""nombre": "Ana \"A\"","#);
        let esp = find("con espacio");
        assert_eq!(d.path(esp), "$.datos[1][\"con espacio\"]");
        assert_eq!(d.value_text(esp), "[\n  true\n]");
        assert_eq!(d.path(esp + 1), "$.datos[1][\"con espacio\"][0]");
        assert_eq!(d.path(0), "$");
        assert_eq!(d.path(find("\"$x\"")), "$.$x");
        assert_eq!(d.value_text(find("\"id\"")), "1");
        // Valor de un objeto: formateado, sin su clave ni la coma.
        assert_eq!(d.value_text(2), "{\n  \"id\": 1\n}");
        assert_eq!(d.line_text(2), "{");
        assert_eq!(d.path(2), "$.datos[0]");
    }

    #[test]
    fn json_dentro_de_una_cadena() {
        let d = Doc::new(r#"{"cfg": "{\"a\": [1, 2], \"b\": \"x\"}", "lista": " [3] ", "no": "{roto", "txt": "hola"}"#).unwrap();
        let nested: Vec<bool> = (0..d.visible()).map(|vi| d.line(vi).unwrap().nested).collect();
        assert_eq!(nested, vec![false, true, true, false, false, false]);
        let inner = d.nested_text(1).unwrap();
        assert_eq!(inner, r#"{"a": [1, 2], "b": "x"}"#);
        let sub = Doc::new(&inner).unwrap();
        assert_eq!(sub.pretty(), "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": \"x\"\n}");
        assert_eq!(d.nested_text(2).as_deref(), Some(" [3] "));
        assert!(d.nested_text(3).is_none());
        assert!(d.nested_text(4).is_none());
        // Parece JSON pero no lo es: se marca, pero al abrirlo no hay nada.
        let d = Doc::new(r#"["{\"a\": }"]"#).unwrap();
        assert!(d.line(1).unwrap().nested);
        assert!(d.nested_text(1).is_none());
    }

    #[test]
    fn grande_y_lineas_largas() {
        let mut s = String::from("[");
        for i in 0..20_000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(r#"{{"id": {i}, "n": "fila {i}"}}"#));
        }
        s.push(']');
        let mut d = Doc::new(&s).unwrap();
        // La vista de código empieza toda desplegada (como VS Code).
        assert_eq!(d.visible(), 2 + 20_000 * 4);
        assert_eq!(d.line(d.visible() - 1).unwrap().num, d.line_count());
        d.set_all(false);
        assert_eq!(d.visible(), 2 + 20_000);
        assert_eq!(d.line(20_000).unwrap().num, 2 + 19_999 * 4);
        // Una línea larguísima se recorta en pantalla, pero se copia entera.
        let long = "x".repeat(LINE_MAX + 500);
        let d = Doc::new(&format!(r#"["{long}"]"#)).unwrap();
        let shown = &d.line(1).unwrap().spans[0].0;
        assert_eq!(shown.chars().count(), LINE_MAX + 1);
        assert!(shown.ends_with('…'));
        assert_eq!(d.value_text(1).len(), LINE_MAX + 500);
        assert!(d.cols > LINE_MAX);
    }
}
