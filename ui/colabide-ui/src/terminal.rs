//! Terminal integrada: la salida del PTY (colabide-go) pasa por `vte` a una rejilla de celdas
//! y se pinta por tramos del mismo estilo. Sólo se rehacen las filas que cambian: una ráfaga
//! de salida cuesta lo que ocupan las filas tocadas, no la pantalla entera.
//! Si estás de invitado en una sala, la terminal es la del anfitrión (aislada, ver
//! go/colabide-go/term/sandbox.go) y lo dice la cabecera.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use serde_json::{Value, json};
use slint::{Color, Model, ModelRc, SharedString, VecModel};
use vte::{Params, Perform};

use crate::{MainWindow, Rpc, TermLine, TermSpan, TermTab};

const SCROLLBACK: usize = 3000;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Attr {
    fg: Option<u32>,
    bg: Option<u32>,
    bold: bool,
    dim: bool,
    inverse: bool,
    underline: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Cell {
    ch: char,
    a: Attr,
}

const BLANK: Cell = Cell { ch: ' ', a: Attr { fg: None, bg: None, bold: false, dim: false, inverse: false, underline: false } };

pub struct Screen {
    pub cols: usize,
    pub rows: usize,
    grid: Vec<Vec<Cell>>,
    alt: Option<(Vec<Vec<Cell>>, (usize, usize))>,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub x: usize,
    pub y: usize,
    wrap: bool,
    attr: Attr,
    saved: (usize, usize, Attr),
    top: usize,
    bot: usize,
    pub cursor_visible: bool,
    pub app_cursor: bool,
    pub bracketed: bool,
    pub title: String,
    /// Carpeta anunciada por el shell con OSC 7 (file://equipo/ruta), ya decodificada.
    pub cwd: String,
    dirty: Vec<bool>,
    /// Respuestas que el programa pidió (p. ej. posición del cursor): van de vuelta al PTY.
    pub reply: Vec<u8>,
}

impl Screen {
    pub fn new(cols: usize, rows: usize) -> Self {
        let (cols, rows) = (cols.max(2), rows.max(1));
        Screen {
            cols,
            rows,
            grid: vec![vec![BLANK; cols]; rows],
            alt: None,
            scrollback: VecDeque::new(),
            x: 0,
            y: 0,
            wrap: false,
            attr: Attr::default(),
            saved: (0, 0, Attr::default()),
            top: 0,
            bot: rows - 1,
            cursor_visible: true,
            app_cursor: false,
            bracketed: false,
            title: String::new(),
            cwd: String::new(),
            dirty: vec![true; rows],
            reply: Vec::new(),
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(2), rows.max(1));
        if cols == self.cols && rows == self.rows {
            return;
        }
        for r in self.grid.iter_mut() {
            r.resize(cols, BLANK);
        }
        // Si encoge, lo de arriba se va al historial (como en cualquier terminal).
        while self.grid.len() > rows {
            if self.y > 0 {
                let r = self.grid.remove(0);
                self.push_scrollback(r);
                self.y -= 1;
            } else {
                self.grid.pop();
            }
        }
        while self.grid.len() < rows {
            match self.scrollback.pop_back().filter(|_| self.alt.is_none()) {
                Some(mut r) => {
                    r.resize(cols, BLANK);
                    self.grid.insert(0, r);
                    self.y += 1;
                }
                None => self.grid.push(vec![BLANK; cols]),
            }
        }
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bot = rows - 1;
        self.x = self.x.min(cols - 1);
        self.y = self.y.min(rows - 1);
        self.wrap = false;
        self.dirty = vec![true; rows];
    }

    pub fn feed(&mut self, parser: &mut vte::Parser, bytes: &[u8]) {
        parser.advance(self, bytes);
    }

    fn push_scrollback(&mut self, row: Vec<Cell>) {
        if self.alt.is_some() {
            return;
        }
        self.scrollback.push_back(row);
        if self.scrollback.len() > SCROLLBACK {
            self.scrollback.pop_front();
        }
    }

    fn mark(&mut self, y: usize) {
        if let Some(d) = self.dirty.get_mut(y) {
            *d = true;
        }
    }

    fn mark_all(&mut self) {
        self.dirty.iter_mut().for_each(|d| *d = true);
    }

    fn blank(&self) -> Cell {
        Cell { ch: ' ', a: Attr { bg: self.attr.bg, ..Attr::default() } }
    }

    fn scroll_up(&mut self, n: usize) {
        for _ in 0..n {
            let r = self.grid.remove(self.top);
            if self.top == 0 {
                self.push_scrollback(r);
            }
            let b = vec![self.blank(); self.cols];
            self.grid.insert(self.bot, b);
        }
        for y in self.top..=self.bot {
            self.mark(y);
        }
    }

    fn scroll_down(&mut self, n: usize) {
        for _ in 0..n {
            self.grid.remove(self.bot);
            let b = vec![self.blank(); self.cols];
            self.grid.insert(self.top, b);
        }
        for y in self.top..=self.bot {
            self.mark(y);
        }
    }

    fn linefeed(&mut self) {
        self.wrap = false;
        if self.y == self.bot {
            self.scroll_up(1);
        } else if self.y + 1 < self.rows {
            self.y += 1;
        }
    }

    fn erase(&mut self, y: usize, from: usize, to: usize) {
        let b = self.blank();
        if let Some(r) = self.grid.get_mut(y) {
            for c in r.iter_mut().take(to.min(self.cols)).skip(from) {
                *c = b;
            }
        }
        self.mark(y);
    }

    fn set_alt(&mut self, on: bool) {
        if on && self.alt.is_none() {
            let main = std::mem::replace(&mut self.grid, vec![vec![BLANK; self.cols]; self.rows]);
            self.alt = Some((main, (self.x, self.y)));
        } else if !on {
            if let Some((main, (x, y))) = self.alt.take() {
                self.grid = main;
                self.grid.resize(self.rows, vec![BLANK; self.cols]);
                for r in self.grid.iter_mut() {
                    r.resize(self.cols, BLANK);
                }
                self.x = x.min(self.cols - 1);
                self.y = y.min(self.rows - 1);
            }
        }
        self.mark_all();
    }

    fn sgr(&mut self, params: &Params) {
        let flat: Vec<Vec<u16>> = params.iter().map(|p| p.to_vec()).collect();
        if flat.is_empty() {
            self.attr = Attr::default();
            return;
        }
        let mut i = 0;
        while i < flat.len() {
            let p = &flat[i];
            let n = p[0];
            // 38/48: o con subparámetros (38:2:r:g:b) o seguidos (38;2;r;g;b).
            let color = |i: &mut usize| -> Option<u32> {
                if p.len() > 1 {
                    return match p[1] {
                        5 => p.get(2).map(|&c| 0x100 | c as u32),
                        2 => {
                            let o = if p.len() >= 6 { 3 } else { 2 };
                            let g = |k: usize| *p.get(o + k).unwrap_or(&0) as u32;
                            Some(0x1000000 | (g(0) << 16) | (g(1) << 8) | g(2))
                        }
                        _ => None,
                    };
                }
                let at = |k: usize| flat.get(*i + k).map(|v| v[0]);
                match at(1) {
                    Some(5) => {
                        let c = at(2).unwrap_or(0) as u32;
                        *i += 2;
                        Some(0x100 | c)
                    }
                    Some(2) => {
                        let (r, g, b) = (at(2).unwrap_or(0) as u32, at(3).unwrap_or(0) as u32, at(4).unwrap_or(0) as u32);
                        *i += 4;
                        Some(0x1000000 | (r << 16) | (g << 8) | b)
                    }
                    _ => None,
                }
            };
            match n {
                0 => self.attr = Attr::default(),
                1 => self.attr.bold = true,
                2 => self.attr.dim = true,
                4 => self.attr.underline = true,
                7 => self.attr.inverse = true,
                22 => {
                    self.attr.bold = false;
                    self.attr.dim = false
                }
                24 => self.attr.underline = false,
                27 => self.attr.inverse = false,
                30..=37 => self.attr.fg = Some(0x100 | (n - 30) as u32),
                38 => self.attr.fg = color(&mut i),
                39 => self.attr.fg = None,
                40..=47 => self.attr.bg = Some(0x100 | (n - 40) as u32),
                48 => self.attr.bg = color(&mut i),
                49 => self.attr.bg = None,
                90..=97 => self.attr.fg = Some(0x100 | (n - 90 + 8) as u32),
                100..=107 => self.attr.bg = Some(0x100 | (n - 100 + 8) as u32),
                _ => {}
            }
            i += 1;
        }
    }

    /// Filas cambiadas desde la última vez (y las borra).
    pub fn take_dirty(&mut self) -> Vec<usize> {
        let out: Vec<usize> = self.dirty.iter().enumerate().filter(|(_, d)| **d).map(|(i, _)| i).collect();
        self.dirty.iter_mut().for_each(|d| *d = false);
        out
    }

    /// Una fila de la vista: con `back` > 0, desplazada hacia el historial.
    pub fn view_row(&self, y: usize, back: usize) -> &[Cell] {
        if back == 0 || self.alt.is_some() {
            return &self.grid[y];
        }
        let sb = self.scrollback.len();
        let back = back.min(sb);
        if y < back {
            &self.scrollback[sb - back + y]
        } else {
            &self.grid[y - back]
        }
    }

    pub fn text(&self) -> String {
        let mut s = String::new();
        for r in self.scrollback.iter().chain(self.grid.iter()) {
            let line: String = r.iter().map(|c| c.ch).collect();
            s.push_str(line.trim_end());
            s.push('\n');
        }
        s
    }
}

fn arg(params: &Params, i: usize, def: usize) -> usize {
    params.iter().nth(i).and_then(|p| p.first().copied()).map(|v| if v == 0 { def } else { v as usize }).unwrap_or(def)
}

impl Perform for Screen {
    fn print(&mut self, c: char) {
        if self.wrap {
            self.x = 0;
            self.linefeed();
        }
        let a = self.attr;
        let (x, y) = (self.x, self.y);
        if let Some(cell) = self.grid.get_mut(y).and_then(|r| r.get_mut(x)) {
            *cell = Cell { ch: c, a };
        }
        self.mark(y);
        if self.x + 1 >= self.cols {
            self.wrap = true;
        } else {
            self.x += 1;
        }
    }

    fn execute(&mut self, b: u8) {
        match b {
            b'\n' | 0x0b | 0x0c => self.linefeed(),
            b'\r' => {
                self.x = 0;
                self.wrap = false
            }
            0x08 => {
                self.x = self.x.saturating_sub(1);
                self.wrap = false
            }
            b'\t' => self.x = ((self.x / 8 + 1) * 8).min(self.cols - 1),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell: bool) {
        if let [kind, title, ..] = params {
            if *kind == b"0" || *kind == b"2" {
                self.title = String::from_utf8_lossy(title).into_owned();
            }
            if *kind == b"7" {
                // Puede venir troceado si la ruta lleva ';'.
                let url = params[1..].iter().map(|p| String::from_utf8_lossy(p)).collect::<Vec<_>>().join(";");
                if let Some(rest) = url.strip_prefix("file://") {
                    let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
                    self.cwd = percent_decode(path);
                }
            }
        }
    }

    fn csi_dispatch(&mut self, params: &Params, inter: &[u8], _ignore: bool, action: char) {
        let private = inter.first() == Some(&b'?');
        let (cols, rows) = (self.cols, self.rows);
        self.wrap = false;
        match action {
            'A' => self.y = self.y.saturating_sub(arg(params, 0, 1)).max(if self.y >= self.top { self.top } else { 0 }),
            'B' | 'e' => self.y = (self.y + arg(params, 0, 1)).min(if self.y <= self.bot { self.bot } else { rows - 1 }),
            'C' | 'a' => self.x = (self.x + arg(params, 0, 1)).min(cols - 1),
            'D' => self.x = self.x.saturating_sub(arg(params, 0, 1)),
            'E' => {
                self.y = (self.y + arg(params, 0, 1)).min(rows - 1);
                self.x = 0
            }
            'F' => {
                self.y = self.y.saturating_sub(arg(params, 0, 1));
                self.x = 0
            }
            'G' | '`' => self.x = (arg(params, 0, 1) - 1).min(cols - 1),
            'd' => self.y = (arg(params, 0, 1) - 1).min(rows - 1),
            'H' | 'f' => {
                self.y = (arg(params, 0, 1) - 1).min(rows - 1);
                self.x = (arg(params, 1, 1) - 1).min(cols - 1);
            }
            'J' => {
                let (x, y) = (self.x, self.y);
                match arg(params, 0, 0) {
                    0 => {
                        self.erase(y, x, cols);
                        for r in y + 1..rows {
                            self.erase(r, 0, cols);
                        }
                    }
                    1 => {
                        self.erase(y, 0, x + 1);
                        for r in 0..y {
                            self.erase(r, 0, cols);
                        }
                    }
                    2 => (0..rows).for_each(|r| self.erase(r, 0, cols)),
                    3 => self.scrollback.clear(),
                    _ => {}
                }
            }
            'K' => {
                let (x, y) = (self.x, self.y);
                match arg(params, 0, 0) {
                    0 => self.erase(y, x, cols),
                    1 => self.erase(y, 0, x + 1),
                    _ => self.erase(y, 0, cols),
                }
            }
            'X' => {
                let (x, y) = (self.x, self.y);
                self.erase(y, x, x + arg(params, 0, 1));
            }
            'P' => {
                let (x, y, n, b) = (self.x, self.y, arg(params, 0, 1), self.blank());
                let r = &mut self.grid[y];
                for _ in 0..n.min(cols - x) {
                    r.remove(x);
                    r.push(b);
                }
                self.mark(y);
            }
            '@' => {
                let (x, y, n, b) = (self.x, self.y, arg(params, 0, 1), self.blank());
                let r = &mut self.grid[y];
                for _ in 0..n.min(cols - x) {
                    r.insert(x, b);
                    r.pop();
                }
                self.mark(y);
            }
            'L' | 'M' if self.y >= self.top && self.y <= self.bot => {
                let saved = self.top;
                self.top = self.y;
                if action == 'L' {
                    self.scroll_down(arg(params, 0, 1));
                } else {
                    // borrar líneas no manda nada al historial
                    let n = arg(params, 0, 1);
                    for _ in 0..n {
                        self.grid.remove(self.top);
                        let b = vec![self.blank(); cols];
                        self.grid.insert(self.bot, b);
                    }
                    for y in self.top..=self.bot {
                        self.mark(y);
                    }
                }
                self.top = saved;
                self.x = 0;
            }
            'S' => self.scroll_up(arg(params, 0, 1)),
            'T' => self.scroll_down(arg(params, 0, 1)),
            'm' => self.sgr(params),
            'r' if !private => {
                let t = arg(params, 0, 1) - 1;
                let b = arg(params, 1, rows) - 1;
                if t < b && b < rows {
                    self.top = t;
                    self.bot = b;
                    self.x = 0;
                    self.y = 0;
                }
            }
            's' => self.saved = (self.x, self.y, self.attr),
            'u' => (self.x, self.y, self.attr) = self.saved,
            'n' if arg(params, 0, 0) == 6 => {
                self.reply.extend(format!("\x1b[{};{}R", self.y + 1, self.x + 1).bytes());
            }
            'c' if !private => self.reply.extend(b"\x1b[?6c"),
            'h' | 'l' if private => {
                let on = action == 'h';
                for p in params.iter() {
                    match p[0] {
                        1 => self.app_cursor = on,
                        25 => self.cursor_visible = on,
                        47 | 1047 | 1049 => {
                            if action == 'h' && p[0] == 1049 {
                                self.saved = (self.x, self.y, self.attr);
                            }
                            self.set_alt(on);
                            if !on && p[0] == 1049 {
                                (self.x, self.y, self.attr) = self.saved;
                            }
                        }
                        2004 => self.bracketed = on,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        let y = self.y;
        self.mark(y);
    }

    fn esc_dispatch(&mut self, inter: &[u8], _ignore: bool, b: u8) {
        if !inter.is_empty() {
            return; // juegos de caracteres (ESC ( B…): se ignoran
        }
        match b {
            b'7' => self.saved = (self.x, self.y, self.attr),
            b'8' => (self.x, self.y, self.attr) = self.saved,
            b'D' => self.linefeed(),
            b'E' => {
                self.x = 0;
                self.linefeed()
            }
            b'M' => {
                if self.y == self.top {
                    self.scroll_down(1);
                } else {
                    self.y = self.y.saturating_sub(1);
                }
            }
            b'c' => {
                let (c, r) = (self.cols, self.rows);
                *self = Screen::new(c, r);
            }
            _ => {}
        }
    }
}

/// base64 (sin otra dependencia): la salida del PTY viaja así por el JSON-RPC.
mod b64 {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(b: &[u8]) -> String {
        let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
        for c in b.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= c.len() {
                    s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    s.push('=');
                }
            }
        }
        s
    }

    pub fn decode(s: &str) -> Result<Vec<u8>, ()> {
        let mut out = Vec::with_capacity(s.len() / 4 * 3);
        let (mut acc, mut bits) = (0u32, 0);
        for c in s.bytes() {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' | b'\n' | b'\r' => continue,
                _ => return Err(()),
            };
            acc = acc << 6 | v as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        Ok(out)
    }
}

// ---------------- colores ----------------

// Los 16 colores ANSI salen del tema (theme::term_ansi): en claro, los de VS Code «Light+».

fn rgb(v: u32) -> Color {
    Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

fn color(c: u32) -> Color {
    if c & 0x1000000 != 0 {
        return rgb(c & 0xffffff);
    }
    let i = (c & 0xff) as usize;
    match i {
        0..=15 => rgb(crate::theme::term_ansi()[i]),
        16..=231 => {
            let i = i - 16;
            let v = |k: usize| if k == 0 { 0 } else { (55 + k * 40) as u8 };
            Color::from_rgb_u8(v(i / 36), v((i / 6) % 6), v(i % 6))
        }
        _ => {
            let g = (8 + (i - 232) * 10) as u8;
            Color::from_rgb_u8(g, g, g)
        }
    }
}

fn spans(row: &[Cell], fg_def: Color, bg_def: Color) -> Vec<TermSpan> {
    let mut out: Vec<TermSpan> = Vec::new();
    let mut i = 0;
    // Lo que queda a la derecha en blanco y sin fondo no se pinta.
    let end = row.iter().rposition(|c| c.ch != ' ' || c.a.bg.is_some() || c.a.inverse).map_or(0, |p| p + 1);
    while i < end {
        let a = row[i].a;
        let mut j = i;
        let mut text = String::new();
        while j < end && row[j].a == a {
            text.push(row[j].ch);
            j += 1;
        }
        let (mut fg, mut bg) = (a.fg.map(color).unwrap_or(fg_def), a.bg.map(color));
        if a.bold && a.fg.is_some_and(|c| c & 0x1000000 == 0 && (c & 0xff) < 8) {
            fg = color(a.fg.unwrap() + 8); // negrita = color brillante, como xterm
        }
        if a.inverse {
            let f = fg;
            fg = bg.unwrap_or(bg_def);
            bg = Some(f);
        }
        if a.dim {
            fg = fg.with_alpha(0.6);
        }
        out.push(TermSpan {
            col: i as i32,
            len: (j - i) as i32,
            text: text.into(),
            fg,
            bg: bg.unwrap_or(Color::from_argb_u8(0, 0, 0, 0)),
            bold: a.bold,
            underline: a.underline,
        });
        i = j;
    }
    out
}

// ---------------- estado y conexión ----------------

/// %20 → espacio (rutas de OSC 7).
fn percent_decode(s: &str) -> String {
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
    String::from_utf8_lossy(&out).into_owned()
}

/// La carpeta del shell: OSC 7 si lo da; si no, el título que pone bash ("usuario@equipo: ruta").
fn dir_of(s: &Screen) -> Option<String> {
    if !s.cwd.is_empty() {
        return Some(s.cwd.clone());
    }
    // "usuario@equipo: ruta" (Debian) o "usuario@equipo:ruta" (Fedora).
    let at = s.title.find('@')?;
    let (_, d) = s.title[at..].split_once(':')?;
    let d = d.trim();
    (d.starts_with('/') || d.starts_with('~')).then(|| d.to_string())
}

struct Term {
    /// Identificador de la pestaña (no cambia aunque la sesión se reinicie).
    key: i32,
    title: String,
    /// Pestaña de una conexión SSH.
    ssh: bool,
    /// Orden propia de la pestaña (p. ej. entrar en un contenedor): al salir, la pestaña termina.
    own: Option<String>,
    /// Terminal del anfitrión (sala ajena): no se escriben avisos de ColabIDE.
    remote: bool,
    /// Última carpeta avisada al explorador SSH.
    last_dir: String,
    id: Option<String>,
    opening: bool,
    screen: Screen,
    parser: vte::Parser,
    lines: Rc<VecModel<TermLine>>,
    back: usize,
    exited: bool,
    /// Lo escrito antes de que la sesión exista.
    queued: Vec<u8>,
    /// Tarea de tasks.json: (guion que ejecuta la sesión con /bin/sh -c, orden que se enseña).
    /// Sin shell interactivo; al acabar, una tecla cierra la pestaña.
    task: Option<(String, String)>,
}

impl Term {
    fn new(key: i32, title: String, ssh: bool, cols: usize, rows: usize) -> Self {
        Term {
            key,
            title,
            ssh,
            own: None,
            remote: false,
            last_dir: String::new(),
            id: None,
            opening: false,
            screen: Screen::new(cols, rows),
            parser: vte::Parser::new(),
            lines: Rc::new(VecModel::<TermLine>::default()),
            back: 0,
            exited: false,
            queued: Vec::new(),
            task: None,
        }
    }

    fn write_msg(&mut self, msg: &str) {
        let mut p = std::mem::take(&mut self.parser);
        self.screen.feed(&mut p, msg.as_bytes());
        self.parser = p;
    }
}

/// Las pestañas de la terminal. Todas comparten el tamaño de la vista; sólo la activa se pinta.
struct Terms {
    list: Vec<Term>,
    active: usize,
    next: i32,
    /// La vista existe (se ha medido): ya se pueden abrir sesiones.
    shown: bool,
    cols: usize,
    rows: usize,
    /// Pestañas esperando la respuesta de term.open, en orden.
    pending: VecDeque<i32>,
}

thread_local! {
    static T: RefCell<Terms> = const {
        RefCell::new(Terms { list: Vec::new(), active: 0, next: 1, shown: false, cols: 80, rows: 24, pending: VecDeque::new() })
    };
}

fn all<R>(f: impl FnOnce(&mut Terms) -> R) -> R {
    T.with(|t| f(&mut t.borrow_mut()))
}

fn new_local(ts: &mut Terms) -> usize {
    let key = ts.next;
    ts.next += 1;
    // Título con el primer número libre (Terminal 1, 2…), aunque se hayan cerrado otras.
    let n = (1..).find(|n| !ts.list.iter().any(|t| t.title == format!("Terminal {n}"))).unwrap_or(key);
    let t = Term::new(key, format!("Terminal {n}"), false, ts.cols, ts.rows);
    ts.list.push(t);
    ts.list.len() - 1
}

/// La pestaña activa (si no hay ninguna, se crea una local).
fn with<R>(ui: &MainWindow, f: impl FnOnce(&mut Term) -> R) -> R {
    let (r, fresh) = all(|ts| {
        let fresh = ts.list.is_empty();
        if fresh {
            new_local(ts);
        }
        ts.active = ts.active.min(ts.list.len() - 1);
        let a = ts.active;
        (f(&mut ts.list[a]), fresh)
    });
    if fresh {
        show_active(ui);
    }
    r
}

fn open_local(rpc: &Rpc, ts: &mut Terms, i: usize) {
    let (cols, rows) = (ts.cols, ts.rows);
    let Some(t) = ts.list.get_mut(i) else { return };
    if t.ssh || t.id.is_some() || t.opening || !ts.shown {
        return;
    }
    t.opening = true;
    t.exited = false;
    let key = t.key;
    // Vacío: el shell del usuario; una tarea: su orden, ejecutada directamente.
    let command = t.task.as_ref().map(|(script, _)| script.clone()).unwrap_or_default();
    ts.pending.push_back(key);
    rpc.call("term.open", json!({ "cols": cols, "rows": rows, "flow": true, "command": command }));
}

fn publish(ui: &MainWindow) {
    let tabs: Vec<TermTab> = all(|ts| {
        ts.list
            .iter()
            .enumerate()
            .map(|(i, t)| TermTab { key: t.key, title: t.title.clone().into(), active: i == ts.active, dead: t.id.is_none() && t.exited, ssh: t.ssh, own: t.own.is_some() || t.task.is_some() })
            .collect()
    });
    ui.set_term_tabs(ModelRc::new(VecModel::from(tabs)));
}

/// Pone la pestaña activa en la vista.
fn show_active(ui: &MainWindow) {
    let lines = with(ui, |t| t.lines.clone());
    ui.set_term_lines(ModelRc::from(lines));
    let remote = with(ui, |t| {
        render(ui, t, true);
        t.remote
    });
    ui.set_term_title(if remote { "terminal del anfitrión (aislada en su proyecto)".into() } else { SharedString::new() });
    publish(ui);
}

/// La pestaña con esa sesión (esté o no a la vista).
fn by_id<R>(id: &str, f: impl FnOnce(&mut Term, bool) -> R) -> Option<R> {
    all(|ts| {
        let i = ts.list.iter().position(|t| t.id.as_deref() == Some(id))?;
        let active = i == ts.active;
        Some(f(&mut ts.list[i], active))
    })
}

fn render(ui: &MainWindow, t: &mut Term, all: bool) {
    let (fg, bg) = (crate::theme::term_fg(), crate::theme::term_bg());
    let rows = t.screen.rows;
    if t.lines.row_count() != rows {
        let v: Vec<TermLine> = (0..rows).map(|_| TermLine { spans: ModelRc::default() }).collect();
        t.lines.set_vec(v);
    }
    let dirty = t.screen.take_dirty();
    let list: Vec<usize> = if all || t.back > 0 { (0..rows).collect() } else { dirty };
    for y in list {
        let sp = spans(t.screen.view_row(y, t.back), fg, bg);
        t.lines.set_row_data(y, TermLine { spans: ModelRc::new(VecModel::from(sp)) });
    }
    ui.set_term_cursor_col(t.screen.x as i32);
    ui.set_term_cursor_row(t.screen.y as i32);
    ui.set_term_cursor_visible(t.screen.cursor_visible && t.back == 0 && !t.exited);
}

fn send(rpc: &Rpc, id: &str, bytes: &[u8]) {
    if id.starts_with("ssh:") {
        crate::ssh::term_write(id, bytes);
        return;
    }
    let data = b64::encode(bytes);
    rpc.call("term.write", json!({ "id": id, "data": data }));
}

fn close_session(rpc: &Rpc, t: &mut Term) {
    if let Some(id) = t.id.take() {
        if id.starts_with("ssh:") {
            crate::ssh::term_close(&id);
        } else {
            rpc.call("term.close", json!({ "id": id }));
        }
    }
}

/// La vista cambió de tamaño (o se acaba de mostrar): ajusta todas y abre la activa si hace falta.
pub fn resized(ui: &MainWindow, rpc: &Rpc, cols: i32, rows: i32) {
    if cols < 2 || rows < 1 {
        return;
    }
    let (cols, rows) = (cols as usize, rows as usize);
    with(ui, |_| ());
    all(|ts| {
        ts.shown = true;
        ts.cols = cols;
        ts.rows = rows;
        for t in ts.list.iter_mut() {
            t.screen.resize(cols, rows);
            match &t.id {
                Some(id) if id.starts_with("ssh:") => crate::ssh::term_resize(id, cols, rows),
                Some(id) => rpc.call("term.resize", json!({ "id": id, "cols": cols, "rows": rows })),
                None => {}
            }
        }
        let a = ts.active;
        if !ts.list[a].exited {
            open_local(rpc, ts, a);
        }
    });
    with(ui, |t| render(ui, t, true));
}

pub fn on_open(ui: &MainWindow, rpc: &Rpc, res: &Value) {
    let id = res["id"].as_str().map(String::from);
    let remote = res["remote"].as_bool().unwrap_or(false);
    let got = all(|ts| {
        let key = ts.pending.pop_front()?;
        let t = ts.list.iter_mut().find(|t| t.key == key)?;
        t.opening = false;
        if t.id.is_some() {
            return None; // se pidió dos veces: sobra esta
        }
        t.id = id.clone();
        t.remote = remote;
        Some(std::mem::take(&mut t.queued))
    });
    match got {
        None => {
            if let Some(id) = id {
                rpc.call("term.close", json!({ "id": id }));
            }
        }
        Some(q) => {
            if let (false, Some(id)) = (q.is_empty(), &id) {
                send(rpc, id, &q);
            }
            show_active(ui);
        }
    }
}

pub fn on_error(ui: &MainWindow, msg: &str) {
    all(|ts| {
        let key = ts.pending.pop_front();
        let a = ts.active;
        let i = key.and_then(|k| ts.list.iter().position(|t| t.key == k)).unwrap_or(a.min(ts.list.len().saturating_sub(1)));
        if let Some(t) = ts.list.get_mut(i) {
            t.opening = false;
            t.exited = true;
            t.write_msg(&format!("\r\n\x1b[31m{msg}\x1b[0m\r\n\x1b[2mPulsa una tecla o «⟳ Reiniciar» para reintentar.\x1b[0m"));
            if i == a {
                render(ui, t, false);
            }
        }
    });
    publish(ui);
}

pub fn on_notify(ui: &MainWindow, rpc: &Rpc, method: &str, p: &Value) {
    let id = p["id"].as_str().unwrap_or_default();
    let exited = by_id(id, |t, active| match method {
        "term_output" => {
            let Ok(bytes) = b64::decode(p["data"].as_str().unwrap_or_default()) else {
                return false;
            };
            let mut parser = std::mem::take(&mut t.parser);
            t.screen.feed(&mut parser, &bytes);
            t.parser = parser;
            // Ya procesado: el Go puede seguir leyendo (control de flujo; las remotas no lo usan).
            if !id.starts_with("ssh:") && !id.starts_with("h:") {
                rpc.call("term.ack", json!({ "id": id, "bytes": bytes.len() }));
            }
            if !t.screen.reply.is_empty() {
                let r = std::mem::take(&mut t.screen.reply);
                send(rpc, id, &r);
            }
            t.back = 0;
            if active {
                render(ui, t, false);
            }
            false
        }
        "term_exit" => {
            t.id = None;
            t.exited = true;
            let msg = match p["error"].as_str() {
                Some(e) => format!("\r\n\x1b[31m{e}\x1b[0m"),
                None if t.task.is_some() => task_end_msg(&p["code"]),
                None if t.own.is_some() => format!("\r\n\x1b[2m[sesión terminada ({})] Pulsa una tecla o «×» para cerrar esta pestaña; «⟳ Reiniciar» para volver a entrar.\x1b[0m", p["code"]),
                None => format!("\r\n\x1b[2m[proceso terminado ({})] Pulsa una tecla para abrir otro.\x1b[0m", p["code"]),
            };
            t.write_msg(&msg);
            if active {
                render(ui, t, false);
            }
            true
        }
        _ => false,
    });
    if exited == Some(true) {
        publish(ui);
    }
}

// ---------------- pestañas ----------------

/// Tamaño actual de la vista (columnas, filas).
pub fn size(_ui: &MainWindow) -> (usize, usize) {
    all(|ts| (ts.cols, ts.rows))
}

pub fn current_id(ui: &MainWindow) -> Option<String> {
    with(ui, |t| t.id.clone())
}

/// Una sesión que no es de colabide-go (SSH) en una pestaña nueva; las demás no se tocan.
pub fn attach(ui: &MainWindow, id: &str, title: &str) {
    all(|ts| {
        let n = ts.next;
        ts.next += 1;
        let mut t = Term::new(n, title.to_string(), true, ts.cols, ts.rows);
        t.id = Some(id.to_string());
        ts.list.push(t);
        ts.active = ts.list.len() - 1;
    });
    show_active(ui);
}

/// Terminal ya arrancada por colabide-go (la abrió una extensión de VS Code): pestaña local más.
/// Como en VS Code, crear la terminal no abre el panel ni cambia la pestaña activa: eso lo
/// hace `show()` de la extensión (`term_show`, ver [`reveal`]).
pub fn adopt(ui: &MainWindow, id: &str, title: &str) {
    all(|ts| adopt_into(ts, id, title));
    show_active(ui);
}

fn adopt_into(ts: &mut Terms, id: &str, title: &str) {
    let n = ts.next;
    ts.next += 1;
    let mut t = Term::new(n, title.to_string(), false, ts.cols, ts.rows);
    t.id = Some(id.to_string());
    t.own = Some(String::new()); // al salir, la pestaña termina (no reabre un shell)
    ts.list.push(t);
    if ts.list.len() == 1 {
        ts.active = 0;
    }
}

/// La extensión pidió ver su terminal (`terminal.show()`): se activa y se abre el panel.
pub fn reveal(ui: &MainWindow, id: &str) {
    if all(|ts| reveal_in(ts, id)) {
        ui.set_show_terminal(true);
        show_active(ui);
    }
}

fn reveal_in(ts: &mut Terms, id: &str) -> bool {
    match ts.list.iter().position(|t| t.id.as_deref() == Some(id)) {
        Some(i) => {
            ts.active = i;
            true
        }
        None => false,
    }
}

/// Una pestaña propia que ejecuta una orden (entrar en un contenedor o un pod). Al salir de
/// ella la pestaña termina; no toca las demás terminales.
pub fn open_own(ui: &MainWindow, rpc: &Rpc, title: &str, cmd: &str) {
    with(ui, |_| ());
    all(|ts| {
        let i = new_local(ts);
        let t = &mut ts.list[i];
        t.title = title.to_string();
        t.own = Some(cmd.to_string());
        t.queued = format!(" exec {cmd}\r").into_bytes();
        ts.active = i;
        open_local(rpc, ts, i);
    });
    show_active(ui);
}

/// Primera línea de la terminal de una tarea (atenuada, como VS Code).
fn task_banner(display: &str) -> String {
    format!("\x1b[2m▶ Ejecutando tarea: {}\x1b[0m\r\n\r\n", display.replace(['\r', '\n'], " "))
}

/// Última línea al acabar la tarea.
fn task_end_msg(code: &Value) -> String {
    let code = code.as_i64().map(|c| c.to_string()).unwrap_or_else(|| "desconocido".into());
    format!("\r\n\x1b[2mLa tarea terminó con código {code}. Pulsa una tecla para cerrar el terminal.\x1b[0m")
}

/// Pestaña de una tarea de .vscode/tasks.json: su orden se ejecuta directamente (no se teclea en
/// un shell interactivo) y la pestaña sigue abierta al acabar, para ver la salida. Si ya hay una
/// pestaña de esa misma tarea, se reutiliza. No toca las demás terminales.
pub fn open_task(ui: &MainWindow, rpc: &Rpc, title: &str, script: &str, display: &str) {
    with(ui, |_| ());
    all(|ts| {
        let (cols, rows) = (ts.cols, ts.rows);
        let i = match ts.list.iter().position(|t| t.task.is_some() && t.title == title) {
            Some(i) => {
                let key = ts.list[i].key;
                let t = &mut ts.list[i];
                close_session(rpc, t);
                t.exited = false;
                t.opening = false;
                t.back = 0;
                t.screen = Screen::new(cols, rows);
                t.parser = vte::Parser::new();
                ts.pending.retain(|k| *k != key);
                i
            }
            None => new_local(ts),
        };
        let t = &mut ts.list[i];
        t.title = title.to_string();
        t.task = Some((script.to_string(), display.to_string()));
        t.write_msg(&task_banner(display));
        ts.active = i;
        open_local(rpc, ts, i);
    });
    ui.set_show_terminal(true);
    show_active(ui);
}

/// El tema cambió: la pestaña a la vista se vuelve a pintar con los colores nuevos (las demás se
/// pintan enteras al ponerlas delante). La sesión sigue tal cual.
pub fn repaint(ui: &MainWindow) {
    if all(|ts| ts.list.is_empty()) {
        return;
    }
    with(ui, |t| render(ui, t, true));
}

/// «+»: otra terminal local.
pub fn new_tab(ui: &MainWindow, rpc: &Rpc) {
    with(ui, |_| ());
    all(|ts| {
        let i = new_local(ts);
        ts.active = i;
        open_local(rpc, ts, i);
    });
    show_active(ui);
}

pub fn select(ui: &MainWindow, rpc: &Rpc, key: i32) {
    all(|ts| {
        if let Some(i) = ts.list.iter().position(|t| t.key == key) {
            ts.active = i;
            if !ts.list[i].exited {
                open_local(rpc, ts, i);
            }
        }
    });
    show_active(ui);
}

/// «×»: cierra la pestaña y su sesión.
pub fn close_tab(ui: &MainWindow, rpc: &Rpc, key: i32) {
    all(|ts| {
        let Some(i) = ts.list.iter().position(|t| t.key == key) else { return };
        let mut t = ts.list.remove(i);
        close_session(rpc, &mut t);
        ts.pending.retain(|k| *k != key);
        if i < ts.active || ts.active >= ts.list.len() {
            ts.active = ts.active.saturating_sub(1);
        }
        if ts.list.is_empty() {
            let j = new_local(ts);
            ts.active = j;
        }
        let a = ts.active;
        if !ts.list[a].exited {
            open_local(rpc, ts, a);
        }
    });
    show_active(ui);
}

/// «⟳ Reiniciar»: la pestaña activa vuelve a empezar (en SSH, otra sesión en la misma conexión).
pub fn restart(ui: &MainWindow, rpc: &Rpc) {
    let (key, ssh) = with(ui, |t| (t.key, t.ssh));
    if ssh {
        close_tab(ui, rpc, key);
        if !crate::ssh::reopen_terminal(ui) {
            crate::ssh::notify(ui, "No hay conexión SSH: conéctate otra vez desde el panel.");
        }
        return;
    }
    all(|ts| {
        let Some(i) = ts.list.iter().position(|t| t.key == key) else { return };
        let (cols, rows) = (ts.cols, ts.rows);
        let t = &mut ts.list[i];
        close_session(rpc, t);
        t.exited = false;
        t.opening = false;
        t.back = 0;
        t.last_dir.clear();
        t.screen = Screen::new(cols, rows);
        t.parser = vte::Parser::new();
        if let Some(c) = &t.own {
            t.queued = format!(" exec {c}\r").into_bytes();
        }
        if let Some(banner) = t.task.as_ref().map(|(_, line)| task_banner(line)) {
            t.write_msg(&banner);
        }
        ts.pending.retain(|k| *k != key);
        open_local(rpc, ts, i);
    });
    show_active(ui);
}

/// Aviso de ColabIDE en las terminales locales (sólo en la vista: no llega al shell).
pub fn notice(ui: &MainWindow, text: &str) {
    with(ui, |_| ());
    all(|ts| {
        let a = ts.active;
        for (i, t) in ts.list.iter_mut().enumerate() {
            if t.ssh || t.remote || t.own.is_some() {
                continue;
            }
            t.write_msg(&format!("\r\n\x1b[1;33m⚠ {text}\x1b[0m\r\n"));
            if i == a {
                render(ui, t, false);
            }
        }
    });
}

/// Salida de una sesión que no es de colabide-go.
pub fn feed(ui: &MainWindow, rpc: &Rpc, id: &str, bytes: &[u8]) {
    let moved = by_id(id, |t, active| {
        let mut parser = std::mem::take(&mut t.parser);
        t.screen.feed(&mut parser, bytes);
        t.parser = parser;
        if !t.screen.reply.is_empty() {
            let r = std::mem::take(&mut t.screen.reply);
            send(rpc, id, &r);
        }
        t.back = 0;
        if active {
            render(ui, t, false);
        }
        let d = dir_of(&t.screen)?;
        (d != t.last_dir).then(|| {
            t.last_dir = d.clone();
            d
        })
    })
    .flatten();
    if let Some(d) = moved {
        crate::ssh::term_moved(ui, id, &d);
    }
}

/// La sesión id terminó (o se cayó): la pestaña lo dice y deja de aceptar teclas para ella.
pub fn ended(ui: &MainWindow, id: &str, msg: &str) {
    by_id(id, |t, active| {
        t.id = None;
        t.exited = true;
        t.write_msg(&format!("\r\n\x1b[1;31m{msg}\x1b[0m\r\n\x1b[2mPulsa una tecla o «×» para cerrar esta pestaña.\x1b[0m"));
        if active {
            render(ui, t, false);
        }
    });
    publish(ui);
}

/// Teclas → bytes, como un xterm. Devuelve false si la tecla es del IDE (Ctrl+P, Ctrl+J…).
pub fn key(ui: &MainWindow, rpc: &Rpc, text: &str, ctrl: bool, alt: bool, shift: bool) -> bool {
    use slint::platform::Key;
    let k = |key: Key| text == SharedString::from(key).as_str();
    if ctrl && shift {
        return false; // Ctrl+Mayús+C/V los resuelve la vista; el resto, el IDE
    }
    if ctrl && matches!(text, "p" | "j" | "`" | "b" | "," | "k") || k(Key::F1) {
        return false;
    }
    let (dead, ssh, tab, id, app) = with(ui, |t| (t.id.is_none() && t.exited, t.ssh || t.own.is_some() || t.task.is_some(), t.key, t.id.clone(), t.screen.app_cursor));
    if dead {
        if ssh {
            close_tab(ui, rpc, tab);
        } else {
            restart(ui, rpc);
        }
        return true;
    }
    let Some(id) = id else { return true };
    let arrow = |c: char| if app { format!("\x1bO{c}") } else { format!("\x1b[{c}") };
    let mods = 1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8;
    let csi_mod = |c: char| if mods > 1 { format!("\x1b[1;{mods}{c}") } else { arrow(c) };
    let seq: String = if k(Key::UpArrow) {
        csi_mod('A')
    } else if k(Key::DownArrow) {
        csi_mod('B')
    } else if k(Key::RightArrow) {
        csi_mod('C')
    } else if k(Key::LeftArrow) {
        csi_mod('D')
    } else if k(Key::Home) {
        csi_mod('H')
    } else if k(Key::End) {
        csi_mod('F')
    } else if k(Key::PageUp) {
        if shift {
            scroll(ui, 10);
            return true;
        }
        "\x1b[5~".into()
    } else if k(Key::PageDown) {
        if shift {
            scroll(ui, -10);
            return true;
        }
        "\x1b[6~".into()
    } else if k(Key::Delete) {
        "\x1b[3~".into()
    } else if k(Key::Insert) {
        "\x1b[2~".into()
    } else if k(Key::Backspace) {
        if ctrl { "\x17".into() } else { "\x7f".into() }
    } else if k(Key::Return) {
        "\r".into()
    } else if k(Key::Tab) {
        if shift { "\x1b[Z".into() } else { "\t".into() }
    } else if k(Key::Escape) {
        "\x1b".into()
    } else if let Some(n) = [Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7, Key::F8, Key::F9, Key::F10, Key::F11, Key::F12]
        .iter()
        .position(|f| k(f.clone()))
    {
        ["\x1bOP", "\x1bOQ", "\x1bOR", "\x1bOS", "\x1b[15~", "\x1b[17~", "\x1b[18~", "\x1b[19~", "\x1b[20~", "\x1b[21~", "\x1b[23~", "\x1b[24~"][n].into()
    } else if text.chars().next().is_some_and(|c| ('\u{f700}'..='\u{f8ff}').contains(&c)) {
        return false; // otra tecla especial sin traducción
    } else if ctrl {
        let c = text.chars().next().unwrap_or('\0').to_ascii_lowercase();
        match c {
            'a'..='z' => ((c as u8 - b'a' + 1) as char).to_string(),
            ' ' | '2' | '@' => "\0".into(),
            '[' | '3' => "\x1b".into(),
            '\\' | '4' => "\x1c".into(),
            ']' | '5' => "\x1d".into(),
            '/' | '7' | '_' => "\x1f".into(),
            _ => return false,
        }
    } else if alt {
        format!("\x1b{text}")
    } else {
        text.to_string()
    };
    if seq.is_empty() {
        return false;
    }
    with(ui, |t| {
        if t.back > 0 {
            t.back = 0;
            render(ui, t, true);
        }
    });
    send(rpc, &id, seq.as_bytes());
    true
}

/// Texto que manda el IDE (p. ej. «Terminal dentro» de un contenedor): siempre a una terminal
/// local, nunca a la de una conexión SSH.
#[cfg(feature = "pruebas")]
pub fn type_text(ui: &MainWindow, rpc: &Rpc, text: &str) {
    with(ui, |_| ());
    let (changed, id) = all(|ts| {
        let before = ts.active;
        let plain = |t: &Term| !t.ssh && t.own.is_none();
        let i = if plain(&ts.list[before]) {
            before
        } else if let Some(i) = ts.list.iter().position(plain) {
            i
        } else {
            new_local(ts)
        };
        ts.active = i;
        if ts.list[i].id.is_none() {
            ts.list[i].queued.extend_from_slice(text.as_bytes());
            if ts.list[i].exited {
                ts.list[i].exited = false;
            }
            open_local(rpc, ts, i);
        }
        (i != before, ts.list[i].id.clone())
    });
    if let Some(id) = id {
        send(rpc, &id, text.as_bytes());
    }
    if changed {
        show_active(ui);
    }
}

pub fn paste(ui: &MainWindow, rpc: &Rpc, text: &str) {
    let Some((id, br)) = with(ui, |t| t.id.clone().map(|id| (id, t.screen.bracketed))) else { return };
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    let data = if br { format!("\x1b[200~{text}\x1b[201~") } else { text };
    send(rpc, &id, data.as_bytes());
}

/// Rueda del ratón: + hacia el historial.
pub fn scroll(ui: &MainWindow, lines: i32) {
    with(ui, |t| {
        let max = t.screen.scrollback.len() as i32;
        let b = (t.back as i32 + lines).clamp(0, max) as usize;
        if b != t.back {
            t.back = b;
            render(ui, t, true);
        }
    });
}

pub fn copy_text(ui: &MainWindow) -> String {
    with(ui, |t| t.screen.text())
}

/// (Re)conexión con colabide-go: lo pedido antes de conectar se perdió; la activa se abre ahora.
pub fn reconnect(ui: &MainWindow, rpc: &Rpc) {
    with(ui, |_| ());
    all(|ts| {
        ts.pending.clear();
        for t in ts.list.iter_mut() {
            t.opening = false;
        }
        let a = ts.active;
        if !ts.list[a].exited {
            open_local(rpc, ts, a);
        }
    });
}

/// Al cambiar de sala las terminales locales son otras: se cierran (las de SSH siguen).
pub fn close(ui: &MainWindow, rpc: &Rpc) {
    with(ui, |_| ());
    all(|ts| {
        for t in ts.list.iter_mut().filter(|t| !t.ssh) {
            close_session(rpc, t);
        }
        ts.list.retain(|t| t.ssh);
        ts.pending.clear();
        let i = new_local(ts);
        ts.list.rotate_right(1); // la local, la primera
        let _ = i;
        ts.active = 0;
        open_local(rpc, ts, 0);
    });
    show_active(ui);
}

#[cfg(test)]
mod tests {
    #[test]
    fn terminal_de_extension_sin_show_no_se_impone() {
        let mut ts = super::Terms { list: Vec::new(), active: 0, next: 1, shown: true, cols: 80, rows: 24, pending: Default::default() };
        let mut mia = super::Term::new(0, "Terminal 1".into(), false, 80, 24);
        mia.id = Some("t1".into());
        ts.list.push(mia);
        super::adopt_into(&mut ts, "t2", "⧉ Extensión");
        assert_eq!(ts.list.len(), 2, "la pestaña existe");
        assert_eq!(ts.active, 0, "pero no quita la vista a la terminal del usuario");
        assert!(super::reveal_in(&mut ts, "t2"), "show() de la extensión");
        assert_eq!(ts.active, 1);
        assert!(!super::reveal_in(&mut ts, "nada"), "id desconocido: no cambia nada");
        assert_eq!(ts.active, 1);
        // Sin terminales previas, la adoptada es la activa (sin abrir el panel).
        let mut vacio = super::Terms { list: Vec::new(), active: 0, next: 1, shown: true, cols: 80, rows: 24, pending: Default::default() };
        super::adopt_into(&mut vacio, "t9", "⧉ X");
        assert_eq!(vacio.active, 0);
    }

    #[test]
    fn terminal_de_tarea() {
        let b = super::task_banner("echo hola desde la tarea");
        assert!(b.contains("▶ Ejecutando tarea: echo hola desde la tarea") && b.starts_with("\x1b[2m"), "atenuada: {b:?}");
        assert!(!b.contains("sh -c") && !b.contains("cd '"));
        assert!(!super::task_banner("a\nb").contains("a\nb"), "una sola línea");
        let fin = super::task_end_msg(&serde_json::json!(0));
        assert!(fin.contains("La tarea terminó con código 0. Pulsa una tecla para cerrar el terminal."), "{fin:?}");
        assert!(super::task_end_msg(&serde_json::json!(2)).contains("código 2"));
        // Se ve en la pantalla tal cual, sin el comando interno.
        let mut s = super::Screen::new(60, 4);
        run(&mut s, &b);
        let fila: String = s.view_row(0, 0).iter().map(|c| c.ch).collect();
        assert!(fila.trim_end().ends_with("Ejecutando tarea: echo hola desde la tarea"), "{fila:?}");
    }

    #[test]
    fn carpeta_del_shell() {
        let mut s = Screen::new(20, 4);
        run(&mut s, "\x1b]0;ana@srv: ~/proyectos/web\x07");
        assert_eq!(dir_of(&s).as_deref(), Some("~/proyectos/web"));
        let mut f = Screen::new(20, 4);
        run(&mut f, "\x1b]0;ana@srv:/tmp\x1b\\");
        assert_eq!(dir_of(&f).as_deref(), Some("/tmp"));
        run(&mut s, "\x1b]7;file://srv/home/ana/mi%20carpeta\x1b\\");
        assert_eq!(dir_of(&s).as_deref(), Some("/home/ana/mi carpeta"));
        let mut t = Screen::new(20, 4);
        run(&mut t, "\x1b]2;vim notas.txt\x07");
        assert_eq!(dir_of(&t), None);
    }

    use super::*;

    fn run(s: &mut Screen, bytes: &str) {
        let mut p = vte::Parser::new();
        s.feed(&mut p, bytes.as_bytes());
    }

    fn row(s: &Screen, y: usize) -> String {
        s.view_row(y, 0).iter().map(|c| c.ch).collect::<String>().trim_end().to_string()
    }

    #[test]
    fn base64_ida_y_vuelta() {
        for s in ["", "a", "ab", "abc", "hola\x1b[0m ñ"] {
            assert_eq!(b64::decode(&b64::encode(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(b64::encode(b"hola"), "aG9sYQ==");
    }

    #[test]
    fn texto_saltos_y_borrado() {
        let mut s = Screen::new(10, 3);
        run(&mut s, "hola\r\nmundo\x1b[1;3H\x1b[K");
        assert_eq!(row(&s, 0), "ho");
        assert_eq!(row(&s, 1), "mundo");
        run(&mut s, "\x1b[2J\x1b[Hx");
        assert_eq!(row(&s, 0), "x");
        assert_eq!(row(&s, 1), "");
    }

    #[test]
    fn ajuste_de_linea_y_scroll_al_historial() {
        let mut s = Screen::new(4, 2);
        run(&mut s, "abcdefgh\r\nij");
        assert_eq!(row(&s, 0), "efgh");
        assert_eq!(row(&s, 1), "ij");
        assert_eq!(s.scrollback.len(), 1);
        assert_eq!(s.view_row(0, 1).iter().map(|c| c.ch).collect::<String>(), "abcd");
    }

    #[test]
    fn colores_y_pantalla_alternativa() {
        let mut s = Screen::new(10, 2);
        run(&mut s, "\x1b[1;31mR\x1b[38;2;1;2;3mT\x1b[0mN");
        let r = s.view_row(0, 0);
        assert_eq!(r[0].a.fg, Some(0x101));
        assert!(r[0].a.bold);
        assert_eq!(r[1].a.fg, Some(0x1010203));
        assert_eq!(r[2].a, Attr::default());
        run(&mut s, "\x1b[?1049h\x1b[Hvim");
        assert_eq!(row(&s, 0), "vim");
        run(&mut s, "\x1b[?1049l");
        assert_eq!(row(&s, 0), "RTN");
        let sp = spans(s.view_row(0, 0), Color::from_rgb_u8(1, 1, 1), Color::from_rgb_u8(0, 0, 0));
        assert_eq!(sp.len(), 3);
    }

    #[test]
    fn region_de_scroll_e_insertar_lineas() {
        let mut s = Screen::new(5, 4);
        run(&mut s, "a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[2;1H\x1b[L");
        assert_eq!((row(&s, 0), row(&s, 1), row(&s, 2), row(&s, 3)), ("a".into(), "".into(), "b".into(), "d".into()));
        run(&mut s, "\x1b[6n");
        assert_eq!(s.reply, b"\x1b[2;1R");
    }
}
