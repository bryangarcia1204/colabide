//! Atajos de teclado configurables (Ajustes → Atajos).
//!
//! La ventana pasa cada tecla con sus modificadores; aquí se convierte en un
//! acorde normalizado ("ctrl+shift+p", "f12", "alt+shift+f") y se busca en un
//! HashMap: una búsqueda por tecla, nada más. Los cambios del usuario se
//! guardan por comando en ui.json ("keys": {"comando": ["ctrl+k"]}); lo que no
//! se cambió sigue a los valores por defecto (los de siempre).
//! Las teclas de edición (Enter, Tab, Alt+↑/↓, Esc, Ctrl+Tab) no se configuran.

use std::cell::RefCell;
use std::collections::HashMap;

use serde_json::{Value, json};
use slint::platform::Key;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Any,
    /// Sólo con el foco en el editor (si no, la tecla sigue a su campo: Ctrl+Z en un cuadro de texto).
    Editor,
    /// En el editor y sin selección (Ctrl+C / Ctrl+X copian la línea; con selección, lo normal).
    EditorNoSel,
}

use Scope::*;

/// (comando, acordes por defecto, ámbito). El orden es el de Ajustes.
pub const DEFAULTS: &[(&str, &[&str], Scope)] = &[
    ("quick-open", &["ctrl+p"], Any),
    ("palette", &["ctrl+shift+p", "f1"], Any),
    ("save", &["ctrl+s"], Any),
    ("find", &["ctrl+f"], Any),
    ("replace", &["ctrl+h"], Any),
    ("search", &["ctrl+shift+f"], Any),
    ("undo", &["ctrl+z"], Editor),
    ("db-run", &["ctrl+enter"], Editor),
    ("db-run-all", &["ctrl+shift+enter"], Editor),
    ("redo", &["ctrl+y", "ctrl+shift+z"], Editor),
    ("toggle-comment", &["ctrl+/", "ctrl+7", "ctrl+:"], Editor),
    ("delete-line", &["ctrl+shift+k"], Editor),
    ("select-line", &["ctrl+l"], Editor),
    ("select-next", &["ctrl+d"], Editor),
    ("cursor-add-above", &["ctrl+alt+up"], Editor),
    ("cursor-add-below", &["ctrl+alt+down"], Editor),
    ("indent", &["ctrl+]"], Editor),
    ("outdent", &["ctrl+["], Editor),
    ("copy-line", &["ctrl+c"], EditorNoSel),
    ("cut-line", &["ctrl+x"], EditorNoSel),
    ("complete", &["ctrl+space"], Editor),
    ("hover", &["ctrl+i"], Editor),
    // Sólo con el foco en el editor (como VS Code): en el explorador F2 renombra el archivo.
    ("definition", &["f12"], Editor),
    ("rename", &["f2"], Editor),
    ("format", &["alt+shift+f"], Editor),
    ("problems", &["ctrl+shift+m"], Any),
    ("next-problem", &["f8"], Any),
    ("prev-problem", &["shift+f8"], Any),
    ("new-file", &["ctrl+n"], Any),
    ("new-dir", &["ctrl+shift+n"], Any),
    ("close-tab", &["ctrl+w"], Any),
    ("close-all", &[], Any),
    ("open-folder", &["ctrl+o"], Any),
    ("toggle-left", &["ctrl+b"], Any),
    ("explorer", &["ctrl+shift+e"], Any),
    ("git", &["ctrl+shift+g"], Any),
    ("toggle-right", &[], Any),
    ("toggle-terminal", &["ctrl+j", "ctrl+ñ", "ctrl+`"], Any),
    ("md-preview", &["ctrl+shift+v"], Any),
    ("settings", &["ctrl+,"], Any),
    ("font-up", &["ctrl++", "ctrl+="], Any),
    ("font-down", &["ctrl+-"], Any),
    ("refresh", &[], Any),
    // Depurador (como VS Code).
    ("debug-start", &["f5"], Any),
    ("debug-stop", &["shift+f5"], Any),
    ("debug-bp", &["f9"], Editor),
    ("debug-next", &["f10"], Any),
    ("debug-in", &["f11"], Any),
    ("debug-out", &["shift+f11"], Any),
];

fn special(c: char) -> Option<&'static str> {
    let k = |k: Key| char::from(k) == c;
    Some(match () {
        _ if k(Key::F1) => "f1",
        _ if k(Key::F2) => "f2",
        _ if k(Key::F3) => "f3",
        _ if k(Key::F4) => "f4",
        _ if k(Key::F5) => "f5",
        _ if k(Key::F6) => "f6",
        _ if k(Key::F7) => "f7",
        _ if k(Key::F8) => "f8",
        _ if k(Key::F9) => "f9",
        _ if k(Key::F10) => "f10",
        _ if k(Key::F11) => "f11",
        _ if k(Key::F12) => "f12",
        _ if k(Key::Tab) || k(Key::Backtab) => "tab",
        _ if k(Key::Return) => "enter",
        _ if k(Key::Escape) => "escape",
        _ if k(Key::Backspace) => "backspace",
        _ if k(Key::Delete) => "delete",
        _ if k(Key::Insert) => "insert",
        _ if k(Key::Home) => "home",
        _ if k(Key::End) => "end",
        _ if k(Key::PageUp) => "pageup",
        _ if k(Key::PageDown) => "pagedown",
        _ if k(Key::UpArrow) => "up",
        _ if k(Key::DownArrow) => "down",
        _ if k(Key::LeftArrow) => "left",
        _ if k(Key::RightArrow) => "right",
        _ if c == ' ' => "space",
        _ => return None,
    })
}

fn is_modifier(c: char) -> bool {
    [Key::Control, Key::Shift, Key::Alt, Key::Meta, Key::ShiftR, Key::ControlR, Key::AltGr].iter().any(|k| char::from(*k) == c)
}

/// Acorde normalizado de una pulsación; None si es sólo un modificador.
pub fn chord(text: &str, ctrl: bool, shift: bool, alt: bool) -> Option<String> {
    let mut chars = text.chars();
    let c = chars.next()?;
    let name = if chars.next().is_none() {
        if is_modifier(c) {
            return None;
        }
        match special(c) {
            Some(s) => s.to_string(),
            // Con Ctrl, algunas plataformas mandan el carácter de control (Ctrl+A = \x01).
            None if (c as u32) < 0x20 => ((b'a' + c as u8 - 1) as char).to_string(),
            None => c.to_lowercase().collect(),
        }
    } else {
        text.to_lowercase()
    };
    let mut out = String::new();
    if ctrl {
        out.push_str("ctrl+");
    }
    if alt {
        out.push_str("alt+");
    }
    if shift {
        out.push_str("shift+");
    }
    out.push_str(&name);
    Some(out)
}

#[derive(Default)]
struct State {
    /// Cambios del usuario: comando → acordes (vacío = sin atajo).
    overrides: HashMap<String, Vec<String>>,
    /// acorde → (comando, ámbito), ya resuelto.
    map: HashMap<String, (&'static str, Scope)>,
}

impl State {
    fn chords(&self, cmd: &str) -> Vec<String> {
        match self.overrides.get(cmd) {
            Some(v) => v.clone(),
            None => DEFAULTS.iter().find(|d| d.0 == cmd).map(|d| d.1.iter().map(|s| s.to_string()).collect()).unwrap_or_default(),
        }
    }
    fn rebuild(&mut self) {
        let mut map = HashMap::new();
        for (cmd, _, scope) in DEFAULTS {
            for c in self.chords(cmd) {
                map.entry(c).or_insert((*cmd, *scope));
            }
        }
        self.map = map;
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new({
        let mut s = State::default();
        s.rebuild();
        s
    });
}

/// Qué comando corresponde a la pulsación (si hay y se puede usar aquí).
pub fn lookup(text: &str, ctrl: bool, shift: bool, alt: bool, editor: bool, selection: bool) -> Option<&'static str> {
    let c = chord(text, ctrl, shift, alt)?;
    STATE.with(|s| {
        let s = s.borrow();
        let hit = s.map.get(&c).copied().or_else(|| {
            // "+" o ":" piden Mayús en muchos teclados: Ctrl+Mayús++ vale como Ctrl++.
            let letter = text.chars().next().is_some_and(char::is_alphabetic);
            (shift && !letter).then(|| chord(text, ctrl, false, alt)).flatten().and_then(|c| s.map.get(&c).copied())
        })?;
        match hit.1 {
            Any => Some(hit.0),
            Editor => editor.then_some(hit.0),
            EditorNoSel => (editor && !selection).then_some(hit.0),
        }
    })
}

/// Comando del IDE que tiene ese acorde, sea cual sea su ámbito (para que los atajos de las
/// extensiones de VS Code no pisen los del IDE).
pub fn owner(chord: &str) -> Option<&'static str> {
    STATE.with(|s| s.borrow().map.get(chord).map(|h| h.0))
}

/// "ctrl+shift+p" → "Ctrl+Mayús+P".
pub fn pretty(chord: &str) -> String {
    let parts: Vec<&str> = if chord.ends_with("++") {
        let mut p: Vec<&str> = chord[..chord.len() - 2].split('+').collect();
        p.push("+");
        p
    } else {
        chord.split('+').collect()
    };
    parts
        .iter()
        .map(|p| match *p {
            "ctrl" => "Ctrl".to_string(),
            "shift" => "Mayús".to_string(),
            "alt" => "Alt".to_string(),
            "space" => "Espacio".to_string(),
            "enter" => "Intro".to_string(),
            "escape" => "Esc".to_string(),
            "backspace" => "Retroceso".to_string(),
            "delete" => "Supr".to_string(),
            "pageup" => "RePág".to_string(),
            "pagedown" => "AvPág".to_string(),
            "up" => "↑".to_string(),
            "down" => "↓".to_string(),
            "left" => "←".to_string(),
            "right" => "→".to_string(),
            "home" => "Inicio".to_string(),
            "end" => "Fin".to_string(),
            "tab" => "Tab".to_string(),
            o => o.to_uppercase(),
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Texto del atajo de un comando (para la paleta y Ajustes); None si no es configurable.
pub fn label(cmd: &str) -> Option<String> {
    if !DEFAULTS.iter().any(|d| d.0 == cmd) {
        return None;
    }
    Some(STATE.with(|s| s.borrow().chords(cmd).iter().map(|c| pretty(c)).collect::<Vec<_>>().join("  ")))
}

pub fn is_changed(cmd: &str) -> bool {
    STATE.with(|s| s.borrow().overrides.contains_key(cmd))
}

/// Asigna un atajo a `cmd` (sustituye los suyos y se lo quita a quien lo tuviera).
/// Devuelve el comando que lo perdió, si había uno.
pub fn assign(cmd: &str, chord: &str) -> Result<Option<String>, String> {
    let plain = !chord.contains("ctrl+") && !chord.contains("alt+");
    let fkey = chord.trim_start_matches("shift+").starts_with('f') && chord.trim_start_matches("shift+").len() > 1;
    if plain && !fkey {
        return Err("usa Ctrl o Alt (o una tecla F): sin ellos la tecla dejaría de escribirse".into());
    }
    if !DEFAULTS.iter().any(|d| d.0 == cmd) {
        return Err(format!("comando desconocido: {cmd}"));
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let mut lost = None;
        for (other, _, _) in DEFAULTS {
            if *other == cmd {
                continue;
            }
            let mut ch = s.chords(other);
            if ch.iter().any(|c| c == chord) {
                ch.retain(|c| c != chord);
                s.overrides.insert(other.to_string(), ch);
                lost = Some(other.to_string());
            }
        }
        s.overrides.insert(cmd.to_string(), vec![chord.to_string()]);
        s.rebuild();
        Ok(lost)
    })
}

pub fn clear(cmd: &str) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.overrides.insert(cmd.to_string(), Vec::new());
        s.rebuild();
    });
}

pub fn reset_all() {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.overrides.clear();
        s.rebuild();
    });
}

pub fn load(v: &Value) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.overrides.clear();
        for (cmd, chords) in v.as_object().into_iter().flatten() {
            if DEFAULTS.iter().any(|d| d.0 == cmd) {
                let ch = chords.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_lowercase).collect();
                s.overrides.insert(cmd.clone(), ch);
            }
        }
        s.rebuild();
    });
}

pub fn to_json() -> Value {
    STATE.with(|s| json!(s.borrow().overrides))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(key: Key) -> String {
        char::from(key).to_string()
    }

    #[test]
    fn acordes_y_cambios() {
        reset_all();
        assert_eq!(chord("P", true, true, false).as_deref(), Some("ctrl+shift+p"));
        assert_eq!(chord(&k(Key::F12), false, false, false).as_deref(), Some("f12"));
        assert_eq!(chord(" ", true, false, false).as_deref(), Some("ctrl+space"));
        assert_eq!(chord("\u{10}", false, true, false), None); // sólo Mayús
        assert_eq!(chord("\u{1}", true, false, false).as_deref(), Some("ctrl+a"));
        assert_eq!(lookup("p", true, false, false, false, false), Some("quick-open"));
        assert_eq!(lookup(&k(Key::F1), false, false, false, false, false), Some("palette"));
        // Ctrl+Z fuera del editor sigue al campo de texto; Ctrl+C con selección, a copiar normal.
        assert_eq!(lookup("z", true, false, false, false, false), None);
        assert_eq!(lookup("z", true, false, false, true, false), Some("undo"));
        assert_eq!(lookup("c", true, false, false, true, true), None);
        assert_eq!(lookup("c", true, false, false, true, false), Some("copy-line"));
        // Ctrl+Mayús++ cuenta como Ctrl++.
        assert_eq!(lookup("+", true, true, false, false, false), Some("font-up"));
        assert_eq!(lookup("x", false, false, false, true, false), None);

        // Cambiar: Ctrl+K pasa a guardar; Ctrl+S queda libre; Ctrl+P se le quita a quick-open.
        assert_eq!(assign("save", "ctrl+k").unwrap(), None);
        assert_eq!(lookup("s", true, false, false, true, false), None);
        assert_eq!(lookup("k", true, false, false, true, false), Some("save"));
        assert_eq!(assign("save", "ctrl+p").unwrap().as_deref(), Some("quick-open"));
        assert_eq!(label("quick-open").as_deref(), Some(""));
        assert!(assign("save", "k").is_err());
        assert!(assign("save", "f5").is_ok());
        // Se guarda y se recupera.
        let saved = to_json();
        reset_all();
        assert_eq!(lookup("s", true, false, false, true, false), Some("save"));
        load(&saved);
        assert_eq!(lookup(&k(Key::F5), false, false, false, false, false), Some("save"));
        assert_eq!(label("palette").as_deref(), Some("Ctrl+Mayús+P  F1"));
        assert_eq!(pretty("ctrl++"), "Ctrl++");
        reset_all();
    }

    #[test]
    fn ctrl_coma_abre_ajustes() {
        reset_all();
        assert_eq!(chord(",", true, false, false).as_deref(), Some("ctrl+,"));
        assert_eq!(lookup(",", true, false, false, false, false), Some("settings"));
        // También con el foco en el editor (como en VS Code).
        assert_eq!(lookup(",", true, false, false, true, false), Some("settings"));
        assert_eq!(label("settings").as_deref(), Some("Ctrl+,"));
    }

    #[test]
    fn f2_en_el_explorador_no_es_del_editor() {
        reset_all();
        // Fuera del editor (explorador, paneles) estas teclas siguen a quien tiene el foco.
        for key in [Key::F2, Key::F12, Key::F9] {
            assert_eq!(lookup(&k(key), false, false, false, false, false), None, "{:?}", chord(&k(key), false, false, false));
        }
        assert_eq!(lookup(" ", true, false, false, false, false), None);
        assert_eq!(lookup("F", false, true, true, false, false), None);
        // En el editor, lo de siempre.
        assert_eq!(lookup(&k(Key::F2), false, false, false, true, false), Some("rename"));
        assert_eq!(lookup(&k(Key::F12), false, false, false, true, false), Some("definition"));
        assert_eq!(lookup(&k(Key::F9), false, false, false, true, false), Some("debug-bp"));
        assert_eq!(lookup(" ", true, false, false, true, false), Some("complete"));
        // F5 (depurar) sigue valiendo desde cualquier sitio.
        assert_eq!(lookup(&k(Key::F5), false, false, false, false, false), Some("debug-start"));
    }
}
