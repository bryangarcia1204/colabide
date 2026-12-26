//! VP8 (libvpx del sistema) a través de vpx_shim.c.

use std::os::raw::{c_int, c_longlong, c_uchar, c_void};

#[repr(C)]
struct ClEnc {
    _p: [u8; 0],
}
#[repr(C)]
struct ClDec {
    _p: [u8; 0],
}

type Sink = extern "C" fn(*mut c_void, *const c_uchar, usize, c_int);

unsafe extern "C" {
    fn cl_vp8_enc_new(w: c_int, h: c_int, fps: c_int, kbps: c_int, threads: c_int, screen: c_int) -> *mut ClEnc;
    fn cl_vp8_encode(e: *mut ClEnc, i420: *mut c_uchar, pts: c_longlong, force_kf: c_int, sink: Sink, user: *mut c_void) -> c_int;
    fn cl_vp8_enc_free(e: *mut ClEnc);
    fn cl_vp8_dec_new() -> *mut ClDec;
    fn cl_vp8_decode(d: *mut ClDec, data: *const c_uchar, len: usize, out: *mut c_uchar, cap: usize, w: *mut c_int, h: *mut c_int) -> c_int;
    fn cl_vp8_dec_free(d: *mut ClDec);
}

pub struct Encoder {
    p: *mut ClEnc,
    pts: i64,
}

// Sólo se usa desde un hilo a la vez (el de la cámara).
unsafe impl Send for Encoder {}

extern "C" fn collect(user: *mut c_void, data: *const c_uchar, len: usize, key: c_int) {
    let out = unsafe { &mut *(user as *mut Vec<(Vec<u8>, bool)>) };
    out.push((unsafe { std::slice::from_raw_parts(data, len) }.to_vec(), key != 0));
}

impl Encoder {
    pub fn new(w: u32, h: u32, fps: u32, kbps: u32) -> Result<Self, String> {
        Self::with(w, h, fps, kbps, false)
    }

    /// Para compartir pantalla: modo "contenido de pantalla" (texto nítido) y 2 hilos.
    pub fn screen(w: u32, h: u32, fps: u32, kbps: u32) -> Result<Self, String> {
        Self::with(w, h, fps, kbps, true)
    }

    fn with(w: u32, h: u32, fps: u32, kbps: u32, screen: bool) -> Result<Self, String> {
        let threads = if screen { 2 } else { 1 };
        let p = unsafe { cl_vp8_enc_new(w as c_int, h as c_int, fps as c_int, kbps as c_int, threads, screen as c_int) };
        if p.is_null() {
            return Err("no se pudo iniciar el codificador VP8 (libvpx)".into());
        }
        Ok(Self { p, pts: 0 })
    }

    /// Codifica un cuadro I420 (w*h*3/2). Devuelve los paquetes (datos, ¿clave?).
    pub fn encode(&mut self, i420: &mut [u8], force_kf: bool) -> Vec<(Vec<u8>, bool)> {
        let mut out: Vec<(Vec<u8>, bool)> = Vec::new();
        let user = &mut out as *mut Vec<(Vec<u8>, bool)> as *mut c_void;
        unsafe { cl_vp8_encode(self.p, i420.as_mut_ptr(), self.pts, force_kf as c_int, collect, user) };
        self.pts += 1;
        out
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { cl_vp8_enc_free(self.p) }
    }
}

pub struct Decoder {
    p: *mut ClDec,
    buf: Vec<u8>,
}

unsafe impl Send for Decoder {}

pub enum Decoded<'a> {
    Frame(&'a [u8], u32, u32),
    Nothing,
    /// Hace falta un cuadro clave (se perdió uno o se cambió de capa).
    NeedKey,
}

impl Decoder {
    pub fn new() -> Result<Self, String> {
        let p = unsafe { cl_vp8_dec_new() };
        if p.is_null() {
            return Err("no se pudo iniciar el decodificador VP8 (libvpx)".into());
        }
        Ok(Self { p, buf: vec![0; 640 * 480 * 3 / 2] })
    }

    pub fn decode(&mut self, data: &[u8]) -> Decoded<'_> {
        for _ in 0..2 {
            let (mut w, mut h) = (0, 0);
            let r = unsafe { cl_vp8_decode(self.p, data.as_ptr(), data.len(), self.buf.as_mut_ptr(), self.buf.len(), &mut w, &mut h) };
            match r {
                1 => {
                    let (w, h) = (w as usize, h as usize);
                    let n = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
                    return Decoded::Frame(&self.buf[..n], w as u32, h as u32);
                }
                0 => return Decoded::Nothing,
                -2 => {
                    // Más grande de lo previsto: se agranda y el siguiente cuadro ya cabe.
                    let (w, h) = (w as usize, h as usize);
                    self.buf.resize(w * h + 2 * w.div_ceil(2) * h.div_ceil(2), 0);
                    return Decoded::Nothing;
                }
                _ => return Decoded::NeedKey,
            }
        }
        Decoded::Nothing
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { cl_vp8_dec_free(self.p) }
    }
}
