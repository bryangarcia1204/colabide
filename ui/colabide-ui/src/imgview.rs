//! Visor de imágenes: al abrir una imagen del proyecto se ve en su pestaña, encima del editor.
//! Sólo archivos del proyecto local (nunca de fuera de él), hasta 50 MB.

use std::path::{Path, PathBuf};

use crate::MainWindow;

const EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp", "svg", "ico", "tif", "tiff", "tga", "qoi"];
const MAX: u64 = 50 * 1024 * 1024;

thread_local! {
    /// SVG que el usuario quiere ver como código (en el editor) en vez de como imagen.
    static SVG_CODE: std::cell::RefCell<std::collections::HashSet<String>> = Default::default();
}

pub fn is_svg(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".svg")
}

/// ¿Se abre en el visor? (las SVG pasadas a código, no).
pub fn as_image(path: &str) -> bool {
    is_image(path) && !SVG_CODE.with(|s| s.borrow().contains(path))
}

pub fn set_svg_code(path: &str, code: bool) {
    SVG_CODE.with(|s| {
        let mut s = s.borrow_mut();
        if code {
            s.insert(path.to_string());
        } else {
            s.remove(path);
        }
    });
}

/// Una SVG desde su código (el del editor, aunque no esté guardado).
pub fn load_svg_text(text: &str) -> Result<(slint::Image, String), String> {
    let img = slint::Image::load_from_svg_data(text.as_bytes()).map_err(|_| "el código SVG tiene errores y no se puede dibujar".to_string())?;
    let s = img.size();
    if s.width == 0 || s.height == 0 {
        return Err("el código SVG no dibuja nada (tamaño 0)".into());
    }
    Ok((img, format!("SVG · {}×{} px · {} (desde el código)", s.width, s.height, human(text.len() as u64))))
}

pub fn is_image(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

fn human(n: u64) -> String {
    match n {
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1} KB", n as f64 / 1024.0),
        n => format!("{n} B"),
    }
}

/// Carga la imagen `rel` del proyecto `root`: (imagen, «PNG · 64×64 px · 2,1 KB»).
pub fn load(root: &Path, rel: &str) -> Result<(slint::Image, String), String> {
    let root = root.canonicalize().map_err(|_| "no hay proyecto abierto".to_string())?;
    let p: PathBuf = root.join(rel).canonicalize().map_err(|_| "el archivo ya no existe".to_string())?;
    if !p.starts_with(&root) {
        return Err("esa imagen está fuera del proyecto".into());
    }
    let size = std::fs::metadata(&p).map_err(|e| e.to_string())?.len();
    if size > MAX {
        return Err(format!("es demasiado grande ({}; el máximo es 50 MB)", human(size)));
    }
    // Las SVG desde sus bytes: load_from_path las guarda en caché y no vería cambios.
    let img = if is_svg(rel) {
        let data = std::fs::read(&p).map_err(|e| e.to_string())?;
        slint::Image::load_from_svg_data(&data)
    } else {
        slint::Image::load_from_path(&p)
    }
    .map_err(|_| "el archivo está dañado o su formato no se puede mostrar (formatos: PNG, JPEG, GIF, BMP, WebP, SVG, ICO, TIFF, TGA, QOI)".to_string())?;
    let s = img.size();
    if s.width == 0 || s.height == 0 {
        return Err("el archivo está dañado o su formato no se puede mostrar (formatos: PNG, JPEG, GIF, BMP, WebP, SVG, ICO, TIFF, TGA, QOI)".to_string());
    }
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_uppercase();
    Ok((img, format!("{ext} · {}×{} px · {}", s.width, s.height, human(size))))
}

pub fn show(ui: &MainWindow, img: slint::Image, info: &str) {
    ui.set_image_src(img);
    ui.set_image_info(info.into());
    ui.set_image_open(true);
}

pub fn hide(ui: &MainWindow) {
    if ui.get_image_open() {
        ui.set_image_open(false);
        ui.set_image_src(slint::Image::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_como_codigo_o_imagen() {
        assert!(as_image("a.svg"));
        set_svg_code("a.svg", true);
        assert!(!as_image("a.svg") && is_image("a.svg"));
        set_svg_code("a.svg", false);
        assert!(as_image("a.svg"));
        let ok = load_svg_text(r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" fill="red"/></svg>"#);
        assert!(ok.unwrap().1.starts_with("SVG · 20×10 px"));
        assert!(load_svg_text("<svg esto no cierra").unwrap_err().contains("errores"));
    }

    #[test]
    fn reconoce_imagenes() {
        assert!(is_image("img/logo.PNG") && is_image("a.svg") && is_image("x.jpeg"));
        assert!(!is_image("main.rs") && !is_image("png") && !is_image(".env"));
    }

    #[test]
    fn no_sale_del_proyecto() {
        let d = std::env::temp_dir().join(format!("colabide-img-{}", std::process::id()));
        std::fs::create_dir_all(d.join("p")).unwrap();
        std::fs::write(d.join("fuera.png"), b"x").unwrap();
        assert!(load(&d.join("p"), "../fuera.png").unwrap_err().contains("fuera del proyecto"));
        std::fs::write(d.join("p/roto.png"), b"no es png").unwrap();
        assert!(load(&d.join("p"), "roto.png").unwrap_err().contains("dañado"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
