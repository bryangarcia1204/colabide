//! Descubrimiento por multicast UDP (sólo anuncios, como LocalSend v2.2).
//! Grupo 224.0.0.167 (el mismo de LocalSend) pero puerto propio, así que no se mezclan.
//!
//! - Se une al grupo en TODAS las interfaces IPv4 activas (Wi-Fi + cable + VPN…)
//!   y anuncia por cada una, como LocalSend. La lista se refresca en cada ciclo.
//! - Sólo emite peer_discovered cuando un par es nuevo o cambia de dirección, y
//!   peer_lost cuando deja de anunciarse: la UI no recibe ruido cada 30 s.
//! - Al ver un par nuevo se re-anuncia enseguida (con límite), así el otro nos
//!   ve sin esperar al siguiente ciclo.
//!
//! - IPv6: grupo ff12::fd3a:e420 (la extensión de LocalSend), un join por interfaz.
//!   Los orígenes link-local (fe80::/10) se ignoran porque su zona (%eth0) no cabe en
//!   una URL; si un par se ve por IPv4 y por IPv6 se prefiere IPv4.
//!
//! Para redes distintas (Canadá ↔ Brasil) el multicast no sirve: se usa unión
//! directa con host:puerto + huella, y STUN/TURN en la Fase 8.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::watch;

use crate::protocol::{CoreConfig, CoreEvent, Emitter, PROTOCOL_VERSION};

pub const MULTICAST_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
pub const MULTICAST_GROUP_V6: Ipv6Addr = Ipv6Addr::new(0xff12, 0, 0, 0, 0, 0, 0xfd3a, 0xe420);
/// Anuncio periódico largo: casi cero CPU en reposo.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(30);
/// Un par que no se anuncia en 3 ciclos se da por perdido.
const PEER_TTL: Duration = Duration::from_secs(95);
const MIN_REANNOUNCE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Announcement {
    proto: String,
    alias: String,
    fingerprint: String,
    port: u16,
}

pub struct DiscoveryConfig {
    pub port: u16,
    announcement: Announcement,
}

impl DiscoveryConfig {
    pub fn from_core(cfg: &CoreConfig, fingerprint: &str) -> Self {
        Self {
            port: cfg.discovery_port,
            announcement: Announcement {
                proto: PROTOCOL_VERSION.into(),
                alias: cfg.alias.clone(),
                fingerprint: fingerprint.into(),
                port: cfg.port,
            },
        }
    }
}

/// Direcciones IPv4 de las interfaces activas con multicast (sin loopback).
pub fn ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            let flags = ifa.ifa_flags;
            let usable = flags & libc::IFF_UP as u32 != 0
                && flags & libc::IFF_MULTICAST as u32 != 0
                && flags & libc::IFF_LOOPBACK as u32 == 0;
            if usable && !ifa.ifa_addr.is_null() && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !out.contains(&ip) {
                    out.push(ip);
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

/// Índices de las interfaces activas con multicast y alguna dirección IPv6.
pub fn ipv6_interfaces() -> Vec<u32> {
    let mut out = Vec::new();
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            let flags = ifa.ifa_flags;
            let usable = flags & libc::IFF_UP as u32 != 0
                && flags & libc::IFF_MULTICAST as u32 != 0
                && flags & libc::IFF_LOOPBACK as u32 == 0;
            if usable && !ifa.ifa_addr.is_null() && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET6 {
                let idx = libc::if_nametoindex(ifa.ifa_name);
                if idx != 0 && !out.contains(&idx) {
                    out.push(idx);
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

fn bind_v6(port: u16) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_only_v6(true)?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0)).into())?;
    s.set_multicast_loop_v6(true)?;
    UdpSocket::from_std(s.into())
}

fn is_link_local(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80)
}

fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)).into())?;
    s.set_multicast_loop_v4(true)?; // dos instancias en la misma máquina se ven
    UdpSocket::from_std(s.into())
}

struct State {
    joined: HashSet<Ipv4Addr>,
    ifaces: Vec<Ipv4Addr>,
    joined6: HashSet<u32>,
    ifaces6: Vec<u32>,
    last_announce: Instant,
}

impl State {
    /// Se une al grupo en las interfaces nuevas (Wi-Fi que se conecta, VPN…).
    fn refresh6(&mut self, sock: &UdpSocket) {
        self.ifaces6 = ipv6_interfaces();
        for idx in &self.ifaces6 {
            if self.joined6.insert(*idx) {
                let _ = sock.join_multicast_v6(&MULTICAST_GROUP_V6, *idx);
            }
        }
    }

    async fn announce6(&self, sock: &UdpSocket, payload: &[u8], port: u16) {
        let target = SocketAddr::V6(SocketAddrV6::new(MULTICAST_GROUP_V6, port, 0, 0));
        for idx in &self.ifaces6 {
            if SockRef::from(sock).set_multicast_if_v6(*idx).is_ok() {
                let _ = sock.send_to(payload, target).await;
            }
        }
    }

    fn refresh(&mut self, sock: &UdpSocket) {
        self.ifaces = ipv4_interfaces();
        if self.ifaces.is_empty() && self.joined.insert(Ipv4Addr::UNSPECIFIED) {
            let _ = sock.join_multicast_v4(MULTICAST_GROUP, Ipv4Addr::UNSPECIFIED);
        }
        for ip in &self.ifaces {
            if self.joined.insert(*ip) {
                let _ = sock.join_multicast_v4(MULTICAST_GROUP, *ip);
            }
        }
    }

    async fn announce(&mut self, sock: &UdpSocket, payload: &[u8], port: u16) {
        let target = SocketAddr::V4(SocketAddrV4::new(MULTICAST_GROUP, port));
        if self.ifaces.is_empty() {
            let _ = sock.send_to(payload, target).await;
        }
        for ip in &self.ifaces {
            // Elegir la interfaz de salida antes de cada envío: un socket, N interfaces.
            if SockRef::from(sock).set_multicast_if_v4(ip).is_ok() {
                let _ = sock.send_to(payload, target).await;
            }
        }
        self.last_announce = Instant::now();
    }
}

/// Lee del socket IPv6 si existe; si no, espera para siempre (rama inactiva del select).
async fn recv_opt(sock: &Option<UdpSocket>, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
    match sock {
        Some(s) => s.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

pub async fn run(cfg: DiscoveryConfig, emit: Emitter, mut shutdown: watch::Receiver<bool>) {
    let sock = match bind(cfg.port) {
        Ok(s) => s,
        Err(e) => {
            emit(CoreEvent::Log { level: "warn".into(), message: format!("multicast desactivado: {e}") });
            return;
        }
    };
    let sock6 = bind_v6(cfg.port).ok(); // sin IPv6 en el sistema: sólo IPv4
    let own = cfg.announcement.fingerprint.clone();
    let payload = serde_json::to_vec(&cfg.announcement).unwrap_or_default();
    let mut st = State {
        joined: HashSet::new(),
        ifaces: Vec::new(),
        joined6: HashSet::new(),
        ifaces6: Vec::new(),
        last_announce: Instant::now() - ANNOUNCE_EVERY,
    };
    let mut peers: HashMap<String, (SocketAddr, Instant)> = HashMap::new();
    let mut tick = tokio::time::interval(ANNOUNCE_EVERY);
    let (mut buf, mut buf6) = ([0u8; 2048], [0u8; 2048]);
    loop {
        let (n, from, data) = tokio::select! {
            _ = shutdown.changed() => return,
            _ = tick.tick() => {
                st.refresh(&sock);
                st.announce(&sock, &payload, cfg.port).await;
                if let Some(s6) = &sock6 {
                    st.refresh6(s6);
                    st.announce6(s6, &payload, cfg.port).await;
                }
                let now = Instant::now();
                peers.retain(|fp, (_, seen)| {
                    let alive = now.duration_since(*seen) < PEER_TTL;
                    if !alive {
                        emit(CoreEvent::PeerLost { fingerprint: fp.clone() });
                    }
                    alive
                });
                continue;
            }
            res = sock.recv_from(&mut buf) => match res { Ok((n, f)) => (n, f, &buf[..]), Err(_) => continue },
            res = recv_opt(&sock6, &mut buf6) => match res { Ok((n, f)) => (n, f, &buf6[..]), Err(_) => continue },
        };
        let Ok(a) = serde_json::from_slice::<Announcement>(&data[..n]) else { continue };
        if a.proto != PROTOCOL_VERSION || a.fingerprint == own || is_link_local(&from.ip()) {
            continue;
        }
        let addr = SocketAddr::new(from.ip().to_canonical(), a.port);
        let now = Instant::now();
        let changed = match peers.get_mut(&a.fingerprint) {
            // Visto ya por IPv4: un anuncio por IPv6 sólo refresca, no cambia la dirección.
            Some((old, seen)) if old.is_ipv4() && addr.is_ipv6() => {
                *seen = now;
                false
            }
            // Mismo equipo visto por otra interfaz: quedarse con la primera mientras
            // siga viva (si no, cada anuncio alternaría la dirección y repetiría eventos).
            Some((_, seen)) if now.duration_since(*seen) < ANNOUNCE_EVERY * 2 => {
                *seen = now;
                false
            }
            Some((old, _)) => *old != addr,
            None => true,
        };
        if changed {
            peers.insert(a.fingerprint.clone(), (addr, now));
            // Anuncio no autenticado: la huella se verifica al conectar por mTLS.
            emit(CoreEvent::PeerDiscovered { alias: a.alias, fingerprint: a.fingerprint, addr: addr.to_string() });
            if st.last_announce.elapsed() >= MIN_REANNOUNCE {
                st.announce(&sock, &payload, cfg.port).await;
                if let Some(s6) = &sock6 {
                    st.announce6(s6, &payload, cfg.port).await;
                }
            }
        } else if let Some((_, seen)) = peers.get_mut(&a.fingerprint) {
            *seen = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interfaces_y_link_local() {
        // No debe fallar aunque la máquina no tenga red.
        let _ = (ipv4_interfaces(), ipv6_interfaces());
        assert!(is_link_local(&"fe80::1".parse().unwrap()));
        assert!(!is_link_local(&"2001:db8::1".parse().unwrap()));
        assert!(!is_link_local(&"192.168.1.2".parse().unwrap()));
    }
}
