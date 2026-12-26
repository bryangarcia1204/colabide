//! Cámara por V4L2 (YUYV, el formato que dan todas las webcam UVC sin comprimir).

use v4l::buffer::Type;
use v4l::io::mmap::Stream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;
use v4l::{Device, FourCC, Fraction};

pub struct Camera {
    stream: Stream<'static>,
    pub w: usize,
    pub h: usize,
    pub stride: usize,
}

impl Camera {
    /// Abre /dev/video<index> pidiendo w×h a fps. El driver puede dar otro tamaño: se usa el suyo.
    pub fn open(index: usize, w: u32, h: u32, fps: u32) -> Result<Self, String> {
        let dev = Device::new(index).map_err(|e| format!("no se pudo abrir la cámara: {e}"))?;
        let mut fmt = dev.format().map_err(|e| format!("cámara: {e}"))?;
        fmt.width = w;
        fmt.height = h;
        fmt.fourcc = FourCC::new(b"YUYV");
        let fmt = dev.set_format(&fmt).map_err(|e| format!("cámara: {e}"))?;
        if fmt.fourcc != FourCC::new(b"YUYV") {
            return Err(format!("la cámara no ofrece YUYV (da {})", fmt.fourcc));
        }
        if let Ok(mut p) = dev.params() {
            p.interval = Fraction::new(1, fps);
            let _ = dev.set_params(&p);
        }
        let stream = Stream::with_buffers(&dev, Type::VideoCapture, 4).map_err(|e| format!("cámara: {e}"))?;
        // Múltiplos de 8: el simulcast reduce a 1/4 y VP8 quiere tamaños pares.
        Ok(Self {
            stream,
            w: (fmt.width as usize) / 8 * 8,
            h: (fmt.height as usize) / 8 * 8,
            stride: (fmt.stride as usize).max(fmt.width as usize * 2),
        })
    }

    /// El siguiente cuadro YUYV (bloquea hasta que llega).
    pub fn next(&mut self) -> Result<&[u8], String> {
        self.stream.next().map(|(b, _)| b).map_err(|e| format!("cámara: {e}"))
    }
}
