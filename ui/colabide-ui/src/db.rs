//! Gestor de bases de datos (Fase 10, punto 5) — lado UI.
//!
//! El trabajo con los servidores lo hace colabide-go (db.*); aquí van el catálogo de
//! conexiones (personal, en la carpeta de datos), las contraseñas (llavero del sistema, nunca
//! en el catálogo), el árbol del esquema, la edición interactiva de tablas (cambios pendientes
//! que se aplican juntos en una transacción), la ejecución de scripts del editor y de la
//! consola, el diagrama del esquema y la guía de comandos. El linter y el autocompletado del
//! editor para .sql/.redis/.mongodb están en sqlassist.rs y usan el esquema que se carga aquí.
//! MongoDB: el árbol es bases → colecciones → índices, los datos son documentos (columnas =
//! claves de primer nivel; el documento entero en la vista JSON) y se cambia con órdenes.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use colabide_ssh::secrets::{KeyringStore, MemoryStore, Secret, SecretKind, SecretStore};
use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::editor::{self, ED};
use crate::sqlassist::{self, Dialect};
use crate::{Db, DbBlock, DbBox, DbCard, DbCell, DbCol, DbConnRow, DbGridRow, DbTreeRow, MainWindow, Rpc};

const PAGE: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
struct ConnCfg {
    id: String,
    name: String,
    kind: String,
    host: String,
    port: u16,
    user: String,
    database: String,
    file: String,
    read_only: bool,
    ssl: String,
    /// MongoDB: base de autenticación y URI completa (siempre sin la contraseña).
    auth_db: String,
    uri: String,
}

impl ConnCfg {
    fn to_json(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "kind": self.kind, "host": self.host, "port": self.port, "user": self.user,
                "database": self.database, "file": self.file, "read_only": self.read_only, "ssl": self.ssl,
                "auth_db": self.auth_db, "uri": self.uri })
    }
    fn from_json(v: &Value) -> Option<Self> {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
        let c = ConnCfg {
            id: s("id"),
            name: s("name"),
            kind: s("kind"),
            host: s("host"),
            port: v["port"].as_u64().unwrap_or(0).min(65535) as u16,
            user: s("user"),
            database: s("database"),
            file: s("file"),
            read_only: v["read_only"].as_bool().unwrap_or(false),
            ssl: s("ssl"),
            auth_db: s("auth_db"),
            // nunca una contraseña en el catálogo, aunque alguien la haya escrito a mano
            uri: mongo_uri_split(&s("uri")).0,
        };
        (!c.id.is_empty() && matches!(c.kind.as_str(), "postgres" | "mysql" | "sqlite" | "redis" | "mongo")).then_some(c)
    }
}

#[derive(Clone, Debug, Default)]
struct TCol {
    name: String,
    ty: String,
    pk: bool,
    fk: bool,
}

#[derive(Clone, Debug, Default)]
struct TFk {
    cols: Vec<String>,
    ref_table: String,
    ref_cols: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct TTable {
    schema: String,
    name: String,
    view: bool,
    rows: i64,
    cols: Vec<TCol>,
    fks: Vec<TFk>,
    indexes: Vec<String>,
}

#[derive(Clone, Debug)]
enum TreeT {
    /// MongoDB: una base (se despliega con sus colecciones).
    Db(String),
    Table(usize),
    Col(String),
    Key(String, String),
    Info,
}

#[derive(Default)]
struct Grid {
    table: Option<usize>,
    key: Option<String>,
    cols: Vec<TCol>,
    rows: Vec<Vec<Option<String>>>,
    edits: BTreeMap<(usize, usize), Option<String>>,
    new_rows: Vec<Vec<Option<String>>>,
    deleted: HashSet<usize>,
    offset: usize,
    order: Option<(usize, bool)>,
    more: bool,
    /// MongoDB: cada documento entero (JSON sangrado) para la vista JSON.
    docs: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Console,
    Script,
}

struct Run {
    target: Target,
    queue: VecDeque<String>,
    tx: bool,
    stop_on_error: bool,
    failed: bool,
    stopping: bool,
    current: Option<String>,
    confirm: Option<String>,
}

struct BlockRes {
    title: String,
    res: Value,
}

#[derive(Default)]
struct State {
    rpc: Option<Rpc>,
    catalog: Vec<ConnCfg>,
    cur: Option<(ConnCfg, String)>,
    pending_open: Option<ConnCfg>,
    connecting: Option<ConnCfg>,
    tables: Vec<TTable>,
    keys: Vec<(String, String, i64)>,
    expanded: HashSet<usize>,
    tree_targets: Vec<TreeT>,
    grid: Grid,
    run: Option<Run>,
    blocks: Vec<BlockRes>,
    console: Vec<String>,
    history: Vec<String>,
    hist_pos: usize,
    pos: HashMap<String, (f32, f32)>,
    guide_idx: Vec<usize>,
    confirm_del: String,
    discard_armed: bool,
    mem_pw: HashMap<String, String>,
    /// MongoDB: bases en el orden del servidor (nombre, error al listarla) y las desplegadas.
    mongo_dbs: Vec<(String, String)>,
    open_dbs: HashSet<String>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn g(ui: &MainWindow) -> Db<'_> {
    ui.global::<Db>()
}

fn rpc() -> Option<Rpc> {
    ST.with(|s| s.borrow().rpc.clone())
}

fn catalog_path() -> PathBuf {
    crate::data_dir().join("db-conexiones.json")
}

fn store() -> Arc<dyn SecretStore> {
    if crate::pruebas::var_os("COLABIDE_DB_MEMSTORE").is_some() {
        thread_local! { static M: Arc<MemoryStore> = Arc::new(MemoryStore::new()); }
        return M.with(|m| m.clone() as Arc<dyn SecretStore>);
    }
    Arc::new(KeyringStore::new("ColabIDE DB"))
}

fn say(ui: &MainWindow, m: impl Into<SharedString>, bad: bool) {
    g(ui).set_msg(m.into());
    g(ui).set_msg_bad(bad);
}

fn kind_idx(k: &str) -> i32 {
    match k {
        "mysql" => 1,
        "sqlite" => 2,
        "redis" => 3,
        "mongo" => 4,
        _ => 0,
    }
}

fn idx_kind(i: i32) -> &'static str {
    ["postgres", "mysql", "sqlite", "redis", "mongo"][i.clamp(0, 4) as usize]
}

fn kind_name(k: &str) -> &'static str {
    match k {
        "mysql" => "MySQL",
        "sqlite" => "SQLite",
        "redis" => "Redis",
        "mongo" => "MongoDB",
        _ => "PostgreSQL",
    }
}

fn label(c: &ConnCfg) -> String {
    if c.kind == "sqlite" {
        return format!("SQLite · {}", c.file);
    }
    if c.kind == "mongo" && !c.uri.is_empty() {
        return format!("MongoDB · {}{}", c.uri, if c.read_only { " · 🔒" } else { "" });
    }
    let port = if c.port == 0 { String::new() } else { format!(":{}", c.port) };
    let user = if c.user.is_empty() { String::new() } else { format!("{}@", c.user) };
    let db = if c.database.is_empty() { String::new() } else { format!("/{}", c.database) };
    format!("{} · {user}{}{port}{db}{}", kind_name(&c.kind), if c.host.is_empty() { "127.0.0.1" } else { &c.host }, if c.read_only { " · 🔒" } else { "" })
}

/// Separa la contraseña de una URI mongodb:// o mongodb+srv:// → (URI sin contraseña,
/// contraseña ya descodificada). El usuario se queda en la URI; lo demás no se toca.
fn mongo_uri_split(uri: &str) -> (String, String) {
    let uri = uri.trim();
    let Some(scheme) = ["mongodb://", "mongodb+srv://"].into_iter().find(|p| uri.len() >= p.len() && uri[..p.len()].eq_ignore_ascii_case(p)) else {
        return (uri.to_string(), String::new());
    };
    let rest = &uri[scheme.len()..];
    // el usuario y la contraseña llegan hasta la última @ antes de las opciones (?…)
    let head = &rest[..rest.find('?').unwrap_or(rest.len())];
    let Some(at) = head.rfind('@') else { return (uri.to_string(), String::new()) };
    let Some((user, pw)) = head[..at].split_once(':') else { return (uri.to_string(), String::new()) };
    let clean = if user.is_empty() { format!("{}{}", &uri[..scheme.len()], &rest[at + 1..]) } else { format!("{}{user}@{}", &uri[..scheme.len()], &rest[at + 1..]) };
    (clean, pct_decode(pw))
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn slug(s: &str) -> String {
    let mut o: String = s.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    while o.contains("--") {
        o = o.replace("--", "-");
    }
    let o = o.trim_matches('-').to_string();
    if o.is_empty() { "conexion".into() } else { o.chars().take(40).collect() }
}

// ---------------------------------------------------------------- catálogo

fn load(ui: &MainWindow) {
    let list: Vec<ConnCfg> = std::fs::read(catalog_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(ConnCfg::from_json).collect()))
        .unwrap_or_default();
    ST.with(|s| s.borrow_mut().catalog = list);
    show_conns(ui);
}

fn save_catalog(ui: &MainWindow) {
    let list = ST.with(|s| s.borrow().catalog.clone());
    let p = catalog_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = p.with_extension("tmp");
    let ok = std::fs::write(&tmp, serde_json::to_vec_pretty(&Value::Array(list.iter().map(ConnCfg::to_json).collect())).unwrap_or_default()).and_then(|_| std::fs::rename(&tmp, &p));
    if let Err(e) = ok {
        say(ui, format!("No pude guardar el catálogo: {e}"), true);
    }
    show_conns(ui);
}

fn show_conns(ui: &MainWindow) {
    let rows: Vec<DbConnRow> = ST.with(|s| {
        let s = s.borrow();
        let cur = s.cur.as_ref().map(|c| c.0.id.clone()).unwrap_or_default();
        s.catalog.iter().map(|c| DbConnRow { id: c.id.as_str().into(), name: c.name.as_str().into(), detail: label(c).into(), connected: c.id == cur }).collect()
    });
    if let Some(m) = update_model(g(ui).get_conns(), rows) {
        g(ui).set_conns(m);
    }
}

fn form_load(ui: &MainWindow, c: &ConnCfg, pw: &str) {
    let d = g(ui);
    d.set_f_id(c.id.as_str().into());
    d.set_f_name(c.name.as_str().into());
    d.set_f_kind(kind_idx(&c.kind));
    d.set_f_host(c.host.as_str().into());
    d.set_f_port(if c.port == 0 { SharedString::new() } else { c.port.to_string().into() });
    d.set_f_user(c.user.as_str().into());
    d.set_f_database(c.database.as_str().into());
    d.set_f_file(c.file.as_str().into());
    d.set_f_password(pw.into());
    d.set_f_remember(false);
    d.set_f_ro(c.read_only);
    d.set_f_ssl(match c.ssl.as_str() {
        "require" => 1,
        "disable" => 2,
        _ => 0,
    });
    d.set_f_authdb(c.auth_db.as_str().into());
    d.set_f_uri(c.uri.as_str().into());
    d.set_f_tls(c.kind == "mongo" && c.ssl == "require");
    d.set_form(true);
}

fn save_form(ui: &MainWindow) {
    let d = g(ui);
    let kind = idx_kind(d.get_f_kind()).to_string();
    let port = d.get_f_port().trim().to_string();
    let port: u16 = if port.is_empty() {
        0
    } else {
        match port.parse() {
            Ok(p) if p > 0 => p,
            _ => return say(ui, "Puerto no válido.", true),
        }
    };
    let host = d.get_f_host().trim().to_string();
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return say(ui, "El servidor no puede llevar espacios.", true);
    }
    let file = d.get_f_file().trim().to_string();
    if kind == "sqlite" && file.is_empty() {
        return say(ui, "Escribe la ruta del archivo SQLite.", true);
    }
    let mut id = d.get_f_id().to_string();
    let name = d.get_f_name().trim().to_string();
    let name = if !name.is_empty() {
        name
    } else if kind == "sqlite" {
        std::path::Path::new(&file).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or(file.clone())
    } else if kind == "mongo" && !d.get_f_uri().trim().is_empty() {
        // el servidor de la URI (sin usuario ni opciones)
        let u = mongo_uri_split(&d.get_f_uri()).0;
        let h = u.split_once("://").map(|x| x.1).unwrap_or(u.as_str());
        let h = h.split(['/', '?']).next().unwrap_or(h);
        format!("MongoDB {}", h.rsplit('@').next().unwrap_or(h))
    } else {
        format!("{} {}", kind_name(&kind), if host.is_empty() { "127.0.0.1" } else { &host })
    };
    if id.is_empty() {
        let base = slug(&name);
        id = base.clone();
        let mut n = 2;
        while ST.with(|s| s.borrow().catalog.iter().any(|c| c.id == id)) {
            id = format!("{base}-{n}");
            n += 1;
        }
    }
    let mut ssl = ["", "require", "disable"][d.get_f_ssl().clamp(0, 2) as usize].to_string();
    let mut pw = d.get_f_password().to_string();
    let (mut auth_db, mut uri) = (String::new(), String::new());
    if kind == "mongo" {
        // La contraseña de una URI se separa aquí: al catálogo va la URI sin ella.
        let (clean, upw) = mongo_uri_split(&d.get_f_uri());
        let low = clean.to_lowercase();
        if !clean.is_empty() && !low.starts_with("mongodb://") && !low.starts_with("mongodb+srv://") {
            return say(ui, "La URI tiene que empezar por mongodb:// o mongodb+srv://", true);
        }
        if clean.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return say(ui, "La URI no puede llevar espacios.", true);
        }
        if pw.is_empty() {
            pw = upw;
        }
        d.set_f_uri(clean.as_str().into());
        uri = clean;
        auth_db = d.get_f_authdb().trim().to_string();
        ssl = if d.get_f_tls() { "require".into() } else { String::new() };
    }
    let c = ConnCfg {
        id: id.clone(),
        name,
        kind,
        host,
        port,
        user: d.get_f_user().trim().to_string(),
        database: d.get_f_database().trim().to_string(),
        file,
        read_only: d.get_f_ro(),
        ssl,
        auth_db,
        uri,
    };
    if !pw.is_empty() {
        if d.get_f_remember() {
            if let Err(e) = store().set(&id, SecretKind::Password, &Secret::new(pw.clone())) {
                say(ui, format!("El llavero del sistema no está disponible ({}): la contraseña sólo vale para esta sesión.", e.code()), true);
            }
        }
        ST.with(|s| s.borrow_mut().mem_pw.insert(id.clone(), pw));
    }
    d.set_f_password(SharedString::new());
    ST.with(|s| {
        let mut s = s.borrow_mut();
        match s.catalog.iter_mut().find(|x| x.id == id) {
            Some(x) => *x = c,
            None => s.catalog.push(c),
        }
    });
    d.set_form(false);
    save_catalog(ui);
}

// ---------------------------------------------------------------- conectar

fn connect(ui: &MainWindow, id: &str) {
    let Some(c) = ST.with(|s| s.borrow().catalog.iter().find(|c| c.id == id).cloned()) else { return };
    if ST.with(|s| s.borrow().cur.is_some()) {
        disconnect(ui);
    }
    if c.kind == "sqlite" {
        return open(ui, c, String::new());
    }
    if let Some(pw) = ST.with(|s| s.borrow().mem_pw.get(id).cloned()) {
        return open(ui, c, pw);
    }
    // El llavero puede tardar (D-Bus): fuera del hilo de la ventana.
    g(ui).set_busy(true);
    say(ui, "Buscando la contraseña en el llavero…", false);
    let w = ui.as_weak();
    let st = store();
    std::thread::spawn(move || {
        let pw = st.get(&c.id, SecretKind::Password).ok().flatten().map(|s| s.expose().to_string());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            g(&ui).set_busy(false);
            match pw {
                Some(pw) => open(&ui, c, pw),
                None => {
                    g(&ui).set_ask_text(format!("Contraseña de {} (déjala vacía si no tiene)", label(&c)).into());
                    g(&ui).set_ask_input(SharedString::new());
                    g(&ui).set_ask_remember(false);
                    g(&ui).set_ask(true);
                    say(&ui, "", false);
                    ST.with(|s| s.borrow_mut().pending_open = Some(c));
                }
            }
        });
    });
}

fn open(ui: &MainWindow, c: ConnCfg, pw: String) {
    let Some(rpc) = rpc() else { return };
    g(ui).set_busy(true);
    say(ui, format!("Conectando a {}…", label(&c)), false);
    g(ui).set_loading_side(format!("Conectando a {}…", label(&c)).into());
    rpc.call(
        "db.open",
        json!({ "kind": c.kind, "host": c.host, "port": c.port, "user": c.user, "password": pw, "database": c.database,
                "file": c.file, "read_only": c.read_only, "ssl": c.ssl, "label": c.name, "auth_db": c.auth_db, "uri": c.uri }),
    );
    ST.with(|s| s.borrow_mut().connecting = Some(c));
}

fn disconnect(ui: &MainWindow) {
    if let Some((_, sid)) = ST.with(|s| s.borrow_mut().cur.take())
        && let Some(rpc) = rpc()
    {
        rpc.call("db.close", json!({ "sid": sid }));
    }
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.tables.clear();
        s.keys.clear();
        s.expanded.clear();
        s.mongo_dbs.clear();
        s.open_dbs.clear();
        s.grid = Grid::default();
        s.run = None;
    });
    sqlassist::set_schema(sqlassist::Schema::default());
    let d = g(ui);
    d.set_cur(SharedString::new());
    d.set_cur_label(SharedString::new());
    d.set_read_only(false);
    d.set_running(false);
    d.set_confirm_text(SharedString::new());
    show_tree(ui);
    show_grid(ui);
    show_conns(ui);
    say(ui, "Desconectado.", false);
}

/// Abre la vista principal en una pestaña (tapa el editor; cierra las otras vistas).
fn show(ui: &MainWindow, tab: &str) {
    crate::front_view(ui, "db");
    let d = g(ui);
    d.set_tab(tab.into());
    if tab == "guia" {
        guide_filter(ui);
    }
}

fn sid() -> Option<String> {
    ST.with(|s| s.borrow().cur.as_ref().map(|c| c.1.clone()))
}

fn cur_kind() -> String {
    ST.with(|s| s.borrow().cur.as_ref().map(|c| c.0.kind.clone()).unwrap_or_default())
}

fn refresh_schema() {
    if let (Some(rpc), Some(sid)) = (rpc(), sid()) {
        rpc.call("db.schema", json!({ "sid": sid }));
    }
}

// ---------------------------------------------------------------- esquema y árbol

fn parse_schema(ui: &MainWindow, v: &Value) {
    let kind = cur_kind();
    let mut tables = Vec::new();
    let mut keys = Vec::new();
    let mut mongo_dbs = Vec::new();
    if kind == "mongo" {
        for db in v["dbs"].as_array().into_iter().flatten() {
            let dname = db["name"].as_str().unwrap_or("").to_string();
            for c in db["collections"].as_array().into_iter().flatten() {
                tables.push(TTable {
                    schema: dname.clone(),
                    name: c["name"].as_str().unwrap_or("").to_string(),
                    view: c["kind"].as_str() == Some("view"),
                    rows: c["count"].as_i64().unwrap_or(-1),
                    indexes: c["indexes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|i| format!("{} {}{}", i["name"].as_str().unwrap_or(""), i["def"].as_str().unwrap_or(""), if i["unique"].as_bool() == Some(true) { " (único)" } else { "" }))
                        .collect(),
                    ..Default::default()
                });
            }
            mongo_dbs.push((dname, db["error"].as_str().unwrap_or("").to_string()));
        }
        if v["truncated"].as_bool() == Some(true) {
            say(ui, format!("Hay más de {TREE_MAX} colecciones: se muestran las primeras (busca con el filtro o con show collections)."), false);
        }
        let cur = v["database"].as_str().unwrap_or("").to_string();
        ST.with(|s| {
            let mut s = s.borrow_mut();
            if s.open_dbs.is_empty() && !cur.is_empty() {
                s.open_dbs.insert(cur);
            }
        });
    } else if kind == "redis" {
        for k in v["keys"].as_array().into_iter().flatten() {
            keys.push((k["key"].as_str().unwrap_or("").to_string(), k["type"].as_str().unwrap_or("").to_string(), k["ttl"].as_i64().unwrap_or(-1)));
        }
        if v["truncated"].as_bool() == Some(true) {
            say(ui, format!("Mostrando 1000 de {} claves (filtra en la consola con SCAN).", v["dbsize"]), false);
        }
    } else {
        for t in v["tables"].as_array().into_iter().flatten() {
            let fks: Vec<TFk> = t["fks"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| TFk {
                    cols: f["cols"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect(),
                    ref_table: f["ref_table"].as_str().unwrap_or("").to_string(),
                    ref_cols: f["ref_cols"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect(),
                })
                .collect();
            let fkcols: HashSet<String> = fks.iter().flat_map(|f| f.cols.clone()).collect();
            tables.push(TTable {
                schema: t["schema"].as_str().unwrap_or("").to_string(),
                name: t["name"].as_str().unwrap_or("").to_string(),
                view: t["kind"].as_str() == Some("view"),
                rows: t["rows"].as_i64().unwrap_or(-1),
                cols: t["columns"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        let name = c["name"].as_str().unwrap_or("").to_string();
                        TCol { fk: fkcols.contains(&name), name, ty: c["type"].as_str().unwrap_or("").to_string(), pk: c["pk"].as_bool().unwrap_or(false) }
                    })
                    .collect(),
                fks,
                indexes: t["indexes"].as_array().into_iter().flatten().map(|i| format!("{}{}", i["name"].as_str().unwrap_or(""), if i["unique"].as_bool() == Some(true) { " (único)" } else { "" })).collect(),
            });
        }
        if let Some(dbs) = v["databases"].as_array() {
            say(ui, format!("Sin base elegida. Bases: {} — edita la conexión y pon una.", dbs.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")), false);
        }
    }
    let dialect = Dialect::from_kind(&kind);
    sqlassist::set_schema(sqlassist::Schema {
        dialect,
        live: true,
        tables: tables
            .iter()
            .map(|t| sqlassist::Table {
                schema: t.schema.clone(),
                name: t.name.clone(),
                rows: t.rows,
                cols: t.cols.iter().map(|c| sqlassist::Col { name: c.name.clone(), ty: c.ty.clone(), pk: c.pk, fk: c.fk }).collect(),
            })
            .collect(),
        keys: keys.iter().map(|k| (k.0.clone(), k.1.clone())).collect(),
    });
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.tables = tables;
        s.keys = keys;
        s.mongo_dbs = mongo_dbs;
        s.expanded.retain(|_| false);
    });
    show_tree(ui);
    layout_diagram(ui, false);
    guide_filter(ui);
    // Los .sql abiertos se vuelven a revisar con el esquema nuevo.
    crate::lsp::schedule(50);
}

fn multi_schema(tables: &[TTable]) -> bool {
    let set: HashSet<&str> = tables.iter().map(|t| t.schema.as_str()).collect();
    set.len() > 1
}

fn tname(t: &TTable, multi: bool) -> String {
    if multi && !t.schema.is_empty() { format!("{}.{}", t.schema, t.name) } else { t.name.clone() }
}

/// Pone `new` en el modelo actual cambiando sólo lo distinto (prefijo y sufijo iguales se
/// quedan): las filas que no cambian conservan su elemento en pantalla, así un doble clic
/// sobre una fila que acaba de desplegarse sigue siendo doble clic, y nada parpadea.
pub(crate) fn update_model<T: Clone + PartialEq + 'static>(cur: ModelRc<T>, new: Vec<T>) -> Option<ModelRc<T>> {
    use slint::Model as _;
    let Some(vm) = cur.as_any().downcast_ref::<VecModel<T>>() else {
        return Some(ModelRc::new(VecModel::from(new)));
    };
    let old = vm.row_count();
    let mut p = 0;
    while p < old.min(new.len()) && vm.row_data(p).as_ref() == Some(&new[p]) {
        p += 1;
    }
    let mut q = 0;
    while q < (old - p).min(new.len() - p) && vm.row_data(old - 1 - q).as_ref() == Some(&new[new.len() - 1 - q]) {
        q += 1;
    }
    let (old_mid, new_mid) = (old - p - q, new.len() - p - q);
    let same = old_mid.min(new_mid);
    for k in 0..same {
        vm.set_row_data(p + k, new[p + k].clone());
    }
    for _ in same..old_mid {
        vm.remove(p + same);
    }
    for k in same..new_mid {
        vm.insert(p + k, new[p + k].clone());
    }
    None
}

const TREE_MAX: usize = 3000;
thread_local! {
    static FILTER_TIMER: slint::Timer = slint::Timer::default();
}

fn show_tree(ui: &MainWindow) {
    let filter = g(ui).get_tree_filter().to_lowercase();
    let (rows, targets) = ST.with(|s| {
        let s = s.borrow();
        let mut rows = Vec::new();
        let mut tg = Vec::new();
        if cur_kind() == "redis" {
            for (k, t, ttl) in s.keys.iter().filter(|k| filter.is_empty() || k.0.to_lowercase().contains(&filter)).take(2000) {
                let icon = match t.as_str() {
                    "hash" => "#",
                    "list" => "≡",
                    "set" => "∘",
                    "zset" => "↕",
                    "stream" => "»",
                    _ => "·",
                };
                let det = if *ttl >= 0 { format!("{t} · {ttl}s") } else { t.clone() };
                rows.push(DbTreeRow { label: k.as_str().into(), detail: det.into(), depth: 0, open: false, icon: icon.into(), table: false });
                tg.push(TreeT::Key(k.clone(), t.clone()));
            }
            if s.keys.is_empty() && s.cur.is_some() {
                rows.push(DbTreeRow { label: "(sin claves)".into(), detail: SharedString::new(), depth: 0, open: false, icon: "·".into(), table: false });
                tg.push(TreeT::Info);
            }
            return (rows, tg);
        }
        if cur_kind() == "mongo" {
            let mut capped = 0usize;
            for (db, err) in &s.mongo_dbs {
                let db_hit = filter.is_empty() || db.to_lowercase().contains(&filter);
                let colls: Vec<(usize, &TTable)> =
                    s.tables.iter().enumerate().filter(|(_, t)| &t.schema == db && (db_hit || t.name.to_lowercase().contains(&filter))).collect();
                if !db_hit && colls.is_empty() {
                    continue;
                }
                if rows.len() >= TREE_MAX {
                    capped += colls.len();
                    continue;
                }
                // con filtro se despliega sola si coincide alguna colección
                let open = s.open_dbs.contains(db) || (!filter.is_empty() && !colls.is_empty());
                let n = s.tables.iter().filter(|t| &t.schema == db).count();
                let det = if !err.is_empty() { err.clone() } else { format!("{n} colección(es)") };
                rows.push(DbTreeRow { label: db.as_str().into(), detail: det.into(), depth: 0, open, icon: SharedString::new(), table: true });
                tg.push(TreeT::Db(db.clone()));
                if !open {
                    continue;
                }
                for (i, t) in colls {
                    if rows.len() >= TREE_MAX {
                        capped += 1;
                        continue;
                    }
                    let det = if t.view {
                        "vista".to_string()
                    } else if t.rows >= 0 {
                        format!("~{} docs", t.rows)
                    } else {
                        String::new()
                    };
                    let ix_open = s.expanded.contains(&i);
                    rows.push(DbTreeRow { label: t.name.as_str().into(), detail: det.into(), depth: 1, open: ix_open, icon: SharedString::new(), table: true });
                    tg.push(TreeT::Table(i));
                    if ix_open {
                        for ix in &t.indexes {
                            rows.push(DbTreeRow { label: ix.as_str().into(), detail: "índice".into(), depth: 2, open: false, icon: "⚡".into(), table: false });
                            tg.push(TreeT::Info);
                        }
                        if t.indexes.is_empty() {
                            rows.push(DbTreeRow { label: "(sin índices leídos)".into(), detail: SharedString::new(), depth: 2, open: false, icon: "·".into(), table: false });
                            tg.push(TreeT::Info);
                        }
                    }
                }
            }
            if capped > 0 {
                rows.push(DbTreeRow { label: format!("… y {capped} colecciones más: escribe más letras en el filtro").into(), detail: SharedString::new(), depth: 0, open: false, icon: "·".into(), table: false });
                tg.push(TreeT::Info);
            }
            if s.mongo_dbs.is_empty() && s.cur.is_some() {
                rows.push(DbTreeRow { label: "(sin bases visibles para este usuario)".into(), detail: SharedString::new(), depth: 0, open: false, icon: "·".into(), table: false });
                tg.push(TreeT::Info);
            }
            return (rows, tg);
        }
        let multi = multi_schema(&s.tables);
        let mut capped = 0usize;
        for (i, t) in s.tables.iter().enumerate() {
            let name = tname(t, multi);
            let col_hit = !filter.is_empty() && t.cols.iter().any(|c| c.name.to_lowercase().contains(&filter));
            if !filter.is_empty() && !name.to_lowercase().contains(&filter) && !col_hit {
                continue;
            }
            if rows.len() >= TREE_MAX {
                capped += 1;
                continue;
            }
            // Si coincide por columna, sólo esas columnas (desplegar todo el detalle de cientos de
            // tablas a la vez dejaba el árbol con decenas de miles de filas).
            let open = s.expanded.contains(&i);
            let det = if t.view {
                "vista".to_string()
            } else if t.rows >= 0 {
                format!("~{} filas", t.rows)
            } else {
                String::new()
            };
            rows.push(DbTreeRow { label: name.into(), detail: det.into(), depth: 0, open: open || col_hit, icon: SharedString::new(), table: true });
            tg.push(TreeT::Table(i));
            if col_hit && !open {
                for c in t.cols.iter().filter(|c| c.name.to_lowercase().contains(&filter)) {
                    let icon = if c.pk { "🔑" } else if c.fk { "↗" } else { "·" };
                    rows.push(DbTreeRow { label: c.name.as_str().into(), detail: c.ty.as_str().into(), depth: 1, open: false, icon: icon.into(), table: false });
                    tg.push(TreeT::Col(c.name.clone()));
                }
            }
            if open {
                for c in &t.cols {
                    let icon = if c.pk { "🔑" } else if c.fk { "↗" } else { "·" };
                    rows.push(DbTreeRow { label: c.name.as_str().into(), detail: c.ty.as_str().into(), depth: 1, open: false, icon: icon.into(), table: false });
                    tg.push(TreeT::Col(c.name.clone()));
                }
                for f in &t.fks {
                    rows.push(DbTreeRow {
                        label: format!("{} → {}({})", f.cols.join(","), f.ref_table, f.ref_cols.join(",")).into(),
                        detail: "clave foránea".into(),
                        depth: 1,
                        open: false,
                        icon: "↗".into(),
                        table: false,
                    });
                    tg.push(TreeT::Info);
                }
                for ix in &t.indexes {
                    rows.push(DbTreeRow { label: ix.as_str().into(), detail: "índice".into(), depth: 1, open: false, icon: "⚡".into(), table: false });
                    tg.push(TreeT::Info);
                }
            }
        }
        if capped > 0 {
            rows.push(DbTreeRow { label: format!("… y {capped} tablas más: escribe más letras en el filtro").into(), detail: SharedString::new(), depth: 0, open: false, icon: "·".into(), table: false });
            tg.push(TreeT::Info);
        }
        (rows, tg)
    });
    ST.with(|s| s.borrow_mut().tree_targets = targets);
    if let Some(m) = update_model(g(ui).get_tree(), rows) {
        g(ui).set_tree(m);
    }
}

fn tree_click(ui: &MainWindow, i: usize, double: bool) {
    let Some(t) = ST.with(|s| s.borrow().tree_targets.get(i).cloned()) else { return };
    match t {
        TreeT::Db(name) => {
            if !double {
                ST.with(|s| {
                    let mut s = s.borrow_mut();
                    if !s.open_dbs.remove(&name) {
                        s.open_dbs.insert(name);
                    }
                });
                show_tree(ui);
            }
        }
        TreeT::Table(ti) => {
            if double {
                open_table(ui, ti);
            } else {
                ST.with(|s| {
                    let mut s = s.borrow_mut();
                    if !s.expanded.remove(&ti) {
                        s.expanded.insert(ti);
                    }
                });
                show_tree(ui);
            }
        }
        TreeT::Col(name) if double => {
            let d = g(ui);
            let mut inp = d.get_input().to_string();
            if !inp.is_empty() && !inp.ends_with(' ') {
                inp.push(' ');
            }
            inp.push_str(&name);
            d.set_input(inp.into());
        }
        TreeT::Key(k, ty) => {
            if double {
                let cmd = match ty.as_str() {
                    "hash" => "HGETALL",
                    "list" => "LRANGE",
                    "set" => "SMEMBERS",
                    "zset" => "ZRANGE",
                    "stream" => "XRANGE",
                    _ => "GET",
                };
                let extra = match ty.as_str() {
                    "list" | "zset" => " 0 -1",
                    "stream" => " - + COUNT 20",
                    _ => "",
                };
                g(ui).set_input(format!("{cmd} {}{extra}", redis_quote(&k)).into());
                show(ui, "consola");
            } else {
                open_key(ui, k);
            }
        }
        _ => {}
    }
}

fn redis_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| !c.is_whitespace() && c != '"' && c != '\'') {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

// ---------------------------------------------------------------- datos (tabla editable)

fn open_table(ui: &MainWindow, ti: usize) {
    if !may_discard(ui) {
        return show(ui, "datos");
    }
    let cols = ST.with(|s| s.borrow().tables.get(ti).map(|t| t.cols.clone())).unwrap_or_default();
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.grid = Grid { table: Some(ti), cols, ..Default::default() };
    });
    g(ui).set_where_text(SharedString::new());
    show(ui, "datos");
    load_rows(ui);
}

fn open_key(ui: &MainWindow, key: String) {
    ST.with(|s| s.borrow_mut().grid = Grid { key: Some(key), ..Default::default() });
    show(ui, "datos");
    load_rows(ui);
}

fn load_rows(ui: &MainWindow) {
    let (Some(rpc), Some(sid)) = (rpc(), sid()) else { return };
    let p = ST.with(|s| {
        let s = s.borrow();
        let gr = &s.grid;
        if let Some(k) = &gr.key {
            return Some(json!({ "sid": sid, "key": k, "offset": gr.offset, "limit": PAGE }));
        }
        let t = s.tables.get(gr.table?)?;
        // Sin orden elegido: por la clave primaria (si no, las filas editadas «saltan» al final).
        let (order, desc) = gr
            .order
            .and_then(|(c, d)| gr.cols.get(c).map(|x| (x.name.clone(), d)))
            .or_else(|| gr.cols.iter().find(|c| c.pk).map(|c| (c.name.clone(), false)))
            .unwrap_or_default();
        Some(json!({ "sid": sid, "schema": t.schema, "table": t.name, "offset": gr.offset, "limit": PAGE, "order": order, "desc": desc,
                     "where": g(ui).get_where_text().to_string() }))
    });
    if let Some(p) = p {
        if !g(ui).get_grid_msg().starts_with('✓') {
            g(ui).set_grid_msg("Cargando…".into());
        }
        g(ui).set_grid_bad(false);
        g(ui).set_loading_grid(true);
        rpc.call("db.rows", p);
    }
}

fn cells_of(v: &Value) -> Vec<Option<String>> {
    v.as_array().into_iter().flatten().map(|c| c.as_str().map(String::from)).collect()
}

fn col_widths(cols: &[TCol], rows: &[Vec<Option<String>>]) -> (Vec<DbCol>, f32) {
    let mut x = 0.0;
    let mut out = Vec::new();
    for (j, c) in cols.iter().enumerate() {
        let mut n = c.name.chars().count() + if c.pk { 3 } else { 0 } + 2;
        for r in rows.iter().take(100) {
            if let Some(Some(v)) = r.get(j) {
                n = n.max(v.chars().take(60).count());
            }
        }
        let w = (n as f32 * 7.4 + 16.0).clamp(60.0, 360.0);
        out.push(DbCol { name: c.name.as_str().into(), ty: c.ty.as_str().into(), pk: c.pk, x: x as _, w: w as _, sorted: 0 });
        x += w;
    }
    (out, x)
}

thread_local! {
    /// Todas las filas de Datos y de Resultados; a la tabla sólo va la ventana visible.
    static FULL_ROWS: RefCell<Vec<DbGridRow>> = const { RefCell::new(Vec::new()) };
    static FULL_RROWS: RefCell<Vec<DbGridRow>> = const { RefCell::new(Vec::new()) };
}

/// Filas que se crean a la vez en la tabla (las visibles y un margen para desplazar sin huecos).
const WINDOW_ROWS: usize = 120;
/// Lo que se dibuja de cada celda (el valor entero se edita y se copia aparte).
const CELL_SHOWN: usize = 300;

pub fn shown_text(v: &str) -> String {
    let one = v.replace('\n', "⏎");
    if one.chars().count() <= CELL_SHOWN {
        return one;
    }
    let mut s: String = one.chars().take(CELL_SHOWN).collect();
    s.push('…');
    s
}

/// (primera, fin) de la ventana para `want` dentro de `total` filas.
pub fn window_range(want: usize, total: usize) -> (usize, usize) {
    let first = want.min(total.saturating_sub(1).max(0));
    let first = if total == 0 { 0 } else { first };
    (first, (first + WINDOW_ROWS).min(total))
}

fn publish_window(ui: &MainWindow, results: bool, want: i32) {
    let d = g(ui);
    let full = if results { &FULL_RROWS } else { &FULL_ROWS };
    let (first, total, part) = full.with(|f| {
        let f = f.borrow();
        let (a, b) = window_range(want.max(0) as usize, f.len());
        (a, f.len(), f[a..b].to_vec())
    });
    let m = ModelRc::new(VecModel::from(part));
    if results {
        d.set_rrows_first(first as i32);
        d.set_rrows_total(total as i32);
        d.set_rrows(m);
    } else {
        d.set_rows_first(first as i32);
        d.set_rows_total(total as i32);
        d.set_rows(m);
    }
}

fn show_grid(ui: &MainWindow) {
    let d = g(ui);
    let (cols, rows, w, pending, label, editable, offset, more) = ST.with(|s| {
        let s = s.borrow();
        let gr = &s.grid;
        let all: Vec<Vec<Option<String>>> = gr.rows.iter().chain(gr.new_rows.iter()).cloned().collect();
        let (mut cols, w) = col_widths(&gr.cols, &all);
        if let Some((c, desc)) = gr.order
            && let Some(x) = cols.get_mut(c)
        {
            x.sorted = if desc { 2 } else { 1 };
        }
        let mut rows = Vec::new();
        for (i, r) in gr.rows.iter().enumerate() {
            let cells = r
                .iter()
                .enumerate()
                .map(|(j, v)| {
                    let (val, changed) = match gr.edits.get(&(i, j)) {
                        Some(e) => (e.clone(), true),
                        None => (v.clone(), false),
                    };
                    DbCell { text: shown_text(&val.clone().unwrap_or_default()).into(), null: val.is_none(), changed }
                })
                .collect::<Vec<_>>();
            rows.push(DbGridRow { cells: ModelRc::new(VecModel::from(cells)), state: if gr.deleted.contains(&i) { 2 } else { 0 } });
        }
        for r in &gr.new_rows {
            let cells = r.iter().map(|v| DbCell { text: shown_text(&v.clone().unwrap_or_default()).into(), null: v.is_none(), changed: v.is_some() }).collect::<Vec<_>>();
            rows.push(DbGridRow { cells: ModelRc::new(VecModel::from(cells)), state: 1 });
        }
        let edited_rows: HashSet<usize> = gr.edits.keys().map(|k| k.0).filter(|r| !gr.deleted.contains(r)).collect();
        let pending = edited_rows.len() + gr.new_rows.len() + gr.deleted.len();
        let ro = s.cur.as_ref().is_some_and(|c| c.0.read_only);
        let (label, editable) = match (&gr.key, gr.table.and_then(|t| s.tables.get(t))) {
            (Some(k), _) => (format!("{k} (Redis · se cambia con comandos en la consola)"), false),
            (None, Some(t)) if s.cur.as_ref().is_some_and(|c| c.0.kind == "mongo") => (format!("{}.{} (MongoDB · se cambia con órdenes en la consola)", t.schema, t.name), false),
            (None, Some(t)) => {
                let pk = t.cols.iter().any(|c| c.pk);
                let l = format!("{}{}", tname(t, multi_schema(&s.tables)), if t.view { " (vista)" } else if !pk { " (sin clave primaria: sólo lectura)" } else { "" });
                (l, !ro && !t.view && pk)
            }
            _ => (String::new(), false),
        };
        (cols, rows, w, pending, label, editable, gr.offset, gr.more)
    });
    d.set_cols(ModelRc::new(VecModel::from(cols)));
    FULL_ROWS.with(|f| *f.borrow_mut() = rows);
    publish_window(ui, false, d.get_rows_first());
    d.set_grid_w(w as _);
    d.set_pending(pending as i32);
    d.set_table_label(label.into());
    d.set_editable(editable);
    d.set_offset(offset as i32);
    d.set_more(more);
    refresh_json(ui);
}

fn on_rows(ui: &MainWindow, v: &Value) {
    let d = g(ui);
    if let Some(e) = v["error"].as_str() {
        d.set_grid_msg(format!("✗ {e}").into());
        d.set_grid_bad(true);
        return;
    }
    let rows: Vec<Vec<Option<String>>> = v["rows"].as_array().into_iter().flatten().map(cells_of).collect();
    let more = v["truncated"].as_bool().unwrap_or(false);
    let mongo = cur_kind() == "mongo";
    ST.with(|s| {
        let mut s = s.borrow_mut();
        let gr = &mut s.grid;
        if gr.key.is_some() || gr.cols.is_empty() || mongo {
            // En MongoDB cada página trae sus columnas (claves de esos documentos): el orden
            // elegido sigue a su columna por el nombre.
            let sorted = gr.order.and_then(|(c, d)| gr.cols.get(c).map(|x| (x.name.clone(), d)));
            gr.cols = v["columns"].as_array().into_iter().flatten().map(|c| TCol { name: c.as_str().unwrap_or("").into(), ..Default::default() }).collect();
            if mongo && let Some((name, d)) = sorted {
                let j = match gr.cols.iter().position(|c| c.name == name) {
                    Some(j) => j,
                    None => {
                        gr.cols.push(TCol { name, ..Default::default() });
                        gr.cols.len() - 1
                    }
                };
                gr.order = Some((j, d));
            }
        }
        gr.docs = v["docs"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        gr.rows = rows;
        gr.more = more;
        gr.edits.clear();
        gr.new_rows.clear();
        gr.deleted.clear();
    });
    d.set_edit_row(-1);
    d.set_sel_row(-1);
    let n = ST.with(|s| s.borrow().grid.rows.len());
    let saved = if d.get_grid_msg().starts_with('✓') { format!("{} · ", d.get_grid_msg()) } else { String::new() };
    d.set_grid_msg(format!("{saved}{n} fila(s){} · {} ms", if more { " (hay más: ▶)" } else { "" }, v["ms"]).into());
    d.set_grid_bad(false);
    show_grid(ui);
}

fn cell_value(i: usize, j: usize) -> Option<Option<String>> {
    ST.with(|s| {
        let s = s.borrow();
        let gr = &s.grid;
        if i < gr.rows.len() {
            if gr.deleted.contains(&i) {
                return None;
            }
            Some(gr.edits.get(&(i, j)).cloned().unwrap_or_else(|| gr.rows[i].get(j).cloned().flatten()))
        } else {
            gr.new_rows.get(i - gr.rows.len()).and_then(|r| r.get(j).cloned())
        }
    })
}

fn set_cell(ui: &MainWindow, val: Option<String>) {
    let d = g(ui);
    let (i, j) = (d.get_edit_row(), d.get_edit_col());
    if i < 0 || j < 0 {
        return;
    }
    let (i, j) = (i as usize, j as usize);
    ST.with(|s| {
        let mut s = s.borrow_mut();
        let gr = &mut s.grid;
        if i < gr.rows.len() {
            let orig = gr.rows[i].get(j).cloned().flatten();
            if orig == val {
                gr.edits.remove(&(i, j));
            } else {
                gr.edits.insert((i, j), val);
            }
        } else if let Some(r) = gr.new_rows.get_mut(i - gr.rows.len()) {
            if let Some(c) = r.get_mut(j) {
                *c = val;
            }
        }
    });
    d.set_edit_row(-1);
    d.set_edit_col(-1);
    d.set_big_edit(false);
    ST.with(|s| s.borrow_mut().discard_armed = false);
    show_grid(ui);
}

/// Antes de recargar/paginar/ordenar/filtrar/cambiar de tabla: con cambios sin guardar, la
/// primera vez sólo avisa; repetir la acción los descarta.
fn may_discard(ui: &MainWindow) -> bool {
    let pending = g(ui).get_pending();
    if pending == 0 {
        return true;
    }
    if ST.with(|s| std::mem::take(&mut s.borrow_mut().discard_armed)) {
        return true;
    }
    ST.with(|s| s.borrow_mut().discard_armed = true);
    g(ui).set_grid_msg(format!("⚠ Tienes {pending} cambio(s) sin guardar. Pulsa «Guardar», o repite la acción para descartarlos.").into());
    g(ui).set_grid_bad(true);
    false
}

fn save_edits(ui: &MainWindow) {
    let (Some(rpc), Some(sid)) = (rpc(), sid()) else { return };
    let p = ST.with(|s| {
        let s = s.borrow();
        let gr = &s.grid;
        let t = s.tables.get(gr.table?)?;
        let pk: Vec<usize> = gr.cols.iter().enumerate().filter(|(_, c)| c.pk).map(|(i, _)| i).collect();
        let key = |i: usize| -> Value {
            let mut m = serde_json::Map::new();
            for &c in &pk {
                m.insert(gr.cols[c].name.clone(), gr.rows[i].get(c).cloned().flatten().map(Value::String).unwrap_or(Value::Null));
            }
            Value::Object(m)
        };
        let mut ops = Vec::new();
        for &i in &gr.deleted {
            ops.push(json!({ "op": "delete", "key": key(i) }));
        }
        let mut by_row: BTreeMap<usize, serde_json::Map<String, Value>> = BTreeMap::new();
        for ((i, j), v) in &gr.edits {
            if gr.deleted.contains(i) {
                continue;
            }
            by_row.entry(*i).or_default().insert(gr.cols[*j].name.clone(), v.clone().map(Value::String).unwrap_or(Value::Null));
        }
        for (i, vals) in by_row {
            ops.push(json!({ "op": "update", "key": key(i), "values": vals }));
        }
        for r in &gr.new_rows {
            let mut m = serde_json::Map::new();
            for (j, v) in r.iter().enumerate() {
                if let Some(v) = v {
                    m.insert(gr.cols[j].name.clone(), Value::String(v.clone()));
                }
            }
            ops.push(json!({ "op": "insert", "values": m }));
        }
        Some(json!({ "sid": sid, "schema": t.schema, "table": t.name, "ops": ops }))
    });
    if let Some(p) = p {
        g(ui).set_grid_msg("Guardando…".into());
        rpc.call("db.edit", p);
    }
}

// ---------------------------------------------------------------- ejecutar (consola y scripts)

fn start_run(ui: &MainWindow, target: Target, stmts: Vec<String>) {
    let Some(_) = sid() else {
        return match target {
            Target::Console => console_push(ui, vec!["(sin conexión: conecta una base en el panel de la izquierda)".into()]),
            Target::Script => {
                g(ui).set_rmsg("Sin conexión: conecta una base en el panel BASES DE DATOS.".into());
            }
        };
    };
    if stmts.is_empty() {
        return;
    }
    if ST.with(|s| s.borrow().run.is_some()) {
        let m = "Ya hay algo ejecutándose: espera o pulsa ■ Parar.";
        match target {
            Target::Console => console_push(ui, vec![m.into()]),
            Target::Script => g(ui).set_rmsg(m.into()),
        }
        return;
    }
    let d = g(ui);
    // Redis y MongoDB: sin BEGIN/COMMIT (cada orden va por su cuenta)
    let no_tx = matches!(cur_kind().as_str(), "redis" | "mongo");
    let tx = target == Target::Script && d.get_in_tx() && !no_tx;
    let mut queue: VecDeque<String> = stmts.into();
    if tx {
        queue.push_front("BEGIN".into());
        queue.push_back("COMMIT".into());
    }
    if target == Target::Script {
        ST.with(|s| s.borrow_mut().blocks.clear());
        d.set_block(-1);
        d.set_rcols(ModelRc::default());
        d.set_rmsg(SharedString::new());
    }
    ST.with(|s| {
        s.borrow_mut().run = Some(Run {
            target,
            queue,
            tx,
            stop_on_error: target == Target::Console || d.get_stop_on_error(),
            failed: false,
            stopping: false,
            current: None,
            confirm: None,
        })
    });
    d.set_running(true);
    next(ui, false);
}

fn title_of(stmt: &str) -> String {
    let one: String = stmt.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 70 { one.chars().take(70).collect::<String>() + "…" } else { one }
}

fn next(ui: &MainWindow, confirmed: bool) {
    let (Some(rpc), Some(sid)) = (rpc(), sid()) else { return finish(ui) };
    let step = ST.with(|s| {
        let mut s = s.borrow_mut();
        let run = s.run.as_mut()?;
        let stmt = if confirmed { run.current.clone() } else { run.queue.pop_front() };
        run.current = stmt.clone();
        Some((stmt?, run.target))
    });
    let Some((stmt, target)) = step else { return finish(ui) };
    // Metacomandos de consola (\dt, \d t, .tables, \?): se contestan con el esquema cargado.
    if let Some(lines) = meta(&stmt) {
        if target == Target::Console {
            console_push(ui, lines);
        } else {
            ST.with(|s| s.borrow_mut().blocks.push(BlockRes { title: title_of(&stmt), res: json!({ "text": lines.join("\n") }) }));
            show_blocks(ui);
        }
        return next(ui, false);
    }
    if target == Target::Script && !confirmed {
        ST.with(|s| s.borrow_mut().blocks.push(BlockRes { title: title_of(&stmt), res: json!({ "pending": true }) }));
        show_blocks(ui);
    }
    rpc.call("db.query", json!({ "sid": sid, "sql": stmt, "confirm": confirmed, "max_rows": if target == Target::Console { 200 } else { 1000 } }));
}

fn finish(ui: &MainWindow) {
    ST.with(|s| s.borrow_mut().run = None);
    g(ui).set_running(false);
    g(ui).set_confirm_text(SharedString::new());
    // Puede haber cambiado la estructura: se recarga el esquema (barato) para el linter y el árbol.
    refresh_schema();
}

fn on_query(ui: &MainWindow, v: &Value) {
    let Some((target, stmt, tx, stop, stopping)) = ST.with(|s| {
        let s = s.borrow();
        let r = s.run.as_ref()?;
        Some((r.target, r.current.clone().unwrap_or_default(), r.tx, r.stop_on_error, r.stopping))
    }) else {
        return;
    };
    if let Some(why) = v["confirm"].as_str().filter(|w| !w.is_empty()) {
        if stopping {
            return finish(ui);
        }
        let msg = format!("«{}» {why}. ¿Seguro?", title_of(&stmt));
        ST.with(|s| {
            if let Some(r) = s.borrow_mut().run.as_mut() {
                r.confirm = Some(why.to_string());
            }
        });
        g(ui).set_confirm_text(msg.into());
        if target == Target::Script {
            set_last_block(ui, json!({ "warn": format!("pide confirmación: {why}") }));
        } else {
            console_push(ui, vec![format!("⚠ {why}: confirma arriba (Ejecutar igualmente / Saltar / Parar).")]);
        }
        return;
    }
    let err = v["error"].as_str().map(String::from);
    match target {
        Target::Console => console_push(ui, format_result(v)),
        Target::Script => {
            set_last_block(ui, v.clone());
        }
    }
    if stopping {
        ST.with(|s| {
            if let Some(r) = s.borrow_mut().run.as_mut() {
                r.queue.clear();
                if tx && !stmt.eq_ignore_ascii_case("ROLLBACK") {
                    r.queue.push_back("ROLLBACK".into());
                }
                r.stopping = false;
            }
        });
        return next(ui, false);
    }
    if err.is_some() {
        ST.with(|s| {
            if let Some(r) = s.borrow_mut().run.as_mut() {
                r.failed = true;
                if stop || tx {
                    r.queue.clear();
                    if tx && !stmt.eq_ignore_ascii_case("ROLLBACK") {
                        r.queue.push_back("ROLLBACK".into());
                    }
                }
            }
        });
        if tx && target == Target::Script {
            g(ui).set_rmsg("Hubo un error dentro de la transacción: se deshace todo (ROLLBACK).".into());
        }
    }
    next(ui, false);
}

fn confirm(ui: &MainWindow, what: i32) {
    g(ui).set_confirm_text(SharedString::new());
    match what {
        0 => next(ui, true),
        1 => {
            set_last_block(ui, json!({ "warn": "saltada" }));
            next(ui, false)
        }
        _ => {
            let tx = ST.with(|s| {
                let mut s = s.borrow_mut();
                let r = s.run.as_mut()?;
                r.queue.clear();
                if r.tx {
                    r.queue.push_back("ROLLBACK".into());
                }
                Some(())
            });
            if tx.is_some() { next(ui, false) } else { finish(ui) }
        }
    }
}

fn stop(ui: &MainWindow) {
    let has = ST.with(|s| {
        let mut s = s.borrow_mut();
        match s.run.as_mut() {
            Some(r) => {
                r.stopping = true;
                r.queue.clear();
                true
            }
            None => false,
        }
    });
    if !has {
        return;
    }
    if !g(ui).get_confirm_text().is_empty() {
        return confirm(ui, 2);
    }
    if let (Some(rpc), Some(sid)) = (rpc(), sid()) {
        rpc.call("db.cancel", json!({ "sid": sid }));
    }
}

fn set_last_block(ui: &MainWindow, v: Value) {
    ST.with(|s| {
        if let Some(b) = s.borrow_mut().blocks.last_mut() {
            b.res = v;
        }
    });
    show_blocks(ui);
    // Se enseña el último que trae filas (o el último).
    let pick = ST.with(|s| {
        let s = s.borrow();
        s.blocks.iter().rposition(|b| b.res["has_rows"].as_bool() == Some(true) || b.res["error"].is_string()).unwrap_or(s.blocks.len().saturating_sub(1))
    });
    pick_block(ui, pick);
}

fn block_status(v: &Value) -> (String, i32) {
    if v["pending"].as_bool() == Some(true) {
        return ("ejecutando…".into(), 3);
    }
    if let Some(e) = v["error"].as_str() {
        return (e.to_string(), 1);
    }
    if let Some(w) = v["warn"].as_str() {
        return (w.to_string(), 2);
    }
    let ms = v["ms"].as_i64().unwrap_or(0);
    if let Some(t) = v["summary"].as_str() {
        return (t.to_string(), 0);
    }
    if v["has_rows"].as_bool() == Some(true) {
        let n = v["rows"].as_array().map(|r| r.len()).unwrap_or(0);
        return (format!("{n}{} fila(s) · {ms} ms", if v["truncated"].as_bool() == Some(true) { "+" } else { "" }), 0);
    }
    if let Some(t) = v["summary"].as_str() {
        return (t.to_string(), 0);
    }
    if let Some(t) = v["text"].as_str() {
        return (t.lines().next().unwrap_or("").to_string(), 0);
    }
    (format!("{} fila(s) afectada(s) · {ms} ms", v["affected"].as_i64().unwrap_or(0)), 0)
}

fn show_blocks(ui: &MainWindow) {
    let rows: Vec<DbBlock> = ST.with(|s| {
        s.borrow()
            .blocks
            .iter()
            .map(|b| {
                let (st, state) = block_status(&b.res);
                DbBlock { title: b.title.as_str().into(), status: st.into(), state }
            })
            .collect()
    });
    if let Some(m) = update_model(g(ui).get_blocks(), rows) {
        g(ui).set_blocks(m);
    }
}

fn pick_block(ui: &MainWindow, i: usize) {
    let d = g(ui);
    let Some(v) = ST.with(|s| s.borrow().blocks.get(i).map(|b| b.res.clone())) else { return };
    d.set_block(i as i32);
    let cols: Vec<TCol> = v["columns"].as_array().into_iter().flatten().map(|c| TCol { name: c.as_str().unwrap_or("").into(), ..Default::default() }).collect();
    let rows: Vec<Vec<Option<String>>> = v["rows"].as_array().into_iter().flatten().map(cells_of).collect();
    if v["has_rows"].as_bool() == Some(true) && !cols.is_empty() {
        let (dcols, w) = col_widths(&cols, &rows);
        let grid: Vec<DbGridRow> = rows
            .iter()
            .map(|r| DbGridRow {
                cells: ModelRc::new(VecModel::from(
                    r.iter().map(|c| DbCell { text: shown_text(&c.clone().unwrap_or_default()).into(), null: c.is_none(), changed: false }).collect::<Vec<_>>(),
                )),
                state: 0,
            })
            .collect();
        d.set_rcols(ModelRc::new(VecModel::from(dcols)));
        FULL_RROWS.with(|f| *f.borrow_mut() = grid);
        publish_window(ui, true, 0);
        d.set_rgrid_w(w as _);
        let (st, _) = block_status(&v);
        d.set_rmsg(st.into());
    } else {
        d.set_rcols(ModelRc::default());
        FULL_RROWS.with(|f| f.borrow_mut().clear());
        publish_window(ui, true, 0);
        let text = v["text"].as_str().map(String::from).unwrap_or_else(|| block_status(&v).0);
        d.set_rmsg(text.into());
    }
    refresh_json(ui);
}

/// Resultado como texto de consola (tabla al estilo psql).
fn format_result(v: &Value) -> Vec<String> {
    let ms = v["ms"].as_i64().unwrap_or(0);
    if let Some(e) = v["error"].as_str() {
        // pgx ya empieza con "ERROR: …": no repetirlo.
        let e = e.strip_prefix("ERROR: ").unwrap_or(e);
        return vec![format!("ERROR: {e}"), String::new()];
    }
    if v["has_rows"].as_bool() != Some(true) {
        if let Some(t) = v["text"].as_str() {
            let mut l: Vec<String> = t.lines().map(String::from).collect();
            l.push(String::new());
            return l;
        }
        return vec![format!("OK · {} fila(s) afectada(s) · {ms} ms", v["affected"].as_i64().unwrap_or(0)), String::new()];
    }
    let cols: Vec<String> = v["columns"].as_array().into_iter().flatten().map(|c| c.as_str().unwrap_or("").to_string()).collect();
    let rows: Vec<Vec<String>> = v["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| cells_of(r).into_iter().map(|c| c.unwrap_or_else(|| "NULL".into()).replace('\n', "⏎")).collect())
        .collect();
    let mut w: Vec<usize> = cols.iter().map(|c| c.chars().count()).collect();
    for r in rows.iter().take(100) {
        for (j, c) in r.iter().enumerate() {
            if let Some(x) = w.get_mut(j) {
                *x = (*x).max(c.chars().count()).min(40);
            }
        }
    }
    let cell = |s: &str, n: usize| {
        let s: String = if s.chars().count() > n { s.chars().take(n.saturating_sub(1)).collect::<String>() + "…" } else { s.to_string() };
        format!("{s}{}", " ".repeat(n.saturating_sub(s.chars().count())))
    };
    let mut out = vec![
        cols.iter().enumerate().map(|(j, c)| cell(c, w[j])).collect::<Vec<_>>().join(" │ "),
        w.iter().map(|n| "─".repeat(*n)).collect::<Vec<_>>().join("─┼─"),
    ];
    for r in rows.iter().take(100) {
        out.push(r.iter().enumerate().map(|(j, c)| cell(c, w.get(j).copied().unwrap_or(10))).collect::<Vec<_>>().join(" │ "));
    }
    let more = if rows.len() > 100 || v["truncated"].as_bool() == Some(true) { " (hay más: ejecútalo desde un script para verlas todas)" } else { "" };
    out.push(format!("({} fila(s){more} · {ms} ms)", rows.len().min(100)));
    out.push(String::new());
    out
}

fn console_push(ui: &MainWindow, lines: Vec<String>) {
    let all = ST.with(|s| {
        let mut s = s.borrow_mut();
        s.console.extend(lines);
        let n = s.console.len();
        if n > 3000 {
            s.console.drain(..n - 3000);
        }
        s.console.clone()
    });
    let v: Vec<SharedString> = all.iter().map(|l| l.as_str().into()).collect();
    g(ui).set_console(ModelRc::new(VecModel::from(v)));
}

fn exec_console(ui: &MainWindow) {
    let d = g(ui);
    let text = d.get_input().trim().to_string();
    if text.is_empty() {
        return;
    }
    d.set_input(SharedString::new());
    ST.with(|s| {
        let mut s = s.borrow_mut();
        if s.history.last() != Some(&text) {
            s.history.push(text.clone());
        }
        s.hist_pos = s.history.len();
    });
    let kind = cur_kind();
    let prompt = match kind.as_str() {
        "redis" => "redis>",
        "mongo" => "mongo>",
        "mysql" => "mysql>",
        "sqlite" => "sqlite>",
        _ => "sql>",
    };
    console_push(ui, vec![format!("{prompt} {text}")]);
    let dl = Dialect::from_kind(&kind);
    let stmts: Vec<String> = if meta(&text).is_some() {
        vec![text.clone()]
    } else {
        sqlassist::statements(&text, dl).into_iter().map(|(a, b)| text[a..b].to_string()).collect()
    };
    start_run(ui, Target::Console, stmts);
}

fn meta(stmt: &str) -> Option<Vec<String>> {
    let t = stmt.trim();
    let low = t.to_lowercase();
    let kind = cur_kind();
    if kind == "redis" {
        return None;
    }
    if kind == "mongo" {
        if low != "\\?" && low != "help" {
            return None;
        }
        return Some(vec![
            "Ayuda de la consola (MongoDB):".into(),
            "  show dbs · show collections · use <base>".into(),
            "  db.coleccion.find({filtro}, {proyección}).sort({campo: 1}).skip(n).limit(n)".into(),
            "  db.coleccion.findOne({…}) · countDocuments({…}) · distinct(\"campo\") · aggregate([…])".into(),
            "  db.coleccion.insertOne({…}) · updateMany({filtro}, {$set: {…}}) · deleteOne({…})".into(),
            "  {\"ping\": 1}  comando de base de datos tal cual (db.runCommand / db.adminCommand)".into(),
            "  ObjectId(\"…\"), ISODate(\"2026-01-31\"), NumberLong(…) y /regex/i valen en los filtros".into(),
            "  Las escrituras piden confirmación. ↑ / ↓ historial. Guía: pestaña «Guía de comandos».".into(),
            String::new(),
        ]);
    }
    let (tables, multi) = ST.with(|s| {
        let s = s.borrow();
        (s.tables.clone(), multi_schema(&s.tables))
    });
    if low == "\\?" || low == "help" || low == ".help" {
        return Some(vec![
            "Ayuda de la consola:".into(),
            "  \\dt  .tables          lista las tablas".into(),
            "  \\d tabla  .schema t   columnas, claves e índices de una tabla".into(),
            "  ↑ / ↓                 historial".into(),
            "  Cualquier otra cosa se manda al servidor (puedes poner varias sentencias separadas por ;).".into(),
            "  Lo peligroso (DROP, TRUNCATE, UPDATE/DELETE sin WHERE) pide confirmación.".into(),
            "  Guía completa de comandos: pestaña «Guía de comandos».".into(),
            String::new(),
        ]);
    }
    if low == "\\dt" || low == ".tables" || low == "\\d" {
        let mut l: Vec<String> = tables.iter().map(|t| format!("  {}{}", tname(t, multi), if t.view { "  (vista)" } else { "" })).collect();
        if l.is_empty() {
            l.push("  (no hay tablas)".into());
        }
        l.push(String::new());
        return Some(l);
    }
    let name = low.strip_prefix("\\d ").or_else(|| low.strip_prefix(".schema ")).or_else(|| low.strip_prefix("\\d+ "))?.trim().trim_matches('"').to_string();
    let t = tables.iter().find(|t| t.name.eq_ignore_ascii_case(&name) || format!("{}.{}", t.schema, t.name).eq_ignore_ascii_case(&name));
    let Some(t) = t else { return Some(vec![format!("No hay ninguna tabla «{name}»."), String::new()]) };
    let mut l = vec![format!("{}{}", tname(t, multi), if t.view { " (vista)" } else { "" })];
    let w = t.cols.iter().map(|c| c.name.chars().count()).max().unwrap_or(4);
    for c in &t.cols {
        l.push(format!("  {}{} {}{}", c.name, " ".repeat(w - c.name.chars().count()), c.ty, if c.pk { "  🔑 clave primaria" } else if c.fk { "  ↗" } else { "" }));
    }
    for f in &t.fks {
        l.push(format!("  ↗ {} → {}({})", f.cols.join(", "), f.ref_table, f.ref_cols.join(", ")));
    }
    for i in &t.indexes {
        l.push(format!("  ⚡ {i}"));
    }
    l.push(String::new());
    Some(l)
}

/// Ctrl+Intro / Ctrl+Mayús+Intro en un .sql/.redis del editor.
/// Las sentencias del editor: la selección, todo el script o la del cursor.
fn editor_stmts(ui: &MainWindow, all: bool) -> Option<Vec<String>> {
    let path = ED.with(|e| e.borrow().path.clone());
    if !sqlassist::handles(&path) {
        ui.set_status_text("Ctrl+Intro ejecuta: abre un archivo .sql, .redis o .mongodb.".into());
        return None;
    }
    let text = ED.with(|e| e.borrow().text.clone());
    let d = sqlassist::dialect_for(&path);
    let (a, c) = crate::selection_doc(ui);
    let (a, c) = (a.min(c), a.max(c));
    Some(if a != c {
        let sel = &text[a..c];
        sqlassist::statements(sel, d).into_iter().map(|(x, y)| sel[x..y].to_string()).collect()
    } else if all {
        sqlassist::statements(&text, d).into_iter().map(|(x, y)| text[x..y].to_string()).collect()
    } else {
        sqlassist::statement_at(&text, d, crate::caret_doc(ui)).map(|(x, y)| vec![text[x..y].to_string()]).unwrap_or_default()
    })
}

/// «⚡ Explain»: el plan y el coste de la sentencia del cursor, sin ejecutarla.
pub fn explain_editor(ui: &MainWindow) {
    let Some(stmts) = editor_stmts(ui, false) else { return };
    let d = g(ui);
    show(ui, "resultados");
    let Some(stmt) = stmts.into_iter().next() else {
        d.set_rmsg("Pon el cursor en una sentencia (o selecciónala) para ver su coste.".into());
        return;
    };
    if d.get_running() {
        d.set_rmsg("Espera a que termine lo que se está ejecutando.".into());
        return;
    }
    let (Some(sid), Some(rpc)) = (sid(), rpc()) else {
        d.set_rmsg("Conéctate primero a una base de datos.".into());
        return;
    };
    ST.with(|s| s.borrow_mut().blocks.push(BlockRes { title: format!("EXPLAIN · {}", title_of(&stmt)), res: json!({ "pending": true }) }));
    show_blocks(ui);
    rpc.call("db.explain", json!({ "sid": sid, "sql": stmt }));
}

/// Documentos de MongoDB (cada uno ya en JSON sangrado) como una lista JSON.
fn docs_json(docs: &[String]) -> String {
    if docs.is_empty() {
        return "[]".into();
    }
    let body: Vec<String> = docs.iter().map(|d| d.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n")).collect();
    format!("[\n{}\n]", body.join(",\n"))
}

/// JSON con las columnas en su orden; NULL → null y los números sencillos como números.
fn rows_json(cols: &[String], rows: &[Vec<Option<String>>]) -> String {
    fn val(v: &Option<String>) -> String {
        match v {
            None => "null".into(),
            Some(s) => {
                let simple = {
                    let t = s.strip_prefix('-').unwrap_or(s);
                    let (int, frac) = t.split_once('.').unwrap_or((t, ""));
                    !int.is_empty()
                        && int.len() <= 15
                        && int.bytes().all(|b| b.is_ascii_digit())
                        && (int == "0" || !int.starts_with('0'))
                        && (frac.is_empty() && !t.ends_with('.') || frac.bytes().all(|b| b.is_ascii_digit()) && !frac.is_empty())
                };
                if simple { s.clone() } else { serde_json::to_string(s).unwrap_or_default() }
            }
        }
    }
    if rows.is_empty() {
        return "[]".into();
    }
    let mut out = String::from("[
");
    for (i, r) in rows.iter().enumerate() {
        out.push_str("  {");
        for (j, c) in cols.iter().enumerate() {
            let k = serde_json::to_string(c).unwrap_or_default();
            out.push_str(&format!("{}
    {k}: {}", if j > 0 { "," } else { "" }, val(r.get(j).unwrap_or(&None))));
        }
        out.push_str(if i + 1 < rows.len() { "
  },
" } else { "
  }
" });
    }
    out.push(']');
    out
}

/// Rehace el texto JSON de lo que está a la vista (sólo si se está mirando como JSON).
fn refresh_json(ui: &MainWindow) {
    let d = g(ui);
    if d.get_json_view() {
        // MongoDB: los documentos enteros, tal cual (con sus subdocumentos y tipos)
        let docs = ST.with(|s| s.borrow().grid.docs.clone());
        if !docs.is_empty() {
            // La vista JSON (ui/jsonview.slint) lo trocea ella sola al cambiar json-text.
            d.set_json_text(docs_json(&docs).into());
        }
    }
    if d.get_json_view() && ST.with(|s| s.borrow().grid.docs.is_empty()) {
        let (cols, rows) = ST.with(|s| {
            let s = s.borrow();
            let gr = &s.grid;
            let cols: Vec<String> = gr.cols.iter().map(|c| c.name.clone()).collect();
            let rows: Vec<Vec<Option<String>>> = gr
                .rows
                .iter()
                .enumerate()
                .filter(|(i, _)| !gr.deleted.contains(i))
                .map(|(i, r)| r.iter().enumerate().map(|(j, v)| gr.edits.get(&(i, j)).cloned().unwrap_or_else(|| v.clone())).collect())
                .chain(gr.new_rows.iter().cloned())
                .collect();
            (cols, rows)
        });
        d.set_json_text(rows_json(&cols, &rows).into());
    }
    if d.get_rjson_view() {
        let i = d.get_block().max(0) as usize;
        let v = ST.with(|s| s.borrow().blocks.get(i).map(|b| b.res.clone())).unwrap_or_default();
        let cols: Vec<String> = v["columns"].as_array().into_iter().flatten().map(|c| c.as_str().unwrap_or("").to_string()).collect();
        let rows: Vec<Vec<Option<String>>> = v["rows"].as_array().into_iter().flatten().map(cells_of).collect();
        let docs: Vec<String> = v["docs"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        let j = if docs.is_empty() { rows_json(&cols, &rows) } else { docs_json(&docs) };
        d.set_rjson_text(j.into());
    }
}

pub fn run_editor(ui: &MainWindow, all: bool) {
    let path = ED.with(|e| e.borrow().path.clone());
    if !sqlassist::handles(&path) {
        ui.set_status_text("Ctrl+Intro ejecuta: abre un archivo .sql, .redis o .mongodb.".into());
        return;
    }
    let text = ED.with(|e| e.borrow().text.clone());
    let d = sqlassist::dialect_for(&path);
    let (a, c) = crate::selection_doc(ui);
    let (a, c) = (a.min(c), a.max(c));
    let stmts: Vec<String> = if a != c {
        let sel = &text[a..c];
        sqlassist::statements(sel, d).into_iter().map(|(x, y)| sel[x..y].to_string()).collect()
    } else if all {
        sqlassist::statements(&text, d).into_iter().map(|(x, y)| text[x..y].to_string()).collect()
    } else {
        sqlassist::statement_at(&text, d, crate::caret_doc(ui)).map(|(x, y)| vec![text[x..y].to_string()]).unwrap_or_default()
    };
    SCRIPT.with(|s| *s.borrow_mut() = path.clone());
    show(ui, "resultados");
    refresh_scripts(ui);
    start_run(ui, Target::Script, stmts);
}

thread_local! {
    /// Script elegido en «Resultados» (ruta del proyecto).
    static SCRIPT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// La lista de scripts (.sql/.redis del proyecto) y cuál está elegido: el que se eligió, o si no
/// el abierto en el editor, o el primero.
fn pick_scripts(files: Vec<String>, chosen: &str, editing: &str) -> (Vec<String>, i32) {
    let mut list: Vec<String> = files.into_iter().filter(|p| sqlassist::handles(p)).collect();
    if sqlassist::handles(editing) && !list.iter().any(|p| p == editing) {
        list.push(editing.to_string());
    }
    list.sort();
    let at = |p: &str| list.iter().position(|x| x == p);
    let i = at(chosen).or_else(|| at(editing)).map_or(if list.is_empty() { -1 } else { 0 }, |i| i as i32);
    (list, i)
}

fn refresh_scripts(ui: &MainWindow) {
    let editing = ED.with(|e| e.borrow().path.clone());
    let chosen = SCRIPT.with(|s| s.borrow().clone());
    let (list, i) = pick_scripts(crate::project_files(), &chosen, &editing);
    SCRIPT.with(|s| *s.borrow_mut() = if i >= 0 { list[i as usize].clone() } else { String::new() });
    let d = g(ui);
    let model: Vec<SharedString> = list.iter().map(|p| p.as_str().into()).collect();
    d.set_scripts(ModelRc::new(VecModel::from(model)));
    d.set_script_index(i);
}

/// «▶▶ Ejecutar script»: todas las sentencias del script elegido (el texto del editor si está
/// abierto, aunque no se haya guardado).
fn run_script(ui: &MainWindow) {
    refresh_scripts(ui);
    let path = SCRIPT.with(|s| s.borrow().clone());
    let d = g(ui);
    if path.is_empty() {
        d.set_rmsg("No hay scripts (.sql, .redis, .mongodb) en el proyecto: crea uno con «Script».".into());
        return;
    }
    let text = match crate::open_text(&path) {
        Some(t) => t,
        None => {
            let folder = ui.get_project_folder().to_string();
            if folder.is_empty() || ui.get_joined() {
                d.set_rmsg(format!("Abre «{path}» («Abrir») para ejecutarlo.").into());
                return;
            }
            match std::fs::read_to_string(std::path::Path::new(&folder).join(&path)) {
                Ok(t) => t,
                Err(e) => {
                    d.set_rmsg(format!("No se pudo leer «{path}»: {e}").into());
                    return;
                }
            }
        }
    };
    let dl = sqlassist::dialect_for(&path);
    let stmts: Vec<String> = sqlassist::statements(&text, dl).into_iter().map(|(x, y)| text[x..y].to_string()).collect();
    if stmts.is_empty() {
        d.set_rmsg(format!("«{path}» no tiene sentencias.").into());
        return;
    }
    show(ui, "resultados");
    start_run(ui, Target::Script, stmts);
}

fn insert_in_editor(ui: &MainWindow, snippet: &str) -> bool {
    let Some(rpc) = rpc() else { return false };
    let path = ED.with(|e| e.borrow().path.clone());
    if path.is_empty() || !ED.with(|e| e.borrow().write) {
        return false;
    }
    let caret = crate::caret_doc(ui);
    let (doc, at) = ED.with(|e| {
        let ed = e.borrow();
        let mut t = ed.text.clone();
        let caret = caret.min(t.len());
        let pre = if caret > 0 && !t[..caret].ends_with('\n') { "\n" } else { "" };
        let ins = format!("{pre}{snippet}\n");
        t.insert_str(caret, &ins);
        (t, caret + ins.len())
    });
    let view = editor::render(&doc);
    crate::local_edit(ui, &rpc, &view);
    let vc = ED.with(|e| editor::doc_to_view(&e.borrow().text, at));
    crate::vista::set_cursor(ui, vc);
    true
}

// ---------------------------------------------------------------- diagrama

const BOX_LINE: f32 = 17.0;
const MAX_LINES: usize = 14;

fn box_size(t: &TTable) -> (f32, f32) {
    let longest = t.cols.iter().map(|c| c.name.chars().count() + c.ty.chars().count().min(18) + 4).max().unwrap_or(10).max(t.name.chars().count() + 4);
    let w = (longest as f32 * 6.8 + 24.0).clamp(150.0, 300.0);
    let lines = t.cols.len().min(MAX_LINES) + usize::from(t.cols.len() > MAX_LINES);
    (w, 26.0 + lines as f32 * BOX_LINE + 6.0)
}

fn layout_diagram(ui: &MainWindow, force: bool) {
    ST.with(|s| {
        let mut s = s.borrow_mut();
        let n = s.tables.len();
        if force {
            s.pos.clear();
        }
        // Nivel: las tablas a las que apuntan otras, a la izquierda.
        let idx: HashMap<String, usize> = s.tables.iter().enumerate().map(|(i, t)| (t.name.to_lowercase(), i)).collect();
        let mut level = vec![0usize; n];
        for _ in 0..n.min(30) {
            let mut changed = false;
            for i in 0..n {
                for f in &s.tables[i].fks {
                    if let Some(&j) = idx.get(&f.ref_table.to_lowercase())
                        && j != i
                        && level[i] < level[j] + 1
                        && level[j] < 20
                    {
                        level[i] = level[j] + 1;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let mut col_y: HashMap<usize, f32> = HashMap::new();
        let mut col_x: Vec<f32> = Vec::new();
        let maxl = level.iter().copied().max().unwrap_or(0);
        let mut x = 30.0;
        for l in 0..=maxl {
            col_x.push(x);
            let w = (0..n).filter(|i| level[*i] == l).map(|i| box_size(&s.tables[i]).0).fold(150.0, f32::max);
            x += w + 90.0;
        }
        // Columnas muy altas se parten en varias.
        let mut extra_x = x;
        for i in 0..n {
            let key = s.tables[i].name.clone();
            if s.pos.contains_key(&key) {
                continue;
            }
            let (w, h) = box_size(&s.tables[i]);
            let l = level[i];
            let y = col_y.entry(l).or_insert(30.0);
            let (px, py) = if *y + h > 1600.0 {
                let p = (extra_x, 30.0);
                extra_x += w + 60.0;
                *y = 30.0 + h + 30.0;
                col_x[l] = p.0;
                p
            } else {
                let p = (col_x[l], *y);
                *y += h + 30.0;
                p
            };
            s.pos.insert(key, (px, py));
        }
    });
    show_diagram(ui);
}

fn show_diagram(ui: &MainWindow) {
    let (boxes, edges, cw, ch) = ST.with(|s| {
        let s = s.borrow();
        let mut boxes = Vec::new();
        let mut geo: HashMap<String, (f32, f32, f32, f32)> = HashMap::new();
        let (mut cw, mut ch) = (400f32, 300f32);
        for t in &s.tables {
            let (x, y) = s.pos.get(&t.name).copied().unwrap_or((30.0, 30.0));
            let (w, h) = box_size(t);
            geo.insert(t.name.to_lowercase(), (x, y, w, h));
            cw = cw.max(x + w + 40.0);
            ch = ch.max(y + h + 40.0);
            let mut lines: Vec<SharedString> = t
                .cols
                .iter()
                .take(MAX_LINES)
                .map(|c| format!("{}{}  {}", if c.pk { "🔑 " } else if c.fk { "↗ " } else { "   " }, c.name, c.ty).into())
                .collect();
            if t.cols.len() > MAX_LINES {
                lines.push(format!("   … {} más", t.cols.len() - MAX_LINES).into());
            }
            boxes.push(DbBox { name: t.name.as_str().into(), x: x as _, y: y as _, w: w as _, h: h as _, lines: ModelRc::new(VecModel::from(lines)), view: t.view });
        }
        let row_y = |t: &TTable, col: &str, y: f32| {
            let k = t.cols.iter().position(|c| c.name.eq_ignore_ascii_case(col)).filter(|k| *k < MAX_LINES);
            match k {
                Some(k) => y + 24.0 + k as f32 * BOX_LINE + BOX_LINE / 2.0,
                None => y + 11.0,
            }
        };
        let mut e = String::from("M 0 0");
        let by_name: HashMap<String, &TTable> = s.tables.iter().map(|t| (t.name.to_lowercase(), t)).collect();
        for t in &s.tables {
            let Some(&(ax, ay, aw, _)) = geo.get(&t.name.to_lowercase()) else { continue };
            for f in &t.fks {
                let Some(&(bx, by, bw, _)) = geo.get(&f.ref_table.to_lowercase()) else { continue };
                let Some(rt) = by_name.get(&f.ref_table.to_lowercase()) else { continue };
                let y1 = row_y(t, f.cols.first().map(|s| s.as_str()).unwrap_or(""), ay);
                let y2 = row_y(rt, f.ref_cols.first().map(|s| s.as_str()).unwrap_or(""), by);
                if std::ptr::eq(*rt, t) {
                    // a sí misma: un lazo por la derecha
                    let x = ax + aw;
                    e += &format!(" M {x} {y1} C {} {y1} {} {y2} {x} {y2}", x + 40.0, x + 40.0);
                    e += &format!(" M {x} {y2} L {} {} M {x} {y2} L {} {}", x + 7.0, y2 - 4.0, x + 7.0, y2 + 4.0);
                    continue;
                }
                let (x1, x2, dir) = if bx >= ax + aw { (ax + aw, bx, 1.0) } else if bx + bw <= ax { (ax, bx + bw, -1.0) } else { (ax + aw, bx + bw, 1.0) };
                let bend = ((x2 - x1).abs() / 2.0).max(40.0);
                let (c1, c2) = if bx >= ax + aw || bx + bw <= ax { (x1 + dir * bend, x2 - dir * bend) } else { (x1 + 50.0, x2 + 50.0) };
                e += &format!(" M {x1} {y1} C {c1} {y1} {c2} {y2} {x2} {y2}");
                let ah = if c2 > x2 { 7.0 } else { -7.0 };
                e += &format!(" M {x2} {y2} L {} {} M {x2} {y2} L {} {}", x2 + ah, y2 - 4.0, x2 + ah, y2 + 4.0);
            }
        }
        (boxes, e, cw, ch)
    });
    let d = g(ui);
    d.set_boxes(ModelRc::new(VecModel::from(boxes)));
    d.set_edges(edges.into());
    d.set_canvas_w(cw as _);
    d.set_canvas_h(ch as _);
}

// ---------------------------------------------------------------- guía

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' => 'a',
            'é' | 'è' | 'ë' => 'e',
            'í' | 'ì' | 'ï' => 'i',
            'ó' | 'ò' | 'ö' => 'o',
            'ú' | 'ù' | 'ü' => 'u',
            c => c,
        })
        .collect()
}

fn guide_dialect(ui: &MainWindow) -> Dialect {
    let k = cur_kind();
    if !k.is_empty() {
        return Dialect::from_kind(&k);
    }
    let path = ED.with(|e| e.borrow().path.clone());
    if sqlassist::handles(&path) {
        return sqlassist::dialect_for(&path);
    }
    let _ = ui;
    Dialect::Postgres
}

fn guide_filter(ui: &MainWindow) {
    let d = g(ui);
    let dl = guide_dialect(ui);
    let gd = sqlassist::guide();
    let mut groups: Vec<SharedString> = vec!["Todos los grupos".into()];
    let gs = match dl {
        Dialect::Redis => &gd.groups_redis,
        Dialect::Mongo => &gd.groups_mongo,
        _ => &gd.groups_sql,
    };
    let cards = sqlassist::cards(dl);
    groups.extend(gs.iter().filter(|g| cards.iter().any(|c| &c.group == *g)).map(|g| g.as_str().into()));
    if !groups.iter().any(|x| *x == d.get_group()) {
        d.set_group("Todos los grupos".into());
    }
    d.set_groups(ModelRc::new(VecModel::from(groups)));
    let group = d.get_group().to_string();
    let q = norm(d.get_query().trim());
    let idx: Vec<usize> = cards
        .iter()
        .enumerate()
        .filter(|(_, c)| group == "Todos los grupos" || c.group == group)
        .filter(|(_, c)| q.is_empty() || q.split_whitespace().all(|w| norm(&format!("{} {} {} {} {}", c.name, c.syntax, c.desc, c.group, c.example)).contains(w)))
        .map(|(i, _)| i)
        .take(500)
        .collect();
    let rows: Vec<DbCard> = idx
        .iter()
        .map(|&i| {
            let c = &cards[i];
            DbCard {
                name: c.name.as_str().into(),
                group: c.group.as_str().into(),
                syntax: c.syntax.as_str().into(),
                desc: c.desc.as_str().into(),
                example: c.example.as_str().into(),
                caution: c.caution.as_str().into(),
            }
        })
        .collect();
    d.set_card(-1);
    d.set_cards(ModelRc::new(VecModel::from(rows)));
    d.set_guide_dialect(
        match dl {
            Dialect::Postgres => "PostgreSQL",
            Dialect::MySql => "MySQL",
            Dialect::Sqlite => "SQLite",
            Dialect::Redis => "Redis",
            Dialect::Mongo => "MongoDB",
        }
        .into(),
    );
    ST.with(|s| s.borrow_mut().guide_idx = idx);
}

// ---------------------------------------------------------------- RPC

pub fn on_result(ui: &MainWindow, method: &str, params: &Value, res: &Value) -> bool {
    let d = g(ui);
    match method {
        "db.open" => {
            d.set_busy(false);
            let Some(c) = ST.with(|s| s.borrow_mut().connecting.take()) else { return true };
            let sid = res["sid"].as_str().unwrap_or("").to_string();
            d.set_cur(c.id.as_str().into());
            d.set_cur_label(c.name.as_str().into());
            d.set_cur_kind(c.kind.as_str().into());
            d.set_read_only(c.read_only);
            say(ui, format!("Conectado a {}.", label(&c)), false);
            d.set_loading_side(
                format!("Leyendo el esquema de {}: tablas, columnas, claves e índices… (con muchas tablas tarda; puedes seguir trabajando)", if c.database.is_empty() { c.name.as_str() } else { c.database.as_str() }).into(),
            );
            ST.with(|s| s.borrow_mut().cur = Some((c, sid)));
            show_conns(ui);
            refresh_schema();
            console_push(ui, vec![format!("— conectado: {} —", d.get_cur_label()), String::new()]);
        }
        "db.schema" => {
            d.set_loading_side(SharedString::new());
            parse_schema(ui, res)
        }
        "db.rows" => {
            d.set_loading_grid(false);
            on_rows(ui, res)
        }
        "db.edit" => {
            d.set_grid_msg(format!("✓ Guardado: {} cambio(s) en una transacción", res["applied"]).into());
            d.set_grid_bad(false);
            load_rows(ui);
            refresh_schema();
        }
        "db.query" => on_query(ui, res),
        "db.explain" => set_last_block(ui, res.clone()),
        "db.detect" => {
            let items = res["items"].as_array().cloned().unwrap_or_default();
            if let Some(e) = res["error"].as_str() {
                say(ui, format!("No pude mirar los contenedores: {e}"), true);
                return true;
            }
            let mut added = 0;
            ST.with(|s| {
                let mut s = s.borrow_mut();
                for it in &items {
                    let id = format!("ctr-{}", slug(it["container"].as_str().unwrap_or("")));
                    let c = ConnCfg {
                        id: id.clone(),
                        name: format!("{} (contenedor)", it["name"].as_str().unwrap_or("")),
                        kind: it["kind"].as_str().unwrap_or("").to_string(),
                        host: it["host"].as_str().unwrap_or("127.0.0.1").to_string(),
                        port: it["port"].as_u64().unwrap_or(0) as u16,
                        user: it["user"].as_str().unwrap_or("").to_string(),
                        database: it["database"].as_str().unwrap_or("").to_string(),
                        auth_db: it["auth_db"].as_str().unwrap_or("").to_string(),
                        ..Default::default()
                    };
                    if let Some(pw) = it["password"].as_str().filter(|p| !p.is_empty()) {
                        s.mem_pw.insert(id.clone(), pw.to_string());
                    }
                    if !s.catalog.iter().any(|x| x.id == id) {
                        s.catalog.push(c);
                        added += 1;
                    }
                }
            });
            save_catalog(ui);
            say(
                ui,
                if items.is_empty() {
                    "No veo bases de datos en contenedores con un puerto publicado.".to_string()
                } else {
                    format!("{} encontrada(s), {added} nueva(s). La contraseña se toma del propio contenedor y no se guarda.", items.len())
                },
                false,
            );
        }
        "db.close" | "db.cancel" => {}
        _ => return false,
    }
    let _ = params;
    true
}

pub fn on_error(ui: &MainWindow, method: &str, _params: &Value, text: &str) {
    let d = g(ui);
    match method {
        "db.open" => {
            d.set_busy(false);
            d.set_loading_side(SharedString::new());
            ST.with(|s| s.borrow_mut().connecting = None);
            say(ui, format!("No se pudo conectar: {text}"), true);
        }
        "db.schema" => {
            d.set_loading_side(SharedString::new());
            say(ui, format!("No pude leer el esquema: {text}"), true)
        }
        "db.rows" => {
            d.set_loading_grid(false);
            d.set_grid_msg(format!("✗ {text}").into());
            d.set_grid_bad(true);
        }
        "db.edit" => {
            d.set_grid_msg(format!("✗ {text}").into());
            d.set_grid_bad(true);
        }
        "db.query" => on_query(ui, &json!({ "error": text })),
        "db.explain" => set_last_block(ui, json!({ "error": text })),
        _ => say(ui, text.to_string(), true),
    }
}

// ---------------------------------------------------------------- arranque

pub fn setup(ui: &MainWindow, rpc_handle: &Rpc) {
    ST.with(|s| s.borrow_mut().rpc = Some(rpc_handle.clone()));
    g(ui).set_mono(crate::code_font().into());
    load(ui);
    let d = g(ui);
    macro_rules! cb {
        ($on:ident, |$ui:ident $(, $a:ident)*| $body:expr) => {{
            let w = ui.as_weak();
            d.$on(move |$($a),*| {
                if let Some($ui) = w.upgrade() {
                    #[allow(unused_variables)]
                    let $ui = &$ui;
                    $body
                }
            });
        }};
    }
    cb!(on_show, |ui, tab| show(ui, &tab));
    cb!(on_shown, |ui| {
        load(ui);
        guide_filter(ui);
    });
    cb!(on_connect, |ui, id| connect(ui, &id));
    cb!(on_disconnect, |ui| disconnect(ui));
    cb!(on_edit, |ui, id| {
        let c = ST.with(|s| s.borrow().catalog.iter().find(|c| c.id == id.as_str()).cloned());
        let c = c.unwrap_or(ConnCfg { kind: "postgres".into(), host: "127.0.0.1".into(), ..Default::default() });
        form_load(ui, &c, "");
    });
    cb!(on_save_form, |ui| save_form(ui));
    cb!(on_remove, |ui, id| {
        let sure = ST.with(|s| s.borrow().confirm_del == id.as_str());
        if !sure {
            ST.with(|s| s.borrow_mut().confirm_del = id.to_string());
            g(ui).set_confirm_del(id);
            return;
        }
        ST.with(|s| {
            let mut s = s.borrow_mut();
            s.confirm_del.clear();
            s.catalog.retain(|c| c.id != id.as_str());
            s.mem_pw.remove(id.as_str());
        });
        let _ = store().delete(&id, SecretKind::Password);
        g(ui).set_confirm_del(SharedString::new());
        save_catalog(ui);
    });
    cb!(on_detect, |ui| {
        if let Some(rpc) = rpc() {
            say(ui, "Buscando bases de datos en los contenedores…", false);
            rpc.call("db.detect", json!({}));
        }
    });
    cb!(on_answer, |ui, ok| {
        let d = g(ui);
        d.set_ask(false);
        let pw = d.get_ask_input().to_string();
        d.set_ask_input(SharedString::new());
        let Some(c) = ST.with(|s| s.borrow_mut().pending_open.take()) else { return };
        if !ok {
            return say(ui, "Cancelado.", false);
        }
        if d.get_ask_remember() && !pw.is_empty() {
            if let Err(e) = store().set(&c.id, SecretKind::Password, &Secret::new(pw.clone())) {
                say(ui, format!("El llavero no está disponible ({}): no se recuerda.", e.code()), true);
            }
        }
        ST.with(|s| s.borrow_mut().mem_pw.insert(c.id.clone(), pw.clone()));
        open(ui, c, pw);
    });
    cb!(on_new_script, |_ui| {
        let Some(rpc) = rpc() else { return };
        let (name, ext) = ST.with(|s| {
            let s = s.borrow();
            let c = s.cur.as_ref().map(|c| c.0.clone()).unwrap_or_default();
            (
                slug(&c.name),
                match c.kind.as_str() {
                    "redis" => "redis",
                    "mongo" => "mongodb",
                    _ => "sql",
                },
            )
        });
        rpc.call("doc.fs", json!({ "action": "create_script", "path": format!("{name}.{ext}"), "db": true }));
    });
    cb!(on_refresh_schema, |_ui| refresh_schema());
    cb!(on_tree_click, |ui, i| tree_click(ui, i.max(0) as usize, false));
    cb!(on_tree_open, |ui, i| tree_click(ui, i.max(0) as usize, true));
    // Espera a que se deje de escribir: con miles de tablas, rehacer el árbol en cada letra se nota.
    cb!(on_tree_filter_changed, |ui| {
        let w = ui.as_weak();
        FILTER_TIMER.with(|t| {
            t.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(250), move || {
                if let Some(ui) = w.upgrade() {
                    show_tree(&ui);
                }
            })
        });
    });
    // datos
    cb!(on_page, |ui, dir| {
        if !may_discard(ui) {
            return;
        }
        ST.with(|s| {
            let mut s = s.borrow_mut();
            let gr = &mut s.grid;
            gr.offset = if dir < 0 { gr.offset.saturating_sub(PAGE) } else { gr.offset + PAGE };
        });
        load_rows(ui);
    });
    cb!(on_sort, |ui, j| {
        if ST.with(|s| s.borrow().grid.key.is_some()) || !may_discard(ui) {
            return;
        }
        ST.with(|s| {
            let mut s = s.borrow_mut();
            let gr = &mut s.grid;
            let j = j.max(0) as usize;
            gr.order = match gr.order {
                Some((c, false)) if c == j => Some((j, true)),
                Some((c, true)) if c == j => None,
                _ => Some((j, false)),
            };
            gr.offset = 0;
        });
        load_rows(ui);
    });
    cb!(on_apply_where, |ui| {
        if !may_discard(ui) {
            return;
        }
        ST.with(|s| s.borrow_mut().grid.offset = 0);
        load_rows(ui);
    });
    cb!(on_reload, |ui| {
        if may_discard(ui) {
            load_rows(ui);
        }
    });
    cb!(on_rows_window, |ui, f| publish_window(ui, false, f));
    cb!(on_rrows_window, |ui, f| publish_window(ui, true, f));
    cb!(on_cell_edit, |ui, i, j| {
        let Some(v) = cell_value(i.max(0) as usize, j.max(0) as usize) else { return };
        let d = g(ui);
        // Texto con saltos de línea: se edita en el editor grande.
        d.set_big_edit(v.as_deref().is_some_and(|t| t.contains('\n')));
        d.set_edit_text(v.unwrap_or_default().into());
        d.set_sel_row(i);
        d.set_edit_row(i);
        d.set_edit_col(j);
    });
    cb!(on_cell_commit, |ui| {
        let t = g(ui).get_edit_text().to_string();
        set_cell(ui, Some(t));
    });
    cb!(on_cell_null, |ui| set_cell(ui, None));
    cb!(on_add_row, |ui| {
        let (n, first) = ST.with(|s| {
            let mut s = s.borrow_mut();
            let gr = &mut s.grid;
            let cols = gr.cols.len();
            gr.new_rows.push(vec![None; cols]);
            let first = gr.cols.iter().position(|c| !c.pk).unwrap_or(0);
            (gr.rows.len() + gr.new_rows.len() - 1, first)
        });
        show_grid(ui);
        let d = g(ui);
        d.set_sel_row(n as i32);
        d.set_edit_text(SharedString::new());
        d.set_edit_row(n as i32);
        d.set_edit_col(first as i32);
    });
    cb!(on_del_row, |ui| {
        let i = g(ui).get_sel_row();
        if i < 0 {
            g(ui).set_grid_msg("Elige antes una fila (clic en su número).".into());
            return;
        }
        let i = i as usize;
        ST.with(|s| {
            let mut s = s.borrow_mut();
            let gr = &mut s.grid;
            if i >= gr.rows.len() {
                let k = i - gr.rows.len();
                if k < gr.new_rows.len() {
                    gr.new_rows.remove(k);
                }
            } else if !gr.deleted.remove(&i) {
                gr.deleted.insert(i);
            }
        });
        g(ui).set_edit_row(-1);
        show_grid(ui);
    });
    cb!(on_save, |ui| save_edits(ui));
    cb!(on_cancel_edit, |ui| {
        let d = g(ui);
        d.set_edit_row(-1);
        d.set_edit_col(-1);
        d.set_big_edit(false);
    });
    cb!(on_discard, |ui| {
        ST.with(|s| {
            let mut s = s.borrow_mut();
            s.grid.edits.clear();
            s.grid.new_rows.clear();
            s.grid.deleted.clear();
        });
        g(ui).set_edit_row(-1);
        show_grid(ui);
    });
    // resultados y consola
    cb!(on_pick_block, |ui, i| pick_block(ui, i.max(0) as usize));
    cb!(on_confirm, |ui, what| confirm(ui, what));
    cb!(on_run_all, |ui| run_script(ui));
    cb!(on_scripts_refresh, |ui| refresh_scripts(ui));
    cb!(on_script_picked, |ui, i| {
        let p = slint::Model::row_data(&g(ui).get_scripts(), i.max(0) as usize).map(|s| s.to_string()).unwrap_or_default();
        SCRIPT.with(|s| *s.borrow_mut() = p);
    });
    cb!(on_script_open, |ui| {
        let p = SCRIPT.with(|s| s.borrow().clone());
        if let (Some(r), false) = (rpc(), p.is_empty()) {
            crate::open_project_file(ui, &r, &p);
        }
    });
    cb!(on_run_current, |ui| run_editor(ui, false));
    cb!(on_explain_current, |ui| explain_editor(ui));
    cb!(on_json_toggled, |ui| refresh_json(ui));
    cb!(on_json_copy, |ui, res| {
        let t = if res { g(ui).get_rjson_text() } else { g(ui).get_json_text() };
        ui.invoke_copy_text(t);
        ui.set_status_text("JSON copiado".into());
    });
    cb!(on_stop, |ui| stop(ui));
    cb!(on_exec, |ui| exec_console(ui));
    cb!(on_history, |ui, dir| {
        let v = ST.with(|s| {
            let mut s = s.borrow_mut();
            let n = s.history.len();
            if n == 0 {
                return None;
            }
            let p = if dir < 0 { s.hist_pos.saturating_sub(1) } else { (s.hist_pos + 1).min(n) };
            s.hist_pos = p;
            Some(s.history.get(p).cloned().unwrap_or_default())
        });
        if let Some(v) = v {
            g(ui).set_input(v.into());
        }
    });
    cb!(on_clear_console, |ui| {
        ST.with(|s| s.borrow_mut().console.clear());
        console_push(ui, Vec::new());
    });
    // diagrama
    cb!(on_moved, |ui, i, x, y| {
        let name = ST.with(|s| s.borrow().tables.get(i.max(0) as usize).map(|t| t.name.clone()));
        if let Some(n) = name {
            ST.with(|s| s.borrow_mut().pos.insert(n, (x, y)));
            show_diagram(ui);
        }
    });
    cb!(on_relayout, |ui| layout_diagram(ui, true));
    cb!(on_box_open, |ui, i| open_table(ui, i.max(0) as usize));
    // guía
    cb!(on_guide_filter, |ui| guide_filter(ui));
    cb!(on_to_console, |ui, ex| {
        let d = g(ui);
        d.set_input(ex.replace('\n', " ").into());
        d.set_tab("consola".into());
    });
    cb!(on_to_script, |ui, ex| {
        if !insert_in_editor(ui, &ex) {
            ui.set_status_text("Abre antes un script (.sql) en el editor.".into());
        } else {
            g(ui).set_open(false);
        }
    });
}

/// Órdenes de prueba (COLABIDE_SNAPSHOT_CMDS «db:…»): connect=<id> | answer=<contraseña> |
/// table=<nombre> | tab=<pestaña> | exec=<texto> | cell=<fila>/<col>=<texto> | save | add=<v1|v2…> |
/// runall | run | guide=<búsqueda> | card=<n> | detect
/// MongoDB: form-mongo=<servidor>|<puerto>|<usuario>|<base auth>|<base>|<uri>|<tls 0/1>|<contraseña> |
/// save-form | dbnode=<base> (despliega/pliega) | where=<filtro> | explain | json=<0/1> | rjson=<0/1>
/// (table=<base>.<colección> también vale)
#[cfg(feature = "pruebas")]
pub fn snapshot(ui: &MainWindow, c: &str) {
    let d = g(ui);
    let (k, v) = c.split_once('=').unwrap_or((c, ""));
    match k {
        "connect" => connect(ui, v),
        "answer" => {
            d.set_ask_input(v.into());
            d.invoke_answer(true);
        }
        "table" => {
            let i = ST.with(|s| s.borrow().tables.iter().position(|t| t.name == v || format!("{}.{}", t.schema, t.name) == v));
            if let Some(i) = i {
                open_table(ui, i);
            }
        }
        "tab" => show(ui, v),
        "input" => d.set_input(v.into()),
        "exec" => {
            show(ui, "consola");
            d.set_input(v.into());
            exec_console(ui);
        }
        "cell" => {
            let Some((rc, text)) = v.split_once('=') else { return };
            let Some((r, col)) = rc.split_once('/') else { return };
            let (r, col) = (r.parse().unwrap_or(0), col.parse().unwrap_or(0));
            d.invoke_cell_edit(r, col);
            d.set_edit_text(text.into());
            d.invoke_cell_commit();
        }
        "add" => {
            d.invoke_add_row();
            let n = d.get_edit_row();
            for (j, val) in v.split('|').enumerate() {
                if val.is_empty() {
                    continue;
                }
                d.invoke_cell_edit(n, j as i32);
                d.set_edit_text(val.into());
                d.invoke_cell_commit();
            }
        }
        "save" => d.invoke_save(),
        "runall" => run_editor(ui, true),
        "run" => run_editor(ui, false),
        "guide" => {
            show(ui, "guia");
            d.set_query(v.into());
            guide_filter(ui);
        }
        "card" => d.set_card(v.parse().unwrap_or(0)),
        "detect" => d.invoke_detect(),
        "confirm" => d.invoke_confirm(v.parse().unwrap_or(0)),
        "form-mongo" => {
            let p: Vec<&str> = v.split('|').collect();
            let at = |i: usize| p.get(i).copied().unwrap_or("");
            form_load(ui, &ConnCfg { kind: "mongo".into(), ..Default::default() }, "");
            d.set_f_host(at(0).into());
            d.set_f_port(at(1).into());
            d.set_f_user(at(2).into());
            d.set_f_authdb(at(3).into());
            d.set_f_database(at(4).into());
            d.set_f_uri(at(5).into());
            d.set_f_tls(at(6) == "1");
            d.set_f_password(at(7).into());
        }
        "save-form" => d.invoke_save_form(),
        "dbnode" => {
            let i = ST.with(|s| s.borrow().tree_targets.iter().position(|t| matches!(t, TreeT::Db(n) if n == v)));
            if let Some(i) = i {
                tree_click(ui, i, false);
            }
        }
        "where" => {
            show(ui, "datos");
            d.set_where_text(v.into());
            d.invoke_apply_where();
        }
        "explain" => explain_editor(ui),
        "json" => {
            d.set_json_view(v == "1");
            refresh_json(ui);
        }
        "rjson" => {
            d.set_rjson_view(v == "1");
            refresh_json(ui);
        }
        _ => {}
    }
}

/// Estado de MongoDB para las pruebas: formulario, catálogo (para comprobar que la contraseña
/// no está), documentos de la tabla y el árbol con su profundidad.
#[cfg(feature = "pruebas")]
pub fn test_state(ui: &MainWindow) -> Value {
    use slint::Model as _;
    let d = g(ui);
    let catalog = std::fs::read_to_string(catalog_path()).unwrap_or_default();
    let (docs, cols, open_dbs, dbs) = ST.with(|s| {
        let s = s.borrow();
        let mut open: Vec<String> = s.open_dbs.iter().cloned().collect();
        open.sort();
        (s.grid.docs.len(), s.grid.cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>(), open, s.mongo_dbs.iter().map(|x| x.0.clone()).collect::<Vec<_>>())
    });
    json!({
        "f_authdb": d.get_f_authdb().to_string(), "f_uri": d.get_f_uri().to_string(), "f_tls": d.get_f_tls(),
        "f_host": d.get_f_host().to_string(), "f_port": d.get_f_port().to_string(), "f_password_len": d.get_f_password().len(),
        "catalog": catalog,
        "docs": docs, "cols": cols, "open_dbs": open_dbs, "dbs": dbs,
        "tree": d.get_tree().iter().map(|t| format!("{}{} {}", "  ".repeat(t.depth.max(0) as usize), t.label, t.detail)).collect::<Vec<_>>(),
        "json_view": d.get_json_view(), "rjson_view": d.get_rjson_view(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn elige_el_script() {
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let files = f(&["b.sql", "README.md", "a/c.sql", "k.redis", "x.rs"]);
        let (l, i) = super::pick_scripts(files.clone(), "", "");
        assert_eq!(l, f(&["a/c.sql", "b.sql", "k.redis"]));
        assert_eq!(i, 0);
        assert_eq!(super::pick_scripts(files.clone(), "", "b.sql").1, 1, "el del editor");
        assert_eq!(super::pick_scripts(files.clone(), "k.redis", "b.sql").1, 2, "el elegido manda");
        let (l, i) = super::pick_scripts(files.clone(), "borrado.sql", "nuevo.sql");
        assert_eq!((l.len(), l[i as usize].as_str()), (4, "nuevo.sql"), "uno abierto aún sin listar");
        assert_eq!(super::pick_scripts(f(&["x.rs"]), "", "").1, -1);
    }

    #[test]
    fn json_de_filas() {
        let cols = vec!["id".to_string(), "nombre".to_string(), "saldo".to_string(), "cp".to_string()];
        let rows = vec![
            vec![Some("1".into()), Some(r#"Ana "la""#.into()), Some("-12.50".into()), Some("08001".into())],
            vec![Some("2".into()), None, Some("1e5".into()), Some("0".into())],
        ];
        let j = super::rows_json(&cols, &rows);
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v[0]["id"], 1);
        assert_eq!(v[0]["nombre"], r#"Ana "la""#);
        assert_eq!(v[0]["saldo"], -12.5);
        assert_eq!(v[0]["cp"], "08001", "con cero delante sigue siendo texto");
        assert!(v[1]["nombre"].is_null());
        assert_eq!(v[1]["saldo"], "1e5");
        assert_eq!(v[1]["cp"], 0);
        assert!(j.find(r#""id""#).unwrap() < j.find(r#""nombre""#).unwrap(), "respeta el orden de columnas");
        assert_eq!(super::rows_json(&cols, &[]), "[]");
    }

    use super::*;

    #[test]
    fn modelo_cambia_solo_lo_distinto() {
        use slint::Model as _;
        let m: ModelRc<i32> = ModelRc::new(VecModel::from(vec![1, 2, 3]));
        for new in [vec![1, 2, 9, 9, 3], vec![1, 3], vec![], vec![4, 5], vec![4, 5, 6, 7], vec![0, 4, 5, 6, 7]] {
            assert!(update_model(m.clone(), new.clone()).is_none());
            assert_eq!(m.iter().collect::<Vec<_>>(), new);
        }
    }

    #[test]
    fn ventana_de_filas_y_celdas_largas() {
        assert_eq!(window_range(0, 0), (0, 0));
        assert_eq!(window_range(0, 50), (0, 50));
        assert_eq!(window_range(200, 1000), (200, 320));
        assert_eq!(window_range(980, 1000), (980, 1000));
        assert_eq!(window_range(5000, 1000), (999, 1000), "nunca fuera de rango");
        assert_eq!(shown_text("a\nb"), "a⏎b");
        let largo = "x".repeat(4000);
        let s = shown_text(&largo);
        assert_eq!(s.chars().count(), CELL_SHOWN + 1);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn mongo_uri_y_catalogo() {
        let s = |u: &str| mongo_uri_split(u);
        assert_eq!(s("mongodb://ana:se%40cr%3At@h1:27017,h2/ventas?authSource=admin"), ("mongodb://ana@h1:27017,h2/ventas?authSource=admin".into(), "se@cr:t".into()));
        assert_eq!(s("mongodb+srv://u:p%2Fq@cluster0.x.net/?retryWrites=true"), ("mongodb+srv://u@cluster0.x.net/?retryWrites=true".into(), "p/q".into()));
        assert_eq!(s("MONGODB://u:clave@h/?x=a@b"), ("MONGODB://u@h/?x=a@b".into(), "clave".into()), "una @ en las opciones no cuenta");
        assert_eq!(s("mongodb://u@h"), ("mongodb://u@h".into(), String::new()));
        assert_eq!(s(":clave@h"), (":clave@h".into(), String::new()), "sin esquema no se toca");
        assert_eq!(s("mongodb://:clave@h"), ("mongodb://h".into(), "clave".into()));
        assert_eq!(pct_decode("a%2"), "a%2");
        // el catálogo nunca guarda una contraseña en la URI, aunque venga a mano
        let c = ConnCfg::from_json(&json!({ "id": "m", "kind": "mongo", "uri": "mongodb://u:secreta@h/db", "auth_db": "admin" })).unwrap();
        assert_eq!((c.uri.as_str(), c.auth_db.as_str()), ("mongodb://u@h/db", "admin"));
        assert!(!c.to_json().to_string().contains("secreta"));
        assert_eq!(ConnCfg::from_json(&c.to_json()), Some(c.clone()));
        assert_eq!((kind_idx("mongo"), idx_kind(4), idx_kind(9), kind_name("mongo")), (4, "mongo", "mongo", "MongoDB"));
        assert_eq!(label(&c), "MongoDB · mongodb://u@h/db");
    }

    #[test]
    fn json_de_documentos() {
        let docs = vec!["{\n  \"_id\": {\"$oid\": \"65a1\"},\n  \"n\": {\"a\": [1, 2]}\n}".to_string(), "{\"_id\": 2}".to_string()];
        let j = docs_json(&docs);
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v[0]["n"]["a"][1], 2);
        assert_eq!(v[1]["_id"], 2);
        assert!(j.lines().nth(1).unwrap().starts_with("  {"), "sangrado dentro de la lista");
        assert_eq!(docs_json(&[]), "[]");
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (l, _) = pick_scripts(f(&["a.mongodb", "b.mongodb.js", "c.js", "d.sql"]), "", "");
        assert_eq!(l, f(&["a.mongodb", "b.mongodb.js", "d.sql"]));
    }

    #[test]
    fn utilidades() {
        assert_eq!(slug("Banco Local (pruebas)"), "banco-local-pruebas");
        assert_eq!(redis_quote("a b"), "\"a b\"");
        assert_eq!(redis_quote("sesion:1"), "sesion:1");
        let v = json!({ "has_rows": true, "columns": ["id", "nombre"], "rows": [["1", "Ana"], ["2", null]], "ms": 3 });
        let l = format_result(&v);
        assert_eq!(l[0], "id │ nombre");
        assert_eq!(l[3], "2  │ NULL  ");
        assert!(format_result(&json!({ "error": "x" }))[0].starts_with("ERROR"));
        assert_eq!(norm("Índice"), "indice");
    }
}
