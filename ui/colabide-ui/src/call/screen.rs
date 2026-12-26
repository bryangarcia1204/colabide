//! Compartir pantalla: el portal ScreenCast de XDG (el diálogo del escritorio, también en Wayland)
//! da un flujo de PipeWire, y GStreamer (pipewiresrc, ya instalado en el sistema) lo convierte en
//! cuadros I420 de tamaño fijo, con bandas si la proporción no encaja, que se leen por una tubería.

use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::{Child, Command, Stdio};

use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};

pub const W: usize = 1280;
pub const H: usize = 720;
pub const FPS: u32 = 8;
pub const KBPS: u32 = 1200;

pub struct Screen {
    child: Child,
    // El portal mantiene la sesión mientras viva el descriptor de PipeWire.
    _fd: OwnedFd,
    frame: Vec<u8>,
}

/// Pide al escritorio qué compartir (bloquea hasta que la persona elige o cancela).
pub fn open() -> Result<Screen, String> {
    let (fd, node) = ashpd::zbus::block_on(async {
        let proxy = Screencast::new().await.map_err(|e| format!("no hay portal de captura de pantalla: {e}"))?;
        let session = proxy.create_session(Default::default()).await.map_err(|e| e.to_string())?;
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(CursorMode::EMBEDDED)
                    .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::DoNot),
            )
            .await
            .map_err(|e| e.to_string())?;
        let streams = proxy
            .start(&session, None, Default::default())
            .await
            .map_err(|e| e.to_string())?
            .response()
            .map_err(|_| "cancelado".to_string())?;
        let node = streams.streams().first().map(|s| s.pipe_wire_node_id()).ok_or("el escritorio no dio ninguna pantalla")?;
        let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await.map_err(|e| e.to_string())?;
        Ok::<_, String>((fd, node))
    })?;
    // GStreamer hereda el descriptor como el 3.
    let raw = fd.as_raw_fd();
    let caps = format!("video/x-raw,format=I420,width={W},height={H},pixel-aspect-ratio=1/1,framerate={FPS}/1");
    let mut cmd = Command::new("gst-launch-1.0");
    cmd.args(["-q", "pipewiresrc", "fd=3"])
        .arg(format!("path={node}"))
        .args(["do-timestamp=true", "keepalive-time=500", "!", "videoconvert", "!", "videoscale", "add-borders=true", "!", "videorate", "drop-only=true", "!"])
        .arg(caps)
        .args(["!", "fdsink", "fd=1", "sync=false"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            if libc::dup2(raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| format!("no se pudo arrancar GStreamer (gst-launch-1.0): {e}"))?;
    Ok(Screen { child, _fd: fd, frame: vec![0; W * H * 3 / 2] })
}

impl Screen {
    /// El siguiente cuadro I420 W×H (bloquea; Err si GStreamer terminó, p. ej. al dejar de compartir
    /// desde el propio escritorio).
    pub fn next(&mut self) -> Result<&mut [u8], String> {
        let out = self.child.stdout.as_mut().ok_or("sin salida")?;
        out.read_exact(&mut self.frame).map_err(|_| "se dejó de compartir la pantalla".to_string())?;
        Ok(&mut self.frame)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
