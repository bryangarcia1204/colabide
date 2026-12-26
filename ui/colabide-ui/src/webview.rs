//! Vistas web de las extensiones de VS Code (paneles, editores propios, vistas laterales) con
//! WebKitGTK (wry). Con X11 (o XWayland, el modo por defecto) van dentro de la ventana: los paneles
//! y editores en el área central, las vistas de la barra de actividad (where = "view") en el área
//! lateral (panel izquierdo); con Wayland nativo, en una ventana propia.
//!
//! Memoria: una vista oculta que no pidió retainContextWhenHidden se destruye al rato de ocultarse
//! y se recrea al volver a mostrarse con su HTML y su estado (setState), como en VS Code.
//!
//! Seguridad: la página se carga desde colabide-res://res/… y ese protocolo sólo sirve archivos
//! dentro de las raíces de la vista (localResourceRoots, o la extensión y el proyecto), 64 MB como
//! mucho. Lo de fuera de esas raíces da 403. Los enlaces http(s) se abren en el navegador.
//! Rendimiento: GTK sólo se atiende (cada 16 ms) mientras hay alguna vista abierta.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};
use wry::http::{Request, Response};
use wry::{WebView, WebViewBuilder};

use crate::{MainWindow, Rpc, WebviewTab, WvContainer, WvSideView};

const SCHEME: &str = "colabide-res";
const INDEX: &str = "/__colabide__/index.html";

thread_local! {
    static NEXT_LOAD: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
const MAX_FILE: u64 = 64 << 20;
/// Una vista oculta sin retainContextWhenHidden se destruye pasado este tiempo (no al instante:
/// abrir la paleta o un diálogo también la oculta un momento).
const FREE_AFTER: Duration = Duration::from_secs(10);
/// Estado (setState) más grande que se guarda para recrear la página.
const MAX_STATE: usize = 4 << 20;

struct Shared {
    roots: Vec<PathBuf>,
    html: String,
    state: Option<String>, // último setState de la página (JSON), para recrearla
}

struct View {
    title: String,
    where_: String, // panel | editor | view (lateral)
    view_type: String,
    shared: Arc<Mutex<Shared>>,
    web: Option<WebView>,        // None: liberada (oculta sin retain); se recrea al mostrarse
    window: Option<gtk::Window>, // modo ventana propia
    rel: String,                 // editor propio: su archivo, relativo al proyecto
    retain: bool,                // retainContextWhenHidden
    hidden_since: Option<Instant>,
    // Hasta que la página avisa de que está lista, los mensajes esperan (si no, se perderían).
    ready: bool,
    queue: Vec<String>,
}

/// Contenedor de vistas web de la barra de actividad (un botón cada uno).
#[derive(Clone, Default)]
struct Container {
    key: String, // «extensión/contenedor»
    title: String,
    views: Vec<(String, String)>, // (viewType, nombre)
}

#[derive(Default)]
struct State {
    views: Vec<(String, View)>,
    active: String, // vista del centro delante
    timer: Option<slint::Timer>,
    gtk_ok: Option<bool>,
    area: (f32, f32, f32, f32),
    shown: bool,
    // Área lateral (panel izquierdo) para las vistas de la barra de actividad.
    side_area: (f32, f32, f32, f32),
    side_shown: bool,
    side_active: String,
    side_key: String,     // contenedor elegido
    side_want: String,    // viewType que se quiere ver en el lateral
    side_err: String,     // por qué no se pudo abrir
    pending: Vec<String>, // viewTypes pedidos (vscode.resolve_view) que aún no llegaron
    containers: Vec<Container>,
    icons: HashMap<String, Option<slint::Image>>,
    ctx: Option<(slint::Weak<MainWindow>, Rpc)>, // para recrear vistas fuera de on_event
    reap_pending: bool,
    idle_since: Option<Instant>, // sin vistas desde entonces (el bombeo de GTK para tras PUMP_GRACE)
}

/// ¿Va en el área lateral? (las vistas de la barra de actividad; el resto, en el centro)
fn is_side(where_: &str) -> bool {
    where_ == "view"
}

/// ¿Se ve ahora? Cada vista en su área: la activa de esa área, si el área se está mostrando.
fn visible_now(where_: &str, handle: &str, center: (&str, bool), side: (&str, bool)) -> bool {
    let (active, shown) = if is_side(where_) { side } else { center };
    shown && active == handle
}

/// ¿Se libera ya? Sólo las de dentro de la ventana, sin retain y ocultas desde hace FREE_AFTER.
fn should_free(retain: bool, separate: bool, hidden_for: Option<Duration>) -> bool {
    !retain && !separate && hidden_for.is_some_and(|d| d >= FREE_AFTER)
}

/// Enlace «command:» que se manda al Go (que decide si la vista lo permite).
fn command_href_ok(href: &str) -> bool {
    href.len() > "command:".len() && href.len() <= 64 << 10 && href.starts_with("command:")
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// HTML de la extensión con sus URIs de recursos pasadas a nuestro protocolo y la CSP ampliada.
pub fn rewrite_html(html: &str) -> String {
    let base = format!("{SCHEME}://res");
    html.replace("https://file%2B.vscode-resource.vscode-cdn.net", &base)
        .replace("https://file+.vscode-resource.vscode-cdn.net", &base)
        .replace("https://*.vscode-cdn.net", &format!("{SCHEME}: https://*.vscode-cdn.net"))
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn mime(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("txt" | "md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// ¿Se puede servir esta ruta? (canónica, dentro de alguna raíz, archivo normal, tamaño)
pub fn allowed(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let p = path.canonicalize().ok()?;
    let inside = roots.iter().filter_map(|r| r.canonicalize().ok()).any(|r| p.starts_with(&r));
    let meta = std::fs::metadata(&p).ok()?;
    (inside && meta.is_file() && meta.len() <= MAX_FILE).then_some(p)
}

fn respond(status: u16, ctype: &str, body: Vec<u8>) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header("Content-Type", ctype)
        .header("Access-Control-Allow-Origin", "*")
        .header("Cache-Control", "no-cache")
        .body(Cow::Owned(body))
        .unwrap_or_else(|_| Response::new(Cow::Owned(Vec::new())))
}

fn serve(shared: &Arc<Mutex<Shared>>, req: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let path = req.uri().path().to_string();
    let sh = shared.lock().unwrap();
    if path == INDEX {
        return respond(200, "text/html; charset=utf-8", sh.html.clone().into_bytes());
    }
    let Some(dec) = percent_decode(&path) else { return respond(400, "text/plain", b"ruta no valida".to_vec()) };
    match allowed(Path::new(&dec), &sh.roots) {
        Some(p) => match std::fs::read(&p) {
            Ok(b) if mime(&p).contains("javascript") => {
                // WebKitGTK aún no entiende «using x = …» (Chromium sí): sin esto el módulo entero falla.
                let b = match std::str::from_utf8(&b).ok().and_then(downlevel_using) {
                    Some(s) => s.into_bytes(),
                    None => b,
                };
                respond(200, mime(&p), b)
            }
            Ok(b) => respond(200, mime(&p), b),
            Err(_) => respond(404, "text/plain", Vec::new()),
        },
        None => respond(403, "text/plain", b"fuera de las carpetas permitidas".to_vec()),
    }
}

/// «using x = e» / «await using x = e» → «const x = e» (se pierde sólo el dispose automático).
/// Sólo al principio de una sentencia y con «=» detrás, para no tocar otros usos de la palabra.
fn downlevel_using(src: &str) -> Option<String> {
    if !src.contains("using") {
        return None;
    }
    let b = src.as_bytes();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let space = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | b'\r');
    let (mut out, mut last, mut i) = (String::new(), 0usize, 0usize);
    while let Some(k) = src[i..].find("using") {
        let at = i + k;
        i = at + 5;
        if at > 0 && ident(b[at - 1]) {
            continue;
        }
        let mut j = at + 5;
        while j < b.len() && matches!(b[j], b' ' | b'\t') {
            j += 1;
        }
        if j == at + 5 || j >= b.len() || !(b[j].is_ascii_alphabetic() || b[j] == b'_' || b[j] == b'$') {
            continue;
        }
        while j < b.len() && ident(b[j]) {
            j += 1;
        }
        while j < b.len() && b[j] == b' ' {
            j += 1;
        }
        if j >= b.len() || b[j] != b'=' || matches!(b.get(j + 1), Some(b'=') | Some(b'>')) {
            continue;
        }
        let mut p = at;
        while p > 0 && space(b[p - 1]) {
            p -= 1;
        }
        let mut start = at;
        if p >= 5 && &b[p - 5..p] == b"await" && (p == 5 || !ident(b[p - 6])) {
            start = p - 5;
            p -= 5;
            while p > 0 && space(b[p - 1]) {
                p -= 1;
            }
        }
        if p > 0 && !matches!(b[p - 1], b';' | b'{' | b'}') {
            continue;
        }
        out.push_str(&src[last..start]);
        out.push_str("const");
        last = at + 5;
    }
    if last == 0 {
        return None;
    }
    out.push_str(&src[last..]);
    Some(out)
}

/// Variables de color de VS Code a partir del tema del IDE (las extensiones las usan en su CSS).
fn theme_css(ui: &MainWindow) -> (String, bool) {
    let t = ui.global::<crate::Theme>();
    let c = |c: slint::Color| format!("rgba({},{},{},{:.3})", c.red(), c.green(), c.blue(), c.alpha() as f32 / 255.0);
    let (bg, panel, el, border, text, muted, accent, sel, err, warn) = (c(t.get_bg()), c(t.get_panel()), c(t.get_elevated()), c(t.get_border()), c(t.get_text()), c(t.get_muted()), c(t.get_accent()), c(t.get_selection()), c(t.get_error()), c(t.get_warn()));
    let vars = [
        ("editor-background", &bg), ("editor-foreground", &text), ("foreground", &text), ("sideBar-background", &panel),
        ("panel-background", &panel), ("descriptionForeground", &muted), ("disabledForeground", &muted),
        ("button-background", &accent), ("button-foreground", &bg), ("button-hoverBackground", &accent),
        ("button-secondaryBackground", &el), ("button-secondaryForeground", &text), ("input-background", &el),
        ("input-foreground", &text), ("input-border", &border), ("input-placeholderForeground", &muted),
        ("focusBorder", &accent), ("textLink-foreground", &accent), ("textLink-activeForeground", &accent),
        ("widget-border", &border), ("panel-border", &border), ("editorWidget-background", &panel),
        ("dropdown-background", &el), ("dropdown-foreground", &text), ("dropdown-border", &border),
        ("list-hoverBackground", &el), ("list-activeSelectionBackground", &sel), ("list-activeSelectionForeground", &text),
        ("editor-selectionBackground", &sel), ("scrollbarSlider-background", &el), ("scrollbarSlider-hoverBackground", &border),
        ("errorForeground", &err), ("editorError-foreground", &err), ("editorWarning-foreground", &warn),
        ("badge-background", &accent), ("badge-foreground", &bg), ("checkbox-background", &el), ("checkbox-border", &border),
        ("tab-activeBackground", &bg), ("tab-inactiveBackground", &panel), ("titleBar-activeBackground", &panel),
        ("editorGroupHeader-tabsBackground", &panel), ("progressBar-background", &accent), ("textCodeBlock-background", &el),
    ];
    let mut css = String::from(":root{");
    for (k, v) in vars {
        css.push_str(&format!("--vscode-{k}:{v};"));
    }
    let font = "system-ui, -apple-system, 'Segoe UI', Ubuntu, sans-serif";
    css.push_str(&format!("--vscode-font-family:{font};--vscode-font-size:13px;--vscode-font-weight:normal;--vscode-editor-font-family:'{}', monospace;--vscode-editor-font-size:13px;}}", ui.get_code_font()));
    css.push_str("html,body{background:var(--vscode-editor-background);color:var(--vscode-foreground);font-family:var(--vscode-font-family);font-size:var(--vscode-font-size);margin:0;}body{padding:0 20px;}a{color:var(--vscode-textLink-foreground);}");
    (css, t.get_light())
}

/// init: estado guardado (JSON) con el que se recrea una vista liberada.
fn init_script(css: &str, light: bool, init: Option<&str>) -> String {
    let kind = if light { "vscode-light" } else { "vscode-dark" };
    let css = serde_json::to_string(css).unwrap_or_default();
    let init = serde_json::to_string(&init).unwrap_or_else(|_| "null".into());
    format!(
        r#"(function(){{
  // Estado: el de esta misma página si se recargó; si no, el que guardó Rust al liberarla.
  let state=null; const init={init};
  try{{const s=sessionStorage.getItem('__vscodeState');if(s!==null)state=JSON.parse(s);else if(init!==null){{state=JSON.parse(init);sessionStorage.setItem('__vscodeState',init)}}}}catch(e){{}}
  const send=(o)=>window.ipc.postMessage(JSON.stringify(o));
  // setState también va a Rust (agrupado, 150 ms) para poder recrear la página si se libera.
  let stT=0;
  // ArrayBuffers como VS Code: referencias {{$$vscode_array_buffer_reference$$,index,view}} y los bytes aparte (base64).
  const TYPES=[null,Int8Array,Uint8Array,Uint8ClampedArray,Int16Array,Uint16Array,Int32Array,Uint32Array,Float32Array,Float64Array,typeof BigInt64Array!=='undefined'?BigInt64Array:null,typeof BigUint64Array!=='undefined'?BigUint64Array:null];
  const b64e=(u8)=>{{let s='';for(let i=0;i<u8.length;i+=0x8000)s+=String.fromCharCode.apply(null,u8.subarray(i,i+0x8000));return btoa(s)}};
  const b64d=(s)=>{{const bin=atob(s||'');const u=new Uint8Array(bin.length);for(let i=0;i<bin.length;i++)u[i]=bin.charCodeAt(i);return u.buffer}};
  const ser=(m)=>{{const bufs=[];const add=(ab)=>{{let i=bufs.indexOf(ab);if(i<0){{i=bufs.length;bufs.push(ab)}};return i}};
    const json=JSON.stringify(m,(k,v)=>{{
      if(v instanceof ArrayBuffer) return {{$$vscode_array_buffer_reference$$:true,index:add(v)}};
      if(ArrayBuffer.isView(v)){{const t=TYPES.indexOf(v.constructor);if(t>0) return {{$$vscode_array_buffer_reference$$:true,index:add(v.buffer),view:{{type:t,byteOffset:v.byteOffset,byteLength:v.byteLength}}}}}}
      return v}});
    return {{json:json===undefined?'null':json,b:bufs.map(ab=>b64e(new Uint8Array(ab)))}}}};
  const de=(json,b)=>{{const bufs=(b||[]).map(b64d);
    return JSON.parse(json,(k,v)=>{{
      if(v&&typeof v==='object'&&v.$$vscode_array_buffer_reference$$){{const ab=bufs[v.index];
        if(v.view&&TYPES[v.view.type]){{const T=TYPES[v.view.type];return new T(ab,v.view.byteOffset,v.view.byteLength/T.BYTES_PER_ELEMENT)}}
        return ab}}
      return v}})}};
  const api=Object.freeze({{
    postMessage:(m)=>{{const s=ser(m);send({{t:'msg',m:s.json,b:s.b}})}},
    getState:()=>state,
    setState:(s)=>{{state=s;let j='null';try{{j=JSON.stringify(s);if(j===undefined)j='null'}}catch(e){{}};try{{sessionStorage.setItem('__vscodeState',j)}}catch(e){{}};clearTimeout(stT);stT=setTimeout(()=>send({{t:'state',s:j}}),150);return s}}
  }});
  let got=false;
  window.acquireVsCodeApi=()=>{{ if(got) throw new Error('An instance of the VS Code API has already been acquired'); got=true; return api; }};
  window.__colabideRecv=(json,b)=>window.dispatchEvent(new MessageEvent('message',{{data:de(json,b)}}));
  // Enlaces que pulsa la persona: fuera, en el navegador (la vista no navega a otros sitios).
  // «command:id?args»: sólo si lo pulsó la persona (no un click() del script); el IDE comprueba
  // además que la vista tenga enableCommandUris.
  document.addEventListener('click',(e)=>{{const a=e.target&&e.target.closest?e.target.closest('a[href]'):null;if(!a)return;const h=a.href||'';
    let u=null;try{{u=new URL(h)}}catch(_){{}};if(!u)return;
    if(u.protocol==='command:'){{e.preventDefault();e.stopPropagation();if(e.isTrusted)send({{t:'cmd',href:h}});return}}
    const local=(u.protocol==='http:'||u.protocol==='https:')&&['127.0.0.1','localhost','[::1]'].includes(u.hostname);
    if(['http:','https:','mailto:'].includes(u.protocol)&&!local){{e.preventDefault();e.stopPropagation();send({{t:'link',href:h}})}}}},true);
  const ready=()=>send({{t:'ready'}});
  if(document.readyState!=='loading') setTimeout(ready,0); else document.addEventListener('DOMContentLoaded',ready);
  const apply=()=>{{
    const b=document.body; if(!b) return;
    b.classList.add('{kind}'); b.setAttribute('data-vscode-theme-kind','{kind}');
    // Variables del tema en el propio <html> (CSSOM: una CSP estricta no lo bloquea, como en VS Code);
    // el <style> lleva el resto de reglas y puede que la CSP de la página lo rechace.
    {{const c={css};const a=c.indexOf('{{'),b=c.indexOf('}}');if(a>=0&&b>a)c.slice(a+1,b).split(';').forEach(d=>{{const k=d.indexOf(':');if(k>0&&d.trim().startsWith('--'))document.documentElement.style.setProperty(d.slice(0,k).trim(),d.slice(k+1).trim())}})}}
    if(!document.getElementById('__colabide_theme')){{const s=document.createElement('style');s.id='__colabide_theme';s.textContent={css};document.head.prepend(s);}}
  }};
  document.addEventListener('DOMContentLoaded',apply); apply();
}})();"#
    )
}

fn ensure_gtk() -> bool {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        if st.gtk_ok.is_none() {
            st.gtk_ok = Some(gtk::init().is_ok());
        }
        st.gtk_ok == Some(true)
    })
}

fn start_pump() {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        if st.timer.is_some() {
            return;
        }
        let t = slint::Timer::default();
        t.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(16), || {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            // Sin vistas: se sigue bombeando un rato antes de parar (ver stop_pump_if_idle).
            ST.with(|st| {
                let mut st = st.borrow_mut();
                if pump_done(st.views.is_empty(), st.idle_since, Instant::now()) {
                    st.timer = None;
                    st.idle_since = None;
                }
            });
        });
        st.timer = Some(t);
        st.idle_since = None;
    });
}

/// Margen de bombeo de GTK tras soltar la última vista.
const PUMP_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);

/// ¿Se puede parar ya el bombeo de GTK? Sólo sin vistas y pasado PUMP_GRACE desde que se quedó sin
/// ellas: al soltar una vista, GTK aún tiene que procesar la destrucción de su ventana hija; si se
/// deja de bombear antes, esa ventana se queda encima del IDE comiéndose el ratón y el teclado.
fn pump_done(empty: bool, idle_since: Option<Instant>, now: Instant) -> bool {
    empty && idle_since.is_some_and(|t| now.duration_since(t) >= PUMP_GRACE)
}

fn stop_pump_if_idle() {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        if st.views.is_empty() {
            if st.idle_since.is_none() {
                st.idle_since = Some(Instant::now());
            }
        } else {
            st.idle_since = None;
        }
    });
}

/// ¿La ventana del IDE es X11 (o XWayland)? Entonces la vista va dentro.
fn embedded_possible(ui: &MainWindow) -> bool {
    use slint::winit_030::WinitWindowAccessor;
    use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    ui.window()
        .with_winit_window(|w| matches!(w.window_handle().map(|h| h.as_raw()), Ok(RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_))))
        .unwrap_or(false)
}

fn bounds(area: (f32, f32, f32, f32)) -> wry::Rect {
    wry::Rect {
        position: wry::dpi::LogicalPosition::new(area.0 as f64, area.1 as f64).into(),
        size: wry::dpi::LogicalSize::new(area.2.max(1.0) as f64, area.3.max(1.0) as f64).into(),
    }
}

fn open_external(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:")) || url.len() > 8192 {
        return;
    }
    // Una página no puede lanzar el navegador en bucle: como mucho una vez por segundo.
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1)) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    if let Ok(mut c) = std::process::Command::new("xdg-open").arg(url).spawn() {
        std::thread::spawn(move || c.wait()); // sin procesos zombi
    }
}

/// http(s) a esta máquina (127.0.0.1, localhost, [::1]).
fn loopback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")) else { return false };
    let host = if rest.starts_with('[') { rest.split(']').next().map(|h| format!("{h}]")).unwrap_or_default() } else { rest.split(|c| c == ':' || c == '/' || c == '?' || c == '#').next().unwrap_or_default().to_string() };
    matches!(host.to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

fn nav_allowed(url: &str) -> bool {
    url.starts_with(&format!("{SCHEME}:")) || url.starts_with("about:") || url.starts_with("data:") || url.starts_with("blob:") || loopback(url)
}

fn build(ui: &MainWindow, rpc: &Rpc, handle: &str, shared: Arc<Mutex<Shared>>, side: bool) -> Result<(WebView, Option<gtk::Window>), String> {
    let (css, light) = theme_css(ui);
    let init = shared.lock().unwrap().state.clone();
    let sh = shared.clone();
    let sh2 = shared.clone();
    let (r, h) = (rpc.clone(), handle.to_string());
    let builder = WebViewBuilder::new()
        .with_custom_protocol(SCHEME.into(), move |_id, req| serve(&sh, &req))
        .with_initialization_script_for_main_only(page_script(&css, light, init.as_deref()), true)
        .with_ipc_handler(move |req: Request<String>| {
            // Sólo nuestra página habla con la extensión (no una web a la que se hubiera ido).
            if req.uri().scheme_str() != Some(SCHEME) {
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(req.body()) else { return };
            match v["t"].as_str() {
                Some("link") => open_external(v["href"].as_str().unwrap_or_default()),
                Some("msg") => {
                    let m = v["m"].as_str().unwrap_or("null");
                    r.call("vscode.webview_msg", json!({ "handle": h, "message": m, "buffers": v["b"] }));
                }
                Some("ready") => {
                    // Fuera del manejador: evaluar scripts desde aquí reentraría en WebKit.
                    let h = h.clone();
                    slint::Timer::single_shot(std::time::Duration::from_millis(0), move || flush(&h));
                }
                // setState: se guarda para recrear la página si se libera al ocultarse.
                Some("state") => {
                    if let Some(s) = v["s"].as_str().filter(|s| s.len() <= MAX_STATE) {
                        sh2.lock().unwrap().state = Some(s.to_string());
                    }
                }
                Some("cmd") => command_link(&r, &h, v["href"].as_str().unwrap_or_default()),
                _ => {}
            }
        })
        // Navegaciones (también las de los iframes): nuestros recursos y http local (Live Preview);
        // lo demás se bloquea sin abrir nada: los enlaces pulsados ya salen por el script.
        .with_navigation_handler(|url| nav_allowed(&url))
        .with_new_window_req_handler(|url, _| {
            open_external(&url);
            wry::NewWindowResponse::Deny
        })
        .with_devtools(cfg!(feature = "pruebas"))
        .with_url(format!("{SCHEME}://res{INDEX}"));
    if embedded_possible(ui) {
        use slint::winit_030::WinitWindowAccessor;
        let area = ST.with(|st| {
            let st = st.borrow();
            if side { st.side_area } else { st.area }
        });
        let b = builder.with_bounds(bounds(area));
        let res = ui.window().with_winit_window(|w| b.build_as_child(w).map_err(|e| e.to_string()));
        return res.unwrap_or_else(|| Err("sin ventana".into())).map(|w| (w, None));
    }
    use gtk::prelude::*;
    use wry::WebViewBuilderExtUnix;
    let win = gtk::Window::new(gtk::WindowType::Toplevel);
    win.set_default_size(1000, 720);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    win.add(&vbox);
    let web = builder.build_gtk(&vbox).map_err(|e| e.to_string())?;
    let (r, h) = (rpc.clone(), handle.to_string());
    let w = ui.as_weak();
    win.connect_delete_event(move |_, _| {
        let h = h.clone();
        if let Some(ui) = w.upgrade() {
            closed_by_user(&ui, &r, &h);
        }
        gtk::glib::Propagation::Proceed
    });
    win.show_all();
    Ok((web, Some(win)))
}

fn refresh_ui(ui: &MainWindow) {
    let folder = ui.get_project_folder().to_string();
    let (tabs, active, embedded, label) = ST.with(|st| {
        let st = st.borrow();
        // Las pestañas son las del centro; las vistas laterales van en su panel.
        let tabs: Vec<WebviewTab> = st
            .views
            .iter()
            .filter(|(_, v)| !is_side(&v.where_))
            .map(|(h, v)| WebviewTab {
                handle: h.as_str().into(),
                title: v.title.as_str().into(),
                separate: v.window.is_some(),
                rel: v.rel.as_str().into(),
                binary: is_binary_rel(&folder, &v.rel),
            })
            .collect();
        let emb = st.views.iter().find(|(h, _)| *h == st.active).map(|(_, v)| v.window.is_none()).unwrap_or(false);
        let label = st.views.iter().find(|(h, _)| *h == st.active).map(|(_, v)| active_label(&v.rel, &v.title)).unwrap_or_default();
        (tabs, st.active.clone(), emb, label)
    });
    ui.set_webview_tabs(ModelRc::new(VecModel::from(tabs)));
    ui.set_webview_active(active.into());
    ui.set_webview_active_label(label.into());
    ui.set_webview_embedded(embedded);
    refresh_side(ui);
    apply_visibility();
}

/// Sólo se ve la vista activa de cada área, y sólo si su área se muestra (si no, taparía la UI).
/// Las ocultas sin retainContextWhenHidden se liberan pasado FREE_AFTER; las liberadas que vuelven
/// a verse se recrean.
fn apply_visibility() {
    let now = Instant::now();
    let (rebuild, reap) = ST.with(|st| {
        let mut st = st.borrow_mut();
        let st = &mut *st;
        let (center, side) = ((st.active.clone(), st.shown), (st.side_active.clone(), st.side_shown));
        let (area, side_area) = (st.area, st.side_area);
        let mut rebuild = Vec::new();
        let mut waiting = false;
        for (h, v) in st.views.iter_mut() {
            if v.window.is_some() {
                continue;
            }
            let show = visible_now(&v.where_, h, (&center.0, center.1), (&side.0, side.1));
            match &v.web {
                Some(web) => {
                    let _ = web.set_visible(show);
                    if show {
                        let _ = web.set_bounds(bounds(if is_side(&v.where_) { side_area } else { area }));
                    }
                }
                None if show => rebuild.push(h.clone()),
                None => {}
            }
            if show {
                v.hidden_since = None;
            } else if v.hidden_since.is_none() {
                v.hidden_since = Some(now);
            }
            waiting |= !show && !v.retain && v.web.is_some();
        }
        let reap = waiting && !st.reap_pending;
        st.reap_pending |= reap;
        (rebuild, reap)
    });
    if !rebuild.is_empty() {
        // Fuera de la llamada de Slint que nos trajo aquí (crear WebKit dentro sería reentrar).
        slint::Timer::single_shot(Duration::ZERO, move || rebuild_views(rebuild));
    }
    if reap {
        slint::Timer::single_shot(FREE_AFTER + Duration::from_millis(200), reap_hidden);
    }
}

/// Destruye las páginas ocultas (sin retainContextWhenHidden) desde hace FREE_AFTER; su HTML y su
/// estado se quedan para recrearlas al volver a mostrarse. Los mensajes que lleguen mientras tanto
/// se descartan (como en VS Code): la extensión recibe el aviso de visibilidad.
fn reap_hidden() {
    let now = Instant::now();
    let (freed, next, ctx) = ST.with(|st| {
        let mut st = st.borrow_mut();
        st.reap_pending = false;
        let mut freed = Vec::new();
        let mut next: Option<Duration> = None;
        for (h, v) in st.views.iter_mut() {
            if v.web.is_none() {
                continue;
            }
            let hidden_for = v.hidden_since.map(|t| now.saturating_duration_since(t));
            if should_free(v.retain, v.window.is_some(), hidden_for) {
                if let Some(w) = v.web.take() {
                    freed.push((h.clone(), w));
                }
                v.ready = false;
                v.queue.clear();
            } else if let (false, None, Some(d)) = (v.retain, &v.window, hidden_for) {
                let left = FREE_AFTER.saturating_sub(d);
                next = Some(next.map_or(left, |n| n.min(left)));
            }
        }
        st.reap_pending = next.is_some();
        (freed, next, st.ctx.clone())
    });
    // Fuera del préstamo: soltar WebKit puede atender eventos de GTK.
    for (h, w) in freed {
        drop(w);
        if let Some((_, rpc)) = &ctx {
            rpc.call("vscode.webview_visible", json!({ "handle": h, "visible": false }));
        }
    }
    if let Some(d) = next {
        slint::Timer::single_shot(d + Duration::from_millis(200), reap_hidden);
    }
}

/// Recrea las vistas liberadas que vuelven a verse (mismo HTML, estado inicial = el guardado).
fn rebuild_views(handles: Vec<String>) {
    let Some((w, rpc)) = ST.with(|st| st.borrow().ctx.clone()) else { return };
    let Some(ui) = w.upgrade() else { return };
    for h in handles {
        let found = ST.with(|st| st.borrow().views.iter().find(|(x, v)| *x == h && v.web.is_none() && v.window.is_none()).map(|(_, v)| (v.shared.clone(), is_side(&v.where_))));
        let Some((shared, side)) = found else { continue };
        match build(&ui, &rpc, &h, shared, side) {
            Ok((web, window)) => {
                // Si la vista se cerró mientras tanto, se suelta fuera del préstamo.
                let left = ST.with(|st| match st.borrow_mut().views.iter_mut().find(|(x, _)| *x == h) {
                    Some((_, v)) => {
                        v.web = Some(web);
                        if window.is_some() {
                            v.window = window;
                        }
                        v.ready = false;
                        v.queue.clear();
                        None
                    }
                    None => Some((web, window)),
                });
                match left {
                    None => rpc.call("vscode.webview_visible", json!({ "handle": h, "visible": true })),
                    Some((web, window)) => {
                        drop(web);
                        if let Some(w) = window {
                            use gtk::prelude::*;
                            unsafe { w.destroy() };
                        }
                    }
                }
            }
            Err(e) => ui.set_status_text(format!("⚠ No pude volver a abrir la vista web: {e}").into()),
        }
    }
    apply_visibility();
}

/// Geometría del área central (coordenadas lógicas de la ventana) y si se está mostrando.
pub fn area(x: f32, y: f32, w: f32, h: f32, shown: bool) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        st.area = (x, y, w, h);
        st.shown = shown;
    });
    apply_visibility();
}

/// Lo mismo para el área lateral (panel izquierdo con la vista web de un contenedor).
pub fn side_area(x: f32, y: f32, w: f32, h: f32, shown: bool) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        st.side_area = (x, y, w, h);
        st.side_shown = shown;
    });
    apply_visibility();
}

/// Texto del panel lateral cuando no hay página encima (cargando, error, ventana propia…).
fn side_msg(st: &State) -> String {
    if st.side_want.is_empty() {
        return "Elige una vista en la barra de la izquierda.".into();
    }
    match st.views.iter().find(|(h, _)| *h == st.side_active) {
        Some((_, v)) if v.window.is_some() => "Esta vista web está abierta en su propia ventana.".into(),
        Some(_) => String::new(),
        None if st.pending.contains(&st.side_want) => "Cargando la vista de la extensión…".into(),
        None if !st.side_err.is_empty() => format!("⚠ {}", st.side_err),
        None => String::new(),
    }
}

fn refresh_side(ui: &MainWindow) {
    let (msg, want) = ST.with(|st| {
        let st = st.borrow();
        (side_msg(&st), st.side_want.clone())
    });
    ui.set_wv_side_msg(msg.into());
    ui.set_wv_side_view(want.into());
}

fn remember_ctx(ui: &MainWindow, rpc: &Rpc) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        if st.ctx.is_none() {
            st.ctx = Some((ui.as_weak(), rpc.clone()));
        }
    });
}

/// Contenedores de vistas web de las extensiones instaladas y activadas (respuesta de vscode.list).
pub fn set_containers(ui: &MainWindow, installed: &[Value]) {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let rows = ST.with(|st| {
        let mut st = st.borrow_mut();
        let st = &mut *st;
        let (mut list, mut rows) = (Vec::new(), Vec::new());
        for e in installed.iter().filter(|e| e["disabled"].as_bool() != Some(true)) {
            let views: Vec<&Value> = e["web_views"].as_array().into_iter().flatten().collect();
            for c in e["view_containers"].as_array().into_iter().flatten() {
                let id = s(c, "id");
                let vs: Vec<(String, String)> = views.iter().filter(|v| v["container"].as_str() == Some(id.as_str())).map(|v| (s(v, "id"), s(v, "name"))).filter(|(vt, _)| !vt.is_empty()).collect();
                if id.is_empty() || vs.is_empty() {
                    continue;
                }
                let title = if s(c, "title").is_empty() { s(e, "name") } else { s(c, "title") };
                let path = s(c, "icon");
                let icon = if path.is_empty() { None } else { st.icons.entry(path.clone()).or_insert_with(|| slint::Image::load_from_path(Path::new(&path)).ok()).clone() };
                rows.push(WvContainer {
                    key: format!("{}/{id}", s(e, "id")).into(),
                    title: title.as_str().into(),
                    has_icon: icon.is_some(),
                    icon: icon.unwrap_or_default(),
                    mono: c["mono"].as_bool() == Some(true),
                    letter: title.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
                });
                list.push(Container { key: format!("{}/{id}", s(e, "id")), title, views: vs });
            }
        }
        st.containers = list;
        rows
    });
    ui.set_wv_containers(ModelRc::new(VecModel::from(rows)));
}

/// Botón de un contenedor en la barra de actividad: el panel izquierdo muestra su vista web (la
/// que ya se veía de ese contenedor, o la primera).
pub fn side_open(ui: &MainWindow, rpc: &Rpc, key: &str) {
    let Some(c) = ST.with(|st| st.borrow().containers.iter().find(|c| c.key == key).cloned()) else { return };
    let Some(first) = c.views.first().map(|(vt, _)| vt.clone()) else { return };
    ST.with(|st| st.borrow_mut().side_key = key.to_string());
    ui.set_show_left(true);
    ui.set_left_view("wv".into());
    ui.set_wv_side_key(key.into());
    ui.set_wv_side_title(c.title.to_uppercase().into());
    let tabs: Vec<WvSideView> = c.views.iter().map(|(vt, n)| WvSideView { view_type: vt.as_str().into(), name: n.as_str().into() }).collect();
    ui.set_wv_side_views(ModelRc::new(VecModel::from(tabs)));
    let want = ST.with(|st| {
        let st = st.borrow();
        if c.views.iter().any(|(vt, _)| *vt == st.side_want) { st.side_want.clone() } else { first }
    });
    side_pick(ui, rpc, &want);
}

/// Elige la vista web del lateral (si el contenedor tiene varias). Si aún no existe, se le pide a
/// la extensión (vscode.resolve_view); llega como un «open» con where = "view".
pub fn side_pick(ui: &MainWindow, rpc: &Rpc, view_type: &str) {
    remember_ctx(ui, rpc);
    let (ask, name, win) = ST.with(|st| {
        let mut st = st.borrow_mut();
        st.side_want = view_type.to_string();
        st.side_err.clear();
        let name = st.containers.iter().flat_map(|c| c.views.iter()).find(|(vt, _)| vt == view_type).map(|(_, n)| n.clone()).unwrap_or_default();
        let have = st.views.iter().find(|(_, v)| is_side(&v.where_) && v.view_type == view_type).map(|(h, v)| (h.clone(), v.window.clone()));
        let ask = have.is_none() && !st.pending.iter().any(|p| p == view_type);
        if ask {
            st.pending.push(view_type.to_string());
        }
        let (h, win) = have.unzip();
        st.side_active = h.unwrap_or_default();
        (ask, name, win.flatten())
    });
    if ask {
        rpc.call("vscode.resolve_view", json!({ "view_type": view_type, "title": name }));
    }
    if let Some(w) = win {
        use gtk::prelude::*;
        w.present();
    }
    refresh_ui(ui);
}

/// La extensión no pudo dar la vista lateral (vscode.resolve_view falló).
pub fn side_error(ui: &MainWindow, msg: &str) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        st.pending.clear();
        st.side_err = msg.to_string();
    });
    refresh_side(ui);
}

/// Para el estado de pruebas: qué muestra el panel lateral.
pub fn side_info() -> String {
    ST.with(|st| {
        let st = st.borrow();
        format!("contenedor={} vista={} activa={} mostrada={} area={:?} pendientes={:?} msg={}", st.side_key, st.side_want, st.side_active, st.side_shown, st.side_area, st.pending, side_msg(&st))
    })
}

/// Enlace «command:» pulsado por la persona: el Go lo ejecuta sólo si la vista lo permite.
pub fn command_link(rpc: &Rpc, handle: &str, href: &str) {
    if command_href_ok(href) {
        rpc.call("vscode.webview_command", json!({ "handle": handle, "href": href }));
    }
}

/// Pruebas: abre el panel lateral de un contenedor por su clave o su título.
#[cfg(feature = "pruebas")]
pub fn side_open_test(ui: &MainWindow, rpc: &Rpc, what: &str) {
    let key = ST.with(|st| st.borrow().containers.iter().find(|c| c.key == what || c.title.eq_ignore_ascii_case(what)).map(|c| c.key.clone()));
    if let Some(k) = key {
        side_open(ui, rpc, &k);
    }
}

/// Pruebas: libera ya las vistas ocultas que se liberarían (sin esperar FREE_AFTER).
#[cfg(feature = "pruebas")]
pub fn free_hidden_now() {
    ST.with(|st| {
        for (_, v) in st.borrow_mut().views.iter_mut() {
            if let Some(t) = v.hidden_since {
                v.hidden_since = Some(t.checked_sub(FREE_AFTER).unwrap_or(t));
            }
        }
    });
    reap_hidden();
}

/// `rel` es el archivo `path` o está dentro de la carpeta `path`.
fn under(rel: &str, path: &str) -> bool {
    rel == path || rel.strip_prefix(path).is_some_and(|r| r.starts_with('/'))
}

/// Se renombró o borró `path`: sus editores propios (SQLite, imágenes de extensiones…) se
/// cierran, como sus pestañas de texto. Devuelve sus archivos (para reabrirlos con el nombre
/// nuevo) y si alguno estaba delante.
pub fn path_gone(ui: &MainWindow, rpc: &Rpc, path: &str) -> (Vec<String>, bool) {
    let hit: Vec<(String, String)> =
        ST.with(|st| st.borrow().views.iter().filter(|(_, v)| !v.rel.is_empty() && under(&v.rel, path)).map(|(h, v)| (h.clone(), v.rel.clone())).collect());
    let front = ST.with(|st| hit.iter().any(|(h, _)| *h == st.borrow().active));
    for (h, _) in &hit {
        closed_by_user(ui, rpc, h);
    }
    (hit.into_iter().map(|(_, r)| r).collect(), front)
}

fn closed_by_user(ui: &MainWindow, rpc: &Rpc, handle: &str) {
    rpc.call("vscode.webview_closed", json!({ "handle": handle }));
    remove(ui, handle);
}

fn remove(ui: &MainWindow, handle: &str) {
    let gone = ST.with(|st| {
        let mut st = st.borrow_mut();
        let i = st.views.iter().position(|(h, _)| h == handle)?;
        let (_, v) = st.views.remove(i);
        if st.active == handle {
            st.active = st.views.iter().rev().find(|(_, v)| !is_side(&v.where_)).map(|(h, _)| h.clone()).unwrap_or_default();
        }
        if st.side_active == handle {
            st.side_active.clear();
        }
        Some(v)
    });
    if let Some(v) = gone {
        // Oculta antes de soltarla: así deja de tapar el IDE aunque GTK tarde en destruirla.
        if let Some(web) = &v.web {
            let _ = web.set_visible(false);
        }
        if let Some(w) = &v.window {
            use gtk::prelude::*;
            unsafe { w.destroy() };
        }
        drop(v);
    }
    stop_pump_if_idle();
    refresh_ui(ui);
}

/// Acciones de la UI: activar una pestaña, cerrarla, traer su ventana al frente.
pub fn action(ui: &MainWindow, rpc: &Rpc, what: &str, handle: &str) {
    match what {
        "activate" => {
            let side = ST.with(|st| st.borrow().views.iter().any(|(h, v)| h == handle && is_side(&v.where_)));
            if side {
                // Vista lateral: se ve en su panel (el del contenedor que se esté mostrando).
                ST.with(|st| st.borrow_mut().side_active = handle.to_string());
            } else {
                // Delante, como una pestaña más: las vistas del centro se cierran y el editor queda detrás.
                crate::front_view(ui, "");
                ST.with(|st| st.borrow_mut().active = handle.to_string());
            }
            let win = ST.with(|st| st.borrow().views.iter().find(|(h, _)| h == handle).and_then(|(_, v)| v.window.clone()));
            if let Some(w) = win {
                use gtk::prelude::*;
                w.present();
            }
            refresh_ui(ui);
        }
        "close" => closed_by_user(ui, rpc, handle),
        // «Texto»: se cierra el editor de la extensión y el mismo archivo se abre en el editor normal.
        // Antes se mira si es texto: un binario (p. ej. una base SQLite) no se abre, y el visor sólo
        // se cierra cuando el texto ya se ve (text_opened); si no se puede abrir, sigue abierto.
        "text" => {
            let rel = ST.with(|st| st.borrow().views.iter().find(|(h, _)| h == handle).map(|(_, v)| v.rel.clone()));
            if let Some(rel) = rel.filter(|r| !r.is_empty()) {
                if is_binary_rel(&ui.get_project_folder(), &rel) {
                    ui.set_status_text(format!("«{}» es un archivo binario: no se puede abrir como texto", crate::tree::name_of(&rel)).into());
                    return;
                }
                TEXT_PENDING.with(|p| *p.borrow_mut() = Some((rel.clone(), handle.to_string())));
                crate::open_file_text(ui, rpc, &rel);
            }
        }
        _ => {}
    }
}

thread_local! {
    /// «Texto» pulsado en un editor propio: (archivo, vista) a cerrar cuando el texto ya se vea.
    static TEXT_PENDING: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

/// El archivo ya está abierto como texto: se cierra el editor propio desde el que se pidió.
pub fn text_opened(ui: &MainWindow, rpc: &Rpc, path: &str) {
    let Some((_, handle)) = TEXT_PENDING.with(|p| p.borrow_mut().take_if(|(rel, _)| *rel == path)) else { return };
    if ST.with(|st| st.borrow().views.iter().any(|(h, _)| *h == handle)) {
        closed_by_user(ui, rpc, &handle);
    }
}

/// No se pudo abrir como texto: el visor se queda como estaba.
pub fn text_failed(path: &str) {
    TEXT_PENDING.with(|p| {
        let _ = p.borrow_mut().take_if(|(rel, _)| *rel == path);
    });
}

/// Lo que dice la cabecera del editor con una pestaña web delante: su archivo, o su título si no
/// es el editor de un archivo.
fn active_label(rel: &str, title: &str) -> String {
    if rel.is_empty() { title.to_string() } else { rel.to_string() }
}

/// ¿Parece binario? Un byte 0 o UTF-8 roto (salvo un carácter cortado justo al final del trozo).
fn looks_binary(bytes: &[u8]) -> bool {
    if bytes.contains(&0) {
        return true;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => false,
        Err(e) => e.error_len().is_some(),
    }
}

/// Mira los primeros 8 KB del archivo del proyecto. Sin carpeta (invitado) o sin poder leerlo:
/// no se sabe, y se intenta abrir como texto (si no se puede, el visor sigue abierto).
fn is_binary_rel(folder: &str, rel: &str) -> bool {
    use std::io::Read;
    if folder.is_empty() || rel.is_empty() {
        return false;
    }
    let Ok(f) = std::fs::File::open(Path::new(folder).join(rel)) else { return false };
    let mut buf = Vec::with_capacity(8192);
    if f.take(8192).read_to_end(&mut buf).is_err() {
        return false;
    }
    looks_binary(&buf)
}

/// Eventos del puente (vscode_webview): open | html | title | post | close.
pub fn on_event(ui: &MainWindow, rpc: &Rpc, p: &Value) {
    let s = |k: &str| p[k].as_str().unwrap_or_default().to_string();
    let handle = s("handle");
    #[cfg(feature = "pruebas")]
    if let Ok(mut e) = EVENTS.lock() {
        if e.len() < 200 {
            e.push(format!("{} {} html={} msg={}", s("kind"), handle, s("html").len(), s("message").len()));
        }
    }
    match p["kind"].as_str().unwrap_or_default() {
        "open" => {
            if !ensure_gtk() {
                ui.set_status_text("⚠ No pude iniciar WebKitGTK: las vistas web de las extensiones no se pueden mostrar.".into());
                if is_side(&s("where")) {
                    side_error(ui, "No pude iniciar WebKitGTK.");
                }
                rpc.call("vscode.webview_closed", json!({ "handle": handle }));
                return;
            }
            let roots: Vec<PathBuf> = p["roots"].as_array().into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from).collect();
            let shared = Arc::new(Mutex::new(Shared { roots, html: String::new(), state: None }));
            let (where_, view_type) = (s("where"), s("view_type"));
            let side = is_side(&where_);
            remember_ctx(ui, rpc);
            match build(ui, rpc, &handle, shared.clone(), side) {
                Ok((web, window)) => {
                    let title = if s("title").is_empty() { s("view_type") } else { s("title") };
                    if let Some(w) = &window {
                        use gtk::prelude::*;
                        w.set_title(&format!("{title} — ColabIDE"));
                    }
                    let retain = p["retain"].as_bool() == Some(true);
                    ST.with(|st| {
                        let mut st = st.borrow_mut();
                        st.pending.retain(|v| *v != view_type);
                        if side {
                            // Se pone en el lateral si es la que se pidió ver (si no, queda oculta).
                            if st.side_want == view_type {
                                st.side_active = handle.clone();
                            }
                        } else {
                            st.active = handle.clone();
                        }
                        let v = View { title, where_, view_type, shared, web: Some(web), window, rel: s("rel"), retain, hidden_since: None, ready: false, queue: Vec::new() };
                        st.views.push((handle.clone(), v));
                    });
                    start_pump();
                    if !side {
                        crate::front_view(ui, "");
                    }
                    ui.set_status_text("".into()); // quita el «Abriendo…»
                    refresh_ui(ui);
                }
                Err(e) => {
                    ST.with(|st| st.borrow_mut().pending.retain(|v| *v != view_type));
                    if side {
                        side_error(ui, &e);
                    }
                    ui.set_status_text(format!("⚠ No pude abrir la vista web: {e}").into());
                    rpc.call("vscode.webview_closed", json!({ "handle": handle }));
                }
            }
        }
        "html" => ST.with(|st| {
            if let Some((_, v)) = st.borrow_mut().views.iter_mut().find(|(h, _)| *h == handle) {
                v.shared.lock().unwrap().html = rewrite_html(&s("html"));
                // Liberada: el HTML nuevo se carga cuando se recree.
                let Some(web) = &v.web else { return };
                v.ready = false; // la página se recarga: lo que llegue espera a que avise
                // URL nueva cada vez: si la carga anterior sigue en curso, WebKit ignora una igual.
                let n = NEXT_LOAD.with(|c| {
                    c.set(c.get() + 1);
                    c.get()
                });
                let _r = web.load_url(&format!("{SCHEME}://res{INDEX}?v={n}"));
                #[cfg(feature = "pruebas")]
                if let Ok(mut e) = EVENTS.lock() {
                    e.push(format!("load_url v={n}: {:?} ahora={:?}", _r.as_ref().err(), web.url().ok()));
                }
            }
        }),
        "title" => {
            ST.with(|st| {
                if let Some((_, v)) = st.borrow_mut().views.iter_mut().find(|(h, _)| *h == handle) {
                    v.title = s("title");
                    if let Some(w) = &v.window {
                        use gtk::prelude::*;
                        w.set_title(&format!("{} — ColabIDE", v.title));
                    }
                }
            });
            refresh_ui(ui);
        }
        "post" => {
            let lit = serde_json::to_string(&s("message")).unwrap_or_else(|_| "\"null\"".into());
            let bufs = serde_json::to_string(&p["buffers"]).unwrap_or_else(|_| "[]".into());
            let script = format!("window.__colabideRecv && window.__colabideRecv({lit}, {bufs})");
            ST.with(|st| {
                if let Some((_, v)) = st.borrow_mut().views.iter_mut().find(|(h, _)| *h == handle) {
                    // Liberada (oculta sin retainContextWhenHidden): el mensaje se descarta, como en VS Code.
                    match &v.web {
                        None => {}
                        Some(web) if v.ready => {
                            let _ = web.evaluate_script(&script);
                        }
                        Some(_) if v.queue.len() < 1000 => v.queue.push(script),
                        Some(_) => {}
                    }
                }
            });
        }
        "close" => remove(ui, &handle),
        // Se volvió a abrir el mismo archivo: se trae delante la vista que ya había.
        "reveal" => {
            ui.set_status_text("".into());
            action(ui, rpc, "activate", &handle);
        }
        _ => {}
    }
}

/// Script de arranque de cada página; en pruebas, además apunta los errores de JS para la sonda.
fn page_script(css: &str, light: bool, init: Option<&str>) -> String {
    #[allow(unused_mut)]
    let mut js = init_script(css, light, init);
    #[cfg(feature = "pruebas")]
    js.push_str(
        r#";(()=>{const E=window.__colabideErrs=[];const p=(s)=>{if(E.length<50)E.push(String(s).slice(0,300))};
addEventListener('error',e=>p((e.message||'error')+' @'+(e.filename||'')+':'+(e.lineno||0)),true);
addEventListener('securitypolicyviolation',e=>p('CSP '+e.violatedDirective+' bloquea '+e.blockedURI+' @'+(e.sourceFile||'')+':'+(e.lineNumber||0)),true);
addEventListener('unhandledrejection',e=>p('promesa: '+(e.reason&&e.reason.stack||e.reason)));
const ce=console.error;console.error=(...a)=>{p('console: '+a.join(' '));ce.apply(console,a)};
const S=window.__colabideStats={in:0,out:0,lastIn:'',lastOut:''};
const r=window.__colabideRecv;if(r)window.__colabideRecv=(j,b)=>{S.in++;S.lastIn=String(j).slice(0,160)+(b&&b.length?' +'+b.length+' buf':'');return r(j,b)};
const aq=window.acquireVsCodeApi;if(aq){let api=null;try{window.acquireVsCodeApi=()=>{if(api)return api;const a=aq();api={postMessage:(m)=>{S.out++;try{S.lastOut=JSON.stringify(m).slice(0,160)}catch(e){S.lastOut='?'};return a.postMessage(m)},getState:()=>a.getState(),setState:(s)=>a.setState(s)};return api}}catch(e){p('no pude envolver acquireVsCodeApi: '+e)}}})();"#,
    );
    js
}

/// Sonda de pruebas: qué hay en cada vista (texto, tablas, errores), sin capturar imágenes.
#[cfg(feature = "pruebas")]
static PROBE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(feature = "pruebas")]
pub fn probe() {
    const JS: &str = r#"(()=>{const d=document;return JSON.stringify({html:(()=>{const c=d.documentElement.cloneNode(true);const t=c.querySelector('#__colabide_theme');if(t)t.remove();return c.outerHTML})().replace(/\s+/g,' ').slice(0,1800),href:location.href,vbg:getComputedStyle(d.documentElement).getPropertyValue('--vscode-editor-background'),scripts:[...d.scripts].map(s=>(s.type||'js')+'|'+(s.src||'inline').split('/').pop()+'|'+s.textContent.length+'|'+(s.nonce?'nonce':'')),body:d.body?d.body.outerHTML.replace(/\s+/g,' ').slice(0,600):'',ready:d.readyState,title:d.title,text:(d.body?d.body.innerText:'').replace(/s+/g,' ').slice(0,500),tables:d.querySelectorAll('table,[role=grid],[role=table],[role=treegrid]').length,canvas:d.querySelectorAll('canvas').length,iframes:d.querySelectorAll('iframe').length,nodes:d.getElementsByTagName('*').length,w:innerWidth,h:innerHeight,errs:(window.__colabideErrs||[]).slice(-8),stats:window.__colabideStats,st:(()=>{try{return (sessionStorage.getItem('__vscodeState')||'').slice(0,200)}catch(e){return '?'}})(),res:performance.getEntriesByType('resource').map(e=>e.name.split('/').pop()+':'+(e.responseStatus||'?')+':'+e.initiatorType).slice(0,25)})})()"#;
    PROBE.lock().unwrap().clear();
    ST.with(|st| {
        for (h, v) in st.borrow().views.iter() {
            let Some(web) = &v.web else { continue };
            let h = h.clone();
            let _ = web.evaluate_script_with_callback(JS, move |s| {
                PROBE.lock().unwrap().push(format!("{h} {s}"));
            });
        }
    });
}

#[cfg(feature = "pruebas")]
static EVENTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(feature = "pruebas")]
pub fn probe_result() -> Vec<String> {
    let mut v = PROBE.lock().unwrap().clone();
    v.extend(EVENTS.lock().unwrap().iter().map(|e| format!("ev: {e}")));
    v
}

/// La página avisó de que está lista: se le entregan los mensajes que esperaban.
fn flush(handle: &str) {
    ST.with(|st| {
        if let Some((_, v)) = st.borrow_mut().views.iter_mut().find(|(h, _)| h == handle) {
            let Some(web) = &v.web else { return };
            v.ready = true;
            for s in std::mem::take(&mut v.queue) {
                let _ = web.evaluate_script(&s);
            }
        }
    });
}

#[cfg(feature = "pruebas")]
pub fn handle_by_title(title: &str) -> Option<String> {
    ST.with(|st| st.borrow().views.iter().find(|(_, v)| v.title == title).map(|(h, _)| h.clone()))
}

/// Para el estado de pruebas: handle|título|dónde|ventana/dentro|lista/cargando|visible/oculta|
/// retiene/libera|viva/liberada|estado=<bytes del último setState>.
pub fn list() -> Vec<String> {
    ST.with(|st| {
        let st = st.borrow();
        st.views
            .iter()
            .map(|(h, v)| {
                let visible = v.window.is_none() && visible_now(&v.where_, h, (&st.active, st.shown), (&st.side_active, st.side_shown));
                let state = v.shared.lock().map(|s| s.state.as_ref().map_or(0, String::len)).unwrap_or(0);
                format!(
                    "{h}|{}|{}|{}|{}|{}|{}|{}|estado={state}",
                    v.title,
                    v.where_,
                    if v.window.is_some() { "ventana" } else { "dentro" },
                    if v.ready { "lista" } else { "cargando" },
                    if visible { "visible" } else { "oculta" },
                    if v.retain { "retiene" } else { "libera" },
                    if v.web.is_some() { "viva" } else { "liberada" }
                )
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texto_o_binario_en_editores_propios() {
        assert!(looks_binary(b"SQLite format 3\0\x10\x00"), "una base SQLite es binaria");
        assert!(!looks_binary("hola ñandú\n".as_bytes()));
        assert!(!looks_binary(&"añ".as_bytes()[..2]), "una ñ cortada al final del trozo no lo hace binario");
        assert!(looks_binary(&[0x66, 0xff, 0x66]), "UTF-8 roto en medio sí");
        assert!(!looks_binary(b""));
        let d = std::env::temp_dir().join(format!("colabide-wvbin-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("prueba.sqlite"), b"SQLite format 3\0rest").unwrap();
        std::fs::write(d.join("uno.txt"), "uno\ndos\n").unwrap();
        let folder = d.to_string_lossy().to_string();
        assert!(is_binary_rel(&folder, "prueba.sqlite"));
        assert!(!is_binary_rel(&folder, "uno.txt"));
        assert!(!is_binary_rel(&folder, "no-existe.bin"), "si no se puede leer, se intenta como texto");
        assert!(!is_binary_rel("", "prueba.sqlite"), "invitado: no se sabe");
        let _ = std::fs::remove_dir_all(&d);
        // La cabecera enseña el archivo de la vista web (o su título si no tiene archivo).
        assert_eq!(active_label("datos/prueba.sqlite", "prueba.sqlite"), "datos/prueba.sqlite");
        assert_eq!(active_label("", "Vista previa"), "Vista previa");
        assert!(super::under("datos/a.sqlite", "datos/a.sqlite"));
        assert!(super::under("datos/a.sqlite", "datos"), "dentro de una carpeta movida");
        assert!(!super::under("datos2/a.sqlite", "datos"));
    }

    #[test]
    fn bombeo_de_gtk_tras_cerrar_la_ultima_vista() {
        // Al soltar la última vista no se para enseguida: GTK tiene que destruir su ventana hija,
        // o se queda encima del IDE y se come el ratón y el teclado.
        let t = Instant::now();
        assert!(!pump_done(true, None, t));
        assert!(!pump_done(true, Some(t), t));
        assert!(!pump_done(true, Some(t), t + PUMP_GRACE / 2));
        assert!(pump_done(true, Some(t), t + PUMP_GRACE));
        // Con vistas abiertas nunca se para.
        assert!(!pump_done(false, Some(t), t + PUMP_GRACE * 10));
    }

    #[test]
    fn recursos_de_vistas_web() {
        // Navegación: nuestros recursos y http local sí; otros sitios (o trucos con @ y subdominios) no.
        assert!(nav_allowed("colabide-res://res/x.js") && nav_allowed("http://127.0.0.1:3000/index.html") && nav_allowed("http://localhost/") && nav_allowed("http://[::1]:8080/"));
        assert!(!nav_allowed("https://evil.com/") && !nav_allowed("http://127.0.0.1.evil.com/") && !nav_allowed("http://localhost.evil.com:3000/") && !nav_allowed("file:///etc/passwd") && !nav_allowed("javascript:alert(1)"));
        // «using» de JS moderno, que WebKitGTK no entiende, pasa a const; lo demás no se toca.
        assert_eq!(downlevel_using("onClick:async()=>{using m=await f();m?.show()}").as_deref(), Some("onClick:async()=>{const m=await f();m?.show()}"));
        assert_eq!(downlevel_using("a;await using r = g();\nusing  s=h()").as_deref(), Some("a;const r = g();\nconst  s=h()"));
        assert_eq!(downlevel_using("{\n  using t = x;").as_deref(), Some("{\n  const t = x;"));
        assert!(downlevel_using("const using=1;x.using = 2;y='using a = b';for(using q of z){}c=using=>1").is_none());
        assert!(downlevel_using("ñ;using").is_none());
        // El puente de la página habla el formato de VS Code para ArrayBuffers y avisa cuando está lista.
        let js = init_script("", false, None);
        assert!(js.contains("$$vscode_array_buffer_reference$$:true") && js.contains("t:'ready'"));
        assert!(!js.contains("{{"), "llaves sin desescapar en el script");
        assert!(js.contains("const init=null;"), "sin estado guardado la página empieza sin estado");
        let html = r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'self' https://*.vscode-cdn.net;"><script src="https://file%2B.vscode-resource.vscode-cdn.net/home/x/ext/main.js"></script>"#;
        let out = rewrite_html(html);
        assert!(out.contains(r#"src="colabide-res://res/home/x/ext/main.js""#), "{out}");
        assert!(out.contains("script-src 'self' colabide-res: https://*.vscode-cdn.net"), "{out}");
        assert_eq!(percent_decode("/home/a%20b/%C3%B1.js").as_deref(), Some("/home/a b/ñ.js"));
        let d = std::env::temp_dir().join(format!("colabide-wv-{}", std::process::id()));
        std::fs::create_dir_all(d.join("ext")).unwrap();
        std::fs::write(d.join("ext/main.js"), "1").unwrap();
        std::fs::write(d.join("secreto.txt"), "x").unwrap();
        let roots = vec![d.join("ext")];
        assert!(allowed(&d.join("ext/main.js"), &roots).is_some());
        assert!(allowed(&d.join("ext/../secreto.txt"), &roots).is_none(), "no se sale de las raíces");
        assert!(allowed(&d.join("secreto.txt"), &roots).is_none());
        assert_eq!(mime(Path::new("a.wasm")), "application/wasm");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn vistas_laterales_memoria_y_enlaces_de_comando() {
        // Cada vista en su área: las laterales (where = "view") siguen al panel izquierdo; el resto, al centro.
        assert!(visible_now("view", "h1", ("h1", true), ("h1", true)));
        assert!(!visible_now("view", "h1", ("h1", true), ("h1", false)), "panel lateral cerrado: oculta");
        assert!(!visible_now("view", "h1", ("h1", true), ("h2", true)), "otra vista en el lateral");
        assert!(visible_now("panel", "h1", ("h1", true), ("", false)) && visible_now("editor", "h1", ("h1", true), ("h1", false)));
        assert!(!visible_now("editor", "h1", ("h1", false), ("h1", true)), "el área lateral no muestra editores");
        // Liberar: sólo sin retain, dentro de la ventana y oculta desde hace FREE_AFTER.
        assert!(should_free(false, false, Some(FREE_AFTER)));
        assert!(!should_free(false, false, Some(FREE_AFTER - Duration::from_millis(1))), "oculta hace poco (paleta, diálogo)");
        assert!(!should_free(true, false, Some(FREE_AFTER * 10)), "retainContextWhenHidden");
        assert!(!should_free(false, true, Some(FREE_AFTER * 10)), "en ventana propia nunca se oculta");
        assert!(!should_free(false, false, None), "visible");
        // Recrear con el estado guardado: va como cadena JSON (escapada) y setState lo manda a Rust.
        let estado = r#"{"a":"x\"y","n":1}"#;
        let js = init_script("", true, Some(estado));
        // El estado va como literal de cadena JS bien escapado (comillas y barras incluidas).
        assert!(js.contains(&format!("const init={};", serde_json::to_string(estado).unwrap())), "{js}");
        assert!(js.contains("t:'state'") && js.contains("sessionStorage.setItem('__vscodeState',init)"));
        assert!(!js.contains("{{"));
        // Enlaces command: sólo con un click de verdad (isTrusted) y el Go decide si la vista lo permite.
        assert!(js.contains("u.protocol==='command:'") && js.contains("e.isTrusted") && js.contains("t:'cmd'"));
        assert!(command_href_ok("command:ext.hola?%5B1%5D"));
        assert!(!command_href_ok("command:") && !command_href_ok("https://x/") && !command_href_ok(&format!("command:{}", "a".repeat(70_000))));
        // Mensaje del panel lateral según lo que pasa.
        let mut st = State::default();
        assert!(side_msg(&st).starts_with("Elige"));
        st.side_want = "chat.vista".into();
        st.pending.push("chat.vista".into());
        assert!(side_msg(&st).starts_with("Cargando"));
        st.pending.clear();
        st.side_err = "la extensión no registró la vista chat.vista".into();
        assert_eq!(side_msg(&st), "⚠ la extensión no registró la vista chat.vista");
    }
}
