//! Ajustes en un overlay al estilo VS Code (Ctrl+, o el botón de Ajustes): búsqueda arriba,
//! categorías a la izquierda y, a la derecha, cada ajuste con su título, descripción y el
//! control según el tipo (casilla, número, texto, desplegable o JSON).
//!
//! Reúne los ajustes del IDE (todos los del panel de Ajustes: los que tienen valor se cambian
//! aquí mismo y los botones hacen lo mismo que en el panel) y los de las extensiones de VS Code
//! (contributes.configuration), que manda colabide-go con vscode.config_schema y guarda en
//! vscode-settings.json con vscode.config_set (y se los pasa en caliente al host).
//!
//! También la escritura segura de los JSON de ajustes: temporal + renombrar encima.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{Ajustes, MainWindow, Rpc, SetCat, SetRow};

/// Tope al leer un JSON de ajustes (ui.json, settings.json): más que esto no es de ajustes.
pub const JSON_MAX: u64 = 4 << 20;

/// Lee un archivo de texto si no pasa de max bytes.
pub fn read_limited(path: &Path, max: u64) -> std::io::Result<String> {
    let f = std::fs::File::open(path)?;
    let big = || std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: demasiado grande", path.display()));
    if f.metadata()?.len() > max {
        return Err(big());
    }
    let mut s = String::new();
    f.take(max + 1).read_to_string(&mut s)?;
    if s.len() as u64 > max {
        return Err(big());
    }
    Ok(s)
}

/// Escribe en un temporal de la misma carpeta, lo vuelca a disco y lo renombra encima: quien
/// lea ve el archivo viejo o el nuevo, nunca uno a medias (un corte de luz no lo rompe).
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("ajustes");
    let tmp = dir.join(format!(".{name}.tmp-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

// ---------------- modelo ----------------

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Bool,
    Number { min: Option<f64>, max: Option<f64>, int: bool },
    Text,
    Enum,
    Json,
    Action,
    Info,
    Key,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub key: String,
    /// Categoría (id): "editor", "apariencia"… o "ext:<id de la extensión>".
    pub cat: String,
    /// Prefijo visible del título («Python › Analysis»); vacío en los del IDE.
    pub cat_label: String,
    pub title: String,
    pub desc: String,
    pub kind: Kind,
    pub value: Value,
    /// Valor por defecto (Null = no se marca como cambiado).
    pub default: Value,
    /// Desplegable: etiquetas y valores.
    pub options: Vec<String>,
    pub values: Vec<Value>,
    /// Texto del botón (Action) o comando (Key).
    pub label: String,
    pub deprecated: String,
    /// Texto normalizado para buscar (título, clave, descripción, opciones).
    pub hay: String,
}

impl Item {
    fn new(cat: &str, key: &str, title: &str, desc: &str, kind: Kind) -> Item {
        Item {
            key: key.into(),
            cat: cat.into(),
            cat_label: String::new(),
            title: title.into(),
            desc: desc.into(),
            kind,
            value: Value::Null,
            default: Value::Null,
            options: vec![],
            values: vec![],
            label: String::new(),
            deprecated: String::new(),
            hay: String::new(),
        }
    }
    fn val(mut self, v: Value, default: Value) -> Item {
        self.value = v;
        self.default = default;
        self
    }
    fn opts(mut self, labels: Vec<String>, values: Vec<Value>) -> Item {
        self.options = labels;
        self.values = values;
        self
    }
    fn label(mut self, l: &str) -> Item {
        self.label = l.into();
        self
    }
    fn index(&self) -> i32 {
        self.values.iter().position(|v| *v == self.value).map(|i| i as i32).unwrap_or(-1)
    }
    pub fn modified(&self) -> bool {
        !self.default.is_null() && self.value != self.default && !matches!(self.kind, Kind::Action | Kind::Info)
    }
    fn finish(mut self) -> Item {
        self.hay = normalize(&format!("{} {} {} {} {} {}", self.title, self.cat_label, self.key, self.desc, self.options.join(" "), self.label));
        self
    }
}

/// Categorías propias del IDE, en orden.
pub const IDE_CATS: &[(&str, &str)] = &[
    ("editor", "Editor"),
    ("apariencia", "Apariencia"),
    ("terminal", "Terminal"),
    ("ia", "IA"),
    ("colab", "Colaboración"),
    ("servicio", "Servicio"),
    ("extensiones", "Extensiones"),
    ("atajos", "Atajos de teclado"),
];

/// Minúsculas y sin tildes: «Tamaño» encuentra «tamano» y al revés.
pub fn normalize(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            c => c,
        })
        .collect()
}

/// ¿Encaja con lo buscado? Todas las palabras tienen que aparecer (en cualquier orden).
pub fn matches(it: &Item, query: &str) -> bool {
    let q = normalize(query);
    q.split_whitespace().all(|w| it.hay.contains(w))
}

/// Índices de los ajustes visibles con esta búsqueda y categoría ("" = todas).
pub fn filter(items: &[Item], query: &str, cat: &str) -> Vec<usize> {
    items.iter().enumerate().filter(|(_, it)| (cat.is_empty() || it.cat == cat) && matches(it, query)).map(|(i, _)| i).collect()
}

/// «typeCheckingMode» → «Type Checking Mode»; «max_line-length» → «Max Line Length».
pub fn humanize(seg: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    let mut start = true;
    for c in seg.chars() {
        if c == '_' || c == '-' || c == ' ' {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            start = true;
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower {
            out.push(' ');
            start = true;
        }
        if start {
            out.extend(c.to_uppercase());
        } else {
            out.push(c);
        }
        start = false;
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
    }
    out.trim().to_string()
}

/// Clave de VS Code → (prefijo, título): «python.analysis.typeCheckingMode» →
/// («Python › Analysis», «Type Checking Mode»).
pub fn split_title(key: &str) -> (String, String) {
    let parts: Vec<&str> = key.split('.').filter(|p| !p.is_empty()).collect();
    match parts.split_last() {
        Some((last, rest)) => (rest.iter().map(|p| humanize(p)).collect::<Vec<_>>().join(" › "), humanize(last)),
        None => (String::new(), key.to_string()),
    }
}

/// Quita lo más visible del Markdown de las descripciones (negritas, código, enlaces).
fn plain(md: &str) -> String {
    let mut s = md.replace("**", "").replace('\u{60}', "");
    // [texto](url) → texto
    while let Some(a) = s.find("](") {
        let Some(open) = s[..a].rfind('[') else { break };
        let Some(close) = s[a..].find(')') else { break };
        let text = s[open + 1..a].to_string();
        s.replace_range(open..a + close + 1, &text);
    }
    s.trim().to_string()
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() > n { format!("{}…", s.chars().take(n).collect::<String>()) } else { s.to_string() }
}

fn show_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::Null => String::new(),
        o => o.to_string(),
    }
}

/// Ajustes de las extensiones a partir de la respuesta de vscode.config_schema.
/// Devuelve los ajustes y las categorías (una por extensión, en el orden recibido).
pub fn ext_items(res: &Value) -> (Vec<Item>, Vec<(String, String)>) {
    let values = &res["values"];
    let mut items = vec![];
    let mut cats: Vec<(String, String)> = vec![];
    for sec in res["sections"].as_array().into_iter().flatten() {
        let ext = sec["ext"].as_str().unwrap_or_default();
        if ext.is_empty() {
            continue;
        }
        let cat = format!("ext:{ext}");
        if !cats.iter().any(|c| c.0 == cat) {
            let name = sec["ext_name"].as_str().filter(|n| !n.is_empty()).unwrap_or(ext);
            cats.push((cat.clone(), name.to_string()));
        }
        for p in sec["props"].as_array().into_iter().flatten() {
            let Some(key) = p["key"].as_str().filter(|k| !k.is_empty()) else { continue };
            let ty = p["type"].as_str().unwrap_or("mixed");
            let enums: Vec<Value> = p["enum"].as_array().cloned().unwrap_or_default();
            let kind = if !enums.is_empty() && matches!(ty, "string" | "number" | "integer" | "boolean") {
                Kind::Enum
            } else {
                match ty {
                    "boolean" => Kind::Bool,
                    "number" => Kind::Number { min: p["minimum"].as_f64(), max: p["maximum"].as_f64(), int: false },
                    "integer" => Kind::Number { min: p["minimum"].as_f64(), max: p["maximum"].as_f64(), int: true },
                    "string" => Kind::Text,
                    _ => Kind::Json,
                }
            };
            let (prefix, title) = split_title(key);
            let default = p.get("default").cloned().unwrap_or(Value::Null);
            let value = values.get(key).cloned().unwrap_or_else(|| default.clone());
            let mut it = Item::new(&cat, key, &title, &plain(p["description"].as_str().unwrap_or_default()), kind.clone()).val(value, default);
            it.cat_label = prefix;
            it.deprecated = plain(p["deprecated"].as_str().unwrap_or_default());
            if kind == Kind::Enum {
                let descs: Vec<&str> = p["enum_descriptions"].as_array().into_iter().flatten().map(|d| d.as_str().unwrap_or_default()).collect();
                let labels = enums
                    .iter()
                    .enumerate()
                    .map(|(i, e)| match descs.get(i).map(|d| plain(d)).filter(|d| !d.is_empty()) {
                        Some(d) => format!("{} — {}", show_value(e), short(&d, 70)),
                        None => show_value(e),
                    })
                    .collect();
                it = it.opts(labels, enums);
            }
            if kind == Kind::Json {
                it.label = "Editar en settings.json".into();
            }
            items.push(it.finish());
        }
    }
    (items, cats)
}

/// Lo escrito en el campo → valor del ajuste (o por qué no vale).
pub fn parse_input(it: &Item, text: &str) -> Result<Value, String> {
    match &it.kind {
        Kind::Bool => match text.trim() {
            "true" | "sí" | "si" | "1" => Ok(json!(true)),
            "false" | "no" | "0" => Ok(json!(false)),
            o => Err(format!("«{o}» no es sí/no")),
        },
        Kind::Number { min, max, int } => {
            let t = text.trim().replace(',', ".");
            let f: f64 = t.parse().map_err(|_| format!("«{}» no es un número", text.trim()))?;
            if !f.is_finite() {
                return Err("número no válido".into());
            }
            if *int && f.fract() != 0.0 {
                return Err("tiene que ser un número entero".into());
            }
            if let Some(m) = min.filter(|m| f < *m) {
                return Err(format!("el mínimo es {}", show_value(&json!(m))));
            }
            if let Some(m) = max.filter(|m| f > *m) {
                return Err(format!("el máximo es {}", show_value(&json!(m))));
            }
            Ok(if *int || (f.fract() == 0.0 && f.abs() < 1e15) { json!(f as i64) } else { json!(f) })
        }
        Kind::Text => Ok(json!(text)),
        Kind::Enum => {
            let t = text.trim();
            // Por el valor escrito o por su posición (lo que manda el desplegable).
            if let Some(v) = it.values.iter().find(|v| show_value(v) == t) {
                return Ok(v.clone());
            }
            t.parse::<usize>().ok().and_then(|i| it.values.get(i).cloned()).ok_or_else(|| format!("«{t}» no está entre los valores permitidos"))
        }
        Kind::Json => {
            let v: Value = serde_json::from_str(text).map_err(|e| format!("JSON no válido: {e}"))?;
            match (&it.default, &v) {
                (Value::Array(_), Value::Array(_)) | (Value::Object(_), Value::Object(_)) => Ok(v),
                (Value::Array(_), _) => Err("se esperaba una lista JSON ([…])".into()),
                (Value::Object(_), _) => Err("se esperaba un objeto JSON ({…})".into()),
                _ => Ok(v),
            }
        }
        _ => Err("este ajuste no se escribe".into()),
    }
}

// ---------------- ajustes del IDE ----------------

fn n(v: i32) -> Value {
    json!(v)
}

/// Los ajustes del IDE con su valor actual (todos los del panel de Ajustes).
fn ide_items(ui: &MainWindow) -> Vec<Item> {
    let strs = |m: ModelRc<SharedString>| m.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let idx = |count: usize| (0..count).map(|i| json!(i as i32)).collect::<Vec<_>>();
    let themes = strs(ui.get_theme_names());
    let icons = strs(ui.get_icon_theme_names());
    let num = |min: f64, max: f64| Kind::Number { min: Some(min), max: Some(max), int: true };
    let lsp = if ui.get_lsp_servers().is_empty() { "Abre una carpeta para ver qué servidores hay.".to_string() } else { ui.get_lsp_servers().to_string() };
    let mut v = vec![
        // Editor
        Item::new("editor", "colabide.font_size", "Tamaño de fuente", "Tamaño de la letra del editor (también con Ctrl++ y Ctrl+-).", num(9.0, 28.0))
            .val(n(ui.get_editor_font_size()), n(13)),
        Item::new("editor", "colabide.tab_width", "Ancho del tabulador", "Cuántas columnas ocupa un tabulador.", num(1.0, 8.0)).val(n(ui.get_tab_width()), n(4)),
        Item::new("editor", "colabide.code_font", "Fuente", "Fuente monoespaciada que usa el editor.", Kind::Info).val(json!(ui.get_code_font().as_str()), Value::Null),
        Item::new(
            "editor",
            "colabide.autosave",
            "Guardar en disco",
            "Al salir: al cambiar de pestaña, de panel o de ventana y con Ctrl+S, nunca mientras escribes. Cada segundo: cada cambio llega al disco en un segundo. A mano: nada se escribe hasta Ctrl+S (útil si un servidor recarga al cambiar un archivo). Ctrl+Z deshace sólo lo que escribiste tú.",
            Kind::Enum,
        )
        .val(json!(ui.get_autosave_mode().as_str()), json!("focus"))
        .opts(
            vec!["Al salir del editor, la pestaña o la ventana".into(), "Cada segundo tras cada cambio".into(), "Sólo a mano (Ctrl+S)".into()],
            vec![json!("focus"), json!("delay"), json!("manual")],
        ),
        Item::new("editor", "colabide.history_max_entries", "Línea de tiempo: versiones por archivo", "Cuántas versiones locales se guardan de cada archivo.", num(1.0, 1000.0))
            .val(n(ui.get_hist_max_entries()), n(50)),
        Item::new("editor", "colabide.history_max_kb", "Línea de tiempo: tamaño máximo de archivo (KB)", "Los archivos más grandes no guardan historial local.", num(1.0, 16384.0))
            .val(n(ui.get_hist_max_kb()), n(256)),
        Item::new("editor", "colabide.timeline_open", "Línea de tiempo abierta", "Mostrar la línea de tiempo (historial local) del archivo abierto.", Kind::Bool)
            .val(json!(ui.get_tl_open()), json!(false)),
        Item::new(
            "editor",
            "colabide.lsp_servers",
            "Servidores de lenguaje",
            "Se usan los del PATH y los que ya traen VS Code o Zed. Para cambiar uno: settings.json → \"lsp\": {\"python\": [\"pylsp\"], \"rust\": false}.",
            Kind::Info,
        )
        .val(json!(lsp), Value::Null),
        Item::new("editor", "colabide.lsp_status", "Comprobar los servidores de lenguaje", "", Kind::Action).label("Comprobar"),
        // Apariencia
        Item::new("apariencia", "colabide.theme", "Tema", "Colores del IDE; los temas de las extensiones también salen aquí.", Kind::Enum)
            .val(n(ui.get_theme_index()), n(0))
            .opts(themes.clone(), idx(themes.len())),
        Item::new("apariencia", "colabide.icon_theme", "Iconos de archivos", ui.get_icon_theme_msg().as_str(), Kind::Enum)
            .val(n(ui.get_icon_theme_index()), n(0))
            .opts(icons.clone(), idx(icons.len())),
        // Terminal
        Item::new("terminal", "colabide.show_terminal", "Panel inferior visible", "Mostrar el panel de la terminal (también con Ctrl+J).", Kind::Bool)
            .val(json!(ui.get_show_terminal()), json!(false)),
        Item::new("terminal", "colabide.bottom_view", "Vista del panel inferior", "Qué se ve en el panel inferior.", Kind::Enum)
            .val(json!(ui.get_bottom_view().as_str()), json!("terminal"))
            .opts(
                vec!["Terminal".into(), "Problemas".into(), "Salida".into(), "Llamada".into()],
                vec![json!("terminal"), json!("problems"), json!("output"), json!("call")],
            ),
        // IA
        Item::new("ia", "colabide.chat_provider", "Asistente", "Con qué habla el panel Asistente.", Kind::Enum).val(n(ui.get_chat_provider()), n(0)).opts(
            vec![
                "Claude Code (tu sesión, con las herramientas de ColabIDE)".into(),
                "API de Claude (ANTHROPIC_API_KEY o ant auth login)".into(),
                "opencode".into(),
            ],
            idx(3),
        ),
        // Colaboración
        Item::new(
            "colab",
            "colabide.git_share_identity",
            "Compartir mi identidad de Git",
            "Al entrar en una sala, para que los commits de la sesión te nombren como coautor (Co-authored-by) y GitHub lo enlace a tu cuenta. Sin esto se usa tu huella.",
            Kind::Bool,
        )
        .val(json!(ui.get_git_share_identity()), json!(true)),
        Item::new(
            "colab",
            "colabide.register_links",
            "Enlaces de invitación",
            "Que los enlaces colabide://join/… se abran con ColabIDE al pulsarlos (en el chat o el navegador). Sólo para tu usuario.",
            Kind::Action,
        )
        .label("Abrir los enlaces colabide:// con ColabIDE"),
        Item::new("colab", "colabide.fingerprint", "Huella", "Compártela para que se unan.", Kind::Info).val(json!(ui.get_fingerprint().as_str()), Value::Null),
        Item::new("colab", "colabide.port_now", "Puerto en uso", "", Kind::Info).val(json!(ui.get_port().as_str()), Value::Null),
        Item::new("colab", "colabide.data_dir", "Datos", "Carpeta con los datos de esta instancia.", Kind::Info).val(json!(ui.get_data_dir().as_str()), Value::Null),
        // Servicio (settings.json; se aplica al reiniciar colabide-go)
        Item::new("servicio", "colabide.alias", "Nombre visible", "Se guarda con «Guardar y reiniciar el servicio».", Kind::Text).val(json!(ui.get_set_alias().as_str()), Value::Null),
        Item::new("servicio", "colabide.port", "Puerto", "Vacío = 53328. Se guarda con «Guardar y reiniciar el servicio».", Kind::Text)
            .val(json!(ui.get_set_port().as_str()), Value::Null),
        Item::new("servicio", "colabide.download", "Carpeta de archivos recibidos", "Vacío = ~/.colabide/…/recibidos.", Kind::Text)
            .val(json!(ui.get_set_download().as_str()), Value::Null),
        Item::new(
            "servicio",
            "colabide.save_service",
            "Guardar y reiniciar el servicio",
            "Se guardan en settings.json y se aplican al reiniciar colabide-go. Las salas se recuperan solas.",
            Kind::Action,
        )
        .label("Guardar y reiniciar el servicio"),
        // Extensiones
        Item::new("extensiones", "colabide.ext_summary", "Extensiones del IDE", "", Kind::Info).val(json!(ui.get_ext_summary().as_str()), Value::Null),
        Item::new("extensiones", "colabide.ext_reload", "Recargar las extensiones", "", Kind::Action).label("Recargar"),
        Item::new(
            "extensiones",
            "colabide.ext_import",
            "Importar de VS Code",
            "Trae de tus extensiones de VS Code lo que funciona aquí sin arrancar nada (snippets, temas y gramáticas) y te dice cuáles ya hace el IDE y cuáles no se pueden usar y por qué.",
            Kind::Action,
        )
        .label("Importar de VS Code"),
        Item::new("extensiones", "colabide.ext_view", "Gestor de extensiones", "Buscar, instalar, activar o desactivar extensiones (Open VSX y las de tu VS Code).", Kind::Action)
            .label("Abrir el gestor de extensiones"),
        Item::new(
            "extensiones",
            "colabide.mcp_list",
            "Servidores MCP",
            "Heredados de ColabIDE (mcp.json), el proyecto, Claude Code, VS Code, Claude Desktop y opencode. Arrancan sólo al usarlos y se paran a los 10 minutos sin uso.",
            Kind::Action,
        )
        .label("Actualizar"),
        Item::new("extensiones", "colabide.mcp_install", "Usar los MCP desde Claude Code y opencode", "", Kind::Action).label("Usar desde Claude Code y opencode"),
        Item::new(
            "extensiones",
            "colabide.panel",
            "Panel lateral de ajustes",
            "Instalar desde una carpeta, un .zip o una URL, aprobar o probar servidores MCP y la lista de extensiones de VS Code siguen en el panel lateral.",
            Kind::Action,
        )
        .label("Abrir el panel lateral"),
    ];
    // Atajos
    for (cmd, _, _) in crate::keymap::DEFAULTS {
        let mut it = Item::new("atajos", &format!("key:{cmd}"), &crate::command_title(cmd), "", Kind::Key)
            .val(json!(crate::keymap::label(cmd).unwrap_or_default()), Value::Null)
            .label(cmd);
        // Para la raya de «cambiado»: el valor por defecto es otro texto cualquiera.
        if crate::keymap::is_changed(cmd) {
            it.default = json!("\u{0}");
        }
        v.push(it);
    }
    v.push(
        Item::new(
            "atajos",
            "colabide.key_reset",
            "Restablecer todos los atajos",
            "Clic en un atajo para cambiarlo (Esc cancela, Retroceso lo deja sin atajo). Fijos: Enter, Tab, Alt+↑/↓, Esc, Ctrl+Tab.",
            Kind::Action,
        )
        .label("Restablecer todos los atajos"),
    );
    v.into_iter().map(Item::finish).collect()
}

/// Cambia un ajuste del IDE como lo haría su control del panel.
fn apply_ide(ui: &MainWindow, key: &str, v: &Value) {
    let i = v.as_i64().unwrap_or(0) as i32;
    let b = v.as_bool().unwrap_or(false);
    let s: SharedString = v.as_str().unwrap_or_default().into();
    match key {
        "colabide.theme" => {
            ui.set_theme_index(i);
            ui.invoke_theme_picked(i);
            return;
        }
        "colabide.icon_theme" => {
            ui.set_icon_theme_index(i);
            ui.invoke_icon_theme_picked(i);
            return;
        }
        // Del servicio: se guardan con «Guardar y reiniciar el servicio», como en el panel.
        "colabide.alias" => return ui.set_set_alias(s),
        "colabide.port" => return ui.set_set_port(s),
        "colabide.download" => return ui.set_set_download(s),
        "colabide.font_size" => ui.set_editor_font_size(i.clamp(9, 28)),
        "colabide.tab_width" => ui.set_tab_width(i.clamp(1, 8)),
        "colabide.autosave" => ui.set_autosave_mode(s),
        "colabide.history_max_entries" => ui.set_hist_max_entries(i.clamp(1, 1000)),
        "colabide.history_max_kb" => ui.set_hist_max_kb(i.clamp(1, 16384)),
        "colabide.timeline_open" => ui.set_tl_open(b),
        "colabide.git_share_identity" => ui.set_git_share_identity(b),
        "colabide.chat_provider" => ui.set_chat_provider(i.clamp(0, 2)),
        "colabide.show_terminal" => {
            ui.set_show_terminal(b);
            if b {
                ui.set_term_focus_tick(ui.get_term_focus_tick() + 1);
            }
        }
        "colabide.bottom_view" => ui.set_bottom_view(s),
        _ => return,
    }
    // Lo mismo que el panel: aplica (autoguardado, historial, tabulador) y guarda ui.json.
    ui.invoke_settings_changed();
}

/// Los botones: lo mismo que en el panel de Ajustes.
fn run_action(ui: &MainWindow, key: &str) {
    match key {
        "colabide.lsp_status" => ui.invoke_command("lsp-status".into()),
        "colabide.register_links" => ui.invoke_command("register-links".into()),
        "colabide.save_service" => ui.invoke_save_service(ui.get_set_alias(), ui.get_set_port(), ui.get_set_download()),
        "colabide.ext_reload" => ui.invoke_command("ext-reload".into()),
        "colabide.ext_import" => ui.invoke_ext_import(),
        "colabide.mcp_list" => ui.invoke_mcp_action("list".into(), "".into()),
        "colabide.mcp_install" => ui.invoke_mcp_action("install".into(), "".into()),
        "colabide.key_reset" => ui.invoke_key_reset(),
        "colabide.panel" | "colabide.ext_view" => {
            let view = if key == "colabide.panel" { "settings" } else { "extensions" };
            close(ui);
            ui.set_show_left(true);
            ui.set_left_view(view.into());
            ui.invoke_command(format!("opened:{view}").into());
            ui.invoke_settings_changed();
            return;
        }
        _ => {}
    }
    render(ui);
}

// ---------------- estado y pintado ----------------

#[derive(Default)]
struct State {
    /// Ajustes de las extensiones (de vscode.config_schema) y sus categorías.
    ext: Vec<Item>,
    ext_cats: Vec<(String, String)>,
    /// Lo que se pinta ahora: ajustes del IDE recién leídos + los de las extensiones.
    items: Vec<Item>,
    model: Option<Rc<VecModel<SetRow>>>,
    /// Clave del ajuste JSON que se está editando.
    editing: Option<String>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn to_row(it: &Item, editing: bool) -> SetRow {
    let kind = match it.kind {
        Kind::Bool => "bool",
        Kind::Number { .. } => "number",
        Kind::Text => "text",
        Kind::Enum => "enum",
        Kind::Json => "json",
        Kind::Action => "action",
        Kind::Info => "info",
        Kind::Key => "key",
    };
    let text = match it.kind {
        Kind::Json if editing => serde_json::to_string_pretty(&it.value).unwrap_or_default(),
        Kind::Json => short(&it.value.to_string(), 200),
        _ => show_value(&it.value),
    };
    SetRow {
        key: it.key.as_str().into(),
        cat: it.cat.as_str().into(),
        cat_label: it.cat_label.as_str().into(),
        title: it.title.as_str().into(),
        desc: it.desc.as_str().into(),
        kind: kind.into(),
        on: it.value.as_bool().unwrap_or(false),
        text: text.into(),
        options: ModelRc::new(VecModel::from(it.options.iter().map(|o| SharedString::from(o.as_str())).collect::<Vec<_>>())),
        index: it.index(),
        int_only: matches!(it.kind, Kind::Number { int: true, min: Some(m), .. } if m >= 0.0),
        label: it.label.as_str().into(),
        modified: it.modified(),
        deprecated: it.deprecated.as_str().into(),
        editing,
    }
}

fn header(label: &str, cat: &str) -> SetRow {
    SetRow { key: format!("#{cat}").into(), cat: cat.into(), title: label.into(), kind: "header".into(), index: -1, ..Default::default() }
}

/// ¿Misma fila? (las opciones se comparan por contenido: cada ModelRc nuevo es distinto).
fn same_row(a: &SetRow, b: &SetRow) -> bool {
    a.key == b.key
        && a.kind == b.kind
        && a.title == b.title
        && a.desc == b.desc
        && a.cat_label == b.cat_label
        && a.on == b.on
        && a.text == b.text
        && a.index == b.index
        && a.modified == b.modified
        && a.editing == b.editing
        && a.label == b.label
        && a.deprecated == b.deprecated
        && a.options.row_count() == b.options.row_count()
        && a.options.iter().zip(b.options.iter()).all(|(x, y)| x == y)
}

fn cat_name(st: &State, cat: &str) -> String {
    IDE_CATS.iter().find(|c| c.0 == cat).map(|c| c.1.to_string()).or_else(|| st.ext_cats.iter().find(|c| c.0 == cat).map(|c| c.1.clone())).unwrap_or_default()
}

/// Vuelve a leer los ajustes del IDE y pinta categorías y filas con la búsqueda actual.
/// Si las filas son las mismas, sólo cambian las que cambiaron (no se pierde el foco).
fn render(ui: &MainWindow) {
    let g = ui.global::<Ajustes>();
    let ide = ide_items(ui);
    let query = g.get_query().to_string();
    let cat = g.get_cat().to_string();
    let (cats, rows_new, shown) = ST.with(|st| {
        let mut st = st.borrow_mut();
        let mut items = ide;
        items.extend(st.ext.iter().cloned());
        st.items = items;
        let st: &State = &st;
        let hits = filter(&st.items, &query, "");
        let count = |c: &str| hits.iter().filter(|&&i| st.items[i].cat == c).count() as i32;
        let mut cats = vec![SetCat { id: "".into(), label: "Todo".into(), count: hits.len() as i32 }];
        for (id, label) in IDE_CATS.iter().map(|(a, b)| (a.to_string(), b.to_string())).chain(st.ext_cats.iter().cloned()) {
            cats.push(SetCat { id: id.as_str().into(), label: label.as_str().into(), count: count(id.as_str()) });
        }
        let mut out: Vec<SetRow> = vec![];
        let mut last_cat = String::new();
        let mut shown = 0;
        for &i in hits.iter().filter(|&&i| cat.is_empty() || st.items[i].cat == cat) {
            let it = &st.items[i];
            if it.cat != last_cat {
                last_cat = it.cat.clone();
                out.push(header(&cat_name(st, &it.cat), &it.cat));
            }
            out.push(to_row(it, st.editing.as_deref() == Some(it.key.as_str())));
            shown += 1;
        }
        (cats, out, shown)
    });
    g.set_cats(ModelRc::new(VecModel::from(cats)));
    g.set_shown(shown);
    let same = ST.with(|st| {
        let st = st.borrow();
        st.model.as_ref().filter(|m| m.row_count() == rows_new.len() && (0..rows_new.len()).all(|i| m.row_data(i).is_some_and(|r| r.key == rows_new[i].key))).cloned()
    });
    match same {
        Some(m) => {
            for (i, r) in rows_new.into_iter().enumerate() {
                if !m.row_data(i).is_some_and(|old| same_row(&old, &r)) {
                    m.set_row_data(i, r);
                }
            }
        }
        None => {
            let m = Rc::new(VecModel::from(rows_new));
            g.set_rows(ModelRc::from(m.clone()));
            ST.with(|st| st.borrow_mut().model = Some(m));
        }
    }
}

fn item(key: &str) -> Option<Item> {
    ST.with(|st| st.borrow().items.iter().find(|i| i.key == key).cloned())
}

/// Guarda un valor ya validado: los del IDE en el acto; los de extensiones, en colabide-go.
fn set_value(ui: &MainWindow, rpc: &Rpc, it: &Item, v: Value) {
    let g = ui.global::<Ajustes>();
    g.set_msg("".into());
    if it.cat.starts_with("ext:") {
        let unchanged = it.value == v;
        ST.with(|st| {
            let mut st = st.borrow_mut();
            if let Some(e) = st.ext.iter_mut().find(|e| e.key == it.key) {
                e.value = v.clone();
            }
            if st.editing.as_deref() == Some(it.key.as_str()) {
                st.editing = None;
            }
        });
        if !unchanged {
            rpc.call("vscode.config_set", json!({ "key": it.key, "value": v }));
        }
    } else {
        if it.value == v {
            return;
        }
        apply_ide(ui, &it.key, &v);
    }
    render(ui);
}

fn reset(ui: &MainWindow, rpc: &Rpc, key: &str) {
    let Some(it) = item(key) else { return };
    if it.cat.starts_with("ext:") {
        ST.with(|st| {
            if let Some(e) = st.borrow_mut().ext.iter_mut().find(|e| e.key == key) {
                e.value = e.default.clone();
            }
        });
        rpc.call("vscode.config_set", json!({ "key": key, "reset": true }));
        render(ui);
    } else if !it.default.is_null() && it.kind != Kind::Key {
        set_value(ui, rpc, &it, it.default.clone());
    }
}

pub fn is_open(ui: &MainWindow) -> bool {
    ui.global::<Ajustes>().get_open()
}

/// Abre el overlay: lee los ajustes del IDE y pide los de las extensiones.
pub fn open(ui: &MainWindow, rpc: &Rpc) {
    let g = ui.global::<Ajustes>();
    g.set_msg("".into());
    g.set_open(true);
    rpc.call("vscode.config_schema", json!({}));
    // Lo mismo que pedía el panel al abrirse (servidores de lenguaje y MCP).
    rpc.call("lsp.status", json!({}));
    rpc.call("mcp.servers", json!({}));
    render(ui);
}

pub fn close(ui: &MainWindow) {
    ui.global::<Ajustes>().set_open(false);
    ST.with(|st| st.borrow_mut().editing = None);
    if !ui.get_key_capture().is_empty() {
        ui.set_key_capture("".into());
    }
}

/// Ctrl+, y el botón de Ajustes.
pub fn toggle(ui: &MainWindow, rpc: &Rpc) {
    if is_open(ui) { close(ui) } else { open(ui, rpc) }
}

/// Respuestas de colabide-go a vscode.config_*.
pub fn on_result(ui: &MainWindow, method: &str, res: &Value) {
    match method {
        "vscode.config_schema" => {
            let (items, cats) = ext_items(res);
            ST.with(|st| {
                let mut st = st.borrow_mut();
                st.ext = items;
                st.ext_cats = cats;
            });
        }
        "vscode.config_set" => {
            let key = res["key"].as_str().unwrap_or_default();
            let v = res.get("value").cloned().unwrap_or(Value::Null);
            ST.with(|st| {
                if let Some(e) = st.borrow_mut().ext.iter_mut().find(|e| e.key == key) {
                    e.value = if v.is_null() { e.default.clone() } else { v };
                }
            });
            let live = res["live"].as_bool() == Some(true);
            ui.global::<Ajustes>().set_msg(if live { "".into() } else { "Guardado en vscode-settings.json: las extensiones lo usarán al arrancar.".into() });
        }
        _ => return,
    }
    if is_open(ui) {
        render(ui);
    }
}

pub fn on_error(ui: &MainWindow, rpc: &Rpc, method: &str, text: &str) {
    ui.global::<Ajustes>().set_msg(format!("⚠ {text}").into());
    // El valor no se guardó: se vuelven a pedir los de verdad.
    if method == "vscode.config_set" {
        rpc.call("vscode.config_schema", json!({}));
    }
}

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let g = ui.global::<Ajustes>();
    let w = ui.as_weak();
    g.on_search(move |q| {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Ajustes>();
        g.set_query(q);
        // Al buscar se mira en todas las categorías (como VS Code).
        g.set_cat("".into());
        render(&ui);
    });
    let w = ui.as_weak();
    g.on_pick_cat(move |c| {
        let Some(ui) = w.upgrade() else { return };
        ui.global::<Ajustes>().set_cat(c);
        render(&ui);
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_set_bool(move |k, b| {
        let Some(ui) = w.upgrade() else { return };
        if let Some(it) = item(&k) {
            set_value(&ui, &r, &it, json!(b));
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_set_text(move |k, t| {
        let Some(ui) = w.upgrade() else { return };
        let Some(it) = item(&k) else { return };
        // Sin cambios (p. ej. al salir del campo sin tocarlo): nada que guardar.
        if it.kind != Kind::Json && show_value(&it.value) == t.as_str() {
            return;
        }
        match parse_input(&it, &t) {
            Ok(v) => set_value(&ui, &r, &it, v),
            Err(e) => {
                ui.global::<Ajustes>().set_msg(format!("⚠ {}: {e}", it.title).into());
                render(&ui);
            }
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_set_index(move |k, i| {
        let Some(ui) = w.upgrade() else { return };
        let Some(it) = item(&k) else { return };
        if let Some(v) = it.values.get(i.max(0) as usize).cloned() {
            set_value(&ui, &r, &it, v);
        }
    });
    let (r, w) = (rpc.clone(), ui.as_weak());
    g.on_action(move |a, k| {
        let Some(ui) = w.upgrade() else { return };
        match a.as_str() {
            "run" => run_action(&ui, &k),
            "reset" => reset(&ui, &r, &k),
            "json-edit" => {
                ST.with(|st| st.borrow_mut().editing = Some(k.to_string()));
                render(&ui);
            }
            "json-cancel" => {
                ST.with(|st| st.borrow_mut().editing = None);
                render(&ui);
            }
            _ => {}
        }
    });
    let w = ui.as_weak();
    g.on_close(move || {
        if let Some(ui) = w.upgrade() {
            close(&ui);
        }
    });
    let w = ui.as_weak();
    g.on_refresh(move || {
        if let Some(ui) = w.upgrade() {
            if is_open(&ui) {
                render(&ui);
            }
        }
    });
}

// ---------------- sólo pruebas ----------------

/// Estado para las pruebas (src/guia.rs).
#[cfg(feature = "pruebas")]
pub fn test_state(ui: &MainWindow) -> Value {
    let g = ui.global::<Ajustes>();
    let rows: Vec<String> = g
        .get_rows()
        .iter()
        .filter(|r| r.kind != "header")
        .take(15)
        .map(|r| format!("{} = {}{}", r.key, if r.kind == "bool" { r.on.to_string() } else { r.text.to_string() }, if r.modified { " *" } else { "" }))
        .collect();
    json!({
        "open": g.get_open(), "cat": g.get_cat().as_str(), "query": g.get_query().as_str(), "visibles": g.get_shown(),
        "cats": g.get_cats().iter().map(|c| format!("{} ({})", c.label, c.count)).collect::<Vec<_>>(),
        "msg": g.get_msg().as_str(), "rows": rows,
    })
}

/// Órdenes de prueba: ajustes:abrir | ajustes:cerrar | ajustes:buscar:<texto> | ajustes:cat:<id>
/// | ajustes:cambiar:<clave>=<valor> | ajustes:restablecer:<clave>
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, rpc: &Rpc, c: &str) {
    let (what, arg) = c.split_once(':').unwrap_or((c, ""));
    match what {
        "abrir" => open(ui, rpc),
        "cerrar" => close(ui),
        "buscar" => ui.global::<Ajustes>().invoke_search(arg.into()),
        "cat" => ui.global::<Ajustes>().invoke_pick_cat(arg.into()),
        "restablecer" => reset(ui, rpc, arg),
        "cambiar" => {
            let (k, v) = arg.split_once('=').unwrap_or((arg, ""));
            match item(k) {
                Some(it) => match parse_input(&it, v) {
                    Ok(val) => set_value(ui, rpc, &it, val),
                    Err(e) => ui.global::<Ajustes>().set_msg(format!("⚠ {e}").into()),
                },
                None => ui.global::<Ajustes>().set_msg(format!("⚠ no hay ajuste {k}").into()),
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esquema() -> Value {
        json!({
            "path": "/tmp/vscode-settings.json",
            "values": {"demo.analysis.typeCheckingMode": "strict", "demo.tam": 6},
            "sections": [{
                "ext": "yo.demo", "ext_name": "Demo", "title": "Demo",
                "props": [
                    {"key": "demo.analysis.typeCheckingMode", "type": "string", "enum": ["off", "basic", "strict"],
                     "enum_descriptions": ["Nada", "", "Todo **estricto**"], "default": "basic", "description": "Modo de **comprobación** de tipos"},
                    {"key": "demo.activo", "type": "boolean", "default": true, "description": "Activa la [extensión](https://x.y)"},
                    {"key": "demo.tam", "type": "integer", "default": 4, "minimum": 1, "maximum": 8},
                    {"key": "demo.ratio", "type": "number", "default": 0.5},
                    {"key": "demo.ruta", "type": "string", "default": "", "deprecated": "Usa demo.rutas"},
                    {"key": "demo.rutas", "type": "array", "default": []},
                    {"key": "demo.mapa", "type": "object", "default": {}}
                ]
            }]
        })
    }

    #[test]
    fn esquema_de_extensiones_a_ajustes() {
        let (items, cats) = ext_items(&esquema());
        assert_eq!(cats, vec![("ext:yo.demo".to_string(), "Demo".to_string())]);
        assert_eq!(items.len(), 7);
        let modo = &items[0];
        assert_eq!(modo.kind, Kind::Enum);
        assert_eq!(modo.cat_label, "Demo › Analysis");
        assert_eq!(modo.title, "Type Checking Mode");
        assert_eq!(modo.desc, "Modo de comprobación de tipos");
        assert_eq!(modo.value, json!("strict"));
        assert_eq!(modo.index(), 2);
        assert!(modo.modified());
        assert_eq!(modo.options[2], "strict — Todo estricto");
        assert_eq!(modo.options[1], "basic");
        assert_eq!(items[1].kind, Kind::Bool);
        assert_eq!(items[1].desc, "Activa la extensión");
        assert!(!items[1].modified());
        assert_eq!(items[2].kind, Kind::Number { min: Some(1.0), max: Some(8.0), int: true });
        assert_eq!(items[2].value, json!(6));
        assert!(items[2].modified());
        assert_eq!(items[3].kind, Kind::Number { min: None, max: None, int: false });
        assert_eq!(items[4].deprecated, "Usa demo.rutas");
        assert_eq!(items[5].kind, Kind::Json);
        assert_eq!(items[5].label, "Editar en settings.json");
        assert_eq!(items[6].kind, Kind::Json);
    }

    #[test]
    fn filtro_de_busqueda() {
        let (items, _) = ext_items(&esquema());
        // Sin búsqueda: todos; por categoría: sólo los suyos.
        assert_eq!(filter(&items, "", "").len(), 7);
        assert_eq!(filter(&items, "", "editor").len(), 0);
        assert_eq!(filter(&items, "", "ext:yo.demo").len(), 7);
        // Por título, clave, descripción y opciones; sin tildes ni mayúsculas; varias palabras.
        assert_eq!(filter(&items, "type checking", ""), vec![0]);
        assert_eq!(filter(&items, "COMPROBACION", ""), vec![0]);
        assert_eq!(filter(&items, "demo.tam", ""), vec![2]);
        assert_eq!(filter(&items, "estricto", ""), vec![0]);
        assert_eq!(filter(&items, "extension activa", ""), vec![1]);
        assert!(filter(&items, "no existe nada", "").is_empty());
        let fuente = Item::new("editor", "colabide.font_size", "Tamaño de fuente", "", Kind::Bool).finish();
        assert!(matches(&fuente, "tamano"));
        assert!(matches(&fuente, "  fuente   TAMAÑO "));
    }

    #[test]
    fn titulos_legibles() {
        assert_eq!(humanize("typeCheckingMode"), "Type Checking Mode");
        assert_eq!(humanize("max_line-length"), "Max Line Length");
        assert_eq!(humanize("python"), "Python");
        assert_eq!(split_title("editor.fontSize"), ("Editor".to_string(), "Font Size".to_string()));
        assert_eq!(split_title("solo"), (String::new(), "Solo".to_string()));
    }

    #[test]
    fn valores_escritos() {
        let (items, _) = ext_items(&esquema());
        let tam = &items[2];
        assert_eq!(parse_input(tam, "5"), Ok(json!(5)));
        assert!(parse_input(tam, "9").is_err());
        assert!(parse_input(tam, "0").is_err());
        assert!(parse_input(tam, "2.5").is_err());
        assert!(parse_input(tam, "abc").is_err());
        assert_eq!(parse_input(&items[3], "0,75"), Ok(json!(0.75)));
        assert_eq!(parse_input(&items[0], "off"), Ok(json!("off")));
        assert_eq!(parse_input(&items[0], "1"), Ok(json!("basic")));
        assert!(parse_input(&items[0], "medio").is_err());
        assert_eq!(parse_input(&items[1], "false"), Ok(json!(false)));
        assert_eq!(parse_input(&items[5], "[\"a\", \"b\"]"), Ok(json!(["a", "b"])));
        assert!(parse_input(&items[5], "{\"a\": 1}").is_err());
        assert!(parse_input(&items[6], "{roto").is_err());
        assert_eq!(parse_input(&items[4], " con espacios "), Ok(json!(" con espacios ")));
        assert_eq!(show_value(&json!(13.0)), "13");
        assert_eq!(show_value(&json!(0.5)), "0.5");
    }

    #[test]
    fn escritura_atomica_y_limite() {
        let dir = std::env::temp_dir().join(format!("colabide-ajustes-{}", std::process::id()));
        let f = dir.join("sub").join("ui.json");
        write_atomic(&f, b"{\"largo\": \"muy largo\"}").unwrap();
        write_atomic(&f, b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{}");
        // No quedan temporales.
        let sueltos = std::fs::read_dir(f.parent().unwrap()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains(".tmp-")).count();
        assert_eq!(sueltos, 0);
        assert_eq!(read_limited(&f, 10).unwrap(), "{}");
        std::fs::write(&f, vec![b' '; 20]).unwrap();
        assert!(read_limited(&f, 10).is_err());
        assert!(read_limited(&dir.join("no-existe.json"), 10).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
