//! Conexión por internet (Fase 7.1) con iroh: QUIC por clave pública, perforación de NAT y relay
//! de respaldo. Es sólo un túnel: dentro va el mismo HTTP sobre mTLS con la huella fijada que en
//! la LAN, así que permisos, CRDT, LSP y archivos no cambian, y el relay sólo ve datos cifrados.
//!
//! Direcciones: "ip:puerto" (LAN, igual que siempre) o "iroh:<id>" (por internet). Para hablar con
//! "iroh:<id>" se abre un reenvío local 127.0.0.1:<puerto> → stream QUIC (reqwest no cambia). Cada
//! conexión QUIC, entrante o saliente, acepta streams en los dos sentidos: el anfitrión llega al
//! invitado por la conexión que abrió éste, aunque el invitado esté detrás de un NAT.
//!
//! El endpoint sólo arranca cuando hace falta (al invitar por internet o al usar una dirección
//! iroh): en la LAN no hay tráfico nuevo. Relay: los públicos de n0 por defecto;
//! COLABIDE_RELAY=<url> usa uno propio y COLABIDE_RELAY=off ninguno (sólo directo).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OnceCell;

use crate::protocol::{CoreEvent, Emitter};

pub const ALPN: &[u8] = b"colabide/1";
pub const PREFIX: &str = "iroh:";
const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Cada cuánto se mira el camino (sólo memoria, sin tráfico) y cuánto debe variar el RTT para avisar.
const PATH_EVERY: Duration = Duration::from_secs(2);
const RTT_STEP_MS: u64 = 25;

struct Net {
    dir: PathBuf,
    emit: Emitter,
    ep: OnceCell<Endpoint>,
    conns: Mutex<HashMap<EndpointId, Connection>>,
    fwd: Mutex<HashMap<EndpointId, u16>>,
    hints: Mutex<HashMap<EndpointId, EndpointAddr>>,
    dialing: tokio::sync::Mutex<()>,
}

static NET: OnceLock<Net> = OnceLock::new();

pub fn init(data_dir: &Path, emit: Emitter) {
    let _ = NET.set(Net {
        dir: data_dir.to_path_buf(),
        emit,
        ep: OnceCell::new(),
        conns: Mutex::default(),
        fwd: Mutex::default(),
        hints: Mutex::default(),
        dialing: tokio::sync::Mutex::new(()),
    });
}

fn net() -> Result<&'static Net, String> {
    NET.get().ok_or_else(|| "red por internet sin inicializar".to_string())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Se invitó por internet alguna vez: al arrancar se levanta el endpoint para que los invitados
/// puedan volver a entrar (la clave, y con ella el id de la invitación, es fija).
pub fn was_enabled(data_dir: &Path) -> bool {
    data_dir.join("iroh.on").exists()
}

fn load_key(dir: &Path) -> SecretKey {
    let p = dir.join("iroh.key");
    if let Ok(b) = std::fs::read(&p)
        && let Ok(a) = <[u8; 32]>::try_from(b.as_slice())
    {
        return SecretKey::from_bytes(&a);
    }
    let k = SecretKey::generate();
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&p) {
        let _ = f.write_all(&k.to_bytes());
    }
    k
}

enum Relay {
    Default,
    Off,
    Custom(RelayUrl),
}

fn relay() -> Relay {
    match crate::test_var("COLABIDE_RELAY").unwrap_or_default().trim() {
        "" => Relay::Default,
        "off" => Relay::Off,
        url => url.parse().map(Relay::Custom).unwrap_or(Relay::Default),
    }
}

/// El endpoint, arrancado la primera vez que se pide.
pub async fn endpoint() -> Result<&'static Endpoint, String> {
    let n = net()?;
    n.ep
        .get_or_try_init(|| async {
            let builder = match relay() {
                // Sin relay ni DNS de n0: sólo direcciones directas (pruebas y redes cerradas).
                Relay::Off => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
                Relay::Custom(url) => Endpoint::builder(presets::N0).relay_mode(RelayMode::custom([url])),
                Relay::Default => Endpoint::builder(presets::N0),
            };
            let ep = builder
                .secret_key(load_key(&n.dir))
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .map_err(|e| format!("no se pudo abrir la red por internet: {e}"))?;
            let _ = std::fs::write(n.dir.join("iroh.on"), b"");
            let e2 = ep.clone();
            tokio::spawn(async move {
                while let Some(inc) = e2.accept().await {
                    tokio::spawn(async move {
                        if let Ok(c) = inc.await {
                            adopt(c);
                        }
                    });
                }
            });
            Ok(ep)
        })
        .await
}

/// Guarda la conexión y atiende los streams que abra el otro lado (le llegan al servidor mTLS).
fn adopt(conn: Connection) {
    let Ok(n) = net() else { return };
    let id = conn.remote_id();
    lock(&n.conns).insert(id, conn.clone());
    tokio::spawn(watch_path(conn.clone()));
    tokio::spawn(async move {
        while let Ok((send, recv)) = conn.accept_bi().await {
            tokio::spawn(crate::transport::serve_tunnel(tokio::io::join(recv, send), id.to_string()));
        }
        let mut conns = lock(&n.conns);
        if conns.get(&id).is_some_and(|c| c.stable_id() == conn.stable_id()) {
            conns.remove(&id);
        }
    });
}

/// Camino elegido de una conexión: directo (IP, con perforación de NAT) o por el relay.
fn path_of(c: &Connection) -> (&'static str, u64) {
    let list = c.paths();
    match (&list).into_iter().find(|p| p.is_selected()) {
        Some(p) if p.is_relay() => ("relay", p.rtt().as_millis() as u64),
        Some(p) => ("direct", p.rtt().as_millis() as u64),
        None => ("connecting", 0),
    }
}

/// Avisa (NetPath) cuando la conexión guardada con un par cambia de camino o de latencia.
async fn watch_path(conn: Connection) {
    let Ok(n) = net() else { return };
    let id = conn.remote_id();
    let mut last = ("", u64::MAX);
    loop {
        let current = lock(&n.conns).get(&id).is_some_and(|c| c.stable_id() == conn.stable_id());
        if conn.close_reason().is_some() {
            // Si ya hay otra conexión viva con ese par, el aviso lo da la suya.
            if current || live(&id).is_none() {
                (n.emit)(CoreEvent::NetPath { id: id.to_string(), path: "closed".into(), rtt_ms: 0 });
            }
            return;
        }
        if current {
            let (path, rtt) = path_of(&conn);
            if path != last.0 || rtt.abs_diff(last.1) > RTT_STEP_MS {
                (n.emit)(CoreEvent::NetPath { id: id.to_string(), path: path.into(), rtt_ms: rtt });
                last = (path, rtt);
            }
        }
        tokio::time::sleep(PATH_EVERY).await;
    }
}

fn live(id: &EndpointId) -> Option<Connection> {
    let n = net().ok()?;
    lock(&n.conns).get(id).filter(|c| c.close_reason().is_none()).cloned()
}

async fn connection(id: EndpointId) -> Result<Connection, String> {
    if let Some(c) = live(&id) {
        return Ok(c);
    }
    let n = net()?;
    let _g = n.dialing.lock().await;
    if let Some(c) = live(&id) {
        return Ok(c);
    }
    let ep = endpoint().await?;
    let addr = lock(&n.hints).get(&id).cloned().unwrap_or_else(|| EndpointAddr::new(id));
    let c = tokio::time::timeout(DIAL_TIMEOUT, ep.connect(addr, ALPN))
        .await
        .map_err(|_| "no se pudo contactar por internet (tiempo agotado)".to_string())?
        .map_err(|e| format!("no se pudo contactar por internet: {e}"))?;
    adopt(c.clone());
    Ok(c)
}

/// "ip:puerto" se devuelve igual; "iroh:<id>" se cambia por el reenvío local hacia ese par.
pub async fn resolve(addr: &str) -> Result<String, String> {
    let Some(id) = addr.strip_prefix(PREFIX) else { return Ok(addr.to_string()) };
    let id: EndpointId = id.trim().parse().map_err(|_| "dirección iroh inválida".to_string())?;
    let n = net()?;
    if let Some(p) = lock(&n.fwd).get(&id) {
        return Ok(format!("127.0.0.1:{p}"));
    }
    endpoint().await?;
    let l = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    {
        let mut fwd = lock(&n.fwd);
        if let Some(p) = fwd.get(&id) {
            return Ok(format!("127.0.0.1:{p}"));
        }
        fwd.insert(id, port);
    }
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            let _ = tcp.set_nodelay(true);
            tokio::spawn(pipe(id, tcp));
        }
    });
    Ok(format!("127.0.0.1:{port}"))
}

async fn pipe(id: EndpointId, mut tcp: TcpStream) {
    // Dos intentos: si la conexión guardada murió (cambio de red), se marca de nuevo.
    for _ in 0..2 {
        let Ok(c) = connection(id).await else { return };
        match c.open_bi().await {
            Ok((send, recv)) => {
                let mut quic = tokio::io::join(recv, send);
                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut quic).await;
                return;
            }
            Err(_) => {
                if let Ok(n) = net() {
                    lock(&n.conns).remove(&id);
                }
            }
        }
    }
}

/// Mi dirección por internet para una invitación: id, relay y direcciones directas.
pub async fn addr() -> Result<Value, String> {
    let ep = endpoint().await?;
    if !matches!(relay(), Relay::Off) {
        // Con relay, esperar a tenerlo (unos cientos de ms) para que vaya en la invitación.
        let _ = tokio::time::timeout(Duration::from_secs(8), ep.online()).await;
    }
    let a = ep.addr();
    Ok(json!({ "id": a.id.to_string(), "addr": format!("{PREFIX}{}", a.id), "node": a }))
}

/// Recuerda cómo llegar a un par (de una invitación) y devuelve su dirección "iroh:<id>".
pub fn hint(node: &Value) -> Result<Value, String> {
    let a: EndpointAddr = serde_json::from_value(node.clone()).map_err(|e| format!("invitación inválida: {e}"))?;
    let id = a.id;
    lock(&net()?.hints).insert(id, a);
    Ok(json!({ "addr": format!("{PREFIX}{id}") }))
}

/// Estado para la UI: si está activa, mi id y por dónde va cada conexión.
pub async fn status() -> Result<Value, String> {
    let n = net()?;
    let Some(ep) = n.ep.get() else { return Ok(json!({ "active": false })) };
    let peers: Vec<Value> = lock(&n.conns)
        .iter()
        .filter(|(_, c)| c.close_reason().is_none())
        .map(|(id, c)| {
            let (path, rtt) = path_of(c);
            json!({ "id": id.to_string(), "path": path, "rtt_ms": rtt })
        })
        .collect();
    Ok(json!({ "active": true, "id": ep.id().to_string(), "peers": peers }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direcciones() {
        init(&std::env::temp_dir(), std::sync::Arc::new(|_| {}));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            // Sin inicializar (o con LAN) la dirección no cambia.
            assert_eq!(resolve("192.168.1.5:53317").await.unwrap(), "192.168.1.5:53317");
            assert!(hint(&json!({"id": "x"})).is_err());
        });
    }
}
