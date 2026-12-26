//! Vigilante de grabaciones sin permiso: mientras se está en una llamada, cada 5 s mira si en este
//! equipo hay abierto un programa que graba la pantalla (OBS, ffmpeg capturando, el grabador de
//! GNOME…). Si lo hay, se avisa a todos los de la llamada. No puede impedirlo (es el equipo de
//! cada uno), sólo hacerlo visible; tampoco ve una cámara apuntando a la pantalla ni un cliente
//! modificado.

use std::path::Path;

/// Programas que graban la pantalla (por su nombre de proceso) y cómo se llaman para el aviso.
const TOOLS: &[(&str, &str)] = &[
    ("obs", "OBS Studio"),
    ("simplescreenrec", "SimpleScreenRecorder"),
    ("kazam", "Kazam"),
    ("vokoscreen", "vokoscreen"),
    ("vokoscreenng", "vokoscreenNG"),
    ("peek", "Peek"),
    ("kooha", "Kooha"),
    ("gpu-screen-reco", "GPU Screen Recorder"),
    ("wf-recorder", "wf-recorder"),
    ("recordmydesktop", "recordMyDesktop"),
    ("byzanz-record", "Byzanz"),
    ("green-recorder", "Green Recorder"),
    ("blue-recorder", "Blue Recorder"),
    ("screenrecorder", "un grabador de pantalla"),
];

/// ¿Es `pid` mío o hijo mío (p. ej. el gst-launch con el que comparto pantalla)?
fn mine(proc_dir: &Path, pid: u32, me: u32) -> bool {
    let mut p = pid;
    for _ in 0..32 {
        if p == me {
            return true;
        }
        if p <= 1 {
            return false;
        }
        let Ok(stat) = std::fs::read_to_string(proc_dir.join(p.to_string()).join("stat")) else { return false };
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else { return false };
        p = rest.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    }
    false
}

/// Qué grabador hay abierto (el primero que se encuentre), si hay alguno.
pub fn scan_in(proc_dir: &Path, me: u32) -> Option<String> {
    for e in std::fs::read_dir(proc_dir).ok()?.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default().trim().to_lowercase();
        if comm.is_empty() {
            continue;
        }
        let cmd = std::fs::read(e.path().join("cmdline")).map(|b| String::from_utf8_lossy(&b).replace('\0', " ")).unwrap_or_default();
        let found = if let Some((_, name)) = TOOLS.iter().find(|(c, _)| comm == *c) {
            Some(name.to_string())
        } else if comm == "ffmpeg" && ["x11grab", "kmsgrab", "pipewiregrab", "gdigrab"].iter().any(|k| cmd.contains(k)) {
            Some("ffmpeg (capturando la pantalla)".into())
        } else if comm.starts_with("gst-launch") && ["ximagesrc", "pipewiresrc"].iter().any(|k| cmd.contains(k)) {
            Some("GStreamer (capturando la pantalla)".into())
        } else if cmd.contains("org.gnome.Shell.Screencast") {
            Some("el grabador de pantalla de GNOME".into())
        } else {
            None
        };
        if found.is_some() && !mine(proc_dir, pid, me) {
            return found;
        }
    }
    None
}

pub fn scan() -> Option<String> {
    scan_in(Path::new("/proc"), std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_grabadores_y_no_los_mios() {
        let d = std::env::temp_dir().join(format!("colabide-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let proc = |pid: u32, comm: &str, cmd: &str, ppid: u32| {
            let p = d.join(pid.to_string());
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(p.join("cmdline"), cmd.replace(' ', "\0")).unwrap();
            std::fs::write(p.join("stat"), format!("{pid} ({comm}) S {ppid} 0 0")).unwrap();
        };
        proc(10, "bash", "bash", 1);
        proc(11, "ffmpeg", "ffmpeg -i in.mp4 out.webm", 1);
        assert_eq!(scan_in(&d, 999_999), None, "ffmpeg convirtiendo un vídeo no es grabar la pantalla");
        proc(12, "obs", "/usr/bin/obs", 1);
        assert_eq!(scan_in(&d, 999_999).as_deref(), Some("OBS Studio"));
        let _ = std::fs::remove_dir_all(d.join("12"));
        proc(13, "ffmpeg", "ffmpeg -f x11grab -i :0 out.mkv", 1);
        assert!(scan_in(&d, 999_999).unwrap().contains("ffmpeg"));
        // Mi propio gst-launch (compartir pantalla) no cuenta, pero el de otro sí.
        let _ = std::fs::remove_dir_all(d.join("13"));
        let me = std::process::id();
        proc(14, "gst-launch-1.0", "gst-launch-1.0 pipewiresrc fd=3", me);
        assert_eq!(scan_in(&d, me), None, "el gst-launch hijo mío no cuenta");
        proc(15, "gst-launch-1.0", "gst-launch-1.0 ximagesrc ! fakesink", 10);
        assert!(scan_in(&d, me).unwrap().contains("GStreamer"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
