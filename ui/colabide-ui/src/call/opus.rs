//! Opus (libopus del sistema): voz a 48 kHz, mono, tramas de 20 ms.

use std::os::raw::{c_int, c_void};

#[link(name = "opus")]
unsafe extern "C" {
    fn opus_encoder_create(fs: i32, channels: c_int, application: c_int, error: *mut c_int) -> *mut c_void;
    fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_encode(st: *mut c_void, pcm: *const i16, frame_size: c_int, data: *mut u8, max_data_bytes: i32) -> i32;
    fn opus_encoder_destroy(st: *mut c_void);
    fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
    fn opus_decode(st: *mut c_void, data: *const u8, len: i32, pcm: *mut i16, frame_size: c_int, decode_fec: c_int) -> c_int;
    fn opus_decoder_destroy(st: *mut c_void);
}

pub const RATE: u32 = 48_000;
/// 20 ms a 48 kHz.
pub const FRAME: usize = 960;
const APPLICATION_VOIP: c_int = 2048;
const SET_BITRATE: c_int = 4002;
const SET_INBAND_FEC: c_int = 4012;
const SET_PACKET_LOSS_PERC: c_int = 4014;
const SET_DTX: c_int = 4016;

pub struct Encoder(*mut c_void);
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(bitrate: i32) -> Result<Self, String> {
        let mut err = 0;
        let p = unsafe { opus_encoder_create(RATE as i32, 1, APPLICATION_VOIP, &mut err) };
        if p.is_null() || err != 0 {
            return Err(format!("no se pudo iniciar Opus ({err})"));
        }
        unsafe {
            opus_encoder_ctl(p, SET_BITRATE, bitrate as c_int);
            opus_encoder_ctl(p, SET_INBAND_FEC, 1 as c_int);
            opus_encoder_ctl(p, SET_PACKET_LOSS_PERC, 5 as c_int);
            opus_encoder_ctl(p, SET_DTX, 1 as c_int);
        }
        Ok(Self(p))
    }

    pub fn encode(&mut self, pcm: &[i16]) -> Option<Vec<u8>> {
        let mut out = vec![0u8; 1500];
        let n = unsafe { opus_encode(self.0, pcm.as_ptr(), pcm.len() as c_int, out.as_mut_ptr(), out.len() as i32) };
        (n > 0).then(|| {
            out.truncate(n as usize);
            out
        })
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.0) }
    }
}

pub struct Decoder(*mut c_void);
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self, String> {
        let mut err = 0;
        let p = unsafe { opus_decoder_create(RATE as i32, 1, &mut err) };
        if p.is_null() || err != 0 {
            return Err(format!("no se pudo iniciar Opus ({err})"));
        }
        Ok(Self(p))
    }

    pub fn decode(&mut self, data: &[u8]) -> Vec<i16> {
        let mut pcm = vec![0i16; FRAME * 6]; // hasta 120 ms por paquete
        let n = unsafe { opus_decode(self.0, data.as_ptr(), data.len() as i32, pcm.as_mut_ptr(), pcm.len() as c_int, 0) };
        pcm.truncate(n.max(0) as usize);
        pcm
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus_decoder_destroy(self.0) }
    }
}
