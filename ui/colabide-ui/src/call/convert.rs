//! Conversiones de imagen (sin dependencias): YUYV de la cámara → I420 para VP8 → RGB para Slint.

/// YUYV 4:2:2 (fila de `stride` bytes) → I420 compacto. w y h pares.
pub fn yuyv_to_i420(src: &[u8], w: usize, h: usize, stride: usize, dst: &mut Vec<u8>) {
    dst.resize(w * h * 3 / 2, 0);
    let (y, uv) = dst.split_at_mut(w * h);
    let (u, v) = uv.split_at_mut(w * h / 4);
    for row in 0..h {
        let s = &src[row * stride..row * stride + w * 2];
        for (x, px) in y[row * w..(row + 1) * w].iter_mut().enumerate() {
            *px = s[2 * x];
        }
    }
    for row in (0..h).step_by(2) {
        let s0 = &src[row * stride..];
        let s1 = &src[(row + 1) * stride..];
        for x in (0..w).step_by(2) {
            let i = 2 * x;
            let o = (row / 2) * (w / 2) + x / 2;
            u[o] = ((s0[i + 1] as u16 + s1[i + 1] as u16 + 1) / 2) as u8;
            v[o] = ((s0[i + 3] as u16 + s1[i + 3] as u16 + 1) / 2) as u8;
        }
    }
}

/// Reduce un I420 por un factor entero (media de cada bloque): la capa baja del simulcast.
pub fn i420_shrink(src: &[u8], w: usize, h: usize, f: usize, dst: &mut Vec<u8>) -> (usize, usize) {
    let (nw, nh) = (w / f / 2 * 2, h / f / 2 * 2);
    dst.resize(nw * nh * 3 / 2, 0);
    let plane = |src: &[u8], sw: usize, dw: usize, dh: usize, dst: &mut [u8]| {
        let n = (f * f) as u32;
        for y in 0..dh {
            for x in 0..dw {
                let mut acc = 0u32;
                for dy in 0..f {
                    let row = &src[(y * f + dy) * sw + x * f..];
                    for p in &row[..f] {
                        acc += *p as u32;
                    }
                }
                dst[y * dw + x] = (acc / n) as u8;
            }
        }
    };
    let (sy, suv) = src.split_at(w * h);
    let (su, sv) = suv.split_at(w * h / 4);
    let (dy, duv) = dst.split_at_mut(nw * nh);
    let (du, dv) = duv.split_at_mut(nw * nh / 4);
    plane(sy, w, nw, nh, dy);
    plane(su, w / 2, nw / 2, nh / 2, du);
    plane(sv, w / 2, nw / 2, nh / 2, dv);
    (nw, nh)
}

/// I420 (crominancia de (w+1)/2) → RGB24, BT.601 de rango limitado (el de las cámaras y VP8).
pub fn i420_to_rgb(src: &[u8], w: usize, h: usize, dst: &mut Vec<u8>) {
    dst.resize(w * h * 3, 0);
    let cw = w.div_ceil(2);
    let (y, uv) = src.split_at(w * h);
    let (u, v) = uv.split_at(cw * h.div_ceil(2));
    for row in 0..h {
        for x in 0..w {
            let c = y[row * w + x] as i32 - 16;
            let ci = (row / 2) * cw + x / 2;
            let d = u[ci] as i32 - 128;
            let e = v[ci] as i32 - 128;
            let o = (row * w + x) * 3;
            dst[o] = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
            dst[o + 1] = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
            dst[o + 2] = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colores_y_tamanos() {
        // 4x2 YUYV: luminancia 16..235 y croma neutra → grises; el blanco queda blanco.
        let mut yuyv = Vec::new();
        for _ in 0..2 {
            yuyv.extend_from_slice(&[235, 128, 235, 128, 16, 128, 16, 128]);
        }
        let mut i420 = Vec::new();
        yuyv_to_i420(&yuyv, 4, 2, 8, &mut i420);
        assert_eq!(i420.len(), 12);
        assert_eq!(&i420[..4], &[235, 235, 16, 16]);
        let mut rgb = Vec::new();
        i420_to_rgb(&i420, 4, 2, &mut rgb);
        assert_eq!(&rgb[..3], &[255, 255, 255]);
        assert_eq!(&rgb[6..9], &[0, 0, 0]);
        // Reducir 8x8 a la cuarta parte: 2x2, media de los bloques.
        let big: Vec<u8> = (0..8 * 8 * 3 / 2).map(|i| if i < 64 { 100 } else { 128 }).collect();
        let mut small = Vec::new();
        assert_eq!(i420_shrink(&big, 8, 8, 4, &mut small), (2, 2));
        assert_eq!(small, vec![100, 100, 100, 100, 128, 128]);
    }
}
