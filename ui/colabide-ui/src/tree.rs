//! Árbol del explorador al estilo VS Code: carpetas plegables, carpetas
//! primero, y una fila editable para crear o renombrar en el sitio.

use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: String,
    pub dir: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EditKind {
    NewFile,
    NewDir,
    Rename,
}

#[derive(Clone, Debug)]
pub struct Editing {
    pub kind: EditKind,
    /// Carpeta donde se crea (o la del elemento que se renombra).
    pub parent: String,
    /// Elemento que se renombra.
    pub target: String,
}

#[derive(Debug, PartialEq)]
pub struct Row {
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub dir: bool,
    pub open: bool,
    pub editing: bool,
    pub selected: bool,
}

#[derive(Default)]
pub struct Tree {
    entries: Vec<Entry>,
    dirs: HashSet<String>,
    pub expanded: HashSet<String>,
    pub selected: String,
    /// Multiselección (Ctrl/Mayús+clic, Ctrl+A); `selected` es la última pulsada (el ancla).
    pub multi: std::collections::BTreeSet<String>,
    /// Donde empieza un rango con Mayús (la última fila pulsada, esté o no seleccionada).
    anchor: String,
    pub editing: Option<Editing>,
}

pub fn parent_of(p: &str) -> &str {
    p.rsplit_once('/').map(|(a, _)| a).unwrap_or("")
}

pub fn name_of(p: &str) -> &str {
    p.rsplit_once('/').map(|(_, b)| b).unwrap_or(p)
}

pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

impl Tree {
    pub fn set_entries(&mut self, mut list: Vec<Entry>) {
        // Las carpetas de los archivos existen aunque el listado no las traiga.
        let mut dirs: HashSet<String> = list.iter().filter(|e| e.dir).map(|e| e.path.clone()).collect();
        let mut extra = Vec::new();
        for e in &list {
            let mut p = parent_of(&e.path);
            while !p.is_empty() && dirs.insert(p.to_string()) {
                extra.push(Entry { path: p.to_string(), dir: true });
                p = parent_of(p);
            }
        }
        list.extend(extra);
        self.expanded.retain(|d| dirs.contains(d));
        self.dirs = dirs;
        self.entries = list;
    }

    pub fn is_dir(&self, p: &str) -> bool {
        p.is_empty() || self.dirs.contains(p)
    }

    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().filter(|e| !e.dir).map(|e| e.path.as_str())
    }

    pub fn toggle(&mut self, path: &str) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_string());
        }
    }

    pub fn collapse_all(&mut self) {
        self.expanded.clear();
    }

    /// Despliega las carpetas que contienen \`path\` y lo selecciona.
    pub fn reveal(&mut self, path: &str) {
        let mut p = parent_of(path);
        while !p.is_empty() {
            self.expanded.insert(p.to_string());
            p = parent_of(p);
        }
        self.selected = path.to_string();
    }

    /// Carpeta en la que se crea algo partiendo de \`path\` (la propia carpeta o
    /// la del archivo).
    pub fn target_dir(&self, path: &str) -> String {
        if self.is_dir(path) { path.to_string() } else { parent_of(path).to_string() }
    }

    pub fn begin_new(&mut self, context: &str, dir: bool) {
        let parent = self.target_dir(context);
        if !parent.is_empty() {
            self.reveal(&join(&parent, "x"));
        }
        let kind = if dir { EditKind::NewDir } else { EditKind::NewFile };
        self.editing = Some(Editing { kind, parent, target: String::new() });
    }

    pub fn begin_rename(&mut self, path: &str) {
        if path.is_empty() {
            return;
        }
        self.selected = path.to_string();
        self.editing = Some(Editing { kind: EditKind::Rename, parent: parent_of(path).to_string(), target: path.to_string() });
    }

    /// Termina la edición en el sitio. Devuelve la operación para el core
    /// (acción, ruta, destino), None si no hay nada que hacer, o el motivo por
    /// el que el nombre no vale (la fila sigue en edición).
    pub fn commit(&mut self, name: &str) -> Option<Result<(String, String, String), String>> {
        let ed = self.editing.as_ref()?;
        let name = name.trim();
        if name.is_empty() {
            self.editing = None;
            return None;
        }
        if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
            return Some(Err(format!("«{name}» no es un nombre válido")));
        }
        let new_path = join(&ed.parent, name);
        let op = match ed.kind {
            EditKind::NewFile => ("create_file".to_string(), new_path.clone(), String::new()),
            EditKind::NewDir => ("create_dir".to_string(), new_path.clone(), String::new()),
            EditKind::Rename => {
                if ed.target == new_path {
                    self.editing = None;
                    return None;
                }
                ("rename".to_string(), ed.target.clone(), new_path.clone())
            }
        };
        if self.entries.iter().any(|e| e.path == new_path) {
            return Some(Err(format!("ya existe {new_path}")));
        }
        self.editing = None;
        self.selected = new_path;
        Some(Ok(op))
    }

    pub fn cancel(&mut self) {
        self.editing = None;
    }

    /// Texto inicial de la fila editable y hasta dónde seleccionarlo
    /// (en un renombrado, el nombre sin la extensión, como VS Code).
    pub fn edit_seed(&self) -> (String, usize) {
        match &self.editing {
            Some(Editing { kind: EditKind::Rename, target, .. }) => {
                let name = name_of(target).to_string();
                let stem = match name.rfind('.') {
                    Some(i) if i > 0 && !self.is_dir(target) => i,
                    _ => name.len(),
                };
                (name, stem)
            }
            _ => (String::new(), 0),
        }
    }

    /// Clic en una fila: solo, con Ctrl (suma/quita) o con Mayús (rango desde el ancla).
    pub fn click(&mut self, path: &str, ctrl: bool, shift: bool) {
        let anchor = if self.anchor.is_empty() { self.selected.clone() } else { self.anchor.clone() };
        if shift && !anchor.is_empty() {
            let rows = self.rows();
            let pos = |p: &str| rows.iter().position(|r| r.path == p);
            if let (Some(a), Some(b)) = (pos(&anchor), pos(path)) {
                let (a, b) = (a.min(b), a.max(b));
                if !ctrl {
                    self.multi.clear();
                }
                self.multi.extend(rows[a..=b].iter().filter(|r| !r.path.is_empty()).map(|r| r.path.clone()));
                self.selected = path.to_string();
                return; // el ancla no cambia
            }
        }
        self.anchor = path.to_string();
        if ctrl {
            if !self.selected.is_empty() {
                self.multi.insert(self.selected.clone());
            }
            if self.multi.remove(path) {
                // Quitada: deja de ser la actual (si no, seguiría pintada como seleccionada).
                self.selected = self.multi.iter().next_back().cloned().unwrap_or_default();
            } else {
                self.multi.insert(path.to_string());
                self.selected = path.to_string();
            }
            return;
        }
        self.multi.clear();
        self.selected = path.to_string();
    }

    /// La raíz del proyecto (cabecera): crear y pegar van ahí.
    pub fn select_root(&mut self) {
        self.selected.clear();
        self.multi.clear();
        self.anchor.clear();
    }

    /// Ctrl+A: todo lo que se ve en el árbol.
    pub fn select_all(&mut self) {
        self.multi = self.rows().into_iter().filter(|r| !r.path.is_empty()).map(|r| r.path).collect();
    }

    /// Lo seleccionado, sin lo que ya va dentro de una carpeta seleccionada.
    pub fn selection(&self) -> Vec<String> {
        let mut all: Vec<String> = self.multi.iter().cloned().collect();
        if all.is_empty() && !self.selected.is_empty() {
            all.push(self.selected.clone());
        }
        all.sort();
        let mut out: Vec<String> = Vec::new();
        for p in all {
            if !out.iter().any(|d| p.starts_with(&format!("{d}/"))) {
                out.push(p);
            }
        }
        out
    }

    pub fn rows(&self) -> Vec<Row> {
        let mut children: HashMap<&str, Vec<&Entry>> = HashMap::new();
        for e in &self.entries {
            children.entry(parent_of(&e.path)).or_default().push(e);
        }
        for list in children.values_mut() {
            list.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| name_of(&a.path).to_lowercase().cmp(&name_of(&b.path).to_lowercase())));
        }
        let mut out = Vec::new();
        self.walk("", 0, &children, &mut out);
        out
    }

    fn walk(&self, parent: &str, depth: usize, children: &HashMap<&str, Vec<&Entry>>, out: &mut Vec<Row>) {
        if let Some(ed) = &self.editing {
            if ed.kind != EditKind::Rename && ed.parent == parent {
                out.push(Row {
                    path: String::new(),
                    name: String::new(),
                    depth,
                    dir: ed.kind == EditKind::NewDir,
                    open: false,
                    editing: true,
                    selected: false,
                });
            }
        }
        for e in children.get(parent).into_iter().flatten() {
            let open = e.dir && self.expanded.contains(&e.path);
            let editing = matches!(&self.editing, Some(ed) if ed.kind == EditKind::Rename && ed.target == e.path);
            out.push(Row {
                path: e.path.clone(),
                name: name_of(&e.path).to_string(),
                depth,
                dir: e.dir,
                open,
                editing,
                selected: self.selected == e.path || self.multi.contains(&e.path),
            });
            if open {
                self.walk(&e.path, depth + 1, children, out);
            }
        }
    }
}

/// Etiqueta y color del icono de un archivo según su extensión.
pub fn file_badge(name: &str) -> (&'static str, (u8, u8, u8)) {
    let lower = name.to_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "rs" => ("RS", (0xde, 0xa5, 0x84)),
        "go" => ("GO", (0x56, 0xb6, 0xc2)),
        "js" | "mjs" | "cjs" | "jsx" => ("JS", (0xe5, 0xc0, 0x7b)),
        "ts" | "tsx" => ("TS", (0x61, 0xaf, 0xef)),
        "py" => ("PY", (0x61, 0xaf, 0xef)),
        "c" | "h" => ("C", (0x61, 0xaf, 0xef)),
        "cpp" | "cc" | "hpp" | "cxx" => ("C+", (0x61, 0xaf, 0xef)),
        "java" | "kt" => ("JV", (0xe0, 0x6c, 0x75)),
        "md" | "markdown" => ("MD", (0x61, 0xaf, 0xef)),
        "json" | "jsonc" => ("{}", (0xe5, 0xc0, 0x7b)),
        "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" => ("⚙", (0xa9, 0xaf, 0xbc)),
        "html" | "htm" | "xml" | "svg" | "vue" => ("<>", (0xe0, 0x6c, 0x75)),
        "css" | "scss" | "sass" | "less" => ("#", (0xc6, 0x78, 0xdd)),
        "sh" | "bash" | "zsh" | "fish" => ("$", (0x98, 0xc3, 0x79)),
        "slint" => ("SL", (0x56, 0xb6, 0xc2)),
        "sql" => ("DB", (0xe5, 0xc0, 0x7b)),
        "lock" => ("🔒", (0xa9, 0xaf, 0xbc)),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "ico" | "bmp" => ("IMG", (0xc6, 0x78, 0xdd)),
        _ if lower == "makefile" || lower == "dockerfile" => ("$", (0x98, 0xc3, 0x79)),
        _ => ("", (0xa9, 0xaf, 0xbc)),
    }
}

/// Buscar escribiendo en el explorador (como VS Code): las letras se acumulan mientras no pase
/// más de `PAUSE` entre una y otra; después se empieza una búsqueda nueva.
#[derive(Default)]
pub struct TypeAhead {
    buf: String,
    last: Option<std::time::Instant>,
}

impl TypeAhead {
    pub const PAUSE: std::time::Duration = std::time::Duration::from_millis(700);

    /// Añade lo tecleado y devuelve lo buscado hasta ahora. None si no es para buscar (un
    /// espacio al empezar: no se come la tecla).
    pub fn push(&mut self, typed: &str, now: std::time::Instant) -> Option<String> {
        if self.last.is_none_or(|t| now.saturating_duration_since(t) > Self::PAUSE) {
            self.buf.clear();
        }
        if self.buf.is_empty() && typed.trim().is_empty() {
            return None;
        }
        self.buf.push_str(typed);
        self.last = Some(now);
        Some(self.buf.clone())
    }
}

/// ¿Es una tecla de texto (una letra, cifra, signo o espacio) y no Intro, flechas, F2…?
/// Slint manda las teclas especiales como caracteres de uso privado (U+F700…) o de control.
pub fn is_type_ahead_key(text: &str) -> bool {
    let mut c = text.chars();
    match (c.next(), c.next()) {
        (Some(ch), None) => !ch.is_control() && !('\u{E000}'..='\u{F8FF}').contains(&ch),
        _ => false,
    }
}

/// Fila del primer archivo o carpeta visible cuyo nombre empieza por `query` (sin distinguir
/// mayúsculas). Con una sola letra se busca a partir de la fila siguiente a la actual (pulsarla
/// otra vez pasa al siguiente que empieza igual); con más letras la actual vale si aún encaja.
/// «aaa» sin nada que empiece así va pasando por los que empiezan por «a», como en VS Code.
pub fn find_prefix(rows: &[Row], query: &str, current: Option<usize>) -> Option<usize> {
    let q = query.to_lowercase();
    let first = q.chars().next()?;
    let n = rows.len();
    let starts = |i: usize, p: &str| !rows[i].path.is_empty() && rows[i].name.to_lowercase().starts_with(p);
    let scan = |from: usize, p: &str| (0..n).map(|k| (from + k) % n).find(|&i| starts(i, p));
    let next = current.map_or(0, |c| c + 1);
    if q.chars().count() == 1 {
        return scan(next, &q);
    }
    if let Some(i) = scan(current.unwrap_or(0), &q) {
        return Some(i);
    }
    if q.chars().all(|c| c == first) {
        return scan(next, &first.to_string());
    }
    None
}

/// Arrastrar `from` y soltarlo sobre la fila `idx` (fuera de la lista = raíz):
/// ruta nueva, None si no cambia de carpeta, Err si no tiene sentido.
pub fn drop_target(rows: &[Row], from: &str, idx: i64) -> Result<Option<String>, String> {
    let dir = match usize::try_from(idx).ok().and_then(|i| rows.get(i)) {
        Some(r) if r.dir => r.path.as_str(),
        Some(r) => parent_of(&r.path),
        None => "",
    };
    if dir == from || dir.starts_with(&format!("{from}/")) {
        return Err("no se puede mover una carpeta dentro de sí misma".into());
    }
    if dir == parent_of(from) {
        return Ok(None);
    }
    let name = name_of(from);
    Ok(Some(if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Tree {
        let mut t = Tree::default();
        t.set_entries(vec![
            Entry { path: "src".into(), dir: true },
            Entry { path: "src/main.rs".into(), dir: false },
            Entry { path: "src/a.rs".into(), dir: false },
            Entry { path: "LEEME.md".into(), dir: false },
            Entry { path: "docs/guia/uno.md".into(), dir: false }, // carpetas implícitas
        ]);
        t
    }

    fn names(t: &Tree) -> Vec<String> {
        t.rows().iter().map(|r| format!("{}{}{}", "  ".repeat(r.depth), r.name, if r.editing { "✎" } else { "" })).collect()
    }

    #[test]
    fn multiseleccion() {
        let mut t = tree();
        t.expanded.insert("src".into());
        t.click("src/a.rs", false, false);
        t.click("src/main.rs", true, false);
        assert_eq!(t.selection(), vec!["src/a.rs".to_string(), "src/main.rs".to_string()]);
        t.click("src/main.rs", true, false);
        assert_eq!(t.selection(), vec!["src/a.rs".to_string()]);
        assert!(!t.rows().iter().any(|r| r.selected && r.path == "src/main.rs"), "la quitada no se pinta");
        t.click("LEEME.md", false, true);
        // El rango sale del ancla (la última pulsada, src/main.rs) y sustituye a lo anterior.
        let sel = t.selection();
        assert!(sel.contains(&"src/main.rs".to_string()) && sel.contains(&"LEEME.md".to_string()), "{sel:?}");
        assert!(!sel.contains(&"src/a.rs".to_string()), "{sel:?}");
        t.select_all();
        assert!(t.selection().contains(&"src".to_string()));
        assert!(!t.selection().contains(&"src/a.rs".to_string()), "lo de dentro de src va con src");
        t.click("LEEME.md", false, false);
        assert_eq!(t.selection(), vec!["LEEME.md".to_string()]);
        t.select_root();
        assert!(t.selection().is_empty());
        assert_eq!(t.target_dir(&t.selected.clone()), "", "crear y pegar van a la raíz");
        assert!(!t.rows().iter().any(|r| r.selected));
    }

    #[test]
    fn carpetas_primero_y_plegadas() {
        let mut t = tree();
        assert_eq!(names(&t), vec!["docs", "src", "LEEME.md"]);
        t.toggle("src");
        assert_eq!(names(&t), vec!["docs", "src", "  a.rs", "  main.rs", "LEEME.md"]);
        t.reveal("docs/guia/uno.md");
        assert_eq!(names(&t)[..3], ["docs", "  guia", "    uno.md"]);
        assert!(t.rows().iter().any(|r| r.selected && r.path == "docs/guia/uno.md"));
        t.collapse_all();
        assert_eq!(names(&t).len(), 3);
    }

    #[test]
    fn crear_y_renombrar_en_el_sitio() {
        let mut t = tree();
        // Nuevo archivo con un archivo seleccionado ⇒ en su carpeta
        t.begin_new("src/main.rs", false);
        assert_eq!(names(&t)[2], "  ✎", "la fila editable va al principio de src");
        assert_eq!(t.commit("b.rs"), Some(Ok(("create_file".into(), "src/b.rs".into(), String::new()))));
        assert!(t.editing.is_none());
        // Nombre repetido o inválido: sigue editando
        t.begin_new("", true);
        assert!(matches!(t.commit("src"), Some(Err(_))));
        assert!(matches!(t.commit("a/b"), Some(Err(_))));
        assert!(t.editing.is_some());
        assert_eq!(t.commit("   "), None, "vacío = cancelar");
        // Renombrar selecciona el nombre sin extensión
        t.begin_rename("src/main.rs");
        assert_eq!(t.edit_seed(), ("main.rs".into(), 4));
        assert_eq!(t.commit("main.rs"), None, "mismo nombre: nada");
        t.begin_rename("src/main.rs");
        assert_eq!(t.commit("lib.rs"), Some(Ok(("rename".into(), "src/main.rs".into(), "src/lib.rs".into()))));
        assert_eq!(t.selected, "src/lib.rs");
    }

    #[test]
    fn arrastrar_y_soltar() {
        let row = |p: &str, dir: bool| Row { path: p.into(), name: name_of(p).into(), depth: 0, dir, open: false, editing: false, selected: false };
        let rows = vec![row("src", true), row("src/a.rs", false), row("docs", true), row("LEEME.md", false)];
        assert_eq!(drop_target(&rows, "LEEME.md", 0), Ok(Some("src/LEEME.md".into())));
        assert_eq!(drop_target(&rows, "LEEME.md", 1), Ok(Some("src/LEEME.md".into()))); // sobre un archivo: su carpeta
        assert_eq!(drop_target(&rows, "src/a.rs", 99), Ok(Some("a.rs".into()))); // debajo de todo: raíz
        assert_eq!(drop_target(&rows, "src/a.rs", 0), Ok(None));
        assert!(drop_target(&rows, "src", 1).is_err());
    }

    #[test]
    fn buscar_escribiendo_en_el_explorador() {
        let row = |p: &str, dir: bool| Row { path: p.into(), name: name_of(p).into(), depth: 0, dir, open: false, editing: false, selected: false };
        let rows = vec![row("docs", true), row("src", true), row("src/main.rs", false), row("Cargo.toml", false), row("cargo.lock", false), row("LEEME.md", false)];
        // Una letra: el primero que empieza así, sin distinguir mayúsculas.
        assert_eq!(find_prefix(&rows, "s", None), Some(1));
        assert_eq!(find_prefix(&rows, "L", None), Some(5));
        // Varias letras: la actual vale si sigue encajando; si no, el siguiente que encaje.
        assert_eq!(find_prefix(&rows, "ca", Some(3)), Some(3));
        assert_eq!(find_prefix(&rows, "cargo.l", Some(3)), Some(4));
        // La misma letra otra vez: el siguiente que empieza por ella, y vuelta al principio.
        assert_eq!(find_prefix(&rows, "c", Some(3)), Some(4));
        assert_eq!(find_prefix(&rows, "cc", Some(4)), Some(3), "«cc» sin coincidencias pasa por los de «c»");
        assert_eq!(find_prefix(&rows, "m", None), Some(2), "también las filas de dentro de una carpeta abierta");
        assert_eq!(find_prefix(&rows, "zz", None), None);
        assert_eq!(find_prefix(&rows, "", None), None);
        // La fila editable (sin ruta) nunca se elige.
        let with_edit = vec![row("", false), row("a.rs", false)];
        assert_eq!(find_prefix(&with_edit, "a", None), Some(1));
    }

    #[test]
    fn letras_acumuladas_con_pausa() {
        let t0 = std::time::Instant::now();
        let mut ta = TypeAhead::default();
        assert_eq!(ta.push(" ", t0), None, "un espacio al empezar no busca");
        assert_eq!(ta.push("c", t0).as_deref(), Some("c"));
        assert_eq!(ta.push("a", t0 + std::time::Duration::from_millis(300)).as_deref(), Some("ca"));
        assert_eq!(ta.push(" ", t0 + std::time::Duration::from_millis(600)).as_deref(), Some("ca "), "en medio, el espacio cuenta");
        let later = t0 + std::time::Duration::from_millis(600) + TypeAhead::PAUSE + std::time::Duration::from_millis(1);
        assert_eq!(ta.push("m", later).as_deref(), Some("m"), "tras la pausa empieza de cero");
        assert!(is_type_ahead_key("a") && is_type_ahead_key("Ñ") && is_type_ahead_key(".") && is_type_ahead_key(" "));
        assert!(!is_type_ahead_key("\n") && !is_type_ahead_key("\u{F700}") && !is_type_ahead_key("\u{1b}") && !is_type_ahead_key("ab") && !is_type_ahead_key(""));
    }
}
