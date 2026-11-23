// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Resolución de `--bind`: el flag declara el **origen autorizado** (una IP del
//! otro extremo o una red), no la dirección local. La dirección local se deriva
//! para escuchar lo mínimo imprescindible.
//!
//! El filtro de peer es el control real; la dirección local es sólo reducción de
//! superficie. Por eso, si no hay ruta hacia el origen, se avisa y se escucha en
//! wildcard sin relajar el filtro (el router central puede rutear lo que la
//! tabla local no resuelve como ruta directa).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    pub base: IpAddr,
    pub prefix: u8,
}

impl IpNet {
    pub fn parse(s: &str) -> Result<IpNet, String> {
        let (addr, prefix) = s
            .split_once('/')
            .ok_or_else(|| format!("red inválida: {s} (esperado a.b.c.d/nn)"))?;
        let base: IpAddr = addr
            .parse()
            .map_err(|_| format!("IP inválida en la red: {addr}"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| format!("prefijo inválido en la red: {s}"))?;
        let max = match base {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix > max {
            return Err(format!("prefijo {prefix} fuera de rango para {addr}"));
        }
        Ok(IpNet { base, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.base, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                prefix_match_u32(u32::from(net), u32::from(ip), self.prefix)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                prefix_match_u128(u128::from(net), u128::from(ip), self.prefix)
            }
            _ => false,
        }
    }
}

fn prefix_match_u32(net: u32, ip: u32, prefix: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - prefix);
    net & mask == ip & mask
}

fn prefix_match_u128(net: u128, ip: u128, prefix: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let mask = u128::MAX << (128 - prefix);
    net & mask == ip & mask
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Ip(IpAddr),
    Net(IpNet),
}

impl Origin {
    /// Acepta una IP suelta (IPv4/IPv6) o una red con prefijo.
    pub fn parse(s: &str) -> Result<Origin, String> {
        if s.contains('/') {
            IpNet::parse(s).map(Origin::Net)
        } else {
            s.parse::<IpAddr>()
                .map(Origin::Ip)
                .map_err(|_| format!("origen inválido: {s} (esperado IP o red/nn)"))
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        match self {
            // 0.0.0.0 / :: son el wildcard explícito del operador: acepta todo.
            Origin::Ip(expected) if expected.is_unspecified() => true,
            Origin::Ip(expected) => expected.to_canonical() == ip,
            Origin::Net(net) => net.contains(ip),
        }
    }
}

/// Dirección local a la que hay que atarse para llegar al peer. El truco de
/// conectar un socket UDP no envía paquetes: sólo consulta la tabla de ruteo
/// (default gateway incluido).
fn local_ip_towards(peer: IpAddr) -> Option<IpAddr> {
    let bind: SocketAddr = match peer {
        IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let sock = UdpSocket::bind(bind).ok()?;
    sock.connect(SocketAddr::new(peer, 9)).ok()?;
    let local = sock.local_addr().ok()?.ip();
    if local.is_unspecified() {
        return None;
    }
    Some(local)
}

/// Resultado de resolver `--bind`: dirección de escucha + avisos para el
/// operador (p. ej. "no hay ruta, escucho en wildcard").
pub struct Resolved {
    pub listen: SocketAddr,
    pub warning: Option<String>,
}

pub fn resolve_listen_addr(origin: &Origin, port: u16) -> Result<Resolved, String> {
    match origin {
        Origin::Ip(ip) if !ip.is_unspecified() => match local_ip_towards(*ip) {
            Some(local) => Ok(Resolved {
                listen: SocketAddr::new(local, port),
                warning: None,
            }),
            None => {
                let wildcard: IpAddr = match ip {
                    IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                };
                Ok(Resolved {
                    listen: SocketAddr::new(wildcard, port),
                    warning: Some(format!(
                        "sin ruta local hacia {ip}: escucho en {wildcard} y filtro por origen"
                    )),
                })
            }
        },
        Origin::Ip(ip) => Ok(Resolved {
            listen: SocketAddr::new(*ip, port),
            warning: None,
        }),
        Origin::Net(net) => match local_addrs().into_iter().find(|a| net.contains(*a)) {
            Some(local) => Ok(Resolved {
                listen: SocketAddr::new(local, port),
                warning: None,
            }),
            None => Err(format!(
                "ninguna IP local pertenece a {}: no puedo escuchar ahí",
                net.base
            )),
        },
    }
}

/// Direcciones de las interfaces con getifaddrs(3). Sin crates de red extra.
fn local_addrs() -> Vec<IpAddr> {
    let mut out = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() {
                let sa = ifa.ifa_addr;
                match (*sa).sa_family as libc::c_int {
                    libc::AF_INET => {
                        let sin = sa as *const libc::sockaddr_in;
                        let raw = u32::from_be((*sin).sin_addr.s_addr);
                        out.push(IpAddr::V4(Ipv4Addr::from(raw)));
                    }
                    libc::AF_INET6 => {
                        let sin6 = sa as *const libc::sockaddr_in6;
                        out.push(IpAddr::V6(Ipv6Addr::from((*sin6).sin6_addr.s6_addr)));
                    }
                    _ => {}
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_v4() {
        let net = IpNet::parse("10.1.2.0/24").unwrap();
        assert!(net.contains("10.1.2.14".parse().unwrap()));
        assert!(!net.contains("10.1.3.14".parse().unwrap()));
    }

    #[test]
    fn red_barrida_y_borde() {
        assert!(IpNet::parse("0.0.0.0/0")
            .unwrap()
            .contains("8.8.8.8".parse().unwrap()));
        let net = IpNet::parse("10.1.2.0/32").unwrap();
        assert!(net.contains("10.1.2.0".parse().unwrap()));
        assert!(!net.contains("10.1.2.1".parse().unwrap()));
    }

    #[test]
    fn red_v6() {
        let net = IpNet::parse("fd00::/8").unwrap();
        assert!(net.contains("fd12::1".parse().unwrap()));
        assert!(!net.contains("fe80::1".parse().unwrap()));
    }

    #[test]
    fn prefijos_invalidos() {
        assert!(IpNet::parse("10.0.0.0/33").is_err());
        assert!(IpNet::parse("fd00::/129").is_err());
        assert!(IpNet::parse("10.0.0.0").is_err());
    }

    #[test]
    fn origen_ip_y_net() {
        let ip = Origin::parse("10.1.2.14").unwrap();
        assert!(ip.contains("10.1.2.14".parse().unwrap()));
        assert!(!ip.contains("10.1.2.15".parse().unwrap()));

        let net = Origin::parse("10.1.2.0/24").unwrap();
        assert!(net.contains("10.1.2.99".parse().unwrap()));
    }

    #[test]
    fn wildcard_acepta_cualquier_origen() {
        let any = Origin::parse("0.0.0.0").unwrap();
        assert!(any.contains("10.9.9.9".parse().unwrap()));
    }

    #[test]
    fn loopback_se_escucha_en_loopback() {
        let origin = Origin::parse("127.0.0.1").unwrap();
        let resolved = resolve_listen_addr(&origin, 4599).unwrap();
        assert_eq!(resolved.listen.port(), 4599);
        assert!(resolved.listen.ip().is_loopback());
    }
}
