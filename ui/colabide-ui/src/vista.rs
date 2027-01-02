//! Editor virtualizado, como VS Code o Zed: en archivos grandes el TextInput sólo tiene una
//! ventana de líneas de la vista (lo visible ± editor::WIN_MARGIN), colocada en su sitio dentro
//! del Flickable. Slint vuelve a componer (shaping) todo el texto del TextInput en cada cambio:
//! con el documento entero, cada tecla costaba ~160 ms de CPU en un archivo de 9000 líneas.
//!
//! Aquí viven la ventana actual y la selección en offsets de la vista entera. El TextInput
//! trabaja en offsets de la ventana; el resto (búsqueda, LSP, deshacer, guardar,
//! colaboración) sigue sobre el documento entero. Con menos de editor::WIN_MIN líneas la
//! ventana es todo el documento y el editor se porta exactamente como antes.

use std::cell::Cell;
use std::time::Duration;

use slint::ComponentHandle;

use crate::editor::{self, ED, Win};
use crate::{MainWindow, Rpc};

/// Si el cursor o lo visible se acercan a menos de estas líneas del borde, la ventana se rehace.
const EDGE: usize = 40;

thread_local! {
    static WIN: Cell<Win> = const { Cell::new(Win::EMPTY) };
    /// Selección (ancla, cursor) en offsets de la vista entera; puede salir de la ventana
    /// (Ctrl+A, Mayús+clic con el ancla lejos…). El TextInput tiene su parte recortada.
    static SEL: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// La selección de antes del último movimiento: Slint mueve el cursor (y avisa) antes de
    /// «edited», así que al escribir sobre una selección, SEL ya es el cursor de después.
    static PREV: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// (primera línea, líneas) que muestra el margen ahora.
    static GUTTER: Cell<(usize, usize)> = const { Cell::new((usize::MAX, 0)) };
    /// Un hold_quiet está en marcha.
    static HOLD: Cell<bool> = const { Cell::new(false) };
    /// El cursor quedó fuera de la ventana (se bajó con la rueda lejos de él): en el TextInput
    /// está pegado al borde de la ventana, y si el editor lo siguiera, la vista saltaría a ese
    /// borde. No se sigue hasta que vuelva (una tecla lo trae, un clic lo pone en otro sitio).
    static OUT: Cell<bool> = const { Cell::new(false) };
}

/// El editor sigue al cursor sólo si está en el TextInput de verdad (no pegado al borde).
fn follows(w: &Win, c: usize) -> bool {
    !w.windowed() || w.contains(c)
}

fn apply_quiet(ui: &MainWindow) {
    ui.set_editor_quiet(HOLD.with(|h| h.get()) || OUT.with(|o| o.get()));
}

/// Tras un aviso del TextInput (selección de antes y de ahora): ¿hay que rehacer la ventana
/// alrededor del cursor? Sólo si el cursor se movió de verdad (tecla, clic) y se acerca al
/// borde. Si no se movió, el aviso es de la selección que puso vista.rs al rehacer la ventana
/// (con la rueda): rehacerla otra vez alrededor del cursor llevaba la vista hasta él, el
/// «rebote» al bajar más de unas 110 líneas desde donde estaba el cursor.
fn rebuild_for_caret(w: &Win, before: (usize, usize), now: (usize, usize), line: impl FnOnce() -> usize) -> bool {
    if now == before || !w.windowed() || !w.contains(now.1) {
        return false;
    }
    let line = line();
    (line < w.line + EDGE && w.line > 0) || (line + EDGE >= w.line + w.lines && w.line + w.lines < w.total)
}

pub fn win() -> Win {
    WIN.with(|w| w.get())
}

fn view_len() -> usize {
    ED.with(|e| e.borrow().view.len())
}

fn line_of(v: usize) -> usize {
    ED.with(|e| {
        let ed = e.borrow();
        ed.view.as_bytes()[..v.min(ed.view.len())].iter().filter(|&&b| b == b'\n').count()
    })
}

/// Pone en el margen los números de las líneas de la ventana (sólo si cambiaron).
pub fn gutter(ui: &MainWindow) {
    let w = win();
    if GUTTER.with(|g| g.replace((w.line, w.lines))) != (w.line, w.lines) {
        ui.set_editor_lines(editor::line_numbers_from(w.line, w.lines).into());
    }
}

/// Sin documento.
pub fn clear(ui: &MainWindow) {
    WIN.with(|w| w.set(Win::EMPTY));
    SEL.with(|s| s.set((0, 0)));
    OUT.with(|o| o.set(false));
    apply_quiet(ui);
    ui.set_editor_windowed(false);
    ui.set_editor_win_line(0);
    ui.set_editor_text("".into());
    gutter(ui);
}

/// Ventana nueva para lo visible [first, first+count) con la selección (a, c) de la vista.
/// `quiet`: sin llevar el scroll al cursor (al rehacerla porque se desplazó con la rueda).
fn load(ui: &MainWindow, first: usize, count: usize, a: usize, c: usize, quiet: bool) {
    let (w, text) = ED.with(|e| {
        let ed = e.borrow();
        let w = editor::window_for(&ed.view, first, count);
        (w, ed.view[w.off..w.off + w.len].to_string())
    });
    WIN.with(|x| x.set(w));
    ui.set_editor_windowed(w.windowed());
    ui.set_editor_win_line(w.line as i32);
    ui.set_editor_text(text.into());
    gutter(ui);
    put_selection(ui, a, c, quiet);
}

/// Ventana que contiene el cursor `c`: la de lo visible si le vale, si no centrada en él.
fn load_around(ui: &MainWindow, a: usize, c: usize, quiet: bool) {
    let (first, count) = crate::viewport_now();
    let line = line_of(c);
    let first = if line + editor::WIN_MARGIN >= first + EDGE && line < first + count + editor::WIN_MARGIN - EDGE {
        first
    } else {
        line.saturating_sub(count / 2)
    };
    load(ui, first, count, a, c, quiet);
}

/// Selección (a, c) de la vista: la guarda y pone en el TextInput su parte recortada.
fn put_selection(ui: &MainWindow, a: usize, c: usize, quiet: bool) {
    let n = view_len();
    let (a, c) = (a.min(n), c.min(n));
    let w = win();
    SEL.with(|s| s.set((a, c)));
    PREV.with(|s| s.set((a, c)));
    if quiet {
        hold_quiet(ui);
    }
    OUT.with(|o| o.set(!follows(&w, c)));
    apply_quiet(ui);
    ui.invoke_editor_show(w.local(a) as i32, w.local(c) as i32);
}

thread_local! {
    static QUIET_GEN: Cell<u64> = const { Cell::new(0) };
}

/// El editor no sigue al cursor durante un momento. cursor-position-changed llega DESPUÉS
/// (al pintar), no dentro de invoke_editor_show: quitar «quiet» en el acto dejaba que, al
/// rehacer la ventana con la rueda, la vista saltara al cursor (el «rebote» hacia arriba).
pub fn hold_quiet(ui: &MainWindow) {
    let mine = QUIET_GEN.with(|g| {
        g.set(g.get() + 1);
        g.get()
    });
    HOLD.with(|h| h.set(true));
    apply_quiet(ui);
    let weak = ui.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(200), move || {
        if QUIET_GEN.with(|g| g.get()) == mine
            && let Some(ui) = weak.upgrade()
        {
            HOLD.with(|h| h.set(false));
            apply_quiet(&ui);
        }
    });
}

/// La vista cambió entera (abrir, cambio remoto, deshacer, reemplazar…): ventana nueva con
/// la selección (a, c), y el scroll lleva al cursor (como el set-cursor de antes).
pub fn reload(ui: &MainWindow, a: usize, c: usize) {
    load_around(ui, a, c, false);
}

fn place(ui: &MainWindow, a: usize, c: usize) {
    let w = win();
    if w.windowed() && !w.contains(c.min(view_len())) {
        load_around(ui, a, c, false);
    } else {
        put_selection(ui, a, c, false);
    }
}

/// Cursor en el offset `v` de la vista (sin quitar el foco a nadie).
pub fn set_cursor(ui: &MainWindow, v: usize) {
    place(ui, v, v);
}

/// Selecciona [a, c] (offsets de la vista) y da el foco al editor.
pub fn select(ui: &MainWindow, a: usize, c: usize) {
    place(ui, a, c);
    ui.invoke_editor_focus();
}

/// Selecciona sin tocar el foco (el buscador se lo queda).
pub fn show(ui: &MainWindow, a: usize, c: usize) {
    place(ui, a, c);
}

/// Lee la selección del TextInput y la pasa a offsets de la vista. Si un extremo estaba
/// fuera de la ventana y el TextInput no lo movió (sigue pegado al borde), se conserva.
fn sync(ui: &MainWindow) {
    let w = win();
    let (ga, gc) = SEL.with(|s| s.get());
    let (la, lc) = ((ui.get_editor_anchor().max(0) as usize).min(w.len), (ui.get_editor_caret().max(0) as usize).min(w.len));
    let (ea, ec) = (w.local(ga), w.local(gc));
    if (la, lc) == (ea, ec) {
        return;
    }
    let a = if la == ea && !w.contains(ga) { ga } else { w.off + la };
    let c = if lc == ec && !w.contains(gc) { gc } else { w.off + lc };
    SEL.with(|s| s.set((a, c)));
}

/// Selección actual (ancla, cursor) en offsets de la vista entera.
pub fn sel(ui: &MainWindow) -> (usize, usize) {
    sync(ui);
    let n = view_len();
    let (a, c) = SEL.with(|s| s.get());
    (a.min(n), c.min(n))
}

/// Cursor en offset de la vista entera.
pub fn caret(ui: &MainWindow) -> usize {
    sel(ui).1
}

pub fn has_selection(ui: &MainWindow) -> bool {
    let (a, c) = sel(ui);
    a != c
}

/// Tras una tecla escrita dentro de la ventana: la ventana crece o mengua con ella.
pub fn grown(le: &editor::LocalEdit) {
    WIN.with(|w| {
        let mut x = w.get();
        x.grow(le);
        w.set(x);
    });
}

/// El TextInput cambió su texto (la ventana) a `new_win`. Si la selección salía de la ventana,
/// lo escrito sustituye la selección entera del documento: (desde, hasta, insertado) en la vista.
pub fn typed_range(new_win: &str) -> Option<(usize, usize, String)> {
    let w = win();
    // La selección de antes de la tecla: SEL si Slint no movió el cursor, si no PREV. Sólo vale
    // si el texto nuevo de la ventana es justo la ventana con esa selección sustituida.
    [SEL.with(|s| s.get()), PREV.with(|s| s.get())].into_iter().find_map(|(a, c)| {
        let (lo, hi) = (a.min(c), a.max(c));
        if lo == hi || (w.contains(lo) && w.contains(hi)) {
            return None;
        }
        ED.with(|e| {
            let ed = e.borrow();
            let (lo, hi) = (lo.min(ed.view.len()), hi.min(ed.view.len()));
            let old = ed.view.get(w.off..w.off + w.len)?;
            let ins = editor::replaced_selection(old, new_win, w.local(lo), w.local(hi))?;
            Some((lo, hi, ins))
        })
    })
}

/// El cursor se movió (tecla, clic): si se acerca al borde de la ventana, se rehace a su
/// alrededor (después, fuera del aviso del TextInput).
pub fn cursor_moved(ui: &MainWindow) {
    // Sólo aquí (cada aviso del TextInput) se guarda la selección de antes: si viniera de
    // cualquier sel(), una selección vieja podría tomarse por la que había al escribir.
    let before = SEL.with(|s| s.get());
    sync(ui);
    PREV.with(|s| s.set(before));
    let w = win();
    let now = SEL.with(|s| s.get());
    let c = now.1;
    // Un clic dentro de la ventana con el cursor fuera: el cursor vuelve y se sigue otra vez.
    if now != before && OUT.with(|o| o.get()) && follows(&w, c) {
        OUT.with(|o| o.set(false));
        apply_quiet(ui);
    }
    if rebuild_for_caret(&w, before, now, || line_of(c)) {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            if let Some(ui) = weak.upgrade() {
                let (a, c) = sel(&ui);
                let (_, count) = crate::viewport_now();
                load(&ui, line_of(c).saturating_sub(count / 2), count, a, c, false);
            }
        });
    }
}

/// Cambió lo visible (rueda, barra, scroll hacia el cursor): si se acerca al borde de la
/// ventana, se rehace sin mover el scroll.
pub fn viewport(ui: &MainWindow, first: usize, count: usize) {
    let w = win();
    if !w.windowed() {
        return;
    }
    let need = (first < w.line + EDGE && w.line > 0) || (first + count + EDGE > w.line + w.lines && w.line + w.lines < w.total);
    if need {
        let (a, c) = sel(ui);
        load(ui, first, count, a, c, true);
    }
}

/// Copia el texto del documento entre dos offsets de la vista (con sus tabuladores reales).
fn copy_range(ui: &MainWindow, lo: usize, hi: usize) {
    let text = ED.with(|e| {
        let ed = e.borrow();
        let (a, b) = (editor::view_to_doc(&ed.text, lo).0, editor::view_to_doc(&ed.text, hi).0);
        ed.text.get(a..b).unwrap_or_default().to_string()
    });
    ui.invoke_copy_text(text.into());
}

/// Sustituye [lo, hi) de la vista por `ins` como una edición local más.
fn edit_range(ui: &MainWindow, rpc: &Rpc, lo: usize, hi: usize, ins: &str) {
    let new = ED.with(|e| {
        let v = &e.borrow().view;
        let mut s = String::with_capacity(v.len() + ins.len());
        s.push_str(&v[..lo]);
        s.push_str(ins);
        s.push_str(&v[hi..]);
        s
    });
    crate::local_edit(ui, rpc, &new);
    set_cursor(ui, lo + ins.len());
}

/// Antes de que el TextInput reciba una tecla (sólo archivos grandes): Ctrl+A, Ctrl+Inicio/Fin
/// y copiar/cortar una selección que sale de la ventana actúan sobre el documento; si el
/// cursor quedó fuera de la ventana (se desplazó con la rueda), la ventana vuelve a él para
/// que la tecla caiga en su sitio. true = tecla atendida aquí.
pub fn before_key(ui: &MainWindow, rpc: &Rpc, text: &str, ctrl: bool, shift: bool, alt: bool) -> bool {
    let w = win();
    if !w.windowed() {
        return false;
    }
    let Some(base) = crate::keymap::chord(text, false, false, false) else { return false };
    let (a, c) = sel(ui);
    let n = view_len();
    let (lo, hi) = (a.min(c), a.max(c));
    let outside = !w.contains(lo) || !w.contains(hi);
    if ctrl && !alt {
        match base.as_str() {
            "a" if !shift => {
                // Todo el documento, sin mover el scroll.
                put_selection(ui, 0, n, true);
                return true;
            }
            "home" | "end" => {
                let to = if base == "home" { 0 } else { n };
                place(ui, if shift { a } else { to }, to);
                return true;
            }
            "c" | "x" if !shift && lo != hi && outside => {
                copy_range(ui, lo, hi);
                if base == "x" && ED.with(|e| e.borrow().write) {
                    edit_range(ui, rpc, lo, hi, "");
                }
                return true;
            }
            _ => {}
        }
    }
    // Escribir con una selección que sale de la ventana: lo resuelve typed_range.
    let nav = matches!(base.as_str(), "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown");
    if !w.contains(c) && (a == c || nav) {
        load_around(ui, a, c, false);
    }
    false
}

/// Órdenes del menú del editor en archivos grandes (el TextInput sólo ve la ventana).
pub fn menu(ui: &MainWindow, rpc: &Rpc, id: &str) {
    let (a, c) = sel(ui);
    let (lo, hi) = (a.min(c), a.max(c));
    match id {
        "editor-select-all" => put_selection(ui, 0, view_len(), true),
        "editor-copy" if lo != hi => copy_range(ui, lo, hi),
        "editor-cut" if lo != hi => {
            copy_range(ui, lo, hi);
            if ED.with(|e| e.borrow().write) {
                edit_range(ui, rpc, lo, hi, "");
            }
        }
        "editor-doc-end" => {
            set_cursor(ui, view_len());
            ui.invoke_editor_focus();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(lines: usize) -> String {
        (0..lines).map(|i| format!("línea {i}\n")).collect()
    }

    fn off_of_line(view: &str, line: usize) -> usize {
        view.match_indices('\n').nth(line.wrapping_sub(1)).map_or(0, |(i, _)| i + 1)
    }

    /// Bajar (y subir) con la rueda por un archivo de 2000 líneas con el cursor en la 300:
    /// cada vez que la ventana se rehace, vista.rs vuelve a poner la selección y el TextInput
    /// avisa sin que el cursor se haya movido. Antes, ese aviso rehacía la ventana alrededor
    /// del cursor (y la vista saltaba a él) cuando quedaba cerca del borde de la ventana nueva.
    #[test]
    fn la_rueda_no_rebota_al_cursor() {
        let view = doc(2000);
        let count = 40;
        let caret = off_of_line(&view, 300);
        let line_of = |v: usize| view[..v].matches('\n').count();
        let mut w = editor::window_for(&view, 0, count);
        let (mut rehechas, mut cerca_del_borde, mut fuera) = (0, 0, 0);
        let firsts: Vec<usize> = (0..1960).chain((0..1960).rev()).collect();
        for first in firsts {
            let need = (first < w.line + EDGE && w.line > 0) || (first + count + EDGE > w.line + w.lines && w.line + w.lines < w.total);
            if !need {
                continue;
            }
            w = editor::window_for(&view, first, count);
            rehechas += 1;
            let sel = (caret, caret);
            // El aviso del TextInput tras poner la selección: la misma que había.
            assert!(!rebuild_for_caret(&w, sel, sel, || line_of(caret)), "rebote con la ventana {w:?} (vista en la línea {first})");
            let line = line_of(caret);
            if w.contains(caret) && ((line < w.line + EDGE && w.line > 0) || (line + EDGE >= w.line + w.lines && w.line + w.lines < w.total)) {
                cerca_del_borde += 1;
            }
            // Con el cursor fuera, el editor no lo sigue (está pegado al borde de la ventana).
            if !w.contains(caret) {
                fuera += 1;
                assert!(!follows(&w, caret));
            }
        }
        assert!(rehechas > 20, "la prueba no llegó a rehacer la ventana ({rehechas})");
        // El caso que rebotaba de verdad aparece en el recorrido.
        assert!(cerca_del_borde > 0 && fuera > 0, "cerca del borde {cerca_del_borde}, fuera {fuera}");
    }

    /// Con el teclado el cursor sí se mueve: al acercarse al borde, la ventana le sigue.
    #[test]
    fn el_cursor_movido_al_borde_rehace_la_ventana() {
        let view = doc(2000);
        let line_of = |v: usize| view[..v].matches('\n').count();
        let w = editor::window_for(&view, 600, 40);
        assert!(w.windowed() && w.line == 450, "{w:?}");
        let (from, to) = (off_of_line(&view, 600), off_of_line(&view, w.line + 10));
        assert!(rebuild_for_caret(&w, (from, from), (to, to), || line_of(to)));
        // En medio de la ventana no hace falta.
        let mid = off_of_line(&view, 601);
        assert!(!rebuild_for_caret(&w, (from, from), (mid, mid), || line_of(mid)));
        // Documento pequeño (sin ventana): nunca.
        let small = doc(100);
        let ws = editor::window_for(&small, 0, 40);
        assert!(!ws.windowed() && follows(&ws, 5));
        assert!(!rebuild_for_caret(&ws, (0, 0), (5, 5), || 0));
    }
}
