//! Temas de color: los dos de serie (oscuro y claro) y los que traigan las
//! extensiones (`[[themes]]` en extension.toml, sobre uno de los de serie).
//! Cambiar de tema sólo escribe unas propiedades del global Theme y la tabla
//! de colores del resaltado: no recarga nada.

use std::cell::RefCell;

use serde_json::Value;
use slint::{Color, ComponentHandle};

use crate::MainWindow;
use crate::highlight::Kind;

/// Claves de color de la interfaz, en el orden de `set`.
pub const UI_KEYS: [&str; 20] = [
    "bg", "panel", "elevated", "border", "text", "muted", "accent", "ok", "warn", "error", "hover", "selected", "selection",
    "popup", "overlay", "shadow", "find", "added", "modified", "removed",
];
/// Claves del resaltado, en el orden de `Kind`.
pub const SYNTAX_KEYS: [&str; 11] =
    ["text", "keyword", "type", "string", "comment", "number", "function", "macro", "variable", "constant", "interpolation"];

const DARK_UI: [u32; 20] = [
    0x282c33ff, 0x2f343eff, 0x3b414dff, 0x464b57ff, 0xdce0e5ff, 0xa9afbcff, 0x74ade8ff, 0xa1c181ff, 0xdec184ff, 0xd07277ff,
    0xffffff0d, 0x37404fff, 0x3e4451ff, 0x21252bff, 0xffffffff, 0x00000080, 0xe5c07bff, 0x73c991ff, 0x61afefff, 0xe06c75ff,
];
const DARK_SYNTAX: [u32; 11] =
    [0xdce0e5ff, 0xc678ddff, 0x4ec9b0ff, 0x98c379ff, 0x7f848eff, 0xd19a66ff, 0xe5c07bff, 0xe06c75ff, 0x61afefff, 0x3f7fc8ff, 0xc678ddff];
const LIGHT_UI: [u32; 20] = [
    0xfafafaff, 0xf0f0f1ff, 0xe3e4e6ff, 0xd3d4d8ff, 0x383a42ff, 0x6a6d77ff, 0x4078f2ff, 0x50a14fff, 0xb07d00ff, 0xd84a3eff,
    0x0000000d, 0xd7e1f7ff, 0xcfdaf3ff, 0xffffffff, 0x000000ff, 0x00000030, 0xc18401ff, 0x3a9a48ff, 0x4078f2ff, 0xd84a3eff,
];
const LIGHT_SYNTAX: [u32; 11] =
    [0x383a42ff, 0xa626a4ff, 0x0f8a8aff, 0x50a14fff, 0x9a9ca5ff, 0x986801ff, 0x4078f2ff, 0xe45649ff, 0x383a42ff, 0x986801ff, 0xa626a4ff];

fn rgba(v: u32) -> Color {
    Color::from_argb_u8(v as u8, (v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8)
}

/// "#rrggbb" o "#rrggbbaa".
pub fn parse_hex(s: &str) -> Option<Color> {
    let h = s.strip_prefix('#')?;
    if !(h.len() == 6 || h.len() == 8) || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(rgba(if h.len() == 6 { v << 8 | 0xff } else { v }))
}

#[derive(Clone)]
pub struct ThemeDef {
    pub id: String,
    pub name: String,
    pub light: bool,
    pub ui: [Color; 20],
    pub syntax: [Color; 11],
}

fn builtin(light: bool) -> ThemeDef {
    let (u, s) = if light { (LIGHT_UI, LIGHT_SYNTAX) } else { (DARK_UI, DARK_SYNTAX) };
    ThemeDef {
        id: if light { "light" } else { "dark" }.into(),
        name: if light { "Claro" } else { "Oscuro" }.into(),
        light,
        ui: u.map(rgba),
        syntax: s.map(rgba),
    }
}

/// Tema de una extensión: {id, name, base: dark|light, colors: {…}, syntax: {…}}.
/// Las claves que falten se toman del tema base; las desconocidas se ignoran (el core ya las rechaza).
pub fn from_ext(v: &Value) -> Option<ThemeDef> {
    let mut t = builtin(v["base"].as_str() == Some("light"));
    t.id = v["id"].as_str()?.to_string();
    t.name = v["name"].as_str()?.to_string();
    for (i, k) in UI_KEYS.iter().enumerate() {
        if let Some(c) = v["colors"][k].as_str().and_then(parse_hex) {
            t.ui[i] = c;
        }
    }
    for (i, k) in SYNTAX_KEYS.iter().enumerate() {
        if let Some(c) = v["syntax"][k].as_str().and_then(parse_hex) {
            t.syntax[i] = c;
        }
    }
    Some(t)
}

thread_local! {
    static THEMES: RefCell<Vec<ThemeDef>> = RefCell::new(vec![builtin(false), builtin(true)]);
    static CURRENT: RefCell<ThemeDef> = RefCell::new(builtin(false));
}

pub fn current_id() -> String {
    CURRENT.with(|c| c.borrow().id.clone())
}

/// Color de acento del tema (cursores extra).
pub fn accent() -> Color {
    let i = UI_KEYS.iter().position(|k| *k == "accent").unwrap_or(0);
    CURRENT.with(|c| c.borrow().ui[i])
}

pub fn term_fg() -> Color {
    let i = UI_KEYS.iter().position(|k| *k == "text").unwrap_or(0);
    CURRENT.with(|c| c.borrow().ui[i])
}

/// Los 16 colores ANSI del terminal según el tema: en los oscuros, los de siempre (One Dark); en
/// los claros, los de VS Code «Light+» (pensados para fondo blanco: el blanco ANSI es gris oscuro).
const TERM_ANSI_DARK: [u32; 16] = [
    0x1e2127, 0xe06c75, 0x98c379, 0xd19a66, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf, //
    0x5c6370, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xffffff,
];
const TERM_ANSI_LIGHT: [u32; 16] = [
    0x000000, 0xcd3131, 0x00bc00, 0x949800, 0x0451a5, 0xbc05bc, 0x0598bc, 0x555555, //
    0x666666, 0xcd3131, 0x14ce14, 0xb5ba00, 0x0451a5, 0xbc05bc, 0x0598bc, 0xa5a5a5,
];

/// Paleta ANSI (0xRRGGBB) para el tema claro u oscuro.
pub fn term_ansi_for(light: bool) -> &'static [u32; 16] {
    if light { &TERM_ANSI_LIGHT } else { &TERM_ANSI_DARK }
}

/// Paleta ANSI del tema actual.
pub fn term_ansi() -> &'static [u32; 16] {
    term_ansi_for(CURRENT.with(|c| c.borrow().light))
}

pub fn term_bg() -> Color {
    let i = UI_KEYS.iter().position(|k| *k == "bg").unwrap_or(0);
    CURRENT.with(|c| c.borrow().ui[i])
}

pub fn syntax_color(k: Kind) -> Color {
    CURRENT.with(|c| c.borrow().syntax[k as usize])
}

/// Lista nueva (al cargar las extensiones); conserva el tema elegido si sigue existiendo.
pub fn set_ext_themes(ui: &MainWindow, list: &[Value]) {
    THEMES.with(|t| {
        let mut t = t.borrow_mut();
        t.truncate(2);
        t.extend(list.iter().filter_map(from_ext));
    });
    let id = current_id();
    refresh_names(ui);
    if !select(ui, &id) {
        select(ui, "dark");
    }
}

fn refresh_names(ui: &MainWindow) {
    let names: Vec<slint::SharedString> = THEMES.with(|t| t.borrow().iter().map(|d| d.name.as_str().into()).collect());
    ui.set_theme_names(slint::ModelRc::new(slint::VecModel::from(names)));
}

/// Elige el tema por id; false si no existe (p. ej. la extensión que lo traía ya no está).
pub fn select(ui: &MainWindow, id: &str) -> bool {
    let Some((i, def)) = THEMES.with(|t| t.borrow().iter().enumerate().find(|(_, d)| d.id == id).map(|(i, d)| (i, d.clone())))
    else {
        return false;
    };
    ui.set_theme_index(i as i32);
    apply(ui, def);
    true
}

pub fn select_index(ui: &MainWindow, i: usize) {
    if let Some(def) = THEMES.with(|t| t.borrow().get(i).cloned()) {
        apply(ui, def);
    }
}

fn apply(ui: &MainWindow, def: ThemeDef) {
    let g = ui.global::<crate::Theme>();
    let c = def.ui;
    g.set_light(def.light);
    g.set_bg(c[0]);
    g.set_panel(c[1]);
    g.set_elevated(c[2]);
    g.set_border(c[3]);
    g.set_text(c[4]);
    g.set_muted(c[5]);
    g.set_accent(c[6]);
    g.set_ok(c[7]);
    g.set_warn(c[8]);
    g.set_error(c[9]);
    g.set_hover(c[10]);
    g.set_selected(c[11]);
    g.set_selection(c[12]);
    g.set_popup(c[13]);
    g.set_overlay(c[14]);
    g.set_shadow(c[15]);
    g.set_find(c[16]);
    g.set_added(c[17]);
    g.set_modified(c[18]);
    g.set_removed(c[19]);
    crate::jsontree::apply_theme(ui, def.light);
    CURRENT.with(|cur| *cur.borrow_mut() = def);
    // El terminal guarda sus colores ya calculados: se repinta con los del tema nuevo (sin reiniciarlo).
    crate::terminal::repaint(ui);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn colores_y_temas_de_extension() {
        assert_eq!(parse_hex("#102030"), Some(Color::from_argb_u8(255, 0x10, 0x20, 0x30)));
        assert_eq!(parse_hex("#10203040"), Some(Color::from_argb_u8(0x40, 0x10, 0x20, 0x30)));
        assert_eq!(parse_hex("102030"), None);
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("#zzzzzz"), None);
        // El orden de las claves del resaltado sigue al de Kind.
        assert_eq!(SYNTAX_KEYS[Kind::Interp as usize], "interpolation");
        assert_eq!(SYNTAX_KEYS[Kind::Comment as usize], "comment");
        let t = from_ext(&json!({
            "id": "nord.frio", "name": "Frío", "base": "light",
            "colors": { "bg": "#eceff4", "nada": "#000000" }, "syntax": { "keyword": "#5e81ac", "string": "mal" }
        }))
        .unwrap();
        assert!(t.light);
        assert_eq!(t.ui[0], parse_hex("#eceff4").unwrap());
        assert_eq!(t.ui[1], rgba(LIGHT_UI[1])); // lo que falta, del tema base
        assert_eq!(t.syntax[Kind::Keyword as usize], parse_hex("#5e81ac").unwrap());
        assert_eq!(t.syntax[Kind::Str as usize], rgba(LIGHT_SYNTAX[3]));
        assert!(from_ext(&json!({ "name": "sin id" })).is_none());
    }

    #[test]
    fn terminal_legible_en_claro() {
        // Luminancia relativa aproximada (0 negro, 1 blanco).
        let lum = |v: u32| (0.2126 * ((v >> 16) & 0xff) as f64 + 0.7152 * ((v >> 8) & 0xff) as f64 + 0.0722 * (v & 0xff) as f64) / 255.0;
        let claro = builtin(true);
        let (fg, bg) = (claro.ui[4], claro.ui[0]);
        let to_u32 = |c: Color| (c.red() as u32) << 16 | (c.green() as u32) << 8 | c.blue() as u32;
        assert!(lum(to_u32(fg)) < 0.3 && lum(to_u32(bg)) > 0.9, "texto casi negro sobre fondo claro");
        // En claro, los colores «normales» (0-7) se leen sobre blanco: ninguno es casi blanco.
        for (i, c) in term_ansi_for(true)[..8].iter().enumerate() {
            assert!(lum(*c) < 0.6, "ANSI {i} ({c:06x}) ilegible sobre blanco");
        }
        assert_eq!(term_ansi_for(false)[7], 0xabb2bf, "el oscuro no cambia");
        assert_ne!(term_ansi_for(true), term_ansi_for(false));
    }
}
