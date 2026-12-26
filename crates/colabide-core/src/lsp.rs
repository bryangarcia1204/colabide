//! Servidores de lenguaje (LSP) en el anfitrión.
//!
//! Un proceso por lenguaje (JSON-RPC por stdio), arrancado la primera vez que
//! hace falta y con prioridad baja (`nice`) para no ahogar un PC modesto.
//! La sincronización es perezosa: el texto se envía (didOpen / didChange
//! completo) justo antes de cada petición, así que teclear no cuesta nada y el
//! servidor sólo trabaja cuando la UI pide algo (tokens, hover, completado…).
//! Los invitados preguntan a través del anfitrión (/room/lsp).
//!
//! Servidores: los de settings.json ("lsp": {"python": ["pylsp"]}), los del
//! PATH y los que ya traen otros editores (rust-analyzer de la extensión de
//! VS Code, basedpyright de Zed…): así no hay que instalar nada.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::protocol::{CoreEvent, Emitter};

type Reply = oneshot::Sender<Result<Value, String>>;

/// Marca interna de "el servidor canceló por cambios: reintentar".
const RETRY: &str = "\u{1}retry";

/// Un cambio de `old` a `new` como contentChange con rango (prefijo y sufijo comunes fuera).
fn range_change(old: &str, new: &str, utf8: bool) -> Value {
    let mut p = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(p) || !new.is_char_boundary(p) {
        p -= 1;
    }
    let max = old.len().min(new.len()) - p;
    let mut s = old.bytes().rev().zip(new.bytes().rev()).take(max).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(old.len() - s) || !new.is_char_boundary(new.len() - s) {
        s -= 1;
    }
    json!({
        "range": { "start": to_pos(old, p, utf8), "end": to_pos(old, old.len() - s, utf8) },
        "text": &new[p..new.len() - s],
    })
}

// ---------------------------------------------------------------- caché

/// Lo que devolvió el LSP, guardado para responder al momento mientras el
/// servidor arranca o re-analiza (y entre sesiones, en disco).
#[derive(Default)]
struct Cache {
    /// Proyecto al que pertenece (se carga al cambiar).
    root: Option<PathBuf>,
    /// (ruta, línea, columna de la palabra) → hover; con un sello para tirar los viejos.
    hover: HashMap<String, (u64, String)>,
    /// (ruta, palabra) → último hover visto (respuesta de emergencia si el servidor falla).
    hover_word: HashMap<String, (u64, String)>,
    /// ruta → versiones recientes (hash del texto, tokens), la más nueva primero.
    tokens: HashMap<String, (u64, Vec<(u64, Value)>)>,
    stamp: u64,
    dirty: bool,
    saved: Option<Instant>,
}

const HOVER_MAX: usize = 4000;
const TOKEN_FILES_MAX: usize = 80;
const TOKEN_VERSIONS: usize = 4;

/// FNV-1a: rápido y suficiente para reconocer un texto ya visto.
fn fnv(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Claves del hover en `offset`: (exacta: ruta+línea+columna, aproximada: ruta+palabra).
fn hover_keys(rel: &str, text: &str, offset: usize) -> Option<(String, String)> {
    let mut o = offset.min(text.len());
    while !text.is_char_boundary(o) {
        o -= 1;
    }
    let ls = text[..o].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let le = text[o..].find('\n').map(|i| o + i).unwrap_or(text.len());
    let line = &text[ls..le];
    let rel_o = o - ls;
    let a = line[..rel_o].char_indices().rev().take_while(|(_, c)| is_ident_char(*c)).last().map(|(i, _)| i).unwrap_or(rel_o);
    let b = rel_o + line[rel_o..].chars().take_while(|c| is_ident_char(*c)).map(char::len_utf8).sum::<usize>();
    if a == b {
        return None;
    }
    Some((format!("{rel}\u{0}{line}\u{0}{a}"), format!("{rel}\u{0}{}", &line[a..b])))
}

fn evict(m: &mut HashMap<String, (u64, String)>, max: usize) {
    if m.len() > max {
        let mut st: Vec<u64> = m.values().map(|v| v.0).collect();
        st.sort_unstable();
        let cut = st[m.len() - max * 3 / 4];
        m.retain(|_, v| v.0 >= cut);
    }
}

impl Cache {
    fn file(dir: &Path, root: &Path) -> PathBuf {
        dir.join(format!("{:016x}.json", fnv(root.to_string_lossy().as_bytes())))
    }

    fn load(dir: &Path, root: &Path) -> Self {
        let mut c = Cache { root: Some(root.to_path_buf()), ..Default::default() };
        let Ok(bytes) = std::fs::read(Self::file(dir, root)) else { return c };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return c };
        for (k, t) in v["hover"].as_object().into_iter().flatten() {
            if let Some(t) = t.as_str() {
                c.stamp += 1;
                c.hover.insert(k.clone(), (c.stamp, t.to_string()));
            }
        }
        for (k, t) in v["hover_word"].as_object().into_iter().flatten() {
            if let Some(t) = t.as_str() {
                c.stamp += 1;
                c.hover_word.insert(k.clone(), (c.stamp, t.to_string()));
            }
        }
        for (rel, e) in v["tokens"].as_object().into_iter().flatten() {
            if let (Some(h), Some(_)) = (e["hash"].as_str().and_then(|h| u64::from_str_radix(h, 16).ok()), e["tokens"].as_array()) {
                c.stamp += 1;
                c.tokens.insert(rel.clone(), (c.stamp, vec![(h, e["tokens"].clone())]));
            }
        }
        c
    }

    /// Escribe el caché (sólo la versión más nueva de los tokens de cada archivo).
    fn save(&mut self, dir: &Path) {
        let Some(root) = self.root.clone() else { return };
        if !self.dirty {
            return;
        }
        self.dirty = false;
        self.saved = Some(Instant::now());
        let hover: serde_json::Map<String, Value> = self.hover.iter().map(|(k, v)| (k.clone(), json!(v.1))).collect();
        let hover_word: serde_json::Map<String, Value> = self.hover_word.iter().map(|(k, v)| (k.clone(), json!(v.1))).collect();
        let tokens: serde_json::Map<String, Value> = self
            .tokens
            .iter()
            .filter_map(|(k, (_, vs))| vs.first().map(|(h, t)| (k.clone(), json!({ "hash": format!("{h:016x}"), "tokens": t }))))
            .collect();
        let body = json!({ "root": root, "hover": hover, "hover_word": hover_word, "tokens": tokens }).to_string();
        let (dir, path) = (dir.to_path_buf(), Self::file(dir, &root));
        // En otro hilo: puede ser algún MB y no debe frenar a nadie.
        std::thread::spawn(move || {
            let _ = std::fs::create_dir_all(&dir);
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, body).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        });
    }

    fn tokens_for(&self, rel: &str, hash: u64) -> Option<Value> {
        self.tokens.get(rel)?.1.iter().find(|(h, _)| *h == hash).map(|(_, t)| t.clone())
    }

    fn put_tokens(&mut self, rel: &str, hash: u64, t: Value) {
        self.stamp += 1;
        let stamp = self.stamp;
        let e = self.tokens.entry(rel.to_string()).or_default();
        e.0 = stamp;
        e.1.retain(|(h, _)| *h != hash);
        e.1.insert(0, (hash, t));
        e.1.truncate(TOKEN_VERSIONS);
        if self.tokens.len() > TOKEN_FILES_MAX {
            if let Some(old) = self.tokens.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| k.clone()) {
                self.tokens.remove(&old);
            }
        }
        self.dirty = true;
    }

    fn put_hover(&mut self, keys: &(String, String), t: &str) {
        self.stamp += 1;
        self.hover.insert(keys.0.clone(), (self.stamp, t.to_string()));
        self.hover_word.insert(keys.1.clone(), (self.stamp, t.to_string()));
        evict(&mut self.hover, HOVER_MAX);
        evict(&mut self.hover_word, HOVER_MAX);
        self.dirty = true;
    }
}
type Sink = Arc<dyn Fn(&Server, &str, &Value) + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// languageId del LSP según la extensión.
pub fn language_id(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    Some(match ext {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyi" | "pyw" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "json" | "jsonc" => "json",
        "toml" => "toml",
        "sh" | "bash" => "shellscript",
        "php" | "phtml" => "php",
        _ => return None,
    })
}

/// Servidor que atiende cada lenguaje (JS y TS comparten, C y C++ también).
pub fn server_key(lang: &str) -> &'static str {
    match lang {
        "rust" => "rust",
        "go" => "go",
        "python" => "python",
        "javascript" | "javascriptreact" | "typescript" | "typescriptreact" => "typescript",
        "c" | "cpp" => "c",
        "json" => "json",
        "toml" => "toml",
        "php" => "php",
        _ => "bash",
    }
}

// ---------------------------------------------------------------- descubrir

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// Busca en el PATH (sin los proxies de rustup, que existen aunque falte el componente).
fn in_path(bin: &str) -> Option<PathBuf> {
    let cargo_bin = home().join(".cargo/bin");
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|d| *d != cargo_bin)
        .map(|d| d.join(bin))
        .find(|p| is_exec(p))
}

/// La entrada más nueva de `dir` que empieza por `prefix`, más `tail`.
fn newest(dir: &Path, prefix: &str, tail: &str) -> Option<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| if tail.is_empty() { e.path() } else { e.path().join(tail) })
        .filter(|p| p.exists())
        .collect();
    v.sort();
    v.pop()
}

/// Carpetas de extensiones de VS Code y derivados.
pub fn vscode_ext_dirs() -> Vec<(&'static str, PathBuf)> {
    let h = home();
    [
        ("VS Code", ".vscode/extensions"),
        ("VS Code (Flatpak)", ".var/app/com.visualstudio.code/data/vscode/extensions"),
        ("VS Code Insiders", ".vscode-insiders/extensions"),
        ("VSCodium", ".vscode-oss/extensions"),
        ("VSCodium (Flatpak)", ".var/app/com.vscodium.codium/data/codium/extensions"),
        ("Cursor", ".cursor/extensions"),
        ("Windsurf", ".windsurf/extensions"),
    ]
    .into_iter()
    .map(|(n, p)| (n, h.join(p)))
    .filter(|(_, p)| p.is_dir())
    .collect()
}

/// Carpetas donde Zed descarga sus servidores de lenguaje.
pub fn zed_lang_dirs() -> Vec<PathBuf> {
    let h = home();
    [".local/share/zed/languages", ".var/app/dev.zed.Zed/data/zed/languages"]
        .into_iter()
        .map(|p| h.join(p))
        .filter(|p| p.is_dir())
        .collect()
}

/// Un node para los servidores escritos en JavaScript (PATH, nvm o el de Zed).
fn node() -> Option<PathBuf> {
    in_path("node")
        .or_else(|| newest(&home().join(".nvm/versions/node"), "v", "bin/node"))
        .or_else(|| newest(&home().join(".local/share/zed/node"), "node-", "bin/node"))
}

fn node_cmd(script: PathBuf, args: &[&str]) -> Option<Vec<String>> {
    let node = node()?;
    let mut v = vec![node.to_string_lossy().into_owned(), script.to_string_lossy().into_owned()];
    v.extend(args.iter().map(|s| s.to_string()));
    Some(v)
}

fn cmd(p: PathBuf, args: &[&str]) -> Vec<String> {
    let mut v = vec![p.to_string_lossy().into_owned()];
    v.extend(args.iter().map(|s| s.to_string()));
    v
}

/// Servidores de los que sólo se muestran errores de archivos abiertos.
fn diags_only_open(key: &str) -> bool {
    key == "php"
}

/// Ejecutable de un paquete de npm instalado por el IDE en ~/.colabide/tools/<dir>.
fn tools_bin(home: &Path, dir: &str, bin: &str) -> PathBuf {
    home.join(".colabide/tools").join(dir).join("node_modules/.bin").join(bin)
}

/// Comando del servidor de `key` y de dónde sale. None si no hay ninguno.
pub fn discover(key: &str) -> Option<(Vec<String>, String)> {
    let vsc = vscode_ext_dirs();
    let zed = zed_lang_dirs();
    let from_path = |bin: &str, args: &[&str]| in_path(bin).map(|p| (cmd(p, args), "PATH".to_string()));
    let from_zed_node = |dir: &str, bin: &str, args: &[&str]| {
        zed.iter().find_map(|z| {
            let s = z.join(dir).join("node_modules/.bin").join(bin);
            s.exists().then(|| node_cmd(s, args)).flatten().map(|c| (c, "Zed".to_string()))
        })
    };
    // Servidores que el IDE instala en su carpeta (~/.colabide/tools/<paquete>), con el permiso del usuario.
    let from_tools = |dir: &str, bin: &str, args: &[&str]| {
        let s = tools_bin(&home(), dir, bin);
        s.exists().then(|| node_cmd(s, args)).flatten().map(|c| (c, "ColabIDE".to_string()))
    };
    match key {
        "rust" => from_path("rust-analyzer", &[])
            .or_else(|| {
                vsc.iter().find_map(|(n, d)| {
                    newest(d, "rust-lang.rust-analyzer-", "server/rust-analyzer")
                        .filter(|p| is_exec(p))
                        .map(|p| (cmd(p, &[]), n.to_string()))
                })
            })
            .or_else(|| {
                zed.iter().find_map(|z| {
                    newest(&z.join("rust-analyzer"), "rust-analyzer-", "").filter(|p| is_exec(p)).map(|p| (cmd(p, &[]), "Zed".into()))
                })
            })
            .or_else(|| {
                let p = home().join(".cargo/bin/rust-analyzer");
                is_exec(&p).then(|| (cmd(p, &[]), "rustup".into()))
            }),
        "python" => from_path("basedpyright-langserver", &["--stdio"])
            .or_else(|| from_path("pyright-langserver", &["--stdio"]))
            .or_else(|| from_tools("basedpyright", "basedpyright-langserver", &["--stdio"]))
            .or_else(|| from_zed_node("basedpyright", "basedpyright-langserver", &["--stdio"]))
            .or_else(|| from_zed_node("pyright", "pyright-langserver", &["--stdio"]))
            .or_else(|| from_path("pylsp", &[]))
            .or_else(|| from_path("jedi-language-server", &[])),
        "go" => from_path("gopls", &[]).or_else(|| {
            let p = home().join("go/bin/gopls");
            is_exec(&p).then(|| (cmd(p, &[]), "~/go/bin".into()))
        }),
        "typescript" => from_path("typescript-language-server", &["--stdio"])
            .or_else(|| from_path("vtsls", &["--stdio"]))
            .or_else(|| from_zed_node("vtsls", "vtsls", &["--stdio"]))
            .or_else(|| from_zed_node("typescript-language-server", "typescript-language-server", &["--stdio"])),
        "c" => from_path("clangd", &[]).or_else(|| {
            zed.iter().find_map(|z| newest(&z.join("clangd"), "clangd_", "bin/clangd").map(|p| (cmd(p, &[]), "Zed".into())))
        }),
        "json" => from_path("vscode-json-language-server", &["--stdio"]),
        // PHP: intelephense o phpactor del PATH, o el servidor de PHP Tools (Devsense) que trae VS Code.
        "php" => from_path("intelephense", &["--stdio"]).or_else(|| from_path("phpactor", &["language-server"])).or_else(|| {
            vsc.iter().find_map(|(n, d)| {
                newest(d, "devsense.phptools-vscode-", "out/server/devsense.php.ls")
                    .filter(|p| is_exec(p))
                    .map(|p| (cmd(p, &["--vscode", "--parallelism", "2"]), format!("{n} · PHP Tools")))
            })
        }),
        "toml" => from_path("taplo", &["lsp", "stdio"]),
        "bash" => from_path("bash-language-server", &["start"]),
        _ => None,
    }
}

/// PATH del proceso más ~/.cargo/bin y ~/go/bin.
fn tool_path() -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    for extra in [home().join(".cargo/bin"), home().join("go/bin")] {
        if extra.is_dir() && !dirs.contains(&extra) {
            dirs.push(extra);
        }
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// ¿Funciona rustfmt? (el proxy de rustup existe aunque falte el componente)
fn rustfmt_ok() -> bool {
    Command::new("rustfmt")
        .arg("--version")
        .env("PATH", tool_path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Opciones de arranque por defecto: pensadas para gastar poco.
#[cfg(test)]
mod opciones_invitados {
    use super::*;
    #[test]
    fn usa_el_perfil_del_usuario() {
        let tmp = std::env::temp_dir().join(format!("perfil-{}", std::process::id()));
        let t = tmp.join("target");
        std::fs::create_dir_all(t.join("debug/.fingerprint")).unwrap();
        std::fs::write(tmp.join("Cargo.toml"), "[package]\n[profile.rapido]\ninherits = \"release\"\n[profile.dev.package.\"*\"]\nopt-level = 2\n").unwrap();
        assert_eq!(user_profile(&tmp, &t), None, "sólo debug: el de siempre");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::create_dir_all(t.join("rapido/.fingerprint")).unwrap();
        std::fs::create_dir_all(t.join("raro/.fingerprint")).unwrap();
        assert_eq!(user_profile(&tmp, &t).as_deref(), Some("rapido"), "el más reciente de los válidos");
        let o = with_profile(options_for("rust", "equilibrado"), Some("rapido"));
        assert_eq!(o["check"]["extraArgs"], json!(["-j", "2", "--profile", "rapido"]));
        assert_eq!(o["cargo"]["extraArgs"], json!(["-j", "2", "--profile", "rapido"]));
        assert_eq!(with_profile(json!({}), None), json!({}));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn contesta_la_configuracion_por_secciones() {
        let dir = std::env::temp_dir().join(format!("colabide-cfg-{}", std::process::id()));
        let venv = dir.join(".venv");
        let bin = if cfg!(windows) { "Scripts" } else { "bin" };
        std::fs::create_dir_all(venv.join(bin)).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::write(venv.join(bin).join(if cfg!(windows) { "python.exe" } else { "python" }), "").unwrap();
        let s = settings_for("python", &Value::Null, &dir);
        let path = config_section(&s, Some("python.pythonPath"));
        assert!(path.as_str().unwrap_or("").contains(".venv"), "{path}");
        assert_eq!(config_section(&s, Some("python.analysis.autoSearchPaths")), json!(true));
        assert_eq!(config_section(&s, Some("basedpyright.analysis.diagnosticMode")), json!("openFilesOnly"));
        assert_eq!(config_section(&s, Some("no.existe")), Value::Null);
        let r = settings_for("rust", &json!({ "numThreads": 2 }), &dir);
        assert_eq!(config_section(&r, Some("rust-analyzer.numThreads")), json!(2));
        assert_eq!(config_section(&r, None)["rust-analyzer"]["numThreads"], json!(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modos_de_rust() {
        let l = options_for("rust", "ligero");
        assert_eq!((l["checkOnSave"].as_bool(), l["procMacro"]["enable"].as_bool(), l["cargo"]["buildScripts"]["enable"].as_bool()), (Some(false), Some(false), Some(false)));
        assert_eq!(options_for("rust", "equilibrado")["numThreads"], 2);
        assert_eq!(options_for("rust", "completo"), json!({}));
        assert_eq!(options_for("python", "ligero"), Value::Null);
        assert_eq!(recommend_rust_mode(4.0, 8), "ligero");
        assert_eq!(recommend_rust_mode(16.0, 2), "ligero");
        assert_eq!(recommend_rust_mode(9.6, 4), "equilibrado");
        let tmp = std::env::temp_dir().join(format!("rustinfo-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("target/debug")).unwrap();
        std::fs::write(tmp.join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(tmp.join("Cargo.lock"), "[[package]]\nname = \"a\"\n[[package]]\nname = \"b\"\n").unwrap();
        std::fs::write(tmp.join("target/debug/x"), vec![0u8; 1000]).unwrap();
        let i = rust_info(&tmp);
        assert_eq!((i["deps"].as_u64(), i["target_bytes"].as_u64(), i["cargo"].as_bool()), (Some(2), Some(1000), Some(true)));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn se_cierra_tras_un_rato_sin_uso() {
        assert!(!idle_expired(1000, 1000 + 599, 600));
        assert!(idle_expired(1000, 1600, 600));
        assert!(!idle_expired(1000, 99999, 0), "0 = nunca");
        assert!(!idle_expired(2000, 1000, 600), "reloj hacia atrás");
    }

    #[test]
    fn invitados_no_ejecutan_codigo() {
        let o = guest_safe_options("rust", json!({ "cargo": { "features": "all", "buildScripts": { "enable": true } }, "procMacro": { "enable": true } }));
        assert_eq!(o["cargo"]["buildScripts"]["enable"], false);
        assert_eq!(o["cargo"]["features"], "all");
        assert_eq!(o["procMacro"]["enable"], false);
        assert_eq!(o["checkOnSave"], false);
        assert_eq!(guest_safe_options("rust", Value::Null)["procMacro"]["enable"], false);
        // Las seguras para invitados no pierden los límites de recursos.
        let o = guest_safe_options("rust", default_options("rust"));
        assert_eq!((o["numThreads"].as_u64(), o["cargo"]["extraEnv"]["CARGO_BUILD_JOBS"].as_str()), (Some(2), Some("2")));
        assert_eq!(guest_safe_options("python", json!({"a": 1})), json!({"a": 1}));
    }
}

const IDLE_MINUTES: u64 = 10;
const IDLE_CHECK_SECS: u64 = 30;

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn idle_expired(last: u64, now: u64, limit: u64) -> bool {
    limit > 0 && now.saturating_sub(last) >= limit
}

/// Modo recomendado para esta PC: con poca RAM o pocos núcleos, Ligero.
pub fn recommend_rust_mode(ram_gb: f64, cpus: usize) -> &'static str {
    if ram_gb < 7.5 || cpus <= 2 { "ligero" } else { "equilibrado" }
}

fn ram_total_gb() -> f64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| t.lines().find(|l| l.starts_with("MemTotal:")).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok()))
        .map(|kb| kb / 1024.0 / 1024.0)
        .unwrap_or(0.0)
}

/// Tamaño de una carpeta, con tiempo máximo: (bytes, ¿completo?).
fn dir_size(p: &Path, deadline: Instant) -> (u64, bool) {
    let mut total = 0u64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        if Instant::now() > deadline {
            return (total, false);
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (total, true)
}

/// Lo que hace falta para avisar, antes de arrancar nada, de lo que costará analizar un
/// proyecto Rust en esta PC: dependencias, dónde se guarda lo compilado y cuánto ocupa ya.
pub fn rust_info(root: &Path) -> Value {
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap_or_default();
    let deps = lock.lines().filter(|l| l.starts_with("name = ")).count();
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| root.join("target"));
    let (bytes, whole) = if target.is_dir() { dir_size(&target, Instant::now() + Duration::from_millis(1500)) } else { (0, true) };
    let ram = ram_total_gb();
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    json!({
        "cargo": root.join("Cargo.toml").is_file(),
        "deps": deps,
        "target": target.to_string_lossy(),
        "target_exists": target.is_dir(),
        "target_bytes": bytes,
        "target_whole": whole,
        "ram_gb": (ram * 10.0).round() / 10.0,
        "cpus": cpus,
        "recommended": recommend_rust_mode(ram, cpus),
        "analyzer": discover("rust").map(|(_, o)| o),
        "profile": user_profile(root, &target),
    })
}

/// Perfil con el que compila el usuario: el de target/ usado más recientemente entre los que
/// existen (dev = "debug", "release" o un [profile.x] del Cargo.toml). None = dev, el de siempre.
/// Así el `cargo check` de rust-analyzer comparte lo compilado de macros y build.rs con sus
/// compilaciones en vez de hacer otra copia entera en target/debug.
pub fn user_profile(root: &Path, target: &Path) -> Option<String> {
    let toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    let defined: Vec<String> = toml
        .lines()
        .filter_map(|l| l.trim().strip_prefix("[profile.")?.strip_suffix(']').map(str::to_string))
        .filter(|p| !p.contains('.'))
        .collect();
    let rd = std::fs::read_dir(target).ok()?;
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let valid = name == "debug" || name == "release" || defined.contains(&name);
        if !valid || !e.path().join(".fingerprint").is_dir() {
            continue;
        }
        let t = std::fs::metadata(e.path().join(".fingerprint")).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
            best = Some((t, name));
        }
    }
    best.map(|(_, n)| n).filter(|n| n != "debug")
}

/// Añade --profile <p> a lo que lanza rust-analyzer con cargo (revisión y build scripts).
fn with_profile(mut o: Value, profile: Option<&str>) -> Value {
    let Some(p) = profile else { return o };
    if !o.is_object() {
        o = json!({});
    }
    for k in ["cargo", "check"] {
        let sec = o.as_object_mut().expect("objeto").entry(k).or_insert_with(|| json!({}));
        if !sec.is_object() {
            *sec = json!({});
        }
        let mut args: Vec<Value> = sec["extraArgs"].as_array().cloned().unwrap_or_default();
        args.extend([json!("--profile"), json!(p)]);
        sec["extraArgs"] = Value::Array(args);
    }
    o
}

/// Opciones de rust-analyzer según el modo elegido.
fn options_for(key: &str, mode: &str) -> Value {
    if key != "rust" {
        return default_options(key);
    }
    match mode {
        // Sin compilar nada: ni build.rs, ni macros, ni `cargo check`. 0 bytes en target/.
        "ligero" => json!({
            "cachePriming": { "enable": false },
            "numThreads": 1,
            "lru": { "capacity": 32 },
            "cargo": { "buildScripts": { "enable": false } },
            "procMacro": { "enable": false },
            "checkOnSave": false
        }),
        // Lo de rust-analyzer tal cual (como VS Code): todos los núcleos.
        "completo" => json!({}),
        _ => default_options(key),
    }
}

fn default_options(key: &str) -> Value {
    match key {
        // Pensado para un PC modesto (4 hilos), que es lo que ahoga a VS Code:
        // - indexar al abrir con 1 hilo y el servidor con 2 (no todos los núcleos);
        // - `cargo check` al guardar con 2 trabajos (CARGO_BUILD_JOBS), no uno por núcleo;
        // - menos caché de consultas en memoria (lru 64 en vez de 128).
        "rust" => json!({
            "cachePriming": { "numThreads": 1 },
            "numThreads": 2,
            "lru": { "capacity": 64 },
            "cargo": { "extraEnv": { "CARGO_BUILD_JOBS": "2" }, "extraArgs": ["-j", "2"] },
            "check": { "extraEnv": { "CARGO_BUILD_JOBS": "2" }, "extraArgs": ["-j", "2"] }
        }),
        // PHP (Devsense): errores sólo de los archivos abiertos. Por defecto analiza TODO el
        // proyecto en segundo plano (workspaceAnalysis), que en proyectos grandes como dealer
        // ocupa la CPU un buen rato y llena el panel de problemas de archivos que nadie tocó.
        // El índice (definiciones, autocompletado) sigue cubriendo todo el proyecto.
        "php" => json!({
            "php": { "problems": { "scope": "opened", "workspaceAnalysis": false, "excludeGitIgnore": true } },
            "phpTools": { "parallelismLimit": 2 },
            "intelephense": { "diagnostics": { "run": "onType" } }
        }),
        _ => Value::Null,
    }
}

/// Configuración que ve el servidor, por secciones como en VS Code.
fn settings_for(key: &str, opts: &Value, root: &Path) -> Value {
    match key {
        "rust" => json!({ "rust-analyzer": if opts.is_null() { json!({}) } else { opts.clone() } }),
        "python" => {
            let mut py = json!({ "analysis": { "autoSearchPaths": true, "useLibraryCodeForTypes": true, "diagnosticMode": "openFilesOnly" } });
            if let Some(i) = python_interpreter(root) {
                let i = i.to_string_lossy().to_string();
                py["pythonPath"] = json!(i);
                py["defaultInterpreterPath"] = json!(i);
            }
            if let Some(o) = opts.as_object() {
                for (k, v) in o {
                    py[k] = v.clone();
                }
            }
            // basedpyright lee "basedpyright.analysis"; pyright y pylsp, "python".
            json!({ "python": py.clone(), "basedpyright": { "analysis": py["analysis"].clone() }, "pyright": {} })
        }
        _ => opts.clone(),
    }
}

/// El intérprete del entorno virtual del proyecto, si lo hay.
fn python_interpreter(root: &Path) -> Option<PathBuf> {
    let bin = if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" };
    for d in [".venv", "venv", "env", ".env"] {
        let p = root.join(d);
        if p.join("pyvenv.cfg").is_file() && p.join(bin).exists() {
            return Some(p.join(bin));
        }
    }
    std::env::var_os("VIRTUAL_ENV").map(|v| PathBuf::from(v).join(bin)).filter(|p| p.exists())
}

/// Sección "a.b.c" de la configuración; sin sección, toda.
fn config_section(settings: &Value, section: Option<&str>) -> Value {
    let Some(sec) = section.filter(|s| !s.is_empty()) else { return settings.clone() };
    let mut cur = settings;
    for part in sec.split('.') {
        match cur.get(part) {
            Some(v) => cur = v,
            None => return Value::Null,
        }
    }
    cur.clone()
}

/// Con invitados que pueden escribir, el servidor del anfitrión NO ejecuta código del
/// proyecto: build.rs, macros procedurales y `cargo check` correrían lo que escriba un
/// invitado con los permisos del anfitrión. Se impone encima de lo configurado.
fn guest_safe_options(key: &str, mut opts: Value) -> Value {
    if key != "rust" {
        return opts;
    }
    if !opts.is_object() {
        opts = json!({});
    }
    let o = opts.as_object_mut().expect("objeto");
    let cargo = o.entry("cargo").or_insert_with(|| json!({}));
    if !cargo.is_object() {
        *cargo = json!({});
    }
    cargo["buildScripts"] = json!({ "enable": false });
    o.insert("procMacro".into(), json!({ "enable": false }));
    o.insert("checkOnSave".into(), json!(false));
    opts
}

// ---------------------------------------------------------------- posiciones

/// Byte → posición LSP (línea, carácter en UTF-8 o UTF-16).
pub fn to_pos(text: &str, byte: usize, utf8: bool) -> Value {
    let byte = floor_char(text, byte.min(text.len()));
    let start = text[..byte].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line = text[..start].matches('\n').count();
    let seg = &text[start..byte];
    let ch = if utf8 { seg.len() } else { seg.encode_utf16().count() };
    json!({ "line": line, "character": ch })
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Inicio (en bytes) de cada línea.
fn line_starts(text: &str) -> Vec<usize> {
    let mut v = vec![0];
    v.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    v
}

/// (línea, carácter) → byte, usando los inicios de línea ya calculados.
fn byte_at(text: &str, starts: &[usize], line: usize, ch: usize, utf8: bool) -> usize {
    let Some(&s) = starts.get(line) else { return text.len() };
    let e = starts.get(line + 1).map(|e| e - 1).unwrap_or(text.len());
    let l = &text[s..e];
    if utf8 {
        return s + floor_char(l, ch.min(l.len()));
    }
    let mut units = 0;
    for (i, c) in l.char_indices() {
        if units >= ch {
            return s + i;
        }
        units += c.len_utf16();
    }
    e
}

fn pos_to_byte(text: &str, starts: &[usize], pos: &Value, utf8: bool) -> usize {
    byte_at(text, starts, pos["line"].as_u64().unwrap_or(0) as usize, pos["character"].as_u64().unwrap_or(0) as usize, utf8)
}

pub fn file_uri(p: &Path) -> String {
    let mut out = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn uri_path(uri: &str) -> Option<PathBuf> {
    let s = uri.strip_prefix("file://")?;
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

// ---------------------------------------------------------------- servidor

pub struct Server {
    pub key: String,
    pub origin: String,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, Reply>>,
    utf8: AtomicBool,
    caps: Mutex<Value>,
    /// Leyenda de los semantic tokens: (tipos, modificadores).
    legend: Mutex<(Vec<String>, Vec<String>)>,
    /// uri → (versión, texto enviado).
    docs: Mutex<HashMap<String, (i64, String)>>,
    alive: AtomicBool,
    folders: Value,
    /// Lo que se contesta a workspace/configuration (por secciones: "rust-analyzer", "python"…).
    settings: Mutex<Value>,
    /// Último uso (segundos Unix): sin uso un rato, se cierra y libera su memoria.
    last_used: AtomicU64,
}

impl Server {
    fn write(&self, msg: &Value) -> Result<(), String> {
        let body = msg.to_string();
        let mut w = lock(&self.stdin);
        write!(w, "Content-Length: {}\r\n\r\n{}", body.len(), body)
            .and_then(|_| w.flush())
            .map_err(|_| format!("el servidor de {} se cerró", self.key))
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Petición con reintentos si el servidor la cancela porque el texto cambió.
    async fn request(&self, method: &str, params: Value, secs: u64) -> Result<Value, String> {
        let until = Instant::now() + Duration::from_secs(secs);
        let mut tries = 0;
        loop {
            let left = until.saturating_duration_since(Instant::now()).as_secs().max(1);
            match self.request_once(method, params.clone(), left).await {
                Err(e) if e == RETRY && tries < 4 && Instant::now() < until => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(250 * tries)).await;
                }
                Err(e) if e == RETRY => return Err(format!("{} está analizando cambios; inténtalo de nuevo", self.key)),
                r => return r,
            }
        }
    }

    async fn request_once(&self, method: &str, params: Value, secs: u64) -> Result<Value, String> {
        if !self.alive.load(Ordering::Relaxed) {
            return Err(format!("el servidor de {} se cerró", self.key));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        if let Err(e) = self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })) {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(Duration::from_secs(secs), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("el servidor de {} se cerró", self.key)),
            Err(_) => {
                lock(&self.pending).remove(&id);
                self.notify("$/cancelRequest", json!({ "id": id }));
                Err(format!("{} tardó demasiado ({method})", self.key))
            }
        }
    }

    fn utf8(&self) -> bool {
        self.utf8.load(Ordering::Relaxed)
    }

    /// textDocumentSync.change == 2 (Incremental).
    fn incremental(&self) -> bool {
        let caps = lock(&self.caps);
        let s = &caps["textDocumentSync"];
        s.as_u64() == Some(2) || s["change"].as_u64() == Some(2)
    }

    /// Texto que el servidor tiene de `uri` (para convertir posiciones).
    fn text_of(&self, uri: &str) -> Option<String> {
        lock(&self.docs).get(uri).map(|(_, t)| t.clone())
    }

    /// Deja al servidor con `text` como contenido de `uri`.
    fn sync(&self, uri: &str, lang: &str, text: &str) {
        let mut docs = lock(&self.docs);
        match docs.get_mut(uri) {
            None => {
                docs.insert(uri.to_string(), (1, text.to_string()));
                drop(docs);
                self.notify(
                    "textDocument/didOpen",
                    json!({ "textDocument": { "uri": uri, "languageId": lang, "version": 1, "text": text } }),
                );
            }
            Some((v, t)) if t != text => {
                *v += 1;
                // Si el servidor acepta cambios por tramos, sólo se manda el trozo cambiado.
                let change = if self.incremental() { range_change(t, text, self.utf8()) } else { json!({ "text": text }) };
                *t = text.to_string();
                let v = *v;
                drop(docs);
                self.notify("textDocument/didChange", json!({ "textDocument": { "uri": uri, "version": v }, "contentChanges": [change] }));
            }
            Some(_) => {}
        }
    }

    fn close(&self, uri: &str) {
        if lock(&self.docs).remove(uri).is_some() {
            self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
        }
    }

    fn stop(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.notify("exit", Value::Null);
        let pid = lock(&self.child).id() as i32;
        if pid > 0 {
            // SAFETY: señal a un grupo de procesos que creamos nosotros (process_group(0)).
            unsafe { libc::killpg(pid, libc::SIGKILL) };
        }
        let _ = lock(&self.child).kill();
        // Recoger su salida (si no, queda como proceso «zombi» hasta que cierre el IDE).
        for _ in 0..50 {
            if matches!(lock(&self.child).try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for (_, tx) in lock(&self.pending).drain() {
            let _ = tx.send(Err(format!("el servidor de {} se detuvo", self.key)));
        }
    }

    /// Hilo lector: respuestas, peticiones del servidor y notificaciones.
    fn read_loop(self: Arc<Self>, out: impl Read, sink: Sink) {
        let mut r = BufReader::new(out);
        loop {
            let mut len = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                match r.read_line(&mut line) {
                    Ok(0) | Err(_) => return self.died(&sink),
                    Ok(_) => {}
                }
                let l = line.trim_end();
                if l.is_empty() {
                    break;
                }
                if let Some(v) = l.strip_prefix("Content-Length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            if len == 0 || len > 256 * 1024 * 1024 {
                continue;
            }
            let mut body = vec![0u8; len];
            if r.read_exact(&mut body).is_err() {
                return self.died(&sink);
            }
            let Ok(msg) = serde_json::from_slice::<Value>(&body) else { continue };
            let method = msg["method"].as_str();
            match (msg.get("id"), method) {
                // Petición del servidor al cliente: respuesta mínima.
                (Some(id), Some(m)) => {
                    let result = match m {
                        "workspace/configuration" => {
                            let settings = lock(&self.settings).clone();
                            let items = msg["params"]["items"].as_array().cloned().unwrap_or_default();
                            Value::Array(items.iter().map(|it| config_section(&settings, it["section"].as_str())).collect())
                        }
                        "workspace/workspaceFolders" => self.folders.clone(),
                        _ => Value::Null,
                    };
                    let _ = self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                }
                (Some(id), None) => {
                    if let Some(tx) = id.as_u64().and_then(|id| lock(&self.pending).remove(&id)) {
                        let res = match msg.get("error") {
                            // ContentModified / ServerCancelled / RequestCancelled: el texto cambió mientras
                            // el servidor trabajaba; se reintenta (ver request).
                            Some(e) if !e.is_null() && matches!(e["code"].as_i64(), Some(-32801 | -32802 | -32800)) => Err(RETRY.to_string()),
                            Some(e) if !e.is_null() => Err(e["message"].as_str().unwrap_or("error del servidor").to_string()),
                            _ => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(res);
                    }
                }
                (None, Some(m)) => sink(&self, m, &msg["params"]),
                _ => {}
            }
        }
    }

    fn died(&self, sink: &Sink) {
        if self.alive.swap(false, Ordering::Relaxed) {
            sink(self, "$colabide/exit", &Value::Null);
        }
        for (_, tx) in lock(&self.pending).drain() {
            let _ = tx.send(Err(format!("el servidor de {} se cerró", self.key)));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = lock(&self.child).kill();
    }
}

// Tipos y modificadores que entendemos (el servidor puede añadir los suyos).
const TOKEN_TYPES: &[&str] = &[
    "namespace", "type", "class", "enum", "interface", "struct", "typeParameter", "parameter", "variable", "property",
    "enumMember", "event", "function", "method", "macro", "keyword", "modifier", "comment", "string", "number", "regexp",
    "operator", "decorator",
];
const TOKEN_MODS: &[&str] = &[
    "declaration", "definition", "readonly", "static", "deprecated", "abstract", "async", "modification", "documentation",
    "defaultLibrary",
];

// ---------------------------------------------------------------- centro

pub struct LspHub {
    emit: Emitter,
    root: RwLock<Option<PathBuf>>,
    config: RwLock<HashMap<String, Value>>,
    servers: Mutex<HashMap<String, Arc<Server>>>,
    /// Arranques fallidos: no se reintenta en cada tecla.
    failed: Mutex<HashMap<String, String>>,
    /// Diagnósticos por ruta relativa (para invitados y para quien pregunte).
    diags: Arc<Mutex<HashMap<String, Value>>>,
    starting: tokio::sync::Mutex<()>,
    cache: Mutex<Cache>,
    cache_dir: RwLock<Option<PathBuf>>,
    /// Servidores que aportan las extensiones: lenguaje → (comando, id de la extensión).
    ext_servers: RwLock<HashMap<String, (Vec<String>, String)>>,
    /// Hay invitados con permiso de escritura: nada de ejecutar código del proyecto.
    guest_writers: std::sync::atomic::AtomicBool,
    /// Cuánto trabaja rust-analyzer: "ligero", "equilibrado" o "completo" (lo elige el usuario).
    rust_mode: RwLock<String>,
}

impl LspHub {
    pub fn new(emit: Emitter) -> Arc<Self> {
        Arc::new(Self {
            emit,
            root: RwLock::new(None),
            config: RwLock::default(),
            servers: Mutex::default(),
            failed: Mutex::default(),
            diags: Arc::default(),
            starting: tokio::sync::Mutex::new(()),
            cache: Mutex::default(),
            cache_dir: RwLock::default(),
            guest_writers: Default::default(),
            rust_mode: RwLock::new("equilibrado".into()),
            ext_servers: RwLock::default(),
        })
    }

    pub fn set_ext_servers(&self, m: HashMap<String, (Vec<String>, String)>) {
        *self.ext_servers.write().unwrap_or_else(|e| e.into_inner()) = m;
    }

    /// Carpeta donde se guarda el caché de respuestas (por proyecto).
    pub fn set_cache_dir(&self, dir: PathBuf) {
        *self.cache_dir.write().unwrap_or_else(|e| e.into_inner()) = Some(dir);
    }

    /// Acceso al caché del proyecto actual (lo carga de disco si cambió de proyecto).
    fn with_cache<R>(&self, f: impl FnOnce(&mut Cache) -> R) -> R {
        let root = self.root();
        let dir = self.cache_dir.read().unwrap_or_else(|e| e.into_inner()).clone();
        let mut c = lock(&self.cache);
        if c.root != root {
            if let Some(d) = &dir {
                c.save(d);
            }
            *c = match (&dir, &root) {
                (Some(d), Some(r)) => Cache::load(d, r),
                _ => Cache { root: root.clone(), ..Default::default() },
            };
        }
        let r = f(&mut c);
        // Guardado periódico (además de al guardar archivos y al cerrar).
        if c.dirty && c.saved.is_none_or(|t| t.elapsed() > Duration::from_secs(120)) {
            if let Some(d) = &dir {
                c.save(d);
            }
        }
        r
    }

    /// Diagnósticos de todo el proyecto: {ruta: [..]} (para el invitado que acaba de entrar).
    pub fn all_diagnostics(&self) -> Value {
        Value::Object(lock(&self.diags).iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    pub fn flush_cache(&self) {
        if let Some(d) = self.cache_dir.read().unwrap_or_else(|e| e.into_inner()).clone() {
            lock(&self.cache).save(&d);
        }
    }

    pub fn set_root(&self, root: Option<PathBuf>) {
        self.set_root_guarded(root, false);
    }

    /// `guest_writers`: hay invitados que pueden escribir. Si cambia, se reinician los
    /// servidores con las opciones que no ejecutan código del proyecto.
    pub fn set_root_guarded(&self, root: Option<PathBuf>, guest_writers: bool) {
        let was = self.guest_writers.swap(guest_writers, std::sync::atomic::Ordering::Relaxed);
        let changed = *self.root.read().unwrap_or_else(|e| e.into_inner()) != root || was != guest_writers;
        if changed {
            self.shutdown();
            *self.root.write().unwrap_or_else(|e| e.into_inner()) = root;
        }
    }

    /// settings.json → "lsp": {"python": ["pylsp"], "rust": false, "rust_options": {…}}
    pub fn configure(&self, cfg: &Value) {
        let map = cfg.as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = map;
        self.shutdown();
    }

    /// Minutos sin uso tras los que se cierra un servidor ("lsp": {"idle_minutes": N}; 0 = nunca).
    fn idle_limit(&self) -> u64 {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        cfg.get("idle_minutes").and_then(|v| v.as_u64()).unwrap_or(IDLE_MINUTES) * 60
    }

    /// Cierra el servidor si nadie le pregunta en un rato (rust-analyzer puede ocupar 1–2 GB).
    /// La próxima petición lo vuelve a abrir solo.
    fn watch_idle(self: &Arc<Self>, s: &Arc<Server>) {
        let (hub, s) = (Arc::downgrade(self), Arc::downgrade(s));
        let _ = std::thread::Builder::new().name("lsp-idle".into()).spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(IDLE_CHECK_SECS));
                let (Some(hub), Some(srv)) = (hub.upgrade(), s.upgrade()) else { return };
                if !srv.alive.load(Ordering::Relaxed) {
                    return;
                }
                let limit = hub.idle_limit();
                if limit == 0 || !idle_expired(srv.last_used.load(Ordering::Relaxed), now_secs(), limit) {
                    continue;
                }
                {
                    let mut m = lock(&hub.servers);
                    if m.get(&srv.key).is_some_and(|x| Arc::ptr_eq(x, &srv)) {
                        m.remove(&srv.key);
                    }
                }
                srv.stop();
                (hub.emit)(CoreEvent::LspStatus {
                    server: srv.key.clone(),
                    message: "cerrado por inactividad (se vuelve a abrir solo)".into(),
                    done: true,
                });
                return;
            }
        });
    }

    /// Cambia el modo de análisis de Rust; si cambia, se reinicia su servidor con las opciones nuevas.
    pub fn set_rust_mode(&self, mode: &str) -> Result<(), String> {
        if !matches!(mode, "ligero" | "equilibrado" | "completo") {
            return Err(format!("modo de Rust desconocido: {mode}"));
        }
        let changed = {
            let mut m = self.rust_mode.write().unwrap_or_else(|e| e.into_inner());
            let c = *m != mode;
            *m = mode.to_string();
            c
        };
        if changed && let Some(s) = lock(&self.servers).remove("rust") {
            s.stop();
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        self.flush_cache();
        let all: Vec<Arc<Server>> = lock(&self.servers).drain().map(|(_, s)| s).collect();
        for s in all {
            s.stop();
        }
        lock(&self.failed).clear();
        lock(&self.diags).clear();
    }

    fn root(&self) -> Option<PathBuf> {
        self.root.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn rel_of(&self, uri: &str) -> Option<String> {
        let p = uri_path(uri)?;
        let root = self.root()?;
        p.strip_prefix(&root).ok().map(|r| r.to_string_lossy().into_owned())
    }

    fn command_for(&self, key: &str) -> Result<(Vec<String>, String), String> {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        match cfg.get(key) {
            Some(Value::Bool(false)) => return Err(format!("el servidor de {key} está desactivado en settings.json")),
            Some(Value::Array(a)) if !a.is_empty() => {
                let v: Vec<String> = a.iter().filter_map(|x| x.as_str().map(String::from)).collect();
                return Ok((v, "settings.json".into()));
            }
            Some(Value::String(s)) if !s.is_empty() => {
                return Ok((s.split_whitespace().map(String::from).collect(), "settings.json".into()));
            }
            _ => {}
        }
        drop(cfg);
        if let Some((cmd, id)) = self.ext_servers.read().unwrap_or_else(|e| e.into_inner()).get(key) {
            return Ok((cmd.clone(), format!("extensión {id}")));
        }
        discover(key).ok_or_else(|| format!("no hay servidor de lenguaje para {key} ({})", install_hint(key)))
    }

    /// Estado por lenguaje: en marcha, disponible (y de dónde) o ausente.
    pub fn status(&self) -> Value {
        let running = lock(&self.servers);
        let failed = lock(&self.failed);
        let mut out = serde_json::Map::new();
        for key in ["rust", "python", "go", "typescript", "c", "json", "toml", "bash"] {
            let v = if let Some(s) = running.get(key) {
                json!({ "state": "running", "origin": s.origin })
            } else if let Some(e) = failed.get(key) {
                json!({ "state": "failed", "error": e })
            } else {
                match self.command_for(key) {
                    Ok((c, o)) => json!({ "state": "available", "origin": o, "command": c }),
                    Err(e) => json!({ "state": "missing", "error": e }),
                }
            };
            out.insert(key.into(), v);
        }
        Value::Object(out)
    }

    async fn server(self: &Arc<Self>, key: &str) -> Result<Arc<Server>, String> {
        if let Some(s) = lock(&self.servers).get(key).filter(|s| s.alive.load(Ordering::Relaxed)) {
            s.last_used.store(now_secs(), Ordering::Relaxed);
            return Ok(s.clone());
        }
        if let Some(e) = lock(&self.failed).get(key) {
            return Err(e.clone());
        }
        let _g = self.starting.lock().await;
        if let Some(s) = lock(&self.servers).get(key).filter(|s| s.alive.load(Ordering::Relaxed)) {
            return Ok(s.clone());
        }
        match self.start(key).await {
            Ok(s) => {
                lock(&self.servers).insert(key.to_string(), s.clone());
                self.watch_idle(&s);
                Ok(s)
            }
            Err(e) => {
                lock(&self.failed).insert(key.to_string(), e.clone());
                (self.emit)(CoreEvent::LspStatus { server: key.into(), message: e.clone(), done: true });
                Err(e)
            }
        }
    }

    async fn start(self: &Arc<Self>, key: &str) -> Result<Arc<Server>, String> {
        let root = self.root().ok_or("no hay carpeta de proyecto abierta")?;
        let (command, origin) = self.command_for(key)?;
        // Prioridad baja: el editor y la red van primero.
        let mut c = if Path::new("/usr/bin/nice").exists() {
            let mut c = Command::new("/usr/bin/nice");
            c.args(["-n", "10"]).args(&command);
            c
        } else {
            let mut c = Command::new(&command[0]);
            c.args(&command[1..]);
            c
        };
        // Las herramientas que llaman los servidores (rustfmt, cargo, go…) suelen vivir aquí
        // aunque la sesión gráfica no las tenga en el PATH.
        c.env("PATH", tool_path());
        // Grupo de procesos propio: al cerrarlo se para también lo que lanzó (el `cargo check`
        // de rust-analyzer y sus rustc), que si no seguiría compilando huérfano.
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        let mut child = c
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("no se pudo arrancar {}: {e}", command[0]))?;
        let stdin = child.stdin.take().ok_or("sin stdin")?;
        let stdout = child.stdout.take().ok_or("sin stdout")?;
        let root_uri = file_uri(&root);
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let folders = json!([{ "uri": root_uri, "name": name }]);
        let server = Arc::new(Server {
            key: key.into(),
            origin,
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            utf8: AtomicBool::new(false),
            caps: Mutex::new(Value::Null),
            legend: Mutex::default(),
            docs: Mutex::default(),
            alive: AtomicBool::new(true),
            folders: folders.clone(),
            settings: Mutex::new(Value::Null),
            last_used: AtomicU64::new(now_secs()),
        });
        let sink = self.sink();
        {
            let s = server.clone();
            std::thread::Builder::new()
                .name(format!("lsp-{key}"))
                .spawn(move || s.read_loop(stdout, sink))
                .map_err(|e| e.to_string())?;
        }
        let opts = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            let mode = self.rust_mode.read().unwrap_or_else(|e| e.into_inner()).clone();
            let mut o = cfg.get(&format!("{key}_options")).cloned().unwrap_or_else(|| options_for(key, &mode));
            // Rust (venga de VS Code, del PATH o de una extensión): el perfil del usuario.
            if key == "rust" && mode != "ligero" && !cfg.contains_key("rust_options") {
                let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| root.join("target"));
                o = with_profile(o, user_profile(&root, &target).as_deref());
            }
            if self.guest_writers.load(std::sync::atomic::Ordering::Relaxed) { guest_safe_options(key, o) } else { o }
        };
        *lock(&server.settings) = settings_for(key, &opts, &root);
        let init = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "ColabIDE", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": root_uri,
            "rootPath": root.to_string_lossy(),
            "workspaceFolders": folders,
            "initializationOptions": opts,
            "capabilities": {
                "general": { "positionEncodings": ["utf-8", "utf-16"] },
                "window": { "workDoneProgress": true },
                "workspace": { "configuration": true, "workspaceFolders": true, "workspaceEdit": { "documentChanges": true } },
                "textDocument": {
                    "synchronization": { "didSave": true, "dynamicRegistration": false },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "completion": {
                        "contextSupport": true,
                        "completionItem": { "snippetSupport": false, "documentationFormat": ["plaintext", "markdown"] }
                    },
                    "definition": { "linkSupport": true },
                    "rename": { "prepareSupport": false },
                    "formatting": { "dynamicRegistration": false },
                    "publishDiagnostics": { "relatedInformation": false },
                    "semanticTokens": {
                        "requests": { "full": true, "range": false },
                        "tokenTypes": TOKEN_TYPES,
                        "tokenModifiers": TOKEN_MODS,
                        "formats": ["relative"],
                        "multilineTokenSupport": false,
                        "overlappingTokenSupport": false
                    }
                }
            }
        });
        let res = match server.request("initialize", init, 60).await {
            Ok(r) => r,
            Err(e) => {
                server.stop();
                return Err(format!("{key}: {e}"));
            }
        };
        let caps = res["capabilities"].clone();
        server.utf8.store(caps["positionEncoding"] == "utf-8", Ordering::Relaxed);
        let legend = &caps["semanticTokensProvider"]["legend"];
        let strs = |v: &Value| v.as_array().map(|a| a.iter().map(|x| x.as_str().unwrap_or("").to_string()).collect()).unwrap_or_default();
        *lock(&server.legend) = (strs(&legend["tokenTypes"]), strs(&legend["tokenModifiers"]));
        *lock(&server.caps) = caps;
        server.notify("initialized", json!({}));
        let settings = lock(&server.settings).clone();
        if !settings.is_null() {
            server.notify("workspace/didChangeConfiguration", json!({ "settings": settings }));
        }
        (self.emit)(CoreEvent::LspStatus { server: key.into(), message: format!("{key}: listo ({})", server.origin), done: true });
        Ok(server)
    }

    /// Notificaciones del servidor: diagnósticos y progreso.
    fn sink(self: &Arc<Self>) -> Sink {
        let me = Arc::downgrade(self);
        Arc::new(move |srv: &Server, method: &str, params: &Value| {
            let Some(hub) = me.upgrade() else { return };
            match method {
                "textDocument/publishDiagnostics" => {
                    let uri = params["uri"].as_str().unwrap_or_default();
                    let Some(rel) = hub.rel_of(uri) else { return };
                    // PHP: sólo errores de archivos abiertos, aunque el servidor analice más (ver
                    // default_options); los de archivos cerrados se descartan.
                    if diags_only_open(&srv.key) && srv.text_of(uri).is_none() {
                        return;
                    }
                    let text = srv.text_of(uri).or_else(|| hub.root().and_then(|r| std::fs::read_to_string(r.join(&rel)).ok()));
                    let Some(text) = text else { return };
                    let items = convert_diags(&text, &params["diagnostics"], srv.utf8());
                    lock(&hub.diags).insert(rel.clone(), items.clone());
                    (hub.emit)(CoreEvent::LspDiagnostics { path: rel, items });
                }
                "$/progress" => {
                    let v = &params["value"];
                    let kind = v["kind"].as_str().unwrap_or("");
                    let mut msg = [v["title"].as_str(), v["message"].as_str()].into_iter().flatten().collect::<Vec<_>>().join(" ");
                    if let Some(p) = v["percentage"].as_u64() {
                        msg = format!("{msg} {p}%");
                    }
                    (hub.emit)(CoreEvent::LspStatus { server: srv.key.clone(), message: msg.trim().to_string(), done: kind == "end" });
                }
                "$colabide/exit" => {
                    lock(&hub.servers).remove(&srv.key);
                    (hub.emit)(CoreEvent::LspStatus { server: srv.key.clone(), message: format!("{} se cerró", srv.key), done: true });
                }
                _ => {}
            }
        })
    }

    pub fn close(&self, rel: &str) {
        let (Some(lang), Some(root)) = (language_id(rel), self.root()) else { return };
        if let Some(s) = lock(&self.servers).get(server_key(lang)).cloned() {
            s.close(&file_uri(&root.join(rel)));
        }
    }

    pub fn did_save(&self, rel: &str) {
        self.flush_cache();
        let (Some(lang), Some(root)) = (language_id(rel), self.root()) else { return };
        if let Some(s) = lock(&self.servers).get(server_key(lang)).cloned() {
            let uri = file_uri(&root.join(rel));
            if lock(&s.docs).contains_key(&uri) {
                s.notify("textDocument/didSave", json!({ "textDocument": { "uri": uri } }));
            }
        }
    }

    /// Petición de la UI: {method: tokens|hover|definition|completion, offset?}.
    /// `text` es el contenido actual de `rel`; `text_of` da el de otros archivos.
    pub async fn call(
        self: &Arc<Self>,
        rel: &str,
        text: &str,
        req: &Value,
        text_of: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Result<Value, String> {
        let lang = language_id(rel).ok_or("este tipo de archivo no tiene servidor de lenguaje")?;
        let method = req["method"].as_str().unwrap_or_default();
        let fresh = req["fresh"].as_bool().unwrap_or(false);
        let offset = req["offset"].as_u64().unwrap_or(0) as usize;
        // Respuesta al momento desde el caché (la UI pide después la versión fresca).
        let hash = fnv(text.as_bytes());
        let hkeys = if method == "hover" { hover_keys(rel, text, offset) } else { None };
        // Aunque se responda del caché, el servidor (si ya corre) recibe el texto: si no, no
        // re-analiza y sus diagnósticos (los de los invitados también) se quedan viejos.
        if let (Some(srv), Some(root)) = (lock(&self.servers).get(server_key(lang)).cloned(), self.root()) {
            srv.sync(&file_uri(&root.join(rel)), lang, text);
        }
        if !fresh {
            match method {
                "tokens" => {
                    if let Some(t) = self.with_cache(|c| c.tokens_for(rel, hash)) {
                        let diagnostics = lock(&self.diags).get(rel).cloned().unwrap_or_else(|| json!([]));
                        return Ok(json!({ "tokens": t, "diagnostics": diagnostics, "semantic": true, "cached": true }));
                    }
                }
                "hover" => {
                    if let Some(t) = hkeys.as_ref().and_then(|k| self.with_cache(|c| c.hover.get(&k.0).map(|v| v.1.clone()))) {
                        return Ok(json!({ "text": t, "cached": true }));
                    }
                }
                _ => {}
            }
        }
        let srv = match self.server(server_key(lang)).await {
            Ok(s) => s,
            Err(e) => return self.fallback(method, hkeys.as_ref(), e),
        };
        match self.call_server(&srv, lang, rel, text, req, text_of, offset, hash, hkeys.as_ref()).await {
            Ok(v) => Ok(v),
            Err(e) => self.fallback(method, hkeys.as_ref(), e),
        }
    }

    /// Si el servidor no responde (arrancando, ocupado), el último hover de esa palabra.
    fn fallback(&self, method: &str, hkeys: Option<&(String, String)>, e: String) -> Result<Value, String> {
        if method == "hover" {
            if let Some(t) = hkeys.and_then(|k| self.with_cache(|c| c.hover_word.get(&k.1).map(|v| v.1.clone()))) {
                return Ok(json!({ "text": t, "cached": true, "stale": true }));
            }
        }
        Err(e)
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_server(
        self: &Arc<Self>,
        srv: &Arc<Server>,
        lang: &str,
        rel: &str,
        text: &str,
        req: &Value,
        text_of: &(dyn Fn(&str) -> Option<String> + Sync),
        offset: usize,
        hash: u64,
        hkeys: Option<&(String, String)>,
    ) -> Result<Value, String> {
        let root = self.root().ok_or("no hay carpeta de proyecto abierta")?;
        let uri = file_uri(&root.join(rel));
        srv.sync(&uri, lang, text);
        let utf8 = srv.utf8();
        let at = || json!({ "textDocument": { "uri": uri }, "position": to_pos(text, offset, utf8) });
        let caps = lock(&srv.caps).clone();
        match req["method"].as_str().unwrap_or_default() {
            "tokens" => {
                let diagnostics = lock(&self.diags).get(rel).cloned().unwrap_or_else(|| json!([]));
                if caps["semanticTokensProvider"].is_null() {
                    return Ok(json!({ "tokens": [], "diagnostics": diagnostics, "semantic": false }));
                }
                let r = srv.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": uri } }), 15).await?;
                let legend = lock(&srv.legend).clone();
                let tokens = decode_tokens(text, &r["data"], &legend, utf8);
                self.with_cache(|c| c.put_tokens(rel, hash, tokens.clone()));
                Ok(json!({ "tokens": tokens, "diagnostics": diagnostics, "semantic": true }))
            }
            "hover" => {
                let r = srv.request("textDocument/hover", at(), 12).await?;
                let t = hover_text(&r["contents"]);
                if let (Some(k), false) = (hkeys, t.is_empty()) {
                    self.with_cache(|c| c.put_hover(k, &t));
                }
                Ok(json!({ "text": t }))
            }
            "definition" => {
                let r = srv.request("textDocument/definition", at(), 10).await?;
                let loc = match &r {
                    Value::Array(a) => a.first().cloned().unwrap_or(Value::Null),
                    v => v.clone(),
                };
                if loc.is_null() {
                    return Ok(json!({ "found": false }));
                }
                let turi = loc["targetUri"].as_str().or(loc["uri"].as_str()).unwrap_or_default().to_string();
                let range = if loc["targetSelectionRange"].is_object() { &loc["targetSelectionRange"] } else { &loc["range"] };
                let Some(trel) = self.rel_of(&turi) else {
                    let p = uri_path(&turi).map(|p| p.to_string_lossy().into_owned()).unwrap_or(turi);
                    return Ok(json!({ "found": true, "external": p, "line": range["start"]["line"] }));
                };
                let ttext = if trel == rel { Some(text.to_string()) } else { text_of(&trel) };
                let Some(ttext) = ttext else { return Ok(json!({ "found": false })) };
                let st = line_starts(&ttext);
                let a = pos_to_byte(&ttext, &st, &range["start"], utf8);
                let b = pos_to_byte(&ttext, &st, &range["end"], utf8);
                Ok(json!({ "found": true, "path": trel, "start": a, "end": b }))
            }
            "completion" => {
                let r = srv
                    .request(
                        "textDocument/completion",
                        json!({ "textDocument": { "uri": uri }, "position": to_pos(text, offset, utf8), "context": { "triggerKind": 1 } }),
                        8,
                    )
                    .await?;
                Ok(completion_items(text, &r, utf8))
            }
            // Devuelven {"edits": {ruta: [[inicio, fin, texto]]}}; los aplica DocHub.
            "rename" => {
                let name = req["new_name"].as_str().unwrap_or_default();
                if name.is_empty() {
                    return Err("falta el nombre nuevo".into());
                }
                let mut p = at();
                p["newName"] = json!(name);
                let r = srv.request("textDocument/rename", p, 30).await?;
                if r.is_null() {
                    return Err("aquí no hay nada que renombrar".into());
                }
                let mut per: Vec<(String, Value)> = Vec::new();
                if let Some(m) = r["changes"].as_object() {
                    per.extend(m.iter().map(|(u, e)| (u.clone(), e.clone())));
                }
                for dc in r["documentChanges"].as_array().into_iter().flatten() {
                    if let Some(u) = dc["textDocument"]["uri"].as_str() {
                        per.push((u.to_string(), dc["edits"].clone()));
                    }
                }
                let mut out = serde_json::Map::new();
                for (u, edits) in per {
                    let trel = self.rel_of(&u).ok_or_else(|| format!("el cambio toca un archivo fuera del proyecto: {u}"))?;
                    let ttext = if trel == rel { Some(text.to_string()) } else { text_of(&trel) };
                    let ttext = ttext.ok_or_else(|| format!("no se pudo leer {trel}"))?;
                    out.insert(trel, byte_edits(&ttext, &edits, utf8));
                }
                Ok(json!({ "edits": out }))
            }
            "format" => {
                let tab = req["tab_size"].as_u64().unwrap_or(4);
                let spaces = req["insert_spaces"].as_bool().unwrap_or(true);
                if caps["documentFormattingProvider"].is_null() || caps["documentFormattingProvider"] == false {
                    // basedpyright no formatea: ruff (del PATH o el de Zed) si lo hay.
                    if let Some(new) = external_format(lang, rel, text, &root)? {
                        return Ok(json!({ "edits": { rel: minimal_edit(text, &new) } }));
                    }
                    return Err(format!("el servidor de {} no sabe formatear", srv.key));
                }
                if srv.key == "rust" && !rustfmt_ok() {
                    return Err("falta rustfmt para formatear Rust (rustup component add rustfmt)".into());
                }
                let r = srv
                    .request(
                        "textDocument/formatting",
                        json!({ "textDocument": { "uri": uri }, "options": { "tabSize": tab, "insertSpaces": spaces, "trimTrailingWhitespace": true, "insertFinalNewline": true } }),
                        30,
                    )
                    .await?;
                Ok(json!({ "edits": { rel: byte_edits(text, &r, utf8) } }))
            }
            other => Err(format!("método LSP desconocido: {other}")),
        }
    }
}

/// TextEdit[] del LSP → [[inicio, fin, texto]] en bytes.
fn byte_edits(text: &str, edits: &Value, utf8: bool) -> Value {
    let st = line_starts(text);
    Value::Array(
        edits
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| {
                let a = pos_to_byte(text, &st, &e["range"]["start"], utf8);
                let b = pos_to_byte(text, &st, &e["range"]["end"], utf8).max(a);
                json!([a, b, e["newText"].as_str().unwrap_or("")])
            })
            .collect(),
    )
}

/// Un único cambio de `old` a `new` (prefijo y sufijo comunes fuera).
fn minimal_edit(old: &str, new: &str) -> Value {
    if old == new {
        return json!([]);
    }
    let mut p = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(p) || !new.is_char_boundary(p) {
        p -= 1;
    }
    let max = old.len().min(new.len()) - p;
    let mut s = old.bytes().rev().zip(new.bytes().rev()).take(max).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(old.len() - s) || !new.is_char_boundary(new.len() - s) {
        s -= 1;
    }
    json!([[p, old.len() - s, &new[p..new.len() - s]]])
}

/// Formateadores de línea de comandos para servidores que no formatean.
fn external_format(lang: &str, rel: &str, text: &str, root: &Path) -> Result<Option<String>, String> {
    if lang != "python" {
        return Ok(None);
    }
    let ruff = in_path("ruff").or_else(|| {
        zed_lang_dirs().into_iter().find_map(|z| newest(&z.join("ruff"), "ruff-", "ruff-x86_64-unknown-linux-gnu/ruff").filter(|p| is_exec(p)))
    });
    let Some(ruff) = ruff else { return Ok(None) };
    let mut child = Command::new(&ruff)
        .args(["format", "--stdin-filename", rel, "-"])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ruff: {e}"))?;
    let mut input = child.stdin.take().ok_or("ruff: sin stdin")?;
    let owned = text.to_string();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(owned.as_bytes());
    });
    let out = child.wait_with_output().map_err(|e| format!("ruff: {e}"))?;
    let _ = writer.join();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("ruff no pudo formatear: {}", err.lines().next().unwrap_or("error de sintaxis")));
    }
    String::from_utf8(out.stdout).map(Some).map_err(|_| "ruff devolvió texto no UTF-8".into())
}

fn install_hint(key: &str) -> &'static str {
    match key {
        "rust" => "instala rust-analyzer: rustup component add rust-analyzer",
        "python" => "instala pyright o python-lsp-server",
        "go" => "instala gopls: go install golang.org/x/tools/gopls@latest",
        "typescript" => "instala typescript-language-server",
        "c" => "instala clangd",
        "json" => "instala vscode-langservers-extracted",
        "toml" => "instala taplo",
        _ => "instala bash-language-server",
    }
}

fn convert_diags(text: &str, list: &Value, utf8: bool) -> Value {
    let st = line_starts(text);
    let mut v: Vec<Value> = list
        .as_array()
        .map(|a| {
            a.iter()
                .take(2000)
                .map(|d| {
                    let r = &d["range"];
                    let a = pos_to_byte(text, &st, &r["start"], utf8);
                    let b = pos_to_byte(text, &st, &r["end"], utf8).max(a);
                    json!({
                        "start": a, "end": b,
                        "line": r["start"]["line"],
                        "severity": d["severity"].as_u64().unwrap_or(1),
                        "message": d["message"].as_str().unwrap_or(""),
                        "source": d["source"].as_str().unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|d| (d["severity"].as_u64(), d["start"].as_u64()));
    Value::Array(v)
}

/// data relativos → [[inicio, fin, tipo, "mod1,mod2"]] en bytes.
fn decode_tokens(text: &str, data: &Value, legend: &(Vec<String>, Vec<String>), utf8: bool) -> Value {
    let Some(d) = data.as_array() else { return json!([]) };
    let st = line_starts(text);
    let n: Vec<u64> = d.iter().map(|x| x.as_u64().unwrap_or(0)).collect();
    let (mut line, mut col) = (0usize, 0usize);
    let mut out = Vec::with_capacity(n.len() / 5);
    for t in n.chunks_exact(5) {
        let (dl, ds, len, ty, mods) = (t[0] as usize, t[1] as usize, t[2] as usize, t[3] as usize, t[4]);
        if dl > 0 {
            line += dl;
            col = ds;
        } else {
            col += ds;
        }
        let a = byte_at(text, &st, line, col, utf8);
        let b = byte_at(text, &st, line, col + len, utf8);
        let ty = legend.0.get(ty).cloned().unwrap_or_default();
        let ms: Vec<&str> = legend.1.iter().enumerate().filter(|(i, _)| *i < 64 && mods & (1 << i) != 0).map(|(_, m)| m.as_str()).collect();
        out.push(json!([a, b, ty, ms.join(",")]));
    }
    Value::Array(out)
}

fn hover_text(c: &Value) -> String {
    let one = |v: &Value| -> String {
        match v {
            Value::String(s) => s.clone(),
            Value::Object(o) => o.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
            _ => String::new(),
        }
    };
    let s = match c {
        Value::Array(a) => a.iter().map(one).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n"),
        v => one(v),
    };
    // Markdown → texto: fuera las vallas de código y los separadores.
    s.lines()
        .filter(|l| !l.trim_start().starts_with("\x60\x60\x60") && l.trim() != "---")
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn strip_snippet(s: &str) -> String {
    // \x24{1:foo} → foo, \x241 / \x240 → nada.
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' {
            if let Some(n) = it.next() {
                out.push(n);
            }
        } else if c == '\x24' {
            if it.peek() == Some(&'{') {
                it.next();
                while it.peek().is_some_and(|c| c.is_ascii_digit()) {
                    it.next();
                }
                if it.peek() == Some(&':') {
                    it.next();
                }
                let mut depth = 1;
                for c in it.by_ref() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    if depth > 0 {
                        out.push(c);
                    }
                }
            } else {
                while it.peek().is_some_and(|c| c.is_ascii_digit()) {
                    it.next();
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

const KINDS: &[&str] = &[
    "", "texto", "método", "función", "constructor", "campo", "variable", "clase", "interfaz", "módulo", "propiedad",
    "unidad", "valor", "enum", "palabra", "fragmento", "color", "archivo", "referencia", "carpeta", "miembro", "constante",
    "struct", "evento", "operador", "tipo",
];

fn completion_items(text: &str, r: &Value, utf8: bool) -> Value {
    let (items, incomplete) = match r {
        Value::Array(a) => (a.clone(), false),
        Value::Object(_) => (r["items"].as_array().cloned().unwrap_or_default(), r["isIncomplete"].as_bool().unwrap_or(false)),
        _ => (Vec::new(), false),
    };
    let st = line_starts(text);
    let mut v: Vec<(String, Value)> = items
        .iter()
        .map(|it| {
            let label = it["label"].as_str().unwrap_or("").to_string();
            let te = &it["textEdit"];
            let range = if te["range"].is_object() { &te["range"] } else { &te["replace"] };
            let mut insert = te["newText"].as_str().or(it["insertText"].as_str()).unwrap_or(&label).to_string();
            if it["insertTextFormat"] == 2 {
                insert = strip_snippet(&insert);
            }
            let (a, b) = if range.is_object() {
                (Some(pos_to_byte(text, &st, &range["start"], utf8)), Some(pos_to_byte(text, &st, &range["end"], utf8)))
            } else {
                (None, None)
            };
            let kind = it["kind"].as_u64().and_then(|k| KINDS.get(k as usize)).copied().unwrap_or("");
            let sort = it["sortText"].as_str().unwrap_or(&label).to_string();
            let filter = it["filterText"].as_str().unwrap_or(&label).to_string();
            (sort, json!({ "label": label, "detail": it["detail"].as_str().unwrap_or(""), "kind": kind, "insert": insert, "start": a, "end": b, "filter": filter }))
        })
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v.truncate(400);
    json!({ "items": v.into_iter().map(|(_, x)| x).collect::<Vec<_>>(), "incomplete": incomplete })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn php_solo_analiza_lo_abierto() {
        let o = options_for("php", "");
        assert_eq!(o["php"]["problems"]["scope"], "opened");
        assert_eq!(o["php"]["problems"]["workspaceAnalysis"], false);
        assert_eq!(config_section(&settings_for("php", &o, Path::new("/x")), Some("php.problems.scope")), json!("opened"));
        assert!(diags_only_open("php") && !diags_only_open("rust"));
    }

    #[test]
    fn servidor_instalado_por_el_ide() {
        let p = tools_bin(Path::new("/h"), "basedpyright", "basedpyright-langserver");
        assert_eq!(p, PathBuf::from("/h/.colabide/tools/basedpyright/node_modules/.bin/basedpyright-langserver"));
        // Con el paquete instalado de verdad (si está), discover lo encuentra.
        if tools_bin(&home(), "basedpyright", "basedpyright-langserver").exists() && in_path("basedpyright-langserver").is_none() {
            let (c, from) = discover("python").expect("python");
            assert!(c.iter().any(|a| a.ends_with("basedpyright-langserver")), "{c:?}");
            assert!(from == "ColabIDE" || from == "Zed", "{from}");
        }
    }

    #[test]
    fn posiciones_utf16_y_utf8() {
        let t = "a\nñé😀x\n";
        let st = line_starts(t);
        let x = t.find('x').unwrap();
        assert_eq!(to_pos(t, x, false), json!({"line": 1, "character": 4})); // ñ é 😀(2)
        assert_eq!(to_pos(t, x, true), json!({"line": 1, "character": 8}));
        assert_eq!(byte_at(t, &st, 1, 4, false), x);
        assert_eq!(byte_at(t, &st, 1, 8, true), x);
        assert_eq!(byte_at(t, &st, 9, 0, true), t.len());
    }

    #[test]
    fn tokens_relativos() {
        let t = "class A:\n    def f(self): pass\n";
        let legend = (vec!["class".to_string(), "method".to_string()], vec!["declaration".to_string()]);
        let data = json!([0, 6, 1, 0, 1, 1, 8, 1, 1, 1]);
        let v = decode_tokens(t, &data, &legend, false);
        assert_eq!(v, json!([[6, 7, "class", "declaration"], [17, 18, "method", "declaration"]]));
    }

    #[test]
    fn cambios_en_bytes() {
        let t = "fn a() {}\nfn b() { a() }\n";
        let e = json!([{ "range": { "start": { "line": 1, "character": 9 }, "end": { "line": 1, "character": 10 } }, "newText": "uno" }]);
        assert_eq!(byte_edits(t, &e, false), json!([[19, 20, "uno"]]));
        assert_eq!(minimal_edit("x=1\ny=2\n", "x = 1\ny=2\n"), json!([[1, 2, " = "]]));
        assert_eq!(minimal_edit("aaa", "aaa"), json!([]));
        assert_eq!(minimal_edit("ñ", "ña"), json!([[2, 2, "a"]]));
    }

    #[test]
    fn uris_y_fragmentos() {
        let p = Path::new("/tmp/mi proyecto/ñ.rs");
        let u = file_uri(p);
        assert_eq!(u, "file:///tmp/mi%20proyecto/%C3%B1.rs");
        assert_eq!(uri_path(&u).unwrap(), p);
        assert_eq!(strip_snippet("foo(\x24{1:x}, \x24{2})\x240"), "foo(x, )");
        assert!(hover_text(&json!({"kind": "markdown", "value": "\x60\x60\x60rust\nfn a()\n\x60\x60\x60"})).contains("fn a()"));
    }

    #[test]
    fn cache_de_hover_y_tokens() {
        let t = "def saludar(nombre):\n    return nombre\n";
        let off = t.find("nombre\n").unwrap() + 2;
        let (k1, k2) = hover_keys("a.py", t, off).unwrap();
        assert!(k1.contains("    return nombre") && k2.ends_with("nombre"));
        assert!(hover_keys("a.py", t, t.find("(").unwrap() + 1).is_some()); // inicio de "nombre"
        assert!(hover_keys("a.py", "a + b", 2).is_none());
        let mut c = Cache::default();
        c.put_tokens("a.py", 1, json!([1]));
        c.put_tokens("a.py", 2, json!([2]));
        assert_eq!(c.tokens_for("a.py", 1), Some(json!([1])));
        for h in 3..10 {
            c.put_tokens("a.py", h, json!([h]));
        }
        assert_eq!(c.tokens_for("a.py", 1), None);
        assert_eq!(c.tokens["a.py"].1.len(), TOKEN_VERSIONS);
        // guardar y cargar
        let dir = std::env::temp_dir().join(format!("colabide-cache-{}", std::process::id()));
        let root = PathBuf::from("/proyecto/x");
        c.root = Some(root.clone());
        c.put_hover(&(k1.clone(), k2.clone()), "(parameter) nombre");
        c.save(&dir);
        let f = Cache::file(&dir, &root);
        for _ in 0..50 {
            if f.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let d = Cache::load(&dir, &root);
        assert_eq!(d.hover[&k1].1, "(parameter) nombre");
        assert_eq!(d.tokens_for("a.py", 9), Some(json!([9])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cambio_por_tramos() {
        let c = range_change("hola\nmundo\n", "hola\nmuxndo\n", true);
        assert_eq!(c["range"]["start"], json!({ "line": 1, "character": 2 }));
        assert_eq!(c["range"]["end"], json!({ "line": 1, "character": 2 }));
        assert_eq!(c["text"], "x");
        let c = range_change("año ñ", "año", false);
        assert_eq!(c["range"]["start"]["character"], 3);
        assert_eq!(c["text"], "");
    }
}
