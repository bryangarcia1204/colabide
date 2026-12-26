//! Vistas de árbol de las extensiones de VS Code (TreeDataProvider). Un botón por contenedor de la
//! barra de actividad que sólo tiene vistas de árbol (los que también tienen vistas web usan el botón
//! de webview.rs, que enseña las pestañas de árbol) y, en el panel izquierdo, el árbol de la vista
//! elegida. Las filas se piden al Go (vscode.tree_children → ExtHostTreeViews.$getChildren) sólo al
//! desplegarlas; la lista es plana con sangría. Los comandos de las filas se quedan en el Go: aquí
//! sólo se manda vista + fila.
//!
//! Rendimiento: nada se sondea. La extensión avisa de los cambios (vscode_tree: refresh, update…) y
//! al ocultar el panel se le dice que la vista ya no se ve (para que deje de trabajar para ella).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{MainWindow, Rpc, Tv, TvContainer, TvRow, TvTab};

/// Filas como mucho en la lista (un árbol enorme todo desplegado no congela la UI).
const MAX_ROWS: usize = 20_000;
/// Iconos guardados como mucho (cada uno es una imagen decodificada).
const MAX_ICONS: usize = 400;

/// Una fila tal como la manda el Go (exthost.TreeItem).
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Item {
    pub handle: String,
    pub label: String,
    pub description: String,
    pub tooltip: String,
    pub collapsible: i64, // 0 hoja, 1 plegada, 2 desplegada
    pub theme_icon: String,
    pub icon: String,
    pub resource: String,
    pub has_command: bool,
}

impl Item {
    pub fn from_json(v: &Value) -> Option<Item> {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let handle = s("handle");
        if handle.is_empty() {
            return None;
        }
        Some(Item {
            handle,
            label: s("label"),
            description: s("description"),
            tooltip: s("tooltip"),
            collapsible: v["collapsible"].as_i64().unwrap_or(0).clamp(0, 2),
            theme_icon: s("theme_icon"),
            icon: s("icon"),
            resource: s("resource"),
            has_command: v["has_command"].as_bool().unwrap_or(false),
        })
    }
}

#[derive(Default, Debug)]
struct Node {
    item: Item,
    children: Option<Vec<String>>,
    expanded: bool,
    loading: bool,
}

/// El árbol (lo ya cargado) de una vista.
#[derive(Default, Debug)]
pub struct ViewTree {
    nodes: HashMap<String, Node>,
    roots: Option<Vec<String>>,
    loading_root: bool,
    /// Filas que estaban desplegadas antes de un refresco (o que hay que abrir para revelar una).
    want_open: HashSet<String>,
    pub msg: String,
    pub title: String,
    pub badge: String,
    pub err: String,
    pub selected: String,
}

impl ViewTree {
    /// ¿Hay que pedir la raíz? (ni cargada ni pedida)
    pub fn needs_root(&self) -> bool {
        self.roots.is_none() && !self.loading_root
    }

    pub fn mark_root_loading(&mut self) {
        self.loading_root = true;
        self.err.clear();
    }

    /// Llegaron los hijos de parent ("" = raíz). Devuelve las filas que hay que pedir ya
    /// (desplegadas de inicio o que estaban abiertas antes de refrescar).
    pub fn set_children(&mut self, parent: &str, items: Vec<Item>) -> Vec<String> {
        let mut fetch = Vec::new();
        let handles: Vec<String> = items.iter().map(|i| i.handle.clone()).collect();
        // Las que ya no están (con todo lo de debajo) se olvidan.
        let old = if parent.is_empty() { self.roots.clone() } else { self.nodes.get(parent).and_then(|n| n.children.clone()) };
        if let Some(old) = old {
            let keep: HashSet<&String> = handles.iter().collect();
            for h in old.iter().filter(|h| !keep.contains(h)) {
                self.forget(h);
            }
        }
        for it in items {
            let h = it.handle.clone();
            let wanted = self.want_open.remove(&h);
            let starts_open = it.collapsible == 2;
            let n = self.nodes.entry(h.clone()).or_default();
            let fresh = n.item.handle.is_empty();
            n.item = it;
            if n.item.collapsible == 0 {
                n.expanded = false;
                n.children = None;
                continue;
            }
            // Desplegada de inicio (sólo la primera vez: luego manda lo que haga la persona).
            if wanted || (fresh && starts_open) {
                n.expanded = true;
            }
            if n.expanded && n.children.is_none() && !n.loading {
                n.loading = true;
                fetch.push(h);
            }
        }
        if parent.is_empty() {
            self.roots = Some(handles);
            self.loading_root = false;
        } else if let Some(n) = self.nodes.get_mut(parent) {
            n.children = Some(handles);
            n.loading = false;
        }
        fetch
    }

    fn forget(&mut self, h: &str) {
        if let Some(n) = self.nodes.remove(h) {
            for c in n.children.unwrap_or_default() {
                self.forget(&c);
            }
        }
    }

    /// No se pudieron cargar los hijos de esa fila.
    pub fn failed(&mut self, parent: &str, err: &str) {
        if parent.is_empty() {
            self.loading_root = false;
        } else if let Some(n) = self.nodes.get_mut(parent) {
            n.loading = false;
            n.expanded = false;
        }
        self.err = err.to_string();
    }

    /// Lista plana (fila, profundidad) de lo que se ve.
    pub fn flatten(&self) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let mut stack: Vec<(String, usize)> = self.roots.iter().flatten().rev().map(|h| (h.clone(), 0)).collect();
        while let Some((h, d)) = stack.pop() {
            if out.len() >= MAX_ROWS {
                break;
            }
            let Some(n) = self.nodes.get(&h) else { continue };
            out.push((h, d));
            if n.expanded {
                for c in n.children.iter().flatten().rev() {
                    stack.push((c.clone(), d + 1));
                }
            }
        }
        out
    }

    /// Despliega o pliega. Some(true): hay que pedir sus hijos; None: no se puede (hoja).
    pub fn toggle(&mut self, h: &str) -> Option<bool> {
        let n = self.nodes.get_mut(h)?;
        if n.item.collapsible == 0 {
            return None;
        }
        if n.expanded {
            n.expanded = false;
            return Some(false);
        }
        n.expanded = true;
        if n.children.is_none() && !n.loading {
            n.loading = true;
            return Some(true);
        }
        Some(false)
    }

    pub fn is_expanded(&self, h: &str) -> bool {
        self.nodes.get(h).is_some_and(|n| n.expanded)
    }

    pub fn item(&self, h: &str) -> Option<&Item> {
        self.nodes.get(h).map(|n| &n.item)
    }

    /// refresh() de la extensión: se olvida lo cargado y se recuerda lo que estaba desplegado.
    pub fn reset(&mut self) {
        for (h, n) in &self.nodes {
            if n.expanded {
                self.want_open.insert(h.clone());
            }
        }
        self.nodes.clear();
        self.roots = None;
        self.loading_root = false;
    }

    /// refresh(elemento): filas cambiadas. Devuelve las desplegadas, cuyos hijos se vuelven a pedir.
    pub fn update(&mut self, items: Vec<Item>) -> Vec<String> {
        let mut fetch = Vec::new();
        for it in items {
            let Some(n) = self.nodes.get_mut(&it.handle) else { continue };
            n.item = it;
            if n.item.collapsible == 0 {
                n.expanded = false;
                n.children = None;
            } else if n.expanded && !n.loading {
                n.loading = true;
                fetch.push(n.item.handle.clone());
            } else {
                n.children = None; // se pedirán al desplegar
            }
        }
        fetch
    }

    /// reveal(): abrir los antepasados y elegir la última fila. Devuelve las filas que pedir.
    pub fn reveal(&mut self, chain: &[String], expand: bool) -> Vec<String> {
        let mut fetch = Vec::new();
        let n = chain.len();
        for (i, h) in chain.iter().enumerate() {
            let open = i + 1 < n || expand;
            if !open {
                continue;
            }
            match self.nodes.get_mut(h) {
                Some(node) if node.item.collapsible > 0 => {
                    node.expanded = true;
                    if node.children.is_none() && !node.loading {
                        node.loading = true;
                        fetch.push(h.clone());
                    }
                }
                Some(_) => {}
                None => {
                    self.want_open.insert(h.clone());
                }
            }
        }
        if let Some(last) = chain.last() {
            self.selected = last.clone();
        }
        fetch
    }
}

#[derive(Clone, Default, Debug)]
struct Container {
    key: String,
    title: String,
    views: Vec<(String, String)>, // (id, nombre) de las vistas de árbol
    webs: Vec<(String, String)>,  // vistas web del mismo contenedor
    icon: String,
    codicon: String,
}

#[derive(Default)]
struct State {
    containers: Vec<Container>,
    key: String,
    view: String,
    trees: HashMap<String, ViewTree>,
    shown: bool,
    flat: Vec<String>, // fila i de la lista → handle (de la vista actual)
    icons: HashMap<String, Option<slint::Image>>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// Glifo para los ThemeIcon más comunes (codicons); el resto, un punto.
pub fn glyph(id: &str) -> &'static str {
    match id {
        "" => "",
        "folder" | "folder-library" | "root-folder" => "📁",
        "folder-opened" | "root-folder-opened" => "📂",
        "file" | "file-code" | "file-text" | "file-media" | "file-binary" | "new-file" => "📄",
        "gear" | "settings-gear" | "settings" => "⚙",
        "account" | "person" => "👤",
        "cloud" | "cloud-upload" | "cloud-download" => "☁",
        "database" => "🛢",
        "server" | "server-environment" | "server-process" | "vm" => "▤",
        "git-branch" | "source-control" => "⎇",
        "git-commit" | "git-merge" | "git-pull-request" => "●",
        "check" | "pass" | "pass-filled" | "check-all" => "✓",
        "error" | "close" | "x" => "✕",
        "warning" => "⚠",
        "info" => "ℹ",
        "bug" | "debug" | "debug-alt" => "🐞",
        "play" | "run" | "debug-start" | "run-all" => "▶",
        "refresh" | "sync" | "loading" | "sync-spin" => "⟳",
        "search" => "🔍",
        "link" | "link-external" => "🔗",
        "key" => "🔑",
        "lock" | "shield" => "🔒",
        "package" | "archive" => "📦",
        "book" | "notebook" => "📖",
        "library" => "📚",
        "star" | "star-full" | "star-empty" => "★",
        "heart" => "♥",
        "trash" => "🗑",
        "edit" | "pencil" => "✎",
        "add" | "plus" => "+",
        "circle-filled" | "record" | "primitive-dot" => "●",
        "circle-outline" | "circle" | "circle-large-outline" => "○",
        "history" | "clock" | "watch" => "⏱",
        "terminal" | "console" => "›",
        "globe" | "remote" | "remote-explorer" => "🌐",
        "tag" => "🏷",
        "rocket" => "🚀",
        "beaker" | "testing" => "⚗",
        "flame" => "🔥",
        "zap" => "⚡",
        "bell" => "🔔",
        "comment" | "comment-discussion" => "💬",
        "eye" | "preview" => "👁",
        "home" => "⌂",
        "list-tree" | "list-flat" | "list-unordered" => "☰",
        "symbol-class" | "symbol-method" | "symbol-function" | "symbol-variable" | "symbol-field" | "symbol-property" | "symbol-interface" | "symbol-enum" | "symbol-constant" | "symbol-namespace" | "symbol-module" | "symbol-struct" => "◆",
        _ => "•",
    }
}

fn ui_tab(id: &str, name: &str, web: bool) -> TvTab {
    TvTab { id: id.into(), name: name.into(), web }
}

/// Pide los contenedores (tras vscode.list: extensiones instaladas, activadas o desactivadas).
pub fn load(rpc: &Rpc) {
    rpc.call("vscode.tree_containers", json!({}));
}

fn load_icon(st: &mut State, path: &str) -> Option<slint::Image> {
    if path.is_empty() {
        return None;
    }
    if st.icons.len() >= MAX_ICONS && !st.icons.contains_key(path) {
        st.icons.clear();
    }
    st.icons.entry(path.to_string()).or_insert_with(|| slint::Image::load_from_path(Path::new(path)).ok()).clone()
}

/// Respuesta de vscode.tree_containers.
pub fn on_containers(ui: &MainWindow, rpc: &Rpc, res: &Value) {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let pairs = |v: &Value| -> Vec<(String, String)> { v.as_array().into_iter().flatten().map(|x| (s(x, "id"), s(x, "name"))).filter(|(id, _)| !id.is_empty()).collect() };
    let list: Vec<Container> = res["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Container { key: s(c, "key"), title: s(c, "title"), views: pairs(&c["views"]), webs: pairs(&c["web_views"]), icon: s(c, "icon"), codicon: s(c, "codicon") })
        .filter(|c| !c.key.is_empty() && !c.views.is_empty())
        .collect();
    let (buttons, still, reload) = ST.with(|st| {
        let mut st = st.borrow_mut();
        let st = &mut *st;
        let mut rows = Vec::new();
        for c in list.iter().filter(|c| c.webs.is_empty()) {
            let icon = load_icon(st, &c.icon);
            let g = glyph(&c.codicon);
            let letter = if !c.codicon.is_empty() && g != "•" { g.to_string() } else { c.title.chars().next().map(|ch| ch.to_uppercase().to_string()).unwrap_or_default() };
            rows.push(TvContainer { key: c.key.as_str().into(), title: c.title.as_str().into(), has_icon: icon.is_some(), icon: icon.unwrap_or_default(), mono: true, letter: letter.into() });
        }
        st.containers = list;
        let still = st.key.is_empty() || st.containers.iter().any(|c| c.key == st.key);
        let reload = st.shown && !st.view.is_empty() && st.trees.get(&st.view).is_none_or(|t| t.needs_root());
        (rows, still, reload)
    });
    ui.global::<Tv>().set_containers(ModelRc::new(VecModel::from(buttons)));
    if !still {
        // La extensión se desinstaló o desactivó: se cierra su panel.
        ST.with(|st| {
            let mut st = st.borrow_mut();
            st.key.clear();
            st.view.clear();
        });
        if ui.get_left_view() == "tree" {
            ui.set_show_left(false);
        }
        refresh_ui(ui);
    } else if reload {
        let view = ST.with(|st| st.borrow().view.clone());
        fetch_root(ui, rpc, &view);
    }
}

/// Botón de un contenedor (o la orden de prueba): el panel izquierdo enseña su primera vista.
pub fn open(ui: &MainWindow, rpc: &Rpc, key: &str) {
    let Some(c) = ST.with(|st| st.borrow().containers.iter().find(|c| c.key == key).cloned()) else { return };
    let cur = ST.with(|st| st.borrow().view.clone());
    let view = if c.views.iter().any(|(id, _)| *id == cur) { cur } else { c.views[0].0.clone() };
    pick(ui, rpc, &view);
}

fn container_of(st: &State, view: &str) -> Option<Container> {
    st.containers.iter().find(|c| c.views.iter().any(|(id, _)| id == view)).cloned()
}

/// Elige una vista de árbol (pestaña): abre el panel de su contenedor y carga su raíz si hace falta.
pub fn pick(ui: &MainWindow, rpc: &Rpc, view: &str) {
    let Some(c) = ST.with(|st| container_of(&st.borrow(), view)) else { return };
    let (prev, need_root) = ST.with(|st| {
        let mut st = st.borrow_mut();
        let prev = std::mem::replace(&mut st.view, view.to_string());
        st.key = c.key.clone();
        let t = st.trees.entry(view.to_string()).or_default();
        (prev, t.needs_root())
    });
    if !prev.is_empty() && prev != view {
        rpc.call("vscode.tree_visible", json!({ "views": [prev], "visible": false }));
    }
    let g = ui.global::<Tv>();
    g.set_key(c.key.as_str().into());
    let mut tabs: Vec<TvTab> = c.views.iter().map(|(id, n)| ui_tab(id, n, false)).collect();
    tabs.extend(c.webs.iter().map(|(id, n)| ui_tab(id, n, true)));
    g.set_tabs(ModelRc::new(VecModel::from(tabs)));
    ui.set_show_left(true);
    ui.set_left_view("tree".into());
    ST.with(|st| st.borrow_mut().shown = true);
    if need_root {
        fetch_root(ui, rpc, view);
    } else {
        rpc.call("vscode.tree_visible", json!({ "views": [view], "visible": true }));
    }
    refresh_ui(ui);
}

/// Pestaña web de un contenedor con vistas de los dos tipos: la enseña el panel de webview.rs.
pub fn pick_web(ui: &MainWindow, rpc: &Rpc, view_type: &str) {
    let key = ST.with(|st| st.borrow().key.clone());
    crate::webview::side_open(ui, rpc, &key);
    crate::webview::side_pick(ui, rpc, view_type);
    on_wv_side(ui, &key);
}

/// Se abrió el panel web de un contenedor: sus vistas de árbol salen como pestañas allí.
pub fn on_wv_side(ui: &MainWindow, key: &str) {
    let tabs: Vec<TvTab> = ST.with(|st| {
        let mut st = st.borrow_mut();
        let found = st.containers.iter().find(|c| c.key == key).cloned();
        match found {
            Some(c) => {
                st.key = c.key.clone();
                c.views.iter().map(|(id, n)| ui_tab(id, n, false)).collect()
            }
            None => Vec::new(),
        }
    });
    let g = ui.global::<Tv>();
    if !tabs.is_empty() {
        g.set_key(key.into());
    }
    g.set_wv_trees(ModelRc::new(VecModel::from(tabs)));
}

fn fetch_root(ui: &MainWindow, rpc: &Rpc, view: &str) {
    if view.is_empty() {
        return;
    }
    ST.with(|st| st.borrow_mut().trees.entry(view.to_string()).or_default().mark_root_loading());
    rpc.call("vscode.tree_children", json!({ "view": view, "handle": "" }));
    refresh_ui(ui);
}

fn fetch(rpc: &Rpc, view: &str, handles: &[String]) {
    for h in handles {
        rpc.call("vscode.tree_children", json!({ "view": view, "handle": h }));
    }
}

/// Respuesta de vscode.tree_children.
pub fn on_children(ui: &MainWindow, rpc: &Rpc, params: &Value, res: &Value) {
    let view = params["view"].as_str().unwrap_or_default().to_string();
    let parent = params["handle"].as_str().unwrap_or_default().to_string();
    #[cfg(feature = "pruebas")]
    debug_note(format!("{} (UI: {} fila(s))", res["debug"].as_str().unwrap_or("sin registro del Go (¿sin -tags pruebas?)"), res["items"].as_array().map_or(0, Vec::len)));
    let items: Vec<Item> = res["items"].as_array().into_iter().flatten().filter_map(Item::from_json).collect();
    let more = ST.with(|st| {
        let mut st = st.borrow_mut();
        let t = st.trees.entry(view.clone()).or_default();
        t.err.clear();
        t.set_children(&parent, items)
    });
    fetch(rpc, &view, &more);
    refresh_ui(ui);
}

/// Error de vscode.tree_children / tree_click.
pub fn on_error(ui: &MainWindow, method: &str, params: &Value, text: &str) {
    match method {
        "vscode.tree_children" => {
            let view = params["view"].as_str().unwrap_or_default().to_string();
            let parent = params["handle"].as_str().unwrap_or_default().to_string();
            #[cfg(feature = "pruebas")]
            debug_note(format!("$getChildren vista={view} fila={parent:?} error={text}"));
            ST.with(|st| st.borrow_mut().trees.entry(view).or_default().failed(&parent, text));
            refresh_ui(ui);
        }
        "vscode.tree_click" => ui.set_status_text(format!("⚠ {text}").into()),
        _ => {}
    }
}

/// Notificación vscode_tree del Go (lo que pide la extensión).
pub fn on_event(ui: &MainWindow, rpc: &Rpc, p: &Value) {
    let kind = p["kind"].as_str().unwrap_or_default();
    let view = p["view"].as_str().unwrap_or_default().to_string();
    let items = || -> Vec<Item> { p["items"].as_array().into_iter().flatten().filter_map(Item::from_json).collect() };
    let text = p["text"].as_str().unwrap_or_default().to_string();
    let (cur, shown) = ST.with(|st| {
        let st = st.borrow();
        (st.view.clone(), st.shown)
    });
    let visible = shown && view == cur;
    match kind {
        "registered" => {
            if visible && ST.with(|st| st.borrow().trees.get(&view).is_none_or(|t| t.needs_root())) {
                fetch_root(ui, rpc, &view);
            }
        }
        "refresh" => {
            ST.with(|st| st.borrow_mut().trees.entry(view.clone()).or_default().reset());
            if visible {
                fetch_root(ui, rpc, &view);
            }
        }
        "update" => {
            let more = ST.with(|st| st.borrow_mut().trees.entry(view.clone()).or_default().update(items()));
            fetch(rpc, &view, &more);
        }
        "reveal" => {
            let chain: Vec<String> = p["chain"].as_array().into_iter().flatten().filter_map(|h| h.as_str().map(str::to_string)).collect();
            let expand = p["expand"].as_bool().unwrap_or(false);
            let (more, root) = ST.with(|st| {
                let mut st = st.borrow_mut();
                let t = st.trees.entry(view.clone()).or_default();
                (t.reveal(&chain, expand), t.needs_root())
            });
            fetch(rpc, &view, &more);
            if root && visible {
                fetch_root(ui, rpc, &view);
            }
        }
        "message" => ST.with(|st| st.borrow_mut().trees.entry(view.clone()).or_default().msg = text),
        "title" => ST.with(|st| st.borrow_mut().trees.entry(view.clone()).or_default().title = text),
        "badge" => ST.with(|st| st.borrow_mut().trees.entry(view.clone()).or_default().badge = p["badge"].as_str().unwrap_or_default().to_string()),
        "disposed" => {
            ST.with(|st| st.borrow_mut().trees.remove(&view));
        }
        // El host se paró o se cayó: todo se vuelve a pedir (al llegar vscode.list, o al abrir la vista).
        "clear" => ST.with(|st| st.borrow_mut().trees.clear()),
        _ => return,
    }
    if view == cur || kind == "clear" {
        refresh_ui(ui);
    }
}

fn with_current<R>(f: impl FnOnce(&mut ViewTree, &str) -> R) -> Option<R> {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        let view = st.view.clone();
        st.trees.get_mut(&view).map(|t| f(t, &view))
    })
}

fn handle_at(i: i32) -> Option<String> {
    ST.with(|st| st.borrow().flat.get(usize::try_from(i).ok()?).cloned())
}

/// Flecha de una fila: desplegar (pidiendo sus hijos la primera vez) o plegar.
pub fn toggle(ui: &MainWindow, rpc: &Rpc, i: i32) {
    let Some(h) = handle_at(i) else { return };
    toggle_handle(ui, rpc, &h);
}

fn toggle_handle(ui: &MainWindow, rpc: &Rpc, h: &str) {
    let Some((r, view, open)) = with_current(|t, v| t.toggle(h).map(|r| (r, v.to_string(), t.is_expanded(h)))).flatten() else { return };
    if r {
        fetch(rpc, &view, &[h.to_string()]);
    }
    rpc.call("vscode.tree_expand", json!({ "view": view, "handle": h, "expanded": open }));
    refresh_ui(ui);
}

/// Clic en una fila: se elige, se despliega o pliega si puede y se ejecuta su comando (en el Go).
pub fn click(ui: &MainWindow, rpc: &Rpc, i: i32) {
    let Some(h) = handle_at(i) else { return };
    click_handle(ui, rpc, &h);
}

fn click_handle(ui: &MainWindow, rpc: &Rpc, h: &str) {
    let Some((view, folder, cmd)) = with_current(|t, v| {
        t.selected = h.to_string();
        t.item(h).map(|it| (v.to_string(), it.collapsible > 0, it.has_command))
    })
    .flatten() else {
        return;
    };
    if folder && !cmd {
        toggle_handle(ui, rpc, h);
    }
    rpc.call("vscode.tree_click", json!({ "view": view, "handle": h }));
    refresh_ui(ui);
}

/// ⟳ del panel: la vista se vuelve a pedir entera (lo desplegado sigue desplegado).
pub fn refresh(ui: &MainWindow, rpc: &Rpc) {
    let view = ST.with(|st| st.borrow().view.clone());
    if view.is_empty() {
        return;
    }
    ST.with(|st| st.borrow_mut().trees.entry(view.clone()).or_default().reset());
    fetch_root(ui, rpc, &view);
}

/// El panel se muestra u oculta (cambió left-view o se cerró el panel izquierdo).
pub fn shown_changed(ui: &MainWindow, rpc: &Rpc, shown: bool) {
    let (view, was, root) = ST.with(|st| {
        let mut st = st.borrow_mut();
        let was = std::mem::replace(&mut st.shown, shown);
        let view = st.view.clone();
        let root = st.trees.get(&view).is_none_or(|t| t.needs_root());
        (view, was, root)
    });
    if view.is_empty() || was == shown {
        return;
    }
    if shown && root {
        fetch_root(ui, rpc, &view);
    } else {
        rpc.call("vscode.tree_visible", json!({ "views": [view], "visible": shown }));
    }
}

/// Vuelve a pintar el panel con lo que hay cargado.
pub fn refresh_ui(ui: &MainWindow) {
    let light = ui.global::<crate::Theme>().get_light();
    let (title, msg, badge, view, rows) = ST.with(|st| {
        let mut st = st.borrow_mut();
        let st = &mut *st;
        let c = container_of(st, &st.view);
        let view = st.view.clone();
        let Some(t) = st.trees.get(&view) else {
            st.flat.clear();
            return (c.map(|c| c.title).unwrap_or_default(), String::new(), String::new(), view, Vec::new());
        };
        let flat = t.flatten();
        let mut rows = Vec::with_capacity(flat.len());
        for (h, d) in &flat {
            let n = &t.nodes[h];
            rows.push((
                n.item.clone(),
                *d,
                n.expanded,
                n.loading,
                *h == t.selected,
            ));
        }
        let msg = if !t.err.is_empty() {
            format!("⚠ {}", t.err)
        } else if t.loading_root {
            "Cargando…".to_string()
        } else if !t.msg.is_empty() {
            t.msg.clone()
        } else if t.roots.as_ref().is_some_and(|r| r.is_empty()) {
            "No hay nada que mostrar.".to_string()
        } else {
            String::new()
        };
        let vname = c.as_ref().and_then(|c| c.views.iter().find(|(id, _)| *id == view).map(|(_, n)| n.clone())).unwrap_or_default();
        let ctitle = c.map(|c| c.title).unwrap_or_default();
        let title = if !t.title.is_empty() { format!("{ctitle} · {}", t.title) } else if vname.is_empty() { ctitle } else { format!("{ctitle} · {vname}") };
        let badge = t.badge.clone();
        st.flat = flat.into_iter().map(|(h, _)| h).collect();
        let rows: Vec<TvRow> = rows
            .into_iter()
            .map(|(it, d, exp, loading, sel)| {
                let mut icon = load_icon(st, &it.icon);
                if icon.is_none() && !it.resource.is_empty() && matches!(it.theme_icon.as_str(), "" | "file" | "folder") {
                    let name = Path::new(&it.resource).file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
                    let dir = it.theme_icon == "folder" || it.collapsible > 0;
                    icon = crate::icontheme::image_for(&name, dir, exp, light);
                }
                TvRow {
                    depth: d.min(64) as i32,
                    label: it.label.as_str().into(),
                    description: it.description.as_str().into(),
                    tooltip: it.tooltip.as_str().into(),
                    collapsible: i32::from(it.collapsible > 0),
                    expanded: exp,
                    loading,
                    glyph: glyph(&it.theme_icon).into(),
                    has_icon: icon.is_some(),
                    icon: icon.unwrap_or_default(),
                    selected: sel,
                }
            })
            .collect();
        (title, msg, badge, view, rows)
    });
    let g = ui.global::<Tv>();
    g.set_title(title.to_uppercase().into());
    g.set_msg(msg.into());
    g.set_badge(badge.into());
    g.set_view(view.into());
    g.set_rows(ModelRc::new(VecModel::from(rows)));
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let g = ui.global::<Tv>();
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_open(move |key| {
        if let Some(ui) = w.upgrade() {
            open(&ui, &r, &key);
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_pick(move |view| {
        if let Some(ui) = w.upgrade() {
            pick(&ui, &r, &view);
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_pick_web(move |vt| {
        if let Some(ui) = w.upgrade() {
            pick_web(&ui, &r, &vt);
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_toggle(move |i| {
        if let Some(ui) = w.upgrade() {
            toggle(&ui, &r, i);
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_click(move |i| {
        if let Some(ui) = w.upgrade() {
            click(&ui, &r, i);
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_refresh(move || {
        if let Some(ui) = w.upgrade() {
            refresh(&ui, &r);
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_shown_changed(move |shown| {
        if let Some(ui) = w.upgrade() {
            shown_changed(&ui, &r, shown);
        }
    });
}

// Para el estado de pruebas: qué enseña el panel.
// Pruebas: el último resultado o error de vscode.tree_children ($getChildren en el host).
#[cfg(feature = "pruebas")]
thread_local! {
    static DEBUG: RefCell<String> = const { RefCell::new(String::new()) };
}

#[cfg(feature = "pruebas")]
fn debug_note(s: String) {
    DEBUG.with(|d| *d.borrow_mut() = s);
}

fn debug_last() -> String {
    #[cfg(feature = "pruebas")]
    return DEBUG.with(|d| d.borrow().clone());
    #[cfg(not(feature = "pruebas"))]
    String::new()
}

pub fn info(ui: &MainWindow) -> Value {
    let g = ui.global::<Tv>();
    ST.with(|st| {
        let st = st.borrow();
        json!({
            "debug": debug_last(),
            "containers": st.containers.iter().map(|c| format!("{}|{}|árbol={}|web={}", c.key, c.title, c.views.len(), c.webs.len())).collect::<Vec<_>>(),
            "buttons": g.get_containers().iter().map(|c| c.title.to_string()).collect::<Vec<_>>(),
            "key": st.key, "view": st.view, "shown": st.shown,
            "visible": ui.get_show_left() && ui.get_left_view() == "tree",
            "title": g.get_title().to_string(), "msg": g.get_msg().to_string(), "badge": g.get_badge().to_string(),
            "rows": g.get_rows().iter().take(60).map(|r| format!("{}{}{}{}", "  ".repeat(r.depth.max(0) as usize), if r.collapsible > 0 { if r.loading { "… " } else if r.expanded { "▾ " } else { "▸ " } } else { "" }, r.label, if r.description.is_empty() { String::new() } else { format!(" — {}", r.description) })).collect::<Vec<_>>(),
            "row_count": slint::Model::row_count(&g.get_rows()),
            "with_icon": g.get_rows().iter().filter(|r| r.has_icon).count(),
            "wv_trees": g.get_wv_trees().iter().map(|t| t.name.to_string()).collect::<Vec<_>>(),
        })
    })
}

/// Órdenes de prueba (sólo con la función «pruebas»): tree:abrir:<clave o título>,
/// tree:vista:<id>, tree:expandir:<etiqueta>, tree:clic:<etiqueta>, tree:refrescar.
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, rpc: &Rpc, c: &str) {
    let (a, arg) = c.split_once(':').unwrap_or((c, ""));
    let by_label = |label: &str| -> Option<String> {
        ST.with(|st| {
            let st = st.borrow();
            let t = st.trees.get(&st.view)?;
            st.flat.iter().find(|h| t.item(h).is_some_and(|it| it.label == label)).cloned()
        })
    };
    match a {
        "abrir" => {
            let key = ST.with(|st| st.borrow().containers.iter().find(|c| c.key == arg || c.title == arg).map(|c| c.key.clone()));
            if let Some(k) = key {
                open(ui, rpc, &k);
            }
        }
        "vista" => pick(ui, rpc, arg),
        "expandir" => {
            if let Some(h) = by_label(arg) {
                toggle_handle(ui, rpc, &h);
            }
        }
        "clic" => {
            if let Some(h) = by_label(arg) {
                click_handle(ui, rpc, &h);
            }
        }
        "refrescar" => refresh(ui, rpc),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(h: &str, c: i64) -> Item {
        Item { handle: h.into(), label: h.into(), collapsible: c, ..Default::default() }
    }

    #[test]
    fn carga_perezosa_y_aplanado() {
        let mut t = ViewTree::default();
        assert!(t.needs_root());
        t.mark_root_loading();
        assert!(!t.needs_root());
        let f = t.set_children("", vec![it("a", 1), it("b", 0), it("c", 2)]);
        assert_eq!(f, vec!["c".to_string()], "la desplegada de inicio pide sus hijos");
        assert_eq!(t.flatten(), vec![("a".into(), 0), ("b".into(), 0), ("c".into(), 0)]);
        // Desplegar «a» pide sus hijos una sola vez.
        assert_eq!(t.toggle("a"), Some(true));
        assert_eq!(t.toggle("b"), None, "una hoja no se despliega");
        t.set_children("a", vec![it("a1", 0), it("a2", 1)]);
        t.set_children("c", vec![it("c1", 0)]);
        let flat: Vec<String> = t.flatten().into_iter().map(|(h, d)| format!("{d}{h}")).collect();
        assert_eq!(flat, ["0a", "1a1", "1a2", "0b", "0c", "1c1"]);
        assert_eq!(t.toggle("a"), Some(false));
        assert_eq!(t.toggle("a"), Some(false), "volver a desplegar no vuelve a pedir");
        assert_eq!(t.flatten().len(), 6);
    }

    #[test]
    fn refresco_recuerda_lo_desplegado() {
        let mut t = ViewTree::default();
        t.set_children("", vec![it("a", 1), it("b", 1)]);
        t.toggle("a");
        t.set_children("a", vec![it("a1", 0)]);
        t.reset();
        assert!(t.needs_root() && t.flatten().is_empty());
        let f = t.set_children("", vec![it("a", 1), it("b", 1)]);
        assert_eq!(f, vec!["a".to_string()], "«a» estaba desplegada: se vuelve a abrir");
        // refresh(elemento) de una fila desplegada: se piden otra vez sus hijos.
        t.set_children("a", vec![it("a1", 0), it("a9", 0)]);
        let f = t.update(vec![Item { label: "A nueva".into(), ..it("a", 1) }, it("zz", 0)]);
        assert_eq!(f, vec!["a".to_string()]);
        assert_eq!(t.item("a").unwrap().label, "A nueva");
        // Las filas que desaparecen se olvidan con lo de debajo.
        t.set_children("", vec![it("b", 1)]);
        assert!(t.item("a").is_none() && t.item("a1").is_none());
        // Si falla la carga, la fila se pliega y se enseña el error.
        t.toggle("b");
        t.failed("b", "sin red");
        assert!(!t.is_expanded("b") && t.err == "sin red");
    }

    #[test]
    fn raiz_fallida_se_vuelve_a_pedir() {
        // Sin proveedor a tiempo: falla la raíz y, al llegar «registered», needs_root manda pedirla otra vez.
        let mut t = ViewTree::default();
        t.mark_root_loading();
        assert!(!t.needs_root());
        t.failed("", "la extensión no ha registrado esta vista");
        assert!(t.needs_root() && !t.err.is_empty());
        t.mark_root_loading();
        t.set_children("", vec![it("venv", 1)]);
        assert!(!t.needs_root() && t.flatten().len() == 1);
    }

    #[test]
    fn revelar_abre_los_antepasados() {
        let mut t = ViewTree::default();
        t.set_children("", vec![it("a", 1)]);
        let f = t.reveal(&["a".into(), "a/x".into()], false);
        assert_eq!(f, vec!["a".to_string()]);
        assert_eq!(t.selected, "a/x");
        let f = t.set_children("a", vec![it("a/x", 1)]);
        assert!(f.is_empty(), "la última sólo se despliega con expand");
        let mut t2 = ViewTree::default();
        t2.reveal(&["p".into(), "p/q".into()], true);
        let f = t2.set_children("", vec![it("p", 1)]);
        assert_eq!(f, vec!["p".to_string()], "antepasado aún no cargado: se abre al llegar");
    }

    #[test]
    fn filas_del_go_y_glifos() {
        let v = json!({"handle": "1", "label": "Uno", "collapsible": 7, "theme_icon": "folder", "has_command": true});
        let i = Item::from_json(&v).unwrap();
        assert_eq!((i.collapsible, i.has_command, i.label.as_str()), (2, true, "Uno"));
        assert!(Item::from_json(&json!({"label": "sin handle"})).is_none());
        assert_eq!(glyph("folder"), "📁");
        assert_eq!(glyph("algo-raro"), "•");
        assert_eq!(glyph(""), "");
    }
}
