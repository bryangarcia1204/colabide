//! Tareas de .vscode/tasks.json («Ejecutar tarea» en la paleta): las de tipo shell, process y npm
//! se lanzan en una pestaña de terminal del IDE. Aquí se arma la orden: variables de VS Code
//! (${workspaceFolder}, ${file}…), entrecomillado, carpeta de trabajo y entorno.

use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Task {
    pub label: String,
    pub kind: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub detail: String,
    pub group: String,
    pub default: bool,
    pub runnable: bool,
    pub reason: String,
}

impl Task {
    pub fn from_json(v: &Value) -> Task {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let mut env: Vec<(String, String)> =
            v["env"].as_object().into_iter().flatten().map(|(k, x)| (k.clone(), x.as_str().unwrap_or_default().to_string())).collect();
        env.sort();
        Task {
            label: s("label"),
            kind: s("type"),
            command: s("command"),
            args: v["args"].as_array().into_iter().flatten().map(|a| a.as_str().unwrap_or_default().to_string()).collect(),
            cwd: s("cwd"),
            env,
            detail: s("detail"),
            group: s("group"),
            default: v["default"].as_bool() == Some(true),
            runnable: v["runnable"].as_bool() == Some(true),
            reason: s("reason"),
        }
    }
}

/// Lo que valen las variables de VS Code ahora.
#[derive(Default)]
pub struct Vars {
    pub folder: String,
    /// Archivo activo (ruta absoluta; vacío si no hay).
    pub file: String,
    pub line: usize,
}

const FILE_VARS: &[&str] = &["file", "fileBasename", "fileBasenameNoExtension", "fileExtname", "fileDirname", "relativeFile", "relativeFileDirname"];

/// Sustituye ${…}. Las que piden algo al usuario o a una extensión (input:, command:, config:)
/// no se pueden resolver aquí: error, y la tarea no se lanza a medias.
pub fn substitute(s: &str, v: &Vars) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    let rel = v.file.strip_prefix(&format!("{}/", v.folder)).unwrap_or(&v.file).to_string();
    let base = v.file.rsplit('/').next().unwrap_or_default().to_string();
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[at..]);
            return Ok(out);
        };
        let name = &after[..end];
        if FILE_VARS.contains(&name) && v.file.is_empty() {
            return Err(format!("usa ${{{name}}} y no hay ningún archivo abierto"));
        }
        let val = match name {
            "workspaceFolder" | "workspaceRoot" | "cwd" => v.folder.clone(),
            "workspaceFolderBasename" => v.folder.rsplit('/').next().unwrap_or_default().to_string(),
            "file" => v.file.clone(),
            "fileBasename" => base.clone(),
            "fileBasenameNoExtension" => base.rsplit_once('.').map(|(b, _)| b.to_string()).unwrap_or_else(|| base.clone()),
            "fileExtname" => base.rsplit_once('.').map(|(_, e)| format!(".{e}")).unwrap_or_default(),
            "fileDirname" => v.file.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default(),
            "relativeFile" => rel.clone(),
            "relativeFileDirname" => rel.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default(),
            "lineNumber" => v.line.to_string(),
            "pathSeparator" | "/" => "/".to_string(),
            "selectedText" => String::new(),
            n if n.starts_with("env:") => std::env::var(&n[4..]).unwrap_or_default(),
            n if n.starts_with("input:") || n.starts_with("command:") || n.starts_with("config:") => {
                return Err(format!("usa ${{{n}}}, que aquí no se puede resolver"));
            }
            n => return Err(format!("variable desconocida ${{{n}}}")),
        };
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Entre comillas simples para sh ('…'), con las comillas de dentro escapadas.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Sólo entrecomilla si hace falta (así la orden se lee mejor en la terminal).
pub fn quote_if_needed(s: &str) -> String {
    let safe = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    if safe { s.to_string() } else { sh_quote(s) }
}

fn valid_env_name(k: &str) -> bool {
    let mut it = k.chars();
    it.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && it.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Lo que hace falta para lanzar una tarea: lo que se enseña al usuario (la orden tal cual, como
/// «▶ Ejecutando tarea: …» de VS Code) y el guion que ejecuta /bin/sh -c en su terminal (con la
/// carpeta de trabajo y el entorno de la tarea). Se ejecuta directamente, sin teclearlo en un
/// shell interactivo.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub display: String,
    pub script: String,
}

/// Guion y orden visible de la tarea.
pub fn launch(t: &Task, v: &Vars) -> Result<Launch, String> {
    if !t.runnable {
        return Err(if t.reason.is_empty() { "esta tarea no se puede lanzar aquí".into() } else { t.reason.clone() });
    }
    let cmd = substitute(&t.command, v)?;
    let args = t.args.iter().map(|a| substitute(a, v)).collect::<Result<Vec<_>, _>>()?;
    let cwd = if t.cwd.is_empty() {
        v.folder.clone()
    } else {
        let c = substitute(&t.cwd, v)?;
        if c.starts_with('/') { c } else { format!("{}/{c}", v.folder) }
    };
    let mut parts: Vec<String> = Vec::with_capacity(args.len() + 1);
    // En las de tipo shell la orden va tal cual (puede llevar && o tuberías); en las demás es un programa.
    parts.push(if t.kind == "shell" { cmd } else { quote_if_needed(&cmd) });
    parts.extend(args.iter().map(|a| quote_if_needed(a)));
    let mut inner = format!("cd {} || exit 1; ", sh_quote(&cwd));
    for (k, val) in &t.env {
        if !valid_env_name(k) {
            return Err(format!("variable de entorno no válida: {k}"));
        }
        inner.push_str(&format!("export {k}={}; ", sh_quote(&substitute(val, v)?)));
    }
    let display = parts.join(" ");
    inner.push_str(&display);
    Ok(Launch { display, script: inner })
}

/// La misma orden en una sola línea: sh -c '…' (vale igual en bash, zsh o fish).
#[allow(dead_code)]
pub fn command_line(t: &Task, v: &Vars) -> Result<String, String> {
    launch(t, v).map(|l| format!("sh -c {}", sh_quote(&l.script)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vars() -> Vars {
        Vars { folder: "/home/u/proj".into(), file: "/home/u/proj/src/app.test.ts".into(), line: 7 }
    }

    #[test]
    fn variables() {
        let v = vars();
        assert_eq!(substitute("${workspaceFolder}/out", &v).unwrap(), "/home/u/proj/out");
        assert_eq!(substitute("${workspaceFolderBasename}", &v).unwrap(), "proj");
        assert_eq!(substitute("${relativeFile}:${lineNumber}", &v).unwrap(), "src/app.test.ts:7");
        assert_eq!(substitute("${fileBasenameNoExtension}${fileExtname}", &v).unwrap(), "app.test.ts");
        assert_eq!(substitute("${fileDirname}", &v).unwrap(), "/home/u/proj/src");
        assert!(substitute("${input:objetivo}", &v).unwrap_err().contains("input:objetivo"));
        assert!(substitute("${raro}", &v).is_err());
        assert!(substitute("${file}", &Vars { folder: "/p".into(), ..Default::default() }).is_err(), "sin archivo abierto");
        assert_eq!(substitute("sin llave ${", &v).unwrap(), "sin llave ${");
    }

    #[test]
    fn orden_shell_y_process() {
        let v = vars();
        let t = Task::from_json(&json!({"label": "compilar", "type": "shell", "command": "make && make test", "args": ["all", "con espacio"],
            "cwd": "sub", "env": {"B": "2", "A": "o'k"}, "runnable": true}));
        let line = command_line(&t, &v).unwrap();
        let inner = "cd '/home/u/proj/sub' || exit 1; export A='o'\\''k'; export B='2'; make && make test all 'con espacio'";
        assert_eq!(line, format!("sh -c {}", sh_quote(inner)));
        let p = Task::from_json(&json!({"type": "process", "command": "./run me.sh", "args": ["${file}"], "runnable": true}));
        let line = command_line(&p, &v).unwrap();
        assert!(line.contains("'\\''./run me.sh'\\'' /home/u/proj/src/app.test.ts"), "{line}");
        assert!(line.contains("cd '\\''/home/u/proj'\\''"), "sin cwd: la carpeta del proyecto: {line}");
        let bad = Task::from_json(&json!({"type": "gulp", "runnable": false, "reason": "tipo desconocido"}));
        assert_eq!(command_line(&bad, &v).unwrap_err(), "tipo desconocido");
        let env = Task::from_json(&json!({"type": "shell", "command": "x", "env": {"MAL NOMBRE": "1"}, "runnable": true}));
        assert!(command_line(&env, &v).is_err());
    }

    #[test]
    fn tarea_sin_shell_interactivo() {
        let v = vars();
        let t = Task::from_json(&json!({"label": "hola", "type": "shell", "command": "echo hola desde la tarea", "runnable": true}));
        let l = launch(&t, &v).unwrap();
        // Al usuario sólo se le enseña la orden, sin el cd ni las comillas internas.
        assert_eq!(l.display, "echo hola desde la tarea");
        assert_eq!(l.script, "cd '/home/u/proj' || exit 1; echo hola desde la tarea");
        assert!(!l.display.contains("sh -c") && !l.display.contains("cd '"));
        let p = Task::from_json(&json!({"type": "process", "command": "cargo", "args": ["build", "--profile", "rapido"], "cwd": "/otra", "runnable": true}));
        let l = launch(&p, &v).unwrap();
        assert_eq!(l.display, "cargo build --profile rapido");
        assert!(l.script.starts_with("cd '/otra' || exit 1; "), "{}", l.script);
    }

    #[test]
    fn comillas() {
        assert_eq!(quote_if_needed("--flag=1"), "--flag=1");
        assert_eq!(quote_if_needed("a b"), "'a b'");
        assert_eq!(quote_if_needed(""), "''");
        assert_eq!(quote_if_needed("$(rm -rf /)"), "'$(rm -rf /)'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
    }
}
