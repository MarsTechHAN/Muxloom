//! IPv6 / dual-stack address discovery and terminal QR formatting for `muxloom web`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::qr;

#[derive(Debug, Clone, Default)]
pub struct DiscoveredAddresses {
    /// Globally routable IPv6 unicast addresses (`2000::/3`).
    pub global_v6: Vec<Ipv6Addr>,
    /// Unique Local IPv6 addresses (`fc00::/7`, e.g. LAN ULA / Tailscale).
    pub ula_v6: Vec<Ipv6Addr>,
    /// Non-loopback IPv4 addresses (LAN / VPN).
    pub lan_v4: Vec<Ipv4Addr>,
}

impl DiscoveredAddresses {
    /// Format clickable URLs ordered by reachability (global IPv6 first!).
    pub fn urls(&self, bound: SocketAddr, fragment: Option<&str>) -> Vec<(String, String)> {
        let port = bound.port();
        let frag = fragment
            .filter(|f| !f.is_empty())
            .map(|f| format!("#{f}"))
            .unwrap_or_default();
        let mut out = Vec::new();
        match bound.ip() {
            IpAddr::V6(addr) if addr.is_unspecified() => {
                for ip in &self.global_v6 {
                    out.push((
                        "IPv6 (public)".into(),
                        format!("http://[{ip}]:{port}/{frag}"),
                    ));
                }
                for ip in &self.ula_v6 {
                    out.push(("IPv6 (ULA)".into(), format!("http://[{ip}]:{port}/{frag}")));
                }
                for ip in &self.lan_v4 {
                    out.push(("IPv4 (LAN)".into(), format!("http://{ip}:{port}/{frag}")));
                }
                out.push(("Local IPv6".into(), format!("http://[::1]:{port}/{frag}")));
            }
            IpAddr::V4(addr) if addr.is_unspecified() => {
                for ip in &self.lan_v4 {
                    out.push(("IPv4 (LAN)".into(), format!("http://{ip}:{port}/{frag}")));
                }
                out.push((
                    "Local IPv4".into(),
                    format!("http://127.0.0.1:{port}/{frag}"),
                ));
            }
            IpAddr::V6(addr) => {
                out.push(("IPv6".into(), format!("http://[{addr}]:{port}/{frag}")));
            }
            IpAddr::V4(addr) => {
                out.push(("IPv4".into(), format!("http://{addr}:{port}/{frag}")));
            }
        }
        out
    }

    pub fn primary_url(&self, bound: SocketAddr, fragment: Option<&str>) -> String {
        self.urls(bound, fragment)
            .into_iter()
            .next()
            .map(|(_, url)| url)
            .unwrap_or_else(|| format!("http://[::1]:{}/", bound.port()))
    }
}

pub fn is_global_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    // 2000::/3 excluding 2001:db8::/32 documentation range
    (first & 0xe000) == 0x2000 && !(first == 0x2001 && ip.segments()[1] == 0x0db8)
}

pub fn is_ula_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

#[cfg(unix)]
pub fn discover_addresses() -> DiscoveredAddresses {
    let mut result = DiscoveredAddresses::default();
    let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: Standard POSIX getifaddrs / freeifaddrs interface enumeration.
    if unsafe { libc::getifaddrs(&mut ifaddrs) } != 0 || ifaddrs.is_null() {
        return result;
    }
    let mut cursor = ifaddrs;
    while !cursor.is_null() {
        let ifa = unsafe { &*cursor };
        cursor = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
            continue;
        }
        if ifa.ifa_addr.is_null() {
            continue;
        }
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if family == libc::AF_INET6 {
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            if is_global_v6(ip) && !result.global_v6.contains(&ip) {
                result.global_v6.push(ip);
            } else if is_ula_v6(ip) && !result.ula_v6.contains(&ip) {
                result.ula_v6.push(ip);
            }
        } else if family == libc::AF_INET {
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            if !ip.is_loopback() && !ip.is_link_local() && !result.lan_v4.contains(&ip) {
                result.lan_v4.push(ip);
            }
        }
    }
    unsafe { libc::freeifaddrs(ifaddrs) };
    result
}

#[cfg(not(unix))]
pub fn discover_addresses() -> DiscoveredAddresses {
    use std::net::UdpSocket;
    let mut result = DiscoveredAddresses::default();
    if let Ok(sock) = UdpSocket::bind("[::]:0")
        && sock.connect("[2001:4860:4860::8888]:80").is_ok()
        && let Ok(SocketAddr::V6(addr)) = sock.local_addr()
    {
        let ip = *addr.ip();
        if is_global_v6(ip) {
            result.global_v6.push(ip);
        } else if is_ula_v6(ip) {
            result.ula_v6.push(ip);
        }
    }
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(SocketAddr::V4(addr)) = sock.local_addr()
    {
        let ip = *addr.ip();
        if !ip.is_loopback() && !ip.is_link_local() {
            result.lan_v4.push(ip);
        }
    }
    result
}

/// Render a crisp terminal QR code using Unicode half-blocks (`▀`, `▄`, `█`, ` `)
/// with inverted black-on-white ANSI colors so phone cameras scan reliably on
/// both dark and light terminal themes.
pub fn render_terminal_qr(url: &str) -> Option<String> {
    let code = qr::encode(url).ok()?;
    let quiet = 2usize;
    let span = code.span(quiet);
    let mut out = String::new();
    let mut y = 0;
    while y < span {
        // Explicit black foreground on white background guarantees high contrast.
        out.push_str("\x1b[30;47m");
        for x in 0..span {
            let top = code.dark_with_quiet(x, y, quiet);
            let bottom = if y + 1 < span {
                code.dark_with_quiet(x, y + 1, quiet)
            } else {
                false
            };
            let ch = match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        out.push_str("\x1b[0m\n");
        y += 2;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_classification_and_url_ordering() {
        assert!(is_global_v6("240e:3b4:1234::1".parse().unwrap()));
        assert!(!is_global_v6("fe80::1".parse().unwrap()));
        assert!(!is_global_v6("2001:db8::1".parse().unwrap()));
        assert!(is_ula_v6("fd7a:115c:a1e0::1".parse().unwrap()));

        let discovered = DiscoveredAddresses {
            global_v6: vec!["240e:3b4:1::42".parse().unwrap()],
            ula_v6: vec!["fd00::1".parse().unwrap()],
            lan_v4: vec!["192.168.1.10".parse().unwrap()],
        };
        let bound: SocketAddr = "[::]:8765".parse().unwrap();
        let urls = discovered.urls(bound, Some("k=abc"));
        assert_eq!(urls[0].1, "http://[240e:3b4:1::42]:8765/#k=abc");
        assert!(urls.iter().any(|(_, u)| u == "http://[::1]:8765/#k=abc"));
        assert!(render_terminal_qr(&urls[0].1).is_some());
    }
}
