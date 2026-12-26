//! Temas de iconos de VS Code (contributes.iconThemes): Material Icon Theme, vscode-icons, etc.
//! Formato estándar: iconDefinitions + file/folder/folderExpanded + fileExtensions, fileNames,
//! folderNames(Expanded), languageIds y la variante «light». Vale para cualquier extensión que lo aporte.
//! Seguridad: sólo SVG/PNG dentro de la carpeta de la extensión, 1 MB por icono y 16 MB el .json.
//! Rendimiento: el .json se lee una vez; cada icono se carga la primera vez que se pinta y se guarda.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Default, Clone)]
struct Maps {
    file: Option<String>,
    folder: Option<String>,
    folder_open: Option<String>,
    ext: HashMap<String, String>,
    names: HashMap<String, String>,
    folders: HashMap<String, String>,
    folders_open: HashMap<String, String>,
    langs: HashMap<String, String>,
}

#[derive(Default)]
pub struct IconTheme {
    pub id: String,
    root: PathBuf,
    defs: HashMap<String, PathBuf>,
    dark: Maps,
    light: Maps,
    has_light: bool,
}

fn map(v: &Value) -> HashMap<String, String> {
    v.as_object()
        .map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.to_lowercase(), s.to_string()))).collect())
        .unwrap_or_default()
}

fn maps(v: &Value) -> Maps {
    let s = |k: &str| v[k].as_str().map(str::to_string);
    Maps {
        file: s("file"),
        folder: s("folder"),
        folder_open: s("folderExpanded"),
        ext: map(&v["fileExtensions"]),
        names: map(&v["fileNames"]),
        folders: map(&v["folderNames"]),
        folders_open: map(&v["folderNamesExpanded"]),
        langs: map(&v["languageIds"]),
    }
}

/// Lo de «light» se superpone a lo oscuro (sólo cambia lo que trae).
fn overlay(base: &Maps, over: &Maps) -> Maps {
    let mut m = base.clone();
    m.file = over.file.clone().or(m.file);
    m.folder = over.folder.clone().or(m.folder);
    m.folder_open = over.folder_open.clone().or(m.folder_open);
    for (dst, src) in [(&mut m.ext, &over.ext), (&mut m.names, &over.names), (&mut m.folders, &over.folders), (&mut m.folders_open, &over.folders_open), (&mut m.langs, &over.langs)] {
        dst.extend(src.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    m
}

/// Lenguaje de VS Code por extensión (para los temas que sólo traen languageIds).
fn lang_of(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase())?;
    Some(match ext.as_str() {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyw" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "php" => "php",
        "java" => "java",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => "cpp",
        "cs" => "csharp",
        "rb" => "ruby",
        "sh" | "bash" | "zsh" => "shellscript",
        "json" => "json",
        "jsonc" => "jsonc",
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "xml" => "xml",
        "yml" | "yaml" => "yaml",
        "toml" => "toml",
        "sql" => "sql",
        "lua" => "lua",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "dart" => "dart",
        "vue" => "vue",
        "svelte" => "svelte",
        "twig" => "twig",
        "ini" => "ini",
        "dockerfile" => "dockerfile",
        "gd" => "gdscript",
        "slint" => "slint",
        _ => return None,
    })
}

impl IconTheme {
    /// Carga el .json; `root` es la carpeta de la extensión (ningún icono puede salir de ella).
    pub fn load(id: &str, json_path: &Path, root: &Path) -> Result<IconTheme, String> {
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        let json_path = json_path.canonicalize().map_err(|e| e.to_string())?;
        if !json_path.starts_with(&root) {
            return Err("el tema está fuera de su extensión".into());
        }
        let meta = std::fs::metadata(&json_path).map_err(|e| e.to_string())?;
        if meta.len() > 16 << 20 {
            return Err("el tema de iconos pasa de 16 MB".into());
        }
        let v: Value = serde_json::from_slice(&std::fs::read(&json_path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let base = json_path.parent().unwrap_or(&root).to_path_buf();
        let mut defs = HashMap::new();
        for (k, d) in v["iconDefinitions"].as_object().into_iter().flatten() {
            // Los de fuente (fontCharacter, como Seti) no se pintan: se queda el icono propio.
            if let Some(p) = d["iconPath"].as_str() {
                defs.insert(k.clone(), base.join(p));
            }
        }
        if defs.is_empty() {
            return Err("este tema usa una fuente de iconos (fontCharacter), aún no se pinta".into());
        }
        let dark = maps(&v);
        let has_light = v["light"].is_object();
        let light = if has_light { overlay(&dark, &maps(&v["light"])) } else { dark.clone() };
        Ok(IconTheme { id: id.to_string(), root, defs, dark, light, has_light })
    }

    /// Id del icono de un archivo o carpeta.
    pub fn resolve(&self, name: &str, dir: bool, open: bool, light: bool) -> Option<&str> {
        let m = if light && self.has_light { &self.light } else { &self.dark };
        let lower = name.to_lowercase();
        if dir {
            let hit = if open { m.folders_open.get(&lower).or_else(|| m.folders.get(&lower)) } else { m.folders.get(&lower) };
            return hit.map(String::as_str).or(if open { m.folder_open.as_deref().or(m.folder.as_deref()) } else { m.folder.as_deref() });
        }
        if let Some(id) = m.names.get(&lower) {
            return Some(id);
        }
        // Extensión compuesta primero: «app.test.ts» → «test.ts», luego «ts».
        let mut rest = lower.as_str();
        while let Some((_, e)) = rest.split_once('.') {
            if let Some(id) = m.ext.get(e) {
                return Some(id);
            }
            rest = e;
        }
        if let Some(id) = lang_of(&lower).and_then(|l| m.langs.get(l)) {
            return Some(id);
        }
        m.file.as_deref()
    }

    /// Ruta del icono, comprobada: dentro de la extensión, SVG o PNG, 1 MB como mucho.
    pub fn icon_path(&self, id: &str) -> Option<PathBuf> {
        let p = self.defs.get(id)?.canonicalize().ok()?;
        let ok_ext = matches!(p.extension().and_then(|e| e.to_str()).map(str::to_lowercase).as_deref(), Some("svg" | "png"));
        let small = std::fs::metadata(&p).map(|m| m.is_file() && m.len() <= 1 << 20).unwrap_or(false);
        (p.starts_with(&self.root) && ok_ext && small).then_some(p)
    }
}

/// Un tema disponible (de una extensión instalada).
#[derive(Clone, Debug, PartialEq)]
pub struct Available {
    pub id: String,
    pub label: String,
    pub path: String,
    pub dir: String,
}

#[derive(Default)]
struct State {
    wanted: String,
    available: Vec<Available>,
    theme: Option<IconTheme>,
    images: HashMap<String, Option<slint::Image>>,
    error: String,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// Temas que aportan las extensiones instaladas (y activadas), de vscode.list.
pub fn available_from(installed: &[Value]) -> Vec<Available> {
    let mut out = Vec::new();
    for e in installed.iter().filter(|e| e["disabled"].as_bool() != Some(true)) {
        for t in e["icon_themes"].as_array().into_iter().flatten() {
            let s = |k: &str| t[k].as_str().unwrap_or_default().to_string();
            out.push(Available { id: s("id"), label: s("label"), path: s("path"), dir: e["dir"].as_str().unwrap_or_default().to_string() });
        }
    }
    out
}

/// Recarga si cambió el elegido o la lista. Devuelve true si hay que repintar el árbol.
fn apply() -> bool {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        let want = st.wanted.clone();
        let cur = st.theme.as_ref().map(|t| t.id.clone()).unwrap_or_default();
        let found = st.available.iter().find(|a| a.id == want).cloned();
        match found {
            Some(a) if cur != want => {
                st.images.clear();
                match IconTheme::load(&a.id, Path::new(&a.path), Path::new(&a.dir)) {
                    Ok(t) => {
                        st.theme = Some(t);
                        st.error.clear();
                    }
                    Err(e) => {
                        st.theme = None;
                        st.error = e;
                    }
                }
                true
            }
            Some(_) => false,
            None => {
                // Sin elegir, o su extensión ya no está (o está desactivada): iconos propios.
                let had = st.theme.take().is_some();
                st.images.clear();
                had
            }
        }
    })
}

pub fn set_available(list: Vec<Available>) -> bool {
    ST.with(|st| st.borrow_mut().available = list);
    apply()
}

pub fn select(id: &str) -> bool {
    ST.with(|st| st.borrow_mut().wanted = id.to_string());
    apply()
}

pub fn wanted() -> String {
    ST.with(|st| st.borrow().wanted.clone())
}

pub fn error() -> String {
    ST.with(|st| st.borrow().error.clone())
}

pub fn list() -> Vec<Available> {
    ST.with(|st| st.borrow().available.clone())
}

/// Icono para una fila del árbol (None = el propio del IDE).
pub fn image_for(name: &str, dir: bool, open: bool, light: bool) -> Option<slint::Image> {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        let st = &mut *st;
        let theme = st.theme.as_ref()?;
        let id = theme.resolve(name, dir, open, light)?.to_string();
        if let Some(img) = st.images.get(&id) {
            return img.clone();
        }
        let img = theme.icon_path(&id).and_then(|p| slint::Image::load_from_path(&p).ok());
        st.images.insert(id, img.clone());
        img
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tema_de_iconos_estandar() {
        let d = std::env::temp_dir().join(format!("colabide-icons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("dist")).unwrap();
        std::fs::create_dir_all(d.join("icons")).unwrap();
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'><rect width='16' height='16'/></svg>";
        for n in ["file", "folder", "folder-open", "rust", "ts-test", "docker", "src", "src-open", "light-rust"] {
            std::fs::write(d.join("icons").join(format!("{n}.svg")), svg).unwrap();
        }
        // Un icono que intenta salir de la extensión.
        std::fs::write(std::env::temp_dir().join("fuera.svg"), svg).unwrap();
        let j = serde_json::json!({
            "iconDefinitions": {
                "file": {"iconPath": "../icons/file.svg"}, "folder": {"iconPath": "../icons/folder.svg"},
                "folder-open": {"iconPath": "../icons/folder-open.svg"}, "rust": {"iconPath": "../icons/rust.svg"},
                "ts-test": {"iconPath": "../icons/ts-test.svg"}, "docker": {"iconPath": "../icons/docker.svg"},
                "src": {"iconPath": "../icons/src.svg"}, "src-open": {"iconPath": "../icons/src-open.svg"},
                "light-rust": {"iconPath": "../icons/light-rust.svg"}, "malo": {"iconPath": "../../fuera.svg"}
            },
            "file": "file", "folder": "folder", "folderExpanded": "folder-open",
            "fileExtensions": {"test.ts": "ts-test", "evil": "malo"},
            "fileNames": {"dockerfile": "docker"},
            "folderNames": {"src": "src"}, "folderNamesExpanded": {"src": "src-open"},
            "languageIds": {"rust": "rust"},
            "light": {"languageIds": {"rust": "light-rust"}}
        });
        std::fs::write(d.join("dist/t.json"), j.to_string()).unwrap();
        let t = IconTheme::load("t", &d.join("dist/t.json"), &d).unwrap();
        assert_eq!(t.resolve("main.rs", false, false, false), Some("rust"));
        assert_eq!(t.resolve("main.rs", false, false, true), Some("light-rust"));
        assert_eq!(t.resolve("App.test.ts", false, false, false), Some("ts-test"));
        assert_eq!(t.resolve("Dockerfile", false, false, false), Some("docker"));
        assert_eq!(t.resolve("nada.xyz", false, false, false), Some("file"));
        assert_eq!(t.resolve("src", true, false, false), Some("src"));
        assert_eq!(t.resolve("src", true, true, false), Some("src-open"));
        assert_eq!(t.resolve("otra", true, true, false), Some("folder-open"));
        assert!(t.icon_path("rust").is_some());
        assert!(t.icon_path("malo").is_none(), "un icono fuera de la extensión no se carga");
        // Un tema de fuente (como Seti) avisa en vez de fallar en silencio.
        std::fs::write(d.join("dist/f.json"), r#"{"iconDefinitions":{"a":{"fontCharacter":"\\E001"}},"file":"a"}"#).unwrap();
        assert!(IconTheme::load("f", &d.join("dist/f.json"), &d).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
