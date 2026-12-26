//! Extensiones (Fase 5).
//!
//! Una extensión es una carpeta en `<datos>/extensions/<id>/` con un `extension.toml`:
//!
//! ```toml
//! id = "mayusculas"
//! name = "Mayúsculas"
//! version = "0.1.0"
//! description = "Pasa la selección a mayúsculas"
//! permissions = ["read", "write"]      # leer el documento activo / proponer cambios
//!                                      # "project": listar y leer otros archivos del proyecto
//! wasm = "extension.wasm"              # opcional: sólo si trae comandos
//!
//! [[commands]]
//! id = "upper"                         # en la paleta como "mayusculas.upper"
//! title = "Pasar a mayúsculas"
//!
//! [[snippets]]
//! language = "python"
//! prefix = "main"
//! body = "if __name__ == \"__main__\":\n    $0"
//!
//! [lsp]
//! python = ["pylsp"]                   # servidor de lenguaje (settings.json manda sobre esto)
//!
//! [[grammars]]
//! language = "python"
//! highlights = "queries/python.scm"    # consultas Tree-sitter extra para nuestras gramáticas
//!
//! [[textmate]]                         # gramática TextMate (.tmLanguage.json) para un lenguaje
//! scope = "source.lua"                 # sin Tree-sitter (las de VS Code se usan directamente)
//! path = "syntaxes/lua.tmLanguage.json"
//! extensions = [".lua"]
//! ```
//!
//! Lo declarativo (snippets, LSP, consultas) no ejecuta nada. El código va en WASM y corre
//! con wasmi (intérprete pequeño) con límite de instrucciones (fuel) y de memoria, sin red
//! ni disco: sólo recibe lo que sus permisos dejan ver y devuelve acciones.
//!
//! ABI v1 del módulo: exporta `memory`, `alloc(len: i32) -> i32` y
//! `run(ptr: i32, len: i32) -> i64` (puntero << 32 | largo de la respuesta).
//! Entrada: JSON {"command", "path", "selection": [a, b], "len"}, un byte 0 y, si tiene
//! `read`, el texto tal cual (UTF-8, sin escapar: los offsets en bytes valen directamente).
//! Salida (JSON): {"edits": [[a, b, "texto"]], "select": [a, b], "message"}.
//! Importaciones (`colabide`): `log(ptr, len)`; con `project`: `list_files() -> i64` (JSON con
//! las rutas) y `read_file(ptr, len) -> i64` (texto de esa ruta relativa). Ambas devuelven
//! puntero << 32 | largo de memoria pedida con `alloc`, o negativo: -1 sin permiso, -2 error
//! (no existe, binario, demasiado grande, sin permiso en la sala), -3 límite superado.
//! Leen con los permisos de sala del usuario: un invitado lee a través del anfitrión.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Instrucciones por ejecución de comando (~0,1–0,5 s en un i5 de 4.ª generación).
const FUEL: u64 = 200_000_000;
/// Memoria lineal máxima de una extensión.
const MEMORY_MAX: usize = 64 << 20;
/// Tamaño máximo de una extensión al instalarla.
const INSTALL_MAX: u64 = 32 << 20;
const PERMISSIONS: &[&str] = &["read", "write", "project"];
/// Lecturas de archivos por ejecución y bytes en total.
const MAX_READS: u32 = 256;
const MAX_READ_BYTES: usize = 64 << 20;

/// Acceso a los archivos del proyecto: ("list", "") o ("read", ruta) → texto.
pub type FileAccess = Box<dyn Fn(&str, &str) -> Result<String, String> + Send + Sync>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub wasm: Option<String>,
    #[serde(default)]
    pub commands: Vec<Command>,
    #[serde(default)]
    pub snippets: Vec<Snippet>,
    #[serde(default)]
    pub lsp: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub grammars: Vec<GrammarQuery>,
    #[serde(default)]
    pub themes: Vec<ThemeDef>,
    #[serde(default)]
    pub textmate: Vec<TextMateDef>,
}

/// Gramática TextMate: sólo datos (expresiones regulares), sin código.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextMateDef {
    pub scope: String,
    pub path: String,
    /// Extensiones (".lua") o nombres de archivo ("Makefile").
    pub extensions: Vec<String>,
}

const TEXTMATE_MAX: u64 = 4 << 20;

fn check_textmate(dir: &Path, t: &TextMateDef) -> Result<PathBuf, String> {
    let p = inner_path(dir, &t.path)?;
    if t.extensions.is_empty() || t.extensions.iter().any(|e| e.is_empty() || e.contains('/')) {
        return Err(format!("textmate {}: extensiones no válidas", t.scope));
    }
    let meta = std::fs::metadata(&p).map_err(|e| format!("{}: {e}", t.path))?;
    if meta.len() > TEXTMATE_MAX {
        return Err(format!("{}: demasiado grande", t.path));
    }
    let v: Value = serde_json::from_slice(&std::fs::read(&p).map_err(|e| format!("{}: {e}", t.path))?)
        .map_err(|e| format!("{}: no es JSON: {e}", t.path))?;
    if v["scopeName"].as_str() != Some(t.scope.as_str()) {
        return Err(format!("{}: scopeName no es {}", t.path, t.scope));
    }
    Ok(p)
}

/// Tema de color: sólo colores, sin código. Las claves que falten se toman de `base`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeDef {
    pub id: String,
    pub name: String,
    /// "dark" o "light"
    pub base: String,
    #[serde(default)]
    pub colors: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub syntax: std::collections::BTreeMap<String, String>,
}

const THEME_UI_KEYS: &[&str] = &[
    "bg", "panel", "elevated", "border", "text", "muted", "accent", "ok", "warn", "error", "hover", "selected", "selection",
    "popup", "overlay", "shadow", "find", "added", "modified", "removed",
];
const THEME_SYNTAX_KEYS: &[&str] =
    &["text", "keyword", "type", "string", "comment", "number", "function", "macro", "variable", "constant", "interpolation"];

fn hex_color_ok(s: &str) -> bool {
    s.strip_prefix('#').is_some_and(|h| (h.len() == 6 || h.len() == 8) && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl ThemeDef {
    fn validate(&self) -> Result<(), String> {
        if !ident_ok(&self.id) {
            return Err(format!("id de tema no válido: {}", self.id));
        }
        if self.name.trim().is_empty() || self.name.chars().count() > 40 {
            return Err(format!("tema {}: falta el nombre (máx. 40)", self.id));
        }
        if self.base != "dark" && self.base != "light" {
            return Err(format!("tema {}: base debe ser \"dark\" o \"light\"", self.id));
        }
        for (map, keys, what) in [(&self.colors, THEME_UI_KEYS, "colors"), (&self.syntax, THEME_SYNTAX_KEYS, "syntax")] {
            for (k, v) in map {
                if !keys.contains(&k.as_str()) {
                    return Err(format!("tema {}: {what}.{k} no existe (válidos: {})", self.id, keys.join(", ")));
                }
                if !hex_color_ok(v) {
                    return Err(format!("tema {}: {what}.{k} = {v:?} (usa #rrggbb o #rrggbbaa)", self.id));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snippet {
    pub language: String,
    pub prefix: String,
    pub body: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrammarQuery {
    pub language: String,
    pub highlights: String,
}

fn ident_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

/// Ruta relativa dentro de la extensión (sin "..", sin absolutas).
fn inner_path(dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if rel.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("ruta no válida en la extensión: {rel}"));
    }
    Ok(dir.join(p))
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Self, String> {
        let m: Manifest = toml::from_str(text).map_err(|e| format!("extension.toml: {e}"))?;
        m.validate()?;
        Ok(m)
    }

    fn validate(&self) -> Result<(), String> {
        if !ident_ok(&self.id) {
            return Err("id: sólo minúsculas, números, - y _ (máx. 64)".into());
        }
        if self.name.trim().is_empty() || self.version.trim().is_empty() {
            return Err("faltan name o version".into());
        }
        if let Some(p) = self.permissions.iter().find(|p| !PERMISSIONS.contains(&p.as_str())) {
            return Err(format!("permiso desconocido: {p} (válidos: {})", PERMISSIONS.join(", ")));
        }
        if !self.commands.is_empty() && self.wasm.is_none() {
            return Err("los comandos necesitan un módulo wasm".into());
        }
        if let Some(c) = self.commands.iter().find(|c| !ident_ok(&c.id)) {
            return Err(format!("id de comando no válido: {}", c.id));
        }
        for t in &self.themes {
            t.validate()?;
        }
        Ok(())
    }

    pub fn can(&self, perm: &str) -> bool {
        self.permissions.iter().any(|p| p == perm)
    }
}

struct Loaded {
    manifest: Manifest,
    dir: PathBuf,
    module: Option<wasmi::Module>,
}

pub struct ExtHub {
    engine: wasmi::Engine,
    dir: RwLock<Option<PathBuf>>,
    exts: RwLock<Vec<Loaded>>,
    /// Carpetas que no se pudieron cargar: (carpeta, motivo).
    broken: RwLock<Vec<(String, String)>>,
}

impl Default for ExtHub {
    fn default() -> Self {
        Self::new()
    }
}

/// Lo que ve la extensión en tiempo de ejecución.
struct Host {
    limits: wasmi::StoreLimits,
    logs: String,
    files: Option<FileAccess>,
    reads: u32,
    read_bytes: usize,
}

/// Copia `bytes` a memoria de la extensión (con su `alloc`): puntero << 32 | largo.
fn give(caller: &mut wasmi::Caller<'_, Host>, bytes: &[u8]) -> i64 {
    let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else { return -2 };
    let Some(alloc) = caller.get_export("alloc").and_then(|e| e.into_func()) else { return -2 };
    let Ok(alloc) = alloc.typed::<i32, i32>(&*caller) else { return -2 };
    let Ok(ptr) = alloc.call(&mut *caller, bytes.len() as i32) else { return -2 };
    if mem.write(&mut *caller, ptr as usize, bytes).is_err() {
        return -2;
    }
    ((ptr as u32 as i64) << 32) | bytes.len() as i64
}

/// Pide al core (`op`, `arg`) respetando permiso y límites; el resultado, a la memoria de la extensión.
fn host_files(caller: &mut wasmi::Caller<'_, Host>, op: &str, arg: &str) -> i64 {
    let res = {
        let h = caller.data_mut();
        let Some(f) = h.files.as_ref() else { return -1 };
        if h.reads >= MAX_READS {
            return -3;
        }
        h.reads += 1;
        f(op, arg)
    };
    match res {
        Ok(s) => {
            let h = caller.data_mut();
            h.read_bytes += s.len();
            if h.read_bytes > MAX_READ_BYTES {
                return -3;
            }
            give(caller, s.as_bytes())
        }
        Err(e) => {
            let h = caller.data_mut();
            if h.logs.len() < 64 * 1024 {
                h.logs.push_str(&format!("{op} {arg}: {e}\n"));
            }
            -2
        }
    }
}

impl ExtHub {
    pub fn new() -> Self {
        let mut cfg = wasmi::Config::default();
        cfg.consume_fuel(true);
        Self { engine: wasmi::Engine::new(&cfg), dir: RwLock::default(), exts: RwLock::default(), broken: RwLock::default() }
    }

    pub fn set_dir(&self, dir: PathBuf) {
        *self.dir.write().unwrap_or_else(|e| e.into_inner()) = Some(dir);
        self.reload();
    }

    fn dir(&self) -> Option<PathBuf> {
        self.dir.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn load(&self, dir: &Path) -> Result<Loaded, String> {
        let text = std::fs::read_to_string(dir.join("extension.toml")).map_err(|e| format!("extension.toml: {e}"))?;
        let manifest = Manifest::parse(&text)?;
        let module = match &manifest.wasm {
            Some(w) => {
                let bytes = std::fs::read(inner_path(dir, w)?).map_err(|e| format!("{w}: {e}"))?;
                Some(wasmi::Module::new(&self.engine, &bytes).map_err(|e| format!("{w}: módulo no válido: {e}"))?)
            }
            None => None,
        };
        for g in &manifest.grammars {
            inner_path(dir, &g.highlights)?;
        }
        for t in &manifest.textmate {
            check_textmate(dir, t)?;
        }
        Ok(Loaded { manifest, dir: dir.to_path_buf(), module })
    }

    /// Vuelve a leer la carpeta de extensiones.
    pub fn reload(&self) {
        let mut ok = Vec::new();
        let mut broken = Vec::new();
        if let Some(Ok(rd)) = self.dir().map(std::fs::read_dir) {
            let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
            dirs.sort();
            for d in dirs {
                let name = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                match self.load(&d) {
                    Ok(l) => ok.push(l),
                    Err(e) => broken.push((name, e)),
                }
            }
        }
        *self.exts.write().unwrap_or_else(|e| e.into_inner()) = ok;
        *self.broken.write().unwrap_or_else(|e| e.into_inner()) = broken;
    }

    /// Para la UI: extensiones con lo que aportan (las consultas, ya leídas).
    pub fn list(&self) -> Value {
        let exts = self.exts.read().unwrap_or_else(|e| e.into_inner());
        let items: Vec<Value> = exts
            .iter()
            .map(|l| {
                let m = &l.manifest;
                let grammars: Vec<Value> = m
                    .grammars
                    .iter()
                    .filter_map(|g| {
                        let q = std::fs::read_to_string(inner_path(&l.dir, &g.highlights).ok()?).ok()?;
                        Some(json!({ "language": g.language, "highlights": q }))
                    })
                    .collect();
                let textmate: Vec<Value> = m
                    .textmate
                    .iter()
                    .filter_map(|t| {
                        let p = inner_path(&l.dir, &t.path).ok()?;
                        Some(json!({ "scope": t.scope, "extensions": t.extensions, "path": p.to_string_lossy() }))
                    })
                    .collect();
                let commands: Vec<Value> =
                    m.commands.iter().map(|c| json!({ "id": format!("{}.{}", m.id, c.id), "title": c.title })).collect();
                json!({
                    "id": m.id, "name": m.name, "version": m.version, "description": m.description,
                    "permissions": m.permissions, "commands": commands, "snippets": m.snippets,
                    "lsp": m.lsp, "grammars": grammars, "textmate": textmate,
                    "themes": m.themes.iter().map(|t| json!({
                        "id": format!("{}.{}", m.id, t.id), "name": t.name, "base": t.base,
                        "colors": t.colors, "syntax": t.syntax,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        let broken: Vec<Value> = self
            .broken
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(d, e)| json!({ "dir": d, "error": e }))
            .collect();
        json!({ "extensions": items, "broken": broken, "dir": self.dir() })
    }

    /// Servidores de lenguaje que aportan las extensiones: lenguaje → (comando, id).
    pub fn lsp_servers(&self) -> HashMap<String, (Vec<String>, String)> {
        let mut out = HashMap::new();
        for l in self.exts.read().unwrap_or_else(|e| e.into_inner()).iter() {
            for (lang, cmd) in &l.manifest.lsp {
                if !cmd.is_empty() && ext_lsp_allowed(cmd) {
                    out.entry(lang.clone()).or_insert_with(|| (cmd.clone(), l.manifest.id.clone()));
                }
            }
        }
        out
    }

    /// Servidores pedidos por extensiones que NO se usan (programa no reconocido): para avisar.
    pub fn lsp_refused(&self) -> Vec<(String, String, Vec<String>)> {
        let mut out = Vec::new();
        for l in self.exts.read().unwrap_or_else(|e| e.into_inner()).iter() {
            for (lang, cmd) in &l.manifest.lsp {
                if !cmd.is_empty() && !ext_lsp_allowed(cmd) {
                    out.push((l.manifest.id.clone(), lang.clone(), cmd.clone()));
                }
            }
        }
        out
    }

    /// Copia la carpeta `src` a las extensiones (sustituye la versión anterior).
    pub fn install(&self, src: &Path) -> Result<Value, String> {
        let dir = self.dir().ok_or("no hay carpeta de extensiones")?;
        let src = src.canonicalize().map_err(|e| format!("{}: {e}", src.display()))?;
        let loaded = self.load(&src)?; // valida manifiesto y módulo antes de copiar nada
        let id = loaded.manifest.id.clone();
        let mut total = 0u64;
        let mut files = Vec::new();
        collect(&src, &src, &mut files, &mut total)?;
        if total > INSTALL_MAX {
            return Err(format!("la extensión ocupa {} MB (máx. {})", total >> 20, INSTALL_MAX >> 20));
        }
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(".{id}.tmp"));
        let _ = std::fs::remove_dir_all(&tmp);
        for rel in &files {
            let to = tmp.join(rel);
            if let Some(p) = to.parent() {
                std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            std::fs::copy(src.join(rel), &to).map_err(|e| format!("{}: {e}", rel.display()))?;
        }
        let dest = dir.join(&id);
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
        self.reload();
        Ok(json!({ "installed": id, "version": loaded.manifest.version, "files": files.len() }))
    }

    pub fn remove(&self, id: &str) -> Result<Value, String> {
        if !ident_ok(id) {
            return Err("id no válido".into());
        }
        let dir = self.dir().ok_or("no hay carpeta de extensiones")?.join(id);
        if !dir.is_dir() {
            return Err(format!("no está instalada: {id}"));
        }
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        self.reload();
        Ok(json!({ "removed": id }))
    }

    /// Ejecuta `ext.comando` sobre el documento `path` (texto y selección en bytes).
    /// `files`: acceso a otros archivos (sólo se usa si la extensión tiene `project`).
    pub fn run(&self, command: &str, path: &str, text: &str, selection: (usize, usize), files: Option<FileAccess>) -> Result<Value, String> {
        let (ext_id, cmd) = command.split_once('.').ok_or("comando de extensión no válido")?;
        let exts = self.exts.read().unwrap_or_else(|e| e.into_inner());
        let l = exts.iter().find(|l| l.manifest.id == ext_id).ok_or_else(|| format!("no está instalada: {ext_id}"))?;
        if !l.manifest.commands.iter().any(|c| c.id == cmd) {
            return Err(format!("{ext_id} no tiene el comando {cmd}"));
        }
        let module = l.module.as_ref().ok_or("la extensión no trae módulo wasm")?;
        let text = if l.manifest.can("read") { text } else { "" };
        let mut input = json!({ "command": cmd, "path": path, "selection": [selection.0, selection.1], "len": text.len() })
            .to_string()
            .into_bytes();
        input.push(0);
        input.extend_from_slice(text.as_bytes());
        let files = files.filter(|_| l.manifest.can("project"));
        let out = self.call(module, &input, files)?;
        let mut v: Value = serde_json::from_str(&out).map_err(|e| format!("respuesta de {ext_id} no es JSON: {e}"))?;
        let edits = v["edits"].as_array().cloned().unwrap_or_default();
        if !edits.is_empty() {
            if !l.manifest.can("write") {
                return Err(format!("{ext_id} intentó editar sin el permiso write"));
            }
            check_edits(&edits, text.len())?;
        }
        v["edits"] = json!(edits);
        Ok(v)
    }

    fn call(&self, module: &wasmi::Module, input: &[u8], files: Option<FileAccess>) -> Result<String, String> {
        use wasmi::{Caller, Linker, Store, StoreLimitsBuilder};
        let limits = StoreLimitsBuilder::new().memory_size(MEMORY_MAX).instances(1).build();
        let host = Host { limits, logs: String::new(), files, reads: 0, read_bytes: 0 };
        let mut store = Store::new(&self.engine, host);
        store.limiter(|h| &mut h.limits);
        store.set_fuel(FUEL).map_err(|e| e.to_string())?;
        let mut linker = <Linker<Host>>::new(&self.engine);
        linker
            .func_wrap("colabide", "log", |caller: Caller<'_, Host>, ptr: i32, len: i32| {
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else { return };
                let mut buf = vec![0u8; (len.max(0) as usize).min(4096)];
                if mem.read(&caller, ptr as usize, &mut buf).is_ok() {
                    let mut caller = caller;
                    let logs = &mut caller.data_mut().logs;
                    if logs.len() < 64 * 1024 {
                        logs.push_str(&String::from_utf8_lossy(&buf));
                        logs.push('\n');
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        linker
            .func_wrap("colabide", "list_files", |mut caller: Caller<'_, Host>| -> i64 { host_files(&mut caller, "list", "") })
            .map_err(|e| e.to_string())?;
        linker
            .func_wrap("colabide", "read_file", |mut caller: Caller<'_, Host>, ptr: i32, len: i32| -> i64 {
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else { return -2 };
                let mut buf = vec![0u8; (len.max(0) as usize).min(4096)];
                if mem.read(&caller, ptr as usize, &mut buf).is_err() {
                    return -2;
                }
                let Ok(path) = String::from_utf8(buf) else { return -2 };
                host_files(&mut caller, "read", &path)
            })
            .map_err(|e| e.to_string())?;
        let err = |e: wasmi::Error| {
            let s = e.to_string();
            if s.contains("fuel") { "la extensión tardó demasiado (límite de instrucciones)".to_string() } else { format!("la extensión falló: {s}") }
        };
        let inst = linker.instantiate_and_start(&mut store, module).map_err(err)?;
        let mem = inst.get_memory(&store, "memory").ok_or("la extensión no exporta memory")?;
        let alloc = inst.get_typed_func::<i32, i32>(&store, "alloc").map_err(|_| "falta alloc(i32) -> i32")?;
        let run = inst.get_typed_func::<(i32, i32), i64>(&store, "run").map_err(|_| "falta run(i32, i32) -> i64")?;
        let ptr = alloc.call(&mut store, input.len() as i32).map_err(err)?;
        mem.write(&mut store, ptr as usize, input).map_err(|_| "alloc devolvió memoria no válida")?;
        let r = run.call(&mut store, (ptr, input.len() as i32)).map_err(err)? as u64;
        let (optr, olen) = ((r >> 32) as usize, (r & 0xffff_ffff) as usize);
        if olen > 16 << 20 {
            return Err("respuesta demasiado grande".into());
        }
        let mut out = vec![0u8; olen];
        mem.read(&store, optr, &mut out).map_err(|_| "respuesta fuera de la memoria")?;
        let logs = std::mem::take(&mut store.data_mut().logs);
        if !logs.is_empty() {
            tracing::info!(target: "ext", "{logs}");
        }
        String::from_utf8(out).map_err(|_| "respuesta no es UTF-8".into())
    }
}

/// Cambios ordenados, sin solaparse y dentro del texto.
fn check_edits(edits: &[Value], len: usize) -> Result<(), String> {
    let mut last = 0usize;
    for e in edits {
        let (a, b) = (e[0].as_u64().ok_or("edit sin inicio")? as usize, e[1].as_u64().ok_or("edit sin fin")? as usize);
        if a < last || b < a || b > len || !e[2].is_string() {
            return Err("la extensión propuso cambios no válidos".into());
        }
        last = b;
    }
    Ok(())
}

/// Archivos normales de la extensión (sin enlaces ni ocultos de control de versiones).
fn collect(root: &Path, dir: &Path, out: &mut Vec<PathBuf>, total: &mut u64) -> Result<(), String> {
    for e in std::fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let ft = e.file_type().map_err(|e| e.to_string())?;
        let name = e.file_name();
        if ft.is_symlink() || name == ".git" {
            continue;
        }
        let p = e.path();
        if ft.is_dir() {
            collect(root, &p, out, total)?;
        } else if ft.is_file() {
            *total += e.metadata().map(|m| m.len()).unwrap_or(0);
            if *total > INSTALL_MAX {
                return Err(format!("la extensión ocupa más de {} MB", INSTALL_MAX >> 20));
            }
            out.push(p.strip_prefix(root).map_err(|e| e.to_string())?.to_path_buf());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Extensión de prueba: "upper" pasa a mayúsculas (ASCII) el texto seleccionado.
    /// Responde {"edits":[[a,b,"TEXTO"]]} construyendo el JSON a mano en su memoria.
    /// La extensión de ejemplo del repositorio (también sirve de prueba del ABI).
    const UPPER_WAT: &str = include_str!("../../../examples/extensions/mayusculas/extension.wat");

    const LOOP_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 64))
  (func (export "run") (param i32 i32) (result i64) (loop $l (br $l)) (i64.const 0)))
"#;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("colabide-ext-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_ext(dir: &Path, id: &str, perms: &str, wat_src: &str) {
        std::fs::create_dir_all(dir.join("queries")).unwrap();
        std::fs::write(dir.join("extension.wasm"), wat::parse_str(wat_src).unwrap()).unwrap();
        std::fs::write(dir.join("queries/python.scm"), "(comment) @comment").unwrap();
        std::fs::write(
            dir.join("extension.toml"),
            format!(
                "id = \"{id}\"\nname = \"Prueba\"\nversion = \"0.1.0\"\npermissions = [{perms}]\nwasm = \"extension.wasm\"\n\n[[commands]]\nid = \"upper\"\ntitle = \"Mayúsculas\"\n\n[[snippets]]\nlanguage = \"python\"\nprefix = \"main\"\nbody = \"if __name__ == '__main__':\"\n\n[lsp]\npython = [\"pylsp\"]\n\n[[grammars]]\nlanguage = \"python\"\nhighlights = \"queries/python.scm\"\n"
            ),
        )
        .unwrap();
    }

    const LEER_WAT: &str = include_str!("../../../examples/extensions/leer-proyecto/extension.wat");

    fn fake_files() -> FileAccess {
        Box::new(|op, p| match (op, p) {
            ("list", _) => Ok(r#"["LEEME.md","src/main.go"]"#.into()),
            ("read", "LEEME.md") => Ok("# Hola\n".into()),
            _ => Err("no existe".into()),
        })
    }

    #[test]
    fn gramatica_textmate() {
        let hub = ExtHub::new();
        hub.set_dir(tmp("dir-tm"));
        let src = tmp("ext-lua");
        std::fs::create_dir_all(src.join("syntaxes")).unwrap();
        std::fs::write(src.join("syntaxes/lua.json"), r#"{"scopeName": "source.otro", "patterns": []}"#).unwrap();
        let toml = "id = \"lua\"\nname = \"Lua\"\nversion = \"1.0.0\"\n\n[[textmate]]\nscope = \"source.lua\"\npath = \"syntaxes/lua.json\"\nextensions = [\".lua\"]\n";
        std::fs::write(src.join("extension.toml"), toml).unwrap();
        // scopeName distinto → no se instala
        let err = hub.install(&src).unwrap_err();
        assert!(err.contains("scopeName"), "{err}");
        std::fs::write(src.join("syntaxes/lua.json"), r#"{"scopeName": "source.lua", "patterns": []}"#).unwrap();
        hub.install(&src).unwrap();
        let l = hub.list();
        let t = &l["extensions"][0]["textmate"][0];
        assert_eq!(t["scope"], "source.lua", "{l}");
        assert_eq!(t["extensions"][0], ".lua");
        assert!(t["path"].as_str().unwrap().ends_with("syntaxes/lua.json"));
    }

    #[test]
    fn temas() {
        let hub = ExtHub::new();
        hub.set_dir(tmp("dir-temas"));
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/extensions/tema-arena");
        hub.install(&src).unwrap();
        let l = hub.list();
        let t = &l["extensions"][0]["themes"];
        assert_eq!(t[0]["id"], "tema-arena.arena");
        assert_eq!(t[0]["base"], "light");
        assert_eq!(t[0]["colors"]["bg"], "#fbf6ec");
        assert_eq!(t[1]["syntax"]["keyword"], "#d68aa0");
        // Claves o colores mal escritos: no se instala y se dice por qué.
        let bad = tmp("tema-malo");
        for (extra, want) in [
            ("[themes.colors]\nfondo = \"#000000\"\n", "colors.fondo no existe"),
            ("[themes.syntax]\nkeyword = \"rojo\"\n", "usa #rrggbb"),
            ("", ""),
        ] {
            let base = if want.is_empty() { "medio" } else { "dark" };
            std::fs::write(
                bad.join("extension.toml"),
                format!("id = \"malo\"\nname = \"M\"\nversion = \"1\"\n\n[[themes]]\nid = \"t\"\nname = \"T\"\nbase = \"{base}\"\n\n{extra}"),
            )
            .unwrap();
            let e = hub.install(&bad).unwrap_err();
            assert!(e.contains(if want.is_empty() { "base debe ser" } else { want }), "{e}");
        }
    }

    #[test]
    fn leer_otros_archivos() {
        let hub = ExtHub::new();
        hub.set_dir(tmp("dir3"));
        for (id, perms) in [("con", "\"project\""), ("sin", "\"read\"")] {
            let src = tmp(id);
            make_ext(&src, id, perms, LEER_WAT);
            let t = std::fs::read_to_string(src.join("extension.toml")).unwrap().replace("id = \"upper\"", "id = \"leeme\"");
            std::fs::write(src.join("extension.toml"), t).unwrap();
            hub.install(&src).unwrap();
        }
        let out = hub.run("con.leeme", "a.py", "", (0, 0), Some(fake_files())).unwrap();
        assert_eq!(out["message"], "LEEME.md: 7 bytes");
        // Sin el permiso "project" no recibe el acceso aunque el core se lo ofrezca.
        let e = hub.run("sin.leeme", "a.py", "", (0, 0), Some(fake_files())).unwrap_err();
        assert!(e.contains("falló"), "{e}");
    }

    /// Genera examples/extensions/mayusculas/extension.wasm y comprueba su manifiesto.
    #[test]
    fn ejemplo_del_repositorio() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/extensions/mayusculas");
        let hub = ExtHub::new();
        for (name, src) in [("mayusculas", UPPER_WAT), ("leer-proyecto", LEER_WAT)] {
            let dir = dir.join("..").join(name);
            let wasm = wat::parse_str(src).unwrap();
            if std::fs::read(dir.join("extension.wasm")).ok().as_deref() != Some(&wasm[..]) {
                std::fs::write(dir.join("extension.wasm"), &wasm).unwrap();
            }
            assert_eq!(hub.load(&dir).unwrap().manifest.id, name);
        }
        assert_eq!(hub.load(&dir).unwrap().manifest.snippets[0].prefix, "ifmain");
    }

    #[test]
    fn manifiesto_valida() {
        assert!(Manifest::parse("id = \"x\"\nname = \"X\"\nversion = \"1\"").is_ok());
        assert!(Manifest::parse("id = \"X Y\"\nname = \"X\"\nversion = \"1\"").is_err());
        assert!(Manifest::parse("id = \"x\"\nname = \"X\"\nversion = \"1\"\npermissions = [\"net\"]").is_err());
        assert!(Manifest::parse("id = \"x\"\nname = \"X\"\nversion = \"1\"\n[[commands]]\nid = \"a\"\ntitle = \"A\"").is_err());
        assert!(Manifest::parse("id = \"x\"\nname = \"X\"\nversion = \"1\"\nraro = 1").is_err());
        assert!(inner_path(Path::new("/e"), "../x").is_err());
        assert!(inner_path(Path::new("/e"), "/etc/passwd").is_err());
    }

    #[test]
    fn instalar_ejecutar_y_quitar() {
        let src = tmp("src");
        make_ext(&src, "mayus", "\"read\", \"write\"", UPPER_WAT);
        let hub = ExtHub::new();
        hub.set_dir(tmp("dir"));
        let r = hub.install(&src).unwrap();
        assert_eq!(r["installed"], "mayus");
        let l = hub.list();
        assert_eq!(l["extensions"][0]["commands"][0]["id"], "mayus.upper");
        assert_eq!(l["extensions"][0]["grammars"][0]["highlights"], "(comment) @comment");
        assert_eq!(hub.lsp_servers()["python"].0, vec!["pylsp".to_string()]);
        // Saltos de línea y comillas antes: los offsets son del texto, no de su JSON.
        let out = hub.run("mayus.upper", "a.py", "\"x\"\nhola mundo", (9, 14), None).unwrap();
        assert_eq!(out["edits"], json!([[9, 14, "MUNDO"]]));
        assert!(hub.run("mayus.nada", "a.py", "x", (0, 0), None).is_err());
        hub.remove("mayus").unwrap();
        assert_eq!(hub.list()["extensions"], json!([]));
    }

    #[test]
    fn permisos_y_limites() {
        // Sin "write": no puede proponer cambios.
        let src = tmp("ro");
        make_ext(&src, "solo-leer", "\"read\"", UPPER_WAT);
        let hub = ExtHub::new();
        hub.set_dir(tmp("dir2"));
        hub.install(&src).unwrap();
        let e = hub.run("solo-leer.upper", "a.py", "hola", (0, 4), None).unwrap_err();
        assert!(e.contains("write"), "{e}");
        // Bucle infinito: lo corta el límite de instrucciones.
        let src = tmp("loop");
        make_ext(&src, "bucle", "", LOOP_WAT);
        hub.install(&src).unwrap();
        let t = std::time::Instant::now();
        let e = hub.run("bucle.upper", "a.py", "x", (0, 0), None).unwrap_err();
        assert!(e.contains("tardó demasiado"), "{e}");
        assert!(t.elapsed() < std::time::Duration::from_secs(10));
        // Una carpeta rota no impide cargar las demás.
        std::fs::create_dir_all(hub.dir().unwrap().join("rota")).unwrap();
        hub.reload();
        let l = hub.list();
        assert_eq!(l["extensions"].as_array().unwrap().len(), 2);
        assert_eq!(l["broken"][0]["dir"], "rota");
    }
}

/// Una extensión (wasm, sin permisos de sistema) sólo puede NOMBRAR un servidor de lenguaje
/// conocido que ya esté instalado: nada de `sh -c …`, rutas a binarios propios ni intérpretes.
/// Otro servidor lo pone el usuario a mano en Ajustes (settings.json → "lsp"), que manda.
pub fn ext_lsp_allowed(cmd: &[String]) -> bool {
    const KNOWN: &[&str] = &[
        "pylsp", "pyright-langserver", "basedpyright-langserver", "jedi-language-server", "ruff", "ruff-lsp",
        "gopls", "rust-analyzer", "typescript-language-server", "vtsls", "clangd", "ccls",
        "bash-language-server", "lua-language-server", "taplo", "vscode-json-language-server",
        "vscode-css-language-server", "vscode-html-language-server", "yaml-language-server", "marksman",
        "zls", "jdtls", "kotlin-language-server", "solargraph", "ruby-lsp", "intelephense", "phpactor",
        "elixir-ls", "haskell-language-server-wrapper", "ocamllsp", "dart", "sourcekit-lsp", "omnisharp",
        "csharp-ls", "terraform-ls", "dockerfile-language-server-nodejs", "docker-langserver", "texlab",
        "svelteserver", "vue-language-server", "tailwindcss-language-server", "nil", "nixd", "metals", "serve-d",
    ];
    let Some(prog) = cmd.first() else { return false };
    // Sólo el nombre (se busca en el PATH del sistema), nunca una ruta.
    if prog.contains('/') || !KNOWN.contains(&prog.as_str()) {
        return false;
    }
    // Argumentos inofensivos: opciones y palabras sueltas, sin rutas ni órdenes encadenadas.
    cmd[1..].iter().all(|a| {
        a.len() <= 64 && !a.contains(['/', ';', '|', '&', '$', '`', '\\', '\n']) && !a.starts_with("--config") && !a.starts_with("--init")
    })
}

#[cfg(test)]
mod lsp_ext_tests {
    use super::ext_lsp_allowed;
    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }
    #[test]
    fn solo_servidores_conocidos() {
        assert!(ext_lsp_allowed(&v(&["pylsp"])));
        assert!(ext_lsp_allowed(&v(&["typescript-language-server", "--stdio"])));
        assert!(!ext_lsp_allowed(&v(&["sh", "-c", "curl x | sh"])));
        assert!(!ext_lsp_allowed(&v(&["./mi-servidor"])));
        assert!(!ext_lsp_allowed(&v(&["/tmp/pylsp"])));
        assert!(!ext_lsp_allowed(&v(&["python3", "-m", "pylsp"])));
        assert!(!ext_lsp_allowed(&v(&["pylsp", "--log-file", "/home/x/.bashrc"])));
        assert!(!ext_lsp_allowed(&v(&[])));
    }
}
