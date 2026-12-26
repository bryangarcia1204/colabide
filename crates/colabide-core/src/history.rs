//! Línea de tiempo local por archivo (Fase 8), como el `History/` de VS Code: cada guardado deja
//! una copia con fecha, origen y autores. Sólo en el anfitrión (el proyecto vive ahí); los invitados
//! la ven y restauran por la sala.
//!
//! `<datos>/history/<hash de carpeta+ruta>/entries.json` + `<id>.txt`. Se escribe en un hilo
//! propio (el guardado no espera), sólo si el contenido cambió (blake3), agrupando las entradas del
//! mismo origen hechas en pocos segundos y con límites por archivo (entradas y tamaño).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Entradas seguidas del mismo origen en menos de esto se agrupan en una.
const GROUP_SECS: i64 = 10;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub id: String,
    /// Segundos Unix.
    pub time: i64,
    /// save | focus | auto | exit | git | external | restore | rename
    pub source: String,
    /// Nombre que le puso el usuario (vacío = el del origen).
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub authors: Vec<String>,
    pub hash: String,
    pub size: usize,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    path: String,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_entries: 50, max_bytes: 256 * 1024 }
    }
}

struct Job {
    folder: PathBuf,
    rel: String,
    text: String,
    source: &'static str,
    authors: Vec<String>,
}

pub struct History {
    dir: Mutex<Option<PathBuf>>,
    limits: Mutex<Limits>,
    worker: OnceLock<Mutex<Sender<Job>>>,
}

fn now() -> (i64, u128) {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_secs() as i64, d.as_millis())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..16].to_string()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Default for History {
    fn default() -> Self {
        Self { dir: Mutex::new(None), limits: Mutex::new(Limits::default()), worker: OnceLock::new() }
    }
}

impl History {
    pub fn set_dir(&self, dir: PathBuf) {
        *lock(&self.dir) = Some(dir);
    }

    pub fn set_limits(&self, l: Limits) {
        *lock(&self.limits) = Limits { max_entries: l.max_entries.clamp(1, 1000), max_bytes: l.max_bytes.clamp(1024, 16 << 20) };
    }

    pub fn limits(&self) -> Limits {
        *lock(&self.limits)
    }

    /// Carpeta del historial de un archivo (aunque aún no exista).
    pub fn file_dir(&self, folder: &Path, rel: &str) -> Option<PathBuf> {
        let base = lock(&self.dir).clone()?;
        let key = blake3::hash(format!("{}\0{rel}", folder.display()).as_bytes()).to_hex()[..20].to_string();
        Some(base.join(key))
    }

    fn load(&self, folder: &Path, rel: &str) -> (Option<PathBuf>, Index) {
        let Some(dir) = self.file_dir(folder, rel) else { return (None, Index::default()) };
        let idx = std::fs::read(dir.join("entries.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Index>(&b).ok())
            .unwrap_or_else(|| Index { path: rel.to_string(), entries: Vec::new() });
        (Some(dir), idx)
    }

    fn store(dir: &Path, idx: &Index) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(".entries.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(idx).unwrap_or_default())?;
        std::fs::rename(tmp, dir.join("entries.json"))
    }

    /// Apunta una versión (en segundo plano).
    pub fn record(self: &Arc<Self>, folder: &Path, rel: &str, text: String, source: &'static str, authors: Vec<String>) {
        if lock(&self.dir).is_none() {
            return;
        }
        let tx = self.worker.get_or_init(|| {
            let (tx, rx) = channel::<Job>();
            let me = self.clone();
            std::thread::Builder::new()
                .name("historial".into())
                .spawn(move || {
                    while let Ok(j) = rx.recv() {
                        let _ = me.record_now(&j.folder, &j.rel, &j.text, j.source, &j.authors);
                    }
                })
                .ok();
            Mutex::new(tx)
        });
        let _ = lock(tx).send(Job { folder: folder.to_path_buf(), rel: rel.to_string(), text, source, authors });
    }

    /// Lo mismo, en este hilo (pruebas y restaurar). Devuelve la entrada escrita, si hubo.
    pub fn record_now(&self, folder: &Path, rel: &str, text: &str, source: &str, authors: &[String]) -> std::io::Result<Option<Entry>> {
        let limits = self.limits();
        if text.len() > limits.max_bytes {
            return Ok(None);
        }
        let (Some(dir), mut idx) = self.load(folder, rel) else { return Ok(None) };
        let h = hash(text);
        if idx.entries.last().is_some_and(|e| e.hash == h) {
            return Ok(None);
        }
        let (secs, millis) = now();
        std::fs::create_dir_all(&dir)?;
        let group = idx
            .entries
            .last()
            .is_some_and(|e| e.source == source && e.label.is_empty() && secs - e.time < GROUP_SECS && source != "restore");
        let entry = if group {
            let e = idx.entries.last_mut().expect("hay última");
            e.time = secs;
            e.hash = h;
            e.size = text.len();
            for a in authors {
                if !e.authors.contains(a) {
                    e.authors.push(a.clone());
                }
            }
            e.clone()
        } else {
            let e = Entry {
                id: format!("{millis:x}"),
                time: secs,
                source: source.to_string(),
                label: String::new(),
                authors: authors.to_vec(),
                hash: h,
                size: text.len(),
            };
            idx.entries.push(e.clone());
            e
        };
        std::fs::write(dir.join(format!("{}.txt", entry.id)), text)?;
        while idx.entries.len() > limits.max_entries {
            let old = idx.entries.remove(0);
            let _ = std::fs::remove_file(dir.join(format!("{}.txt", old.id)));
        }
        idx.path = rel.to_string();
        Self::store(&dir, &idx)?;
        Ok(Some(entry))
    }

    pub fn list(&self, folder: &Path, rel: &str) -> Vec<Entry> {
        self.load(folder, rel).1.entries
    }

    /// Hash de la última versión apuntada (para ver si el disco cambió fuera del IDE).
    pub fn last_hash(&self, folder: &Path, rel: &str) -> Option<String> {
        self.load(folder, rel).1.entries.last().map(|e| e.hash.clone())
    }

    pub fn content(&self, folder: &Path, rel: &str, id: &str) -> Result<String, String> {
        if !valid_id(id) {
            return Err("entrada no válida".into());
        }
        let dir = self.file_dir(folder, rel).ok_or("sin historial")?;
        std::fs::read_to_string(dir.join(format!("{id}.txt"))).map_err(|_| "esa versión ya no está".to_string())
    }

    pub fn delete(&self, folder: &Path, rel: &str, id: &str) -> Result<(), String> {
        let (Some(dir), mut idx) = self.load(folder, rel) else { return Err("sin historial".into()) };
        let before = idx.entries.len();
        idx.entries.retain(|e| e.id != id);
        if idx.entries.len() == before {
            return Err("esa versión ya no está".into());
        }
        let _ = std::fs::remove_file(dir.join(format!("{id}.txt")));
        Self::store(&dir, &idx).map_err(|e| e.to_string())
    }

    pub fn rename(&self, folder: &Path, rel: &str, id: &str, label: &str) -> Result<(), String> {
        let label: String = label.trim().chars().filter(|c| !c.is_control()).take(80).collect();
        let (Some(dir), mut idx) = self.load(folder, rel) else { return Err("sin historial".into()) };
        let e = idx.entries.iter_mut().find(|e| e.id == id).ok_or("esa versión ya no está")?;
        e.label = label;
        Self::store(&dir, &idx).map_err(|e| e.to_string())
    }

    /// El archivo cambió de nombre: su historial lo sigue.
    pub fn moved(&self, folder: &Path, from: &str, to: &str) {
        let (Some(a), Some(b)) = (self.file_dir(folder, from), self.file_dir(folder, to)) else { return };
        if a.exists() && !b.exists() && std::fs::rename(&a, &b).is_ok() {
            let (_, mut idx) = self.load(folder, to);
            idx.path = to.to_string();
            let _ = Self::store(&b, &idx);
        }
    }

    pub fn to_json(e: &Entry) -> Value {
        json!({ "kind": "local", "id": e.id, "time": e.time, "source": e.source, "label": e.label,
                "authors": e.authors, "size": e.size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apuntar_agrupar_y_limites() {
        let base = std::env::temp_dir().join(format!("colabide-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let h = History::default();
        h.set_dir(base.clone());
        let f = Path::new("/proyecto");
        assert!(h.record_now(f, "a.py", "uno", "save", &[]).unwrap().is_some());
        // Mismo contenido: nada.
        assert!(h.record_now(f, "a.py", "uno", "save", &[]).unwrap().is_none());
        // Mismo origen al momento: se agrupa (sigue habiendo una), con los autores sumados.
        h.record_now(f, "a.py", "dos", "save", &["Ana".into()]).unwrap();
        let l = h.list(f, "a.py");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].authors, vec!["Ana".to_string()]);
        assert_eq!(h.content(f, "a.py", &l[0].id).unwrap(), "dos");
        // Otro origen: entrada nueva.
        std::thread::sleep(std::time::Duration::from_millis(3));
        h.record_now(f, "a.py", "tres", "git", &[]).unwrap();
        assert_eq!(h.list(f, "a.py").len(), 2);
        // Límite de entradas: se van las más viejas.
        h.set_limits(Limits { max_entries: 2, max_bytes: 2048 });
        std::thread::sleep(std::time::Duration::from_millis(3));
        h.record_now(f, "a.py", "cuatro", "restore", &[]).unwrap();
        let l = h.list(f, "a.py");
        assert_eq!(l.iter().map(|e| e.source.as_str()).collect::<Vec<_>>(), ["git", "restore"]);
        // Demasiado grande: no se apunta.
        assert!(h.record_now(f, "a.py", &"x".repeat(3000), "save", &[]).unwrap().is_none());
        // Renombrar, mover y borrar.
        h.rename(f, "a.py", &l[0].id, " Antes del cambio\n").unwrap();
        assert_eq!(h.list(f, "a.py")[0].label, "Antes del cambio");
        h.moved(f, "a.py", "b.py");
        assert!(h.list(f, "a.py").is_empty());
        assert_eq!(h.list(f, "b.py").len(), 2);
        h.delete(f, "b.py", &l[0].id).unwrap();
        assert_eq!(h.list(f, "b.py").len(), 1);
        assert!(h.content(f, "b.py", "../x").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
