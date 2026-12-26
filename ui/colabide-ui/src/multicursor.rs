//! Cursores múltiples: el principal es el del TextInput; los demás ("extra") viven aquí como
//! (ancla, cursor) en bytes del documento. Escribir o pegar se repite en todos; Retroceso,
//! Supr e Intro los hace este módulo para todos a la vez. Cada cambio sale como un doc.edit
//! normal: los demás de la sala lo ven igual que si fuese a mano.

use std::cell::RefCell;

use serde_json::Value;

thread_local! {
    static EXTRA: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
}

pub fn active() -> bool {
    EXTRA.with(|e| !e.borrow().is_empty())
}

pub fn get() -> Vec<(usize, usize)> {
    EXTRA.with(|e| e.borrow().clone())
}

pub fn set(mut v: Vec<(usize, usize)>) {
    v.sort_by_key(|c| c.1);
    v.dedup_by_key(|c| c.1);
    EXTRA.with(|e| *e.borrow_mut() = v);
}

pub fn clear() {
    EXTRA.with(|e| e.borrow_mut().clear());
}

/// Añade un cursor (si no está ya ahí ni es el principal).
pub fn add(anchor: usize, head: usize, primary: usize) -> bool {
    if head == primary {
        return false;
    }
    let mut v = get();
    if v.iter().any(|c| c.1 == head) {
        return false;
    }
    v.push((anchor, head));
    set(v);
    true
}

/// Tras una edición (propia o remota) en [index, index+delete) → insert bytes.
pub fn shift(index: usize, delete: usize, insert: usize) {
    let v = get().into_iter().map(|(a, h)| (crate::editor::shift_offset(a, index, delete, insert), crate::editor::shift_offset(h, index, delete, insert))).collect();
    set(v);
}

pub fn transform(ops: &[Value]) {
    let v = get().into_iter().map(|(a, h)| (crate::editor::transform_offset(a, ops), crate::editor::transform_offset(h, ops))).collect();
    set(v);
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// Escribir/pegar: sustituye la selección de cada cursor.
    Insert(String),
    /// Retroceso / Supr: borra la selección o un carácter.
    Back,
    Del,
    /// Cortar: sólo borra las selecciones.
    DeleteSel,
}

fn prev_char(doc: &str, i: usize) -> usize {
    doc[..i].char_indices().next_back().map(|(p, _)| p).unwrap_or(0)
}

fn next_char(doc: &str, i: usize) -> usize {
    doc[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i)
}

/// Ediciones (índice, borrar, insertar) para cada cursor, de la última a la primera: así cada
/// índice vale sobre el texto tal como está al aplicarla. Devuelve también los cursores nuevos
/// (en el mismo orden que `carets`).
pub fn plan(doc: &str, carets: &[(usize, usize)], kind: &Kind) -> (Vec<(usize, usize, String)>, Vec<usize>) {
    let mut ranges: Vec<(usize, usize, usize)> = carets
        .iter()
        .enumerate()
        .map(|(n, &(a, h))| {
            let (s, e) = (a.min(h).min(doc.len()), a.max(h).min(doc.len()));
            let (s, e) = if s == e {
                match kind {
                    Kind::Back => (prev_char(doc, s), s),
                    Kind::Del => (s, next_char(doc, s)),
                    _ => (s, s),
                }
            } else {
                (s, e)
            };
            (s, e, n)
        })
        .collect();
    ranges.sort_by_key(|r| (r.0, r.1));
    // Rangos que se pisan (dos cursores en el mismo sitio): se funden.
    let mut merged: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    for (s, e, n) in ranges {
        match merged.last_mut() {
            Some(last) if s < last.1 || (s == last.1 && s == e && last.0 == last.1) => {
                last.1 = last.1.max(e);
                last.2.push(n);
            }
            _ => merged.push((s, e, vec![n])),
        }
    }
    let ins = match kind {
        Kind::Insert(t) => t.as_str(),
        _ => "",
    };
    let mut new_pos = vec![0usize; carets.len()];
    let mut delta: isize = 0;
    let mut edits = Vec::new();
    for (s, e, ns) in &merged {
        let pos = (*s as isize + delta) as usize + ins.len();
        for &n in ns {
            new_pos[n] = pos;
        }
        if e > s || !ins.is_empty() {
            edits.push((*s, e - s, ins.to_string()));
        }
        delta += ins.len() as isize - (*e - *s) as isize;
    }
    edits.reverse();
    (edits, new_pos)
}

pub fn apply(doc: &str, edits: &[(usize, usize, String)]) -> String {
    let mut t = doc.to_string();
    for (i, d, ins) in edits {
        t.replace_range(*i..*i + *d, ins);
    }
    t
}

fn line_start(doc: &str, i: usize) -> usize {
    doc[..i].rfind('\n').map(|p| p + 1).unwrap_or(0)
}

fn line_end(doc: &str, i: usize) -> usize {
    doc[i..].find('\n').map(|p| i + p).unwrap_or(doc.len())
}

fn col_of(doc: &str, i: usize) -> usize {
    doc[line_start(doc, i)..i].chars().count()
}

fn at_col(doc: &str, start: usize, col: usize) -> usize {
    let end = line_end(doc, start);
    doc[start..end].char_indices().nth(col).map(|(p, _)| start + p).unwrap_or(end)
}

/// Posición en la misma columna una línea arriba/abajo.
pub fn vertical(doc: &str, i: usize, up: bool) -> Option<usize> {
    let col = col_of(doc, i);
    let ls = line_start(doc, i);
    if up {
        if ls == 0 {
            return None;
        }
        Some(at_col(doc, line_start(doc, ls - 1), col))
    } else {
        let le = line_end(doc, i);
        if le >= doc.len() {
            return None;
        }
        Some(at_col(doc, le + 1, col))
    }
}

/// Mueve los cursores extra como se mueve el principal con esa tecla.
pub fn moved(doc: &str, key: &str, extend: bool) -> bool {
    let v = get();
    if v.is_empty() {
        return false;
    }
    let out = v
        .into_iter()
        .map(|(a, h)| {
            let (s, e) = (a.min(h), a.max(h));
            let nh = match key {
                "left" if !extend && s != e => s,
                "right" if !extend && s != e => e,
                "left" => prev_char(doc, h),
                "right" => next_char(doc, h),
                "home" => line_start(doc, h),
                "end" => line_end(doc, h),
                "up" => vertical(doc, h, true).unwrap_or(0),
                "down" => vertical(doc, h, false).unwrap_or(doc.len()),
                _ => h,
            };
            (if extend { a } else { nh }, nh)
        })
        .collect();
    set(out);
    true
}

/// Siguiente aparición de `needle` desde `from` (da la vuelta).
pub fn next_occurrence(doc: &str, needle: &str, from: usize) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let from = from.min(doc.len());
    let found = doc[from..].find(needle).map(|p| from + p).or_else(|| doc.find(needle))?;
    Some((found, found + needle.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escribir_en_tres_sitios() {
        let doc = "uno\ndos\ntres";
        let carets = [(0, 0), (4, 4), (8, 8)];
        let (edits, pos) = plan(doc, &carets, &Kind::Insert("> ".into()));
        let t = apply(doc, &edits);
        assert_eq!(t, "> uno\n> dos\n> tres");
        assert_eq!(pos, vec![2, 8, 14]);
        assert!(t[pos[2]..].starts_with("tres"));
    }

    #[test]
    fn retroceso_y_supr_con_y_sin_seleccion() {
        let doc = "abc abc abc";
        // dos cursores tras cada "abc" y uno con "abc" seleccionado
        let (e, pos) = plan(doc, &[(3, 3), (7, 7), (8, 11)], &Kind::Back);
        assert_eq!(apply(doc, &e), "ab ab ");
        assert_eq!(pos, vec![2, 5, 6]);
        let (e, _) = plan(doc, &[(0, 0), (4, 4)], &Kind::Del);
        assert_eq!(apply(doc, &e), "bc bc abc");
        // multibyte
        let doc = "año ñu";
        let (e, _) = plan(doc, &[(3, 3), (doc.len(), doc.len())], &Kind::Back);
        assert_eq!(apply(doc, &e), "ao ñ");
    }

    #[test]
    fn cursores_en_el_mismo_sitio_se_funden() {
        let (e, pos) = plan("hola", &[(2, 2), (2, 2)], &Kind::Insert("X".into()));
        assert_eq!(apply("hola", &e), "hoXla");
        assert_eq!(pos, vec![3, 3]);
    }

    #[test]
    fn mover_y_añadir_en_vertical() {
        let doc = "abcdef\nab\nabcdef";
        assert_eq!(vertical(doc, 4, false), Some(9)); // columna 4 no existe en "ab": final
        assert_eq!(vertical(doc, 9, false), Some(12));
        assert_eq!(vertical(doc, 2, true), None);
        set(vec![(1, 1)]);
        assert!(moved(doc, "right", false));
        assert_eq!(get(), vec![(2, 2)]);
        moved(doc, "end", true);
        assert_eq!(get(), vec![(2, 6)]);
        clear();
        assert!(!active());
        assert_eq!(next_occurrence("a.b.c", ".", 2), Some((3, 4)));
        assert_eq!(next_occurrence("a.b.c", ".", 4), Some((1, 2)));
    }
}
