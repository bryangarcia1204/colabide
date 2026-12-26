//! Git (Fase 7) con el `git` del sistema: sin libgit2 ni crates nuevos.
//!
//! El repositorio vive en el anfitrión; los invitados piden lo mismo por `/room/git` y el
//! anfitrión comprueba sus permisos (ver `DocHub::git`). Aquí sólo hay lo que habla con git y
//! el diff por líneas para las marcas del margen (contra el texto compartido, no el disco).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::{Value, json};

/// Diferencias más allá de esto: el tramo central se marca entero como cambiado.
const MAX_EDIT_DISTANCE: usize = 2000;

pub fn run_in(root: &Path, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(root).args(["-c", "core.quotepath=off", "-c", "color.ui=never"]);
    // Nada de lo que un repositorio (o quien lo toque) ponga en su config se ejecuta al mirar:
    // sin fsmonitor, sin el transporte ext:: (ejecuta órdenes), sin protocolo file para submódulos.
    cmd.args(["-c", "core.fsmonitor=false", "-c", "protocol.ext.allow=never", "-c", "protocol.file.allow=user"]);
    cmd.args(args);
    // Nunca preguntar por credenciales en una terminal que no existe; sin bloqueos opcionales
    // (status no reescribe el índice mientras otro proceso trabaja).
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("no se pudo ejecutar git: {e}"))?;
    if let (Some(s), Some(mut w)) = (stdin, child.stdin.take()) {
        use std::io::Write;
        w.write_all(s.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.lines().filter(|l| !l.trim().is_empty()).take(6).collect::<Vec<_>>().join("\n");
        return Err(if msg.is_empty() { format!("git {} falló", args.first().unwrap_or(&"")) } else { msg });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Default)]
pub struct GitState {
    /// Carpeta del proyecto → (raíz del repo, prefijo de la carpeta dentro del repo), o None si no es repo.
    repos: Mutex<HashMap<PathBuf, Option<(PathBuf, String)>>>,
    /// Texto del índice por archivo: (mtime de .git/index, texto o None si no está en el índice).
    base: Mutex<HashMap<PathBuf, (Option<SystemTime>, Option<String>)>>,
}

impl GitState {
    pub fn repo(&self, folder: &Path) -> Option<(PathBuf, String)> {
        let mut m = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.get(folder) {
            return r.clone();
        }
        let r = run_in(folder, &["rev-parse", "--show-toplevel", "--show-prefix"], None).ok().map(|o| {
            let mut l = o.lines();
            (PathBuf::from(l.next().unwrap_or_default()), l.next().unwrap_or_default().to_string())
        });
        m.insert(folder.to_path_buf(), r.clone());
        r
    }

    /// Olvida lo que se sabe de la carpeta (tras `git init` o al cambiar de sala).
    pub fn forget(&self, folder: &Path) {
        self.repos.lock().unwrap_or_else(|e| e.into_inner()).remove(folder);
        self.base.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| !k.starts_with(folder));
    }

    /// Texto de `rel` en el índice (lo preparado). Se cachea hasta que cambie .git/index.
    fn base_text(&self, folder: &Path, rel: &str) -> Option<String> {
        let (root, _) = self.repo(folder)?;
        let stamp = std::fs::metadata(git_dir(&root).join("index")).and_then(|m| m.modified()).ok();
        let key = folder.join(rel);
        if let Some((s, t)) = self.base.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            if *s == stamp && stamp.is_some() {
                return t.clone();
            }
        }
        let t = run_in(folder, &["show", &format!(":./{rel}")], None).ok();
        let mut b = self.base.lock().unwrap_or_else(|e| e.into_inner());
        if b.len() > 500 {
            b.clear();
        }
        b.insert(key, (stamp, t.clone()));
        t
    }

    /// Marcas del margen para `text` (el documento compartido) frente al índice.
    pub fn gutter(&self, folder: &Path, rel: &str, text: &str) -> Value {
        if self.repo(folder).is_none() {
            return json!({ "marks": [], "repo": false });
        }
        let marks = match self.base_text(folder, rel) {
            Some(base) => marks(&base, text),
            // Fuera del índice: nuevo (o ignorado, que no se marca). En conflicto (sólo etapas
            // 1-3 en el índice) tampoco: las marcas <<<<<<< ya lo dicen todo.
            None if ignored(folder, rel) => Vec::new(),
            None if run_in(folder, &["ls-files", "-s", "--", rel], None).is_ok_and(|o| !o.trim().is_empty()) => Vec::new(),
            None => vec![json!({ "line": 0, "count": text.lines().count().max(1), "kind": "add" })],
        };
        json!({ "marks": marks, "repo": true })
    }

    /// Original (índice) y actual de un archivo, para la vista de comparación.
    pub fn original(&self, folder: &Path, rel: &str) -> Option<String> {
        self.base_text(folder, rel)
    }
}

fn git_dir(root: &Path) -> PathBuf {
    let g = root.join(".git");
    // Worktrees y submódulos: .git es un archivo "gitdir: …".
    if let Ok(s) = std::fs::read_to_string(&g) {
        if let Some(p) = s.trim().strip_prefix("gitdir: ") {
            let p = PathBuf::from(p);
            return if p.is_absolute() { p } else { root.join(p) };
        }
    }
    g
}

fn ignored(folder: &Path, rel: &str) -> bool {
    run_in(folder, &["check-ignore", "-q", "--", rel], None).is_ok()
}

/// Estado del repositorio: rama, remoto y archivos (rutas relativas a la carpeta del proyecto).
pub fn status(state: &GitState, folder: &Path) -> Result<Value, String> {
    let Some((_, prefix)) = state.repo(folder) else { return Ok(json!({ "repo": false })) };
    let out = match run_in(folder, &["status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all", "--ignored=matching", "--", "."], None) {
        Ok(o) => o,
        Err(e) => {
            // Se borró .git (o la carpeta dejó de estar en un repo): se olvida lo cacheado y,
            // si de verdad ya no hay repo, se dice (la UI quita las decoraciones del árbol).
            state.forget(folder);
            if state.repo(folder).is_none() {
                return Ok(json!({ "repo": false }));
            }
            return Err(e);
        }
    };
    let mut branch = String::new();
    let (mut upstream, mut ahead, mut behind) = (String::new(), 0i64, 0i64);
    let mut files = Vec::new();
    let mut it = out.split('\0').peekable();
    let strip = |p: &str| p.strip_prefix(prefix.as_str()).unwrap_or(p).to_string();
    while let Some(rec) = it.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(h) = rec.strip_prefix("# branch.head ") {
            branch = h.to_string();
        } else if let Some(u) = rec.strip_prefix("# branch.upstream ") {
            upstream = u.to_string();
        } else if let Some(ab) = rec.strip_prefix("# branch.ab ") {
            let mut p = ab.split(' ');
            ahead = p.next().and_then(|x| x.trim_start_matches('+').parse().ok()).unwrap_or(0);
            behind = p.next().and_then(|x| x.trim_start_matches('-').parse().ok()).unwrap_or(0);
        } else if rec.starts_with('#') {
        } else if let Some(p) = rec.strip_prefix("? ") {
            files.push(json!({ "path": strip(p), "index": "?", "work": "?", "code": "U" }));
        } else if let Some(p) = rec.strip_prefix("! ") {
            files.push(json!({ "path": strip(p.trim_end_matches('/')), "index": "!", "work": "!", "code": "I", "dir": p.ends_with('/') }));
        } else {
            let kind = rec.as_bytes()[0];
            let fields: Vec<&str> = rec.splitn(if kind == b'2' { 10 } else if kind == b'u' { 11 } else { 9 }, ' ').collect();
            let xy = fields.get(1).copied().unwrap_or("..");
            let path = fields.last().copied().unwrap_or_default();
            let (x, y) = (&xy[..1], &xy[1..2]);
            let mut f = json!({ "path": strip(path), "index": x, "work": y });
            if kind == b'2' {
                f["from"] = json!(strip(it.next().unwrap_or_default()));
            }
            f["code"] = json!(if kind == b'u' {
                "C"
            } else if x == "D" || y == "D" {
                "D"
            } else if x == "A" {
                "A"
            } else if x == "R" {
                "R"
            } else {
                "M"
            });
            files.push(f);
        }
    }
    Ok(json!({ "repo": true, "branch": branch, "upstream": upstream, "ahead": ahead, "behind": behind, "files": files }))
}

pub fn branches(folder: &Path) -> Result<Value, String> {
    let out = run_in(folder, &["for-each-ref", "--format=%(HEAD)%00%(refname:short)%00%(upstream:short)", "refs/heads"], None)?;
    let list: Vec<Value> = out
        .lines()
        .map(|l| {
            let p: Vec<&str> = l.split('\0').collect();
            json!({ "current": p.first() == Some(&"*"), "name": p.get(1).unwrap_or(&""), "upstream": p.get(2).unwrap_or(&"") })
        })
        .collect();
    Ok(json!({ "branches": list }))
}

pub fn log(folder: &Path, rel: Option<&str>, n: usize) -> Result<Value, String> {
    let n = format!("-n{}", n.clamp(1, 500));
    let mut args = vec!["log", n.as_str(), "--format=%H%x00%an%x00%ae%x00%at%x00%s"];
    if let Some(r) = rel {
        args.extend(["--follow", "--", r]);
    }
    let out = match run_in(folder, &args, None) {
        Ok(o) => o,
        // Repo sin commits todavía.
        Err(e) if e.contains("does not have any commits") => String::new(),
        Err(e) => return Err(e),
    };
    let commits: Vec<Value> = out
        .lines()
        .map(|l| {
            let p: Vec<&str> = l.split('\0').collect();
            json!({ "hash": p.first().unwrap_or(&""), "author": p.get(1).unwrap_or(&""), "email": p.get(2).unwrap_or(&""),
                    "time": p.get(3).and_then(|t| t.parse::<i64>().ok()).unwrap_or(0), "subject": p.get(4).unwrap_or(&"") })
        })
        .collect();
    Ok(json!({ "commits": commits }))
}

/// Mensaje con los coautores de la sesión (`Co-authored-by`), sin repetir los que ya estén.
pub fn with_coauthors(message: &str, coauthors: &[(String, String)]) -> String {
    let mut msg = message.trim_end().to_string();
    let mut added = false;
    for (name, email) in coauthors {
        let line = format!("Co-authored-by: {name} <{email}>");
        if !msg.contains(&line) {
            if !added {
                msg.push_str(if msg.contains("\nCo-authored-by: ") { "\n" } else { "\n\n" });
                added = true;
            }
            msg.push_str(&line);
            msg.push('\n');
        }
    }
    if !msg.ends_with('\n') {
        msg.push('\n');
    }
    msg
}

/// Texto de `rel` en una revisión ("HEAD", un hash…); None si no existe ahí.
pub fn show_file(folder: &Path, rev: &str, rel: &str) -> Option<String> {
    if rev.starts_with('-') {
        return None;
    }
    run_in(folder, &["show", &format!("{rev}:./{rel}")], None).ok()
}

/// Texto de `rel` en el índice (sin caché).
pub fn index_file(folder: &Path, rel: &str) -> Option<String> {
    run_in(folder, &["show", &format!(":./{rel}")], None).ok()
}

/// Escribe `content` como versión preparada de `rel` (sin tocar el disco).
pub fn write_index(folder: &Path, rel: &str, content: &str) -> Result<(), String> {
    let sha = run_in(folder, &["hash-object", "-w", "--stdin", &format!("--path={rel}")], Some(content))?;
    let mode = run_in(folder, &["ls-files", "-s", "--", rel], None)?
        .split_whitespace()
        .next()
        .map(String::from)
        .unwrap_or_else(|| "100644".into());
    // --cacheinfo va relativo a la raíz del repo, no a la carpeta del proyecto.
    let prefix = run_in(folder, &["rev-parse", "--show-prefix"], None)?;
    let full = format!("{}{rel}", prefix.trim());
    run_in(folder, &["update-index", "--add", "--cacheinfo", &format!("{mode},{},{full}", sha.trim())], None)?;
    Ok(())
}

/// Blame del texto actual (el compartido, aunque no esté guardado): una entrada por línea.
pub fn blame(folder: &Path, rel: &str, text: &str) -> Result<Value, String> {
    let out = run_in(folder, &["blame", "--porcelain", "--contents", "-", "--", rel], Some(text))?;
    let mut info: HashMap<String, (String, i64, String)> = HashMap::new();
    let mut lines: Vec<Value> = Vec::new();
    let mut cur = String::new();
    let (mut author, mut time, mut summary) = (String::new(), 0i64, String::new());
    for l in out.lines() {
        if let Some(rest) = l.strip_prefix('\t') {
            let _ = rest;
            let (a, t, s) = info.entry(cur.clone()).or_insert_with(|| (author.clone(), time, summary.clone())).clone();
            let uncommitted = cur.chars().all(|c| c == '0');
            lines.push(json!({
                "hash": if uncommitted { String::new() } else { cur.get(..8).unwrap_or(&cur).to_string() },
                "author": if uncommitted { "Sin commit".to_string() } else { a },
                "time": t, "summary": s,
            }));
            continue;
        }
        let mut parts = l.splitn(2, ' ');
        let (k, v) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        if k.len() == 40 && k.bytes().all(|b| b.is_ascii_hexdigit()) {
            cur = k.to_string();
            if let Some((a, t, s)) = info.get(&cur) {
                (author, time, summary) = (a.clone(), *t, s.clone());
            } else {
                (author, time, summary) = (String::new(), 0, String::new());
            }
        } else if k == "author" {
            author = v.to_string();
        } else if k == "author-time" {
            time = v.parse().unwrap_or(0);
        } else if k == "summary" {
            summary = v.to_string();
        }
    }
    Ok(json!({ "lines": lines }))
}

pub fn stash_list(folder: &Path) -> Result<Value, String> {
    let out = run_in(folder, &["stash", "list", "--format=%gd%x00%s%x00%ct"], None)?;
    let list: Vec<Value> = out
        .lines()
        .map(|l| {
            let p: Vec<&str> = l.split('\0').collect();
            json!({ "ref": p.first().unwrap_or(&""), "message": p.get(1).unwrap_or(&""), "time": p.get(2).and_then(|t| t.parse::<i64>().ok()).unwrap_or(0) })
        })
        .collect();
    Ok(json!({ "stashes": list }))
}

/// "stash@{N}" y nada más (no se pasa nada que git pueda leer como opción).
pub fn stash_ref_ok(r: &str) -> bool {
    r.strip_prefix("stash@{").and_then(|x| x.strip_suffix('}')).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Nombre de rama aceptable (lo comprueba git y además no puede parecer una opción).
pub fn branch_ok(folder: &Path, b: &str) -> bool {
    !b.is_empty() && !b.starts_with('-') && run_in(folder, &["check-ref-format", "--branch", b], None).is_ok()
}

pub fn merging(folder: &Path) -> bool {
    run_in(folder, &["rev-parse", "-q", "--verify", "MERGE_HEAD"], None).is_ok()
}

/// Mensaje que git dejó preparado para el commit del merge (.git/MERGE_MSG), sin comentarios.
pub fn merge_message(folder: &Path) -> Option<String> {
    let p = run_in(folder, &["rev-parse", "--git-path", "MERGE_MSG"], None).ok()?;
    let p = PathBuf::from(p.trim());
    let p = if p.is_absolute() { p } else { folder.join(p) };
    let m = clean_merge_msg(&std::fs::read_to_string(p).ok()?);
    (!m.is_empty()).then_some(m)
}

/// MERGE_MSG sin las líneas "# Conflicts: …" y sin blancos alrededor.
pub fn clean_merge_msg(raw: &str) -> String {
    raw.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// Nombres de los remotos configurados.
pub fn remotes(folder: &Path) -> Vec<String> {
    run_in(folder, &["remote"], None).map(|o| o.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()).unwrap_or_default()
}

/// Rama remota que sigue la actual (None: sin upstream, o HEAD suelto).
pub fn upstream(folder: &Path) -> Option<String> {
    run_in(folder, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"], None).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// ¿Hay algún commit? (un repo recién creado no tiene HEAD).
pub fn has_commits(folder: &Path) -> bool {
    run_in(folder, &["rev-parse", "-q", "--verify", "HEAD"], None).is_ok()
}

/// URL aceptable para `git remote add` o `git clone`: de red (https, ssh, git, usuario@host:ruta),
/// file:// o una ruta absoluta (un repo local o bare). Nada que git pueda leer como opción ni
/// transportes que ejecutan órdenes (ext::, fd::…).
pub fn remote_url_ok(url: &str) -> bool {
    let u = url.trim();
    if u.is_empty() || u.len() > 2000 || u.starts_with('-') || u.contains("::") || u.chars().any(|c| c.is_control() || c == ' ') {
        return false;
    }
    if let Some((scheme, rest)) = u.split_once("://") {
        return ["https", "http", "ssh", "git", "file"].contains(&scheme.to_ascii_lowercase().as_str()) && !rest.is_empty();
    }
    u.starts_with('/') || sanitize_remote(u).is_some()
}

/// Nombre válido en GitHub a partir de un texto: letras, números, '.', '-' y '_' (lo demás, '-').
pub fn repo_name_from(s: &str) -> Option<String> {
    let n: String = s.trim().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' }).collect();
    let n = n.trim_matches(|c| c == '-' || c == '.').to_string();
    (!n.is_empty() && n.len() <= 100).then_some(n)
}

/// Nombre del repositorio de GitHub para una carpeta (como hace VS Code: el de la carpeta).
pub fn repo_name_for(folder: &Path) -> String {
    folder.file_name().and_then(|n| n.to_str()).and_then(repo_name_from).unwrap_or_else(|| "proyecto".into())
}

/// Carpeta en la que `git clone` dejaría la URL (la última parte, sin .git).
pub fn clone_dir_name(url: &str) -> Option<String> {
    let u = url.trim().trim_end_matches('/');
    let last = u.rsplit(['/', ':']).next()?;
    repo_name_from(last.strip_suffix(".git").unwrap_or(last))
}

/// Nombre y correo para user.name / user.email: una línea corta, sin '<' ni '>', con '@'.
pub fn identity_ok(name: &str, email: &str) -> bool {
    let bad = |s: &str| s.is_empty() || s.len() > 200 || s.contains(['\n', '\r', '<', '>']) || s.starts_with('-');
    !bad(name.trim()) && !bad(email.trim()) && email.contains('@') && !email.trim().contains(' ')
}

// ---------------- GitHub (con `gh`) ----------------

pub fn gh(folder: &Path, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    let mut cmd = Command::new("gh");
    cmd.current_dir(folder).args(args);
    cmd.env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1").env("NO_COLOR", "1").env("GIT_TERMINAL_PROMPT", "0");
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "no está instalado gh (GitHub CLI): https://cli.github.com".to_string()
        } else {
            format!("no se pudo ejecutar gh: {e}")
        }
    })?;
    if let (Some(s), Some(mut w)) = (stdin, child.stdin.take()) {
        use std::io::Write;
        w.write_all(s.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.lines().filter(|l| !l.trim().is_empty()).take(4).collect::<Vec<_>>().join("\n");
        return Err(if msg.is_empty() { "gh falló".into() } else { msg });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn gh_json(folder: &Path, args: &[&str]) -> Result<Value, String> {
    let out = gh(folder, args, None)?;
    serde_json::from_str(&out).map_err(|e| format!("respuesta de gh: {e}"))
}

// ---------------- diff por líneas (Myers) ----------------

/// Tramo distinto: [a, a+a_len) del original frente a [b, b+b_len) del actual.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Hunk {
    pub a: usize,
    pub a_len: usize,
    pub b: usize,
    pub b_len: usize,
}

pub fn hunks_json(old: &str, new: &str) -> Value {
    json!(diff_lines(old, new).iter().map(|h| json!({ "a": h.a, "a_len": h.a_len, "b": h.b, "b_len": h.b_len })).collect::<Vec<_>>())
}

impl Hunk {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Hunk {
            a: v["a"].as_u64()? as usize,
            a_len: v["a_len"].as_u64()? as usize,
            b: v["b"].as_u64()? as usize,
            b_len: v["b_len"].as_u64()? as usize,
        })
    }
}

/// `old` con las líneas del tramo sustituidas por las de `new` (lo demás, como en `old`).
pub fn apply_hunk(old: &str, new: &str, h: Hunk) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.split_inclusive('\n').collect(), new.split_inclusive('\n').collect());
    let mut out = String::with_capacity(old.len() + new.len() / 4);
    a[..h.a.min(a.len())].iter().for_each(|l| out.push_str(l));
    let end_b = (h.b + h.b_len).min(b.len());
    let mut taken: Vec<&str> = b[h.b.min(end_b)..end_b].to_vec();
    let rest = &a[(h.a + h.a_len).min(a.len())..];
    // Si lo que sigue existe y la última línea tomada no acaba en \n (final de `new`), se añade.
    if !rest.is_empty() {
        if let Some(last) = taken.last_mut() {
            if !last.ends_with('\n') {
                out.push_str(&taken.concat());
                out.push('\n');
                taken.clear();
            }
        }
    }
    out.push_str(&taken.concat());
    rest.iter().for_each(|l| out.push_str(l));
    out
}

/// Desplazamiento en bytes del comienzo de la línea `line` (o el final si no hay tantas).
pub fn line_offset(text: &str, line: usize) -> usize {
    if line == 0 {
        return 0;
    }
    text.match_indices('\n').nth(line - 1).map(|(i, _)| i + 1).unwrap_or(text.len())
}

fn split_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    s.strip_suffix('\n').unwrap_or(s).split('\n').collect()
}

pub fn diff_lines(old: &str, new: &str) -> Vec<Hunk> {
    let (a, b) = (split_lines(old), split_lines(new));
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    if am.is_empty() && bm.is_empty() {
        return Vec::new();
    }
    let matches = if am.is_empty() || bm.is_empty() { Some(Vec::new()) } else { myers(am, bm) };
    let Some(matches) = matches else {
        return vec![Hunk { a: pre, a_len: am.len(), b: pre, b_len: bm.len() }];
    };
    let mut out = Vec::new();
    let (mut x, mut y) = (0usize, 0usize);
    for (mx, my) in matches.into_iter().chain(std::iter::once((am.len(), bm.len()))) {
        if mx > x || my > y {
            out.push(Hunk { a: pre + x, a_len: mx - x, b: pre + y, b_len: my - y });
        }
        x = mx + 1;
        y = my + 1;
    }
    out
}

/// Pares de líneas iguales (en orden) de la subsecuencia común más larga; None si la
/// distancia supera MAX_EDIT_DISTANCE (para no gastar memoria ni tiempo en un PC modesto).
fn myers(a: &[&str], b: &[&str]) -> Option<Vec<(usize, usize)>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = ((n + m) as usize).min(MAX_EDIT_DISTANCE) as isize;
    let off = max + 1;
    let mut v = vec![0isize; (2 * max + 3) as usize];
    // trace[d] = v[-(d+1)..=(d+1)] al empezar el paso d.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=max {
        trace.push(v[(off - d - 1) as usize..=(off + d + 1) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            let i = (off + k) as usize;
            let mut x = if k == -d || (k != d && v[i - 1] < v[i + 1]) { v[i + 1] } else { v[i - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[i] = x;
            if x >= n && y >= m {
                return Some(backtrack(&trace, n, m));
            }
            k += 2;
        }
    }
    None
}

fn backtrack(trace: &[Vec<isize>], n: isize, m: isize) -> Vec<(usize, usize)> {
    let (mut x, mut y) = (n, m);
    let mut out = Vec::new();
    for d in (0..trace.len() as isize).rev() {
        let vd = &trace[d as usize];
        let get = |k: isize| vd[(k + d + 1) as usize];
        let k = x - y;
        let pk = if k == -d || (k != d && get(k - 1) < get(k + 1)) { k + 1 } else { k - 1 };
        let px = get(pk);
        let py = px - pk;
        while x > px && y > py && x > 0 && y > 0 {
            out.push(((x - 1) as usize, (y - 1) as usize));
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            x = px;
            y = py;
        }
    }
    out.reverse();
    out
}

/// Marcas del margen (líneas del texto actual, desde 0): add, mod o del (borrado justo antes).
pub fn marks(base: &str, text: &str) -> Vec<Value> {
    diff_lines(base, text)
        .into_iter()
        .map(|h| {
            if h.b_len == 0 {
                json!({ "line": h.b, "count": 1, "kind": "del" })
            } else if h.a_len == 0 {
                json!({ "line": h.b, "count": h.b_len, "kind": "add" })
            } else {
                json!({ "line": h.b, "count": h.b_len, "kind": "mod" })
            }
        })
        .collect()
}

/// URL de un remoto que se puede pasar a un invitado para que clone: sólo de red (https, ssh,
/// git o "usuario@host:ruta"), sin usuario ni contraseña en las URL con esquema. None si es una
/// ruta local, file:// u otro transporte.
pub fn sanitize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('-') || url.chars().any(|c| c.is_control() || c == ' ') {
        return None;
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        if !["https", "http", "ssh", "git"].contains(&scheme.to_ascii_lowercase().as_str()) {
            return None;
        }
        let (auth, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = auth.rsplit_once('@').map(|(_, h)| h).unwrap_or(auth);
        if host.is_empty() {
            return None;
        }
        // En ssh:// el usuario (git@) no es secreto y hace falta; en http(s) puede ser un token.
        let user = if scheme == "ssh" { auth.rsplit_once('@').map(|(u, _)| u).filter(|u| !u.contains(':')) } else { None };
        return Some(match user {
            Some(u) => format!("{scheme}://{u}@{host}/{path}"),
            None => format!("{scheme}://{host}/{path}"),
        });
    }
    // Estilo scp: git@github.com:usuario/repo.git (no "C:\\…" ni rutas).
    let (host, path) = url.split_once(':')?;
    let hostname = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    if hostname.len() < 2 || hostname.contains('/') || path.is_empty() || path.starts_with('/') && path.starts_with("//") {
        return None;
    }
    Some(url.to_string())
}

/// Remoto para clonar: origin, o el primero que haya. (url, rama actual)
pub fn shareable_remote(folder: &Path) -> Option<(String, String)> {
    let remotes = run_in(folder, &["remote"], None).ok()?;
    let name = remotes.lines().find(|r| *r == "origin").or_else(|| remotes.lines().next())?.to_string();
    let url = run_in(folder, &["remote", "get-url", &name], None).ok()?;
    let branch = run_in(folder, &["rev-parse", "--abbrev-ref", "HEAD"], None).map(|b| b.trim().to_string()).unwrap_or_default();
    Some((sanitize_remote(url.trim())?, branch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotos_que_se_pueden_compartir() {
        assert_eq!(sanitize_remote("https://user:ghp_secreto@github.com/a/b.git").as_deref(), Some("https://github.com/a/b.git"));
        assert_eq!(sanitize_remote("git@github.com:a/b.git").as_deref(), Some("git@github.com:a/b.git"));
        assert_eq!(sanitize_remote("ssh://git@gitlab.com/a/b").as_deref(), Some("ssh://git@gitlab.com/a/b"));
        assert_eq!(sanitize_remote("/home/ana/repo"), None);
        assert_eq!(sanitize_remote("file:///home/ana/repo"), None);
        assert_eq!(sanitize_remote("ext::sh -c touch% /tmp/x"), None);
        assert_eq!(sanitize_remote("--upload-pack=touch /tmp/x"), None);
        assert_eq!(sanitize_remote("../otro"), None);
    }

    #[test]
    fn diff_por_lineas() {
        assert!(diff_lines("a\nb\n", "a\nb\n").is_empty());
        assert_eq!(diff_lines("a\nb\nc\n", "a\nX\nc\n"), vec![Hunk { a: 1, a_len: 1, b: 1, b_len: 1 }]);
        assert_eq!(diff_lines("a\nc\n", "a\nb\nc\n"), vec![Hunk { a: 1, a_len: 0, b: 1, b_len: 1 }]);
        assert_eq!(diff_lines("a\nb\nc\n", "a\nc\n"), vec![Hunk { a: 1, a_len: 1, b: 1, b_len: 0 }]);
        // Varios tramos con líneas iguales entre medias (Myers de verdad, no sólo prefijo/sufijo).
        let h = diff_lines("1\n2\n3\n4\n5\n6\n", "1\nX\n3\n4\n6\nY\n");
        assert_eq!(h, vec![
            Hunk { a: 1, a_len: 1, b: 1, b_len: 1 },
            Hunk { a: 4, a_len: 1, b: 4, b_len: 0 },
            Hunk { a: 6, a_len: 0, b: 5, b_len: 1 },
        ]);
        let m = marks("1\n2\n3\n4\n5\n6\n", "1\nX\n3\n4\n6\nY\n");
        let kinds: Vec<&str> = m.iter().map(|v| v["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["mod", "del", "add"]);
        // Muy distintos: un único tramo, sin explotar en memoria.
        let a: String = (0..5000).map(|i| format!("a{i}\n")).collect();
        let b: String = (0..5000).map(|i| format!("b{i}\n")).collect();
        assert_eq!(diff_lines(&a, &b), vec![Hunk { a: 0, a_len: 5000, b: 0, b_len: 5000 }]);
    }

    #[test]
    fn aplicar_tramos() {
        let old = "1\n2\n3\n4\n";
        let new = "1\nX\n3\n4\nY\n";
        let hs = diff_lines(old, new);
        assert_eq!(hs.len(), 2);
        // Sólo el primer tramo: el segundo queda como estaba.
        assert_eq!(apply_hunk(old, new, hs[0]), "1\nX\n3\n4\n");
        assert_eq!(apply_hunk(old, new, hs[1]), "1\n2\n3\n4\nY\n");
        // Al revés (deshacer un tramo de new con old).
        let back = Hunk { a: hs[0].b, a_len: hs[0].b_len, b: hs[0].a, b_len: hs[0].a_len };
        assert_eq!(apply_hunk(new, old, back), "1\n2\n3\n4\nY\n");
        assert_eq!(line_offset("ab\ncd\nef", 2), 6);
        assert_eq!(line_offset("ab\n", 5), 3);
        assert!(stash_ref_ok("stash@{3}") && !stash_ref_ok("stash@{x}") && !stash_ref_ok("--all"));
    }

    #[test]
    fn urls_y_nombres_para_publicar_y_clonar() {
        assert!(remote_url_ok("https://github.com/ana/proyecto.git"));
        assert!(remote_url_ok("git@github.com:ana/proyecto.git"));
        assert!(remote_url_ok("ssh://git@gitlab.com/a/b"));
        assert!(remote_url_ok("/srv/git/proyecto.git"));
        assert!(!remote_url_ok(""));
        assert!(!remote_url_ok("--upload-pack=touch /tmp/x"));
        assert!(!remote_url_ok("ext::sh -c touch% /tmp/x"));
        assert!(!remote_url_ok("fd::17"));
        assert!(!remote_url_ok("ftp://x/y"));
        assert!(!remote_url_ok("https://a b/c"));
        assert_eq!(repo_name_for(Path::new("/home/ana/Mi Proyecto")), "Mi-Proyecto");
        assert_eq!(repo_name_for(Path::new("/home/ana/colabide")), "colabide");
        assert_eq!(repo_name_from("..."), None);
        assert_eq!(clone_dir_name("https://github.com/ana/proyecto.git").as_deref(), Some("proyecto"));
        assert_eq!(clone_dir_name("git@github.com:ana/otro").as_deref(), Some("otro"));
        assert_eq!(clone_dir_name("/srv/git/base.git/").as_deref(), Some("base"));
        assert!(identity_ok("Ana Pérez", "ana@example.com"));
        assert!(!identity_ok("", "ana@example.com"));
        assert!(!identity_ok("Ana", "sin-arroba"));
        assert!(!identity_ok("Ana <x>", "ana@example.com"));
        assert!(!identity_ok("Ana\nMal", "ana@example.com"));
        assert_eq!(clean_merge_msg("Merge branch 'rama'\n\n# Conflicts:\n#\tuno.txt\n"), "Merge branch 'rama'");
        assert_eq!(clean_merge_msg("# sólo comentarios\n"), "");
    }

    #[test]
    fn sin_repo_tras_borrar_git_y_merge_en_curso() {
        let dir = std::env::temp_dir().join(format!("colabide-git-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| run_in(&dir, args, None);
        g(&["init", "-q", "-b", "main"]).unwrap();
        // Identidad sólo de este repo (nunca --global en las pruebas).
        g(&["config", "user.name", "Prueba"]).unwrap();
        g(&["config", "user.email", "prueba@colabide"]).unwrap();
        assert!(!has_commits(&dir));
        assert!(remotes(&dir).is_empty());
        assert_eq!(upstream(&dir), None);
        std::fs::write(dir.join("uno.txt"), "base\n").unwrap();
        g(&["add", "-A"]).unwrap();
        g(&["commit", "-q", "-m", "inicio"]).unwrap();
        assert!(has_commits(&dir));
        g(&["checkout", "-q", "-b", "rama"]).unwrap();
        std::fs::write(dir.join("uno.txt"), "de la rama\n").unwrap();
        g(&["commit", "-q", "-am", "rama"]).unwrap();
        g(&["checkout", "-q", "main"]).unwrap();
        std::fs::write(dir.join("uno.txt"), "de main\n").unwrap();
        g(&["commit", "-q", "-am", "main"]).unwrap();
        assert!(g(&["merge", "--no-edit", "rama"]).is_err(), "tiene que dar conflicto");
        assert!(merging(&dir));
        assert_eq!(merge_message(&dir).as_deref(), Some("Merge branch 'rama'"));
        g(&["merge", "--abort"]).unwrap();
        assert!(!merging(&dir));
        // Remoto añadido: aparece en la lista.
        g(&["remote", "add", "origin", "/srv/no-existe.git"]).unwrap();
        assert_eq!(remotes(&dir), ["origin"]);
        // Sin .git: el estado dice que no hay repo (aunque estuviera cacheado).
        let st = GitState::default();
        assert_eq!(status(&st, &dir).unwrap()["repo"], true);
        std::fs::remove_dir_all(dir.join(".git")).unwrap();
        assert_eq!(status(&st, &dir).unwrap()["repo"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coautores() {
        let c = vec![("Ana".to_string(), "ana@x".to_string())];
        assert_eq!(with_coauthors("Arreglo", &c), "Arreglo\n\nCo-authored-by: Ana <ana@x>\n");
        assert_eq!(with_coauthors("Arreglo\n\nCo-authored-by: Ana <ana@x>", &c), "Arreglo\n\nCo-authored-by: Ana <ana@x>\n");
    }

    #[test]
    fn repo_real() {
        let dir = std::env::temp_dir().join(format!("colabide-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let g = |args: &[&str]| run_in(&dir, args, None).unwrap();
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "Prueba"]);
        g(&["config", "user.email", "prueba@colabide"]);
        std::fs::write(dir.join("sub/a.txt"), "uno\ndos\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "inicio"]);
        std::fs::write(dir.join("sub/a.txt"), "uno\nDOS\n").unwrap();
        std::fs::write(dir.join("sub/nuevo.txt"), "x\n").unwrap();
        std::fs::write(dir.join("sub/b.log"), "x\n").unwrap();
        let st = GitState::default();
        // La carpeta del proyecto es un subdirectorio del repo: rutas relativas a ella.
        let folder = dir.join("sub");
        let s = status(&st, &folder).unwrap();
        assert_eq!(s["branch"], "main");
        let code = |p: &str| s["files"].as_array().unwrap().iter().find(|f| f["path"] == p).map(|f| f["code"].clone());
        assert_eq!(code("a.txt"), Some(json!("M")));
        assert_eq!(code("nuevo.txt"), Some(json!("U")));
        assert_eq!(code("b.log"), Some(json!("I")));
        let gm = st.gutter(&folder, "a.txt", "uno\nDOS\ntres\n");
        assert_eq!(gm["marks"], json!([{ "line": 1, "count": 2, "kind": "mod" }]));
        assert_eq!(st.gutter(&folder, "nuevo.txt", "x\n")["marks"][0]["kind"], "add");
        assert_eq!(st.gutter(&folder, "b.log", "x\n")["marks"], json!([]));
        assert_eq!(log(&folder, Some("a.txt"), 10).unwrap()["commits"][0]["subject"], "inicio");
        assert_eq!(branches(&folder).unwrap()["branches"][0]["name"], "main");
        // Blame del texto sin guardar: la línea nueva es "Sin commit".
        let b = blame(&folder, "a.txt", "uno\ndos\nnueva\n").unwrap();
        assert_eq!(b["lines"][0]["summary"], "inicio");
        assert_eq!(b["lines"][2]["author"], "Sin commit");
        // Preparar un tramo escribe el índice sin tocar el disco (rutas relativas a la subcarpeta).
        write_index(&folder, "a.txt", "uno\nDOS\n").unwrap();
        assert_eq!(index_file(&folder, "a.txt").as_deref(), Some("uno\nDOS\n"));
        assert_eq!(show_file(&folder, "HEAD", "a.txt").as_deref(), Some("uno\ndos\n"));
        assert!(branch_ok(&folder, "nueva-rama") && !branch_ok(&folder, "-x") && !branch_ok(&folder, "a..b"));
        assert!(!merging(&folder));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
