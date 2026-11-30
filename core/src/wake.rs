//! Wake-on-LAN (M3e, ADR 0014, protocol v20 `HostWake`).
//!
//! A host tells each viewer its network adapters' hardware addresses when
//! it connects; the viewer keeps them with the paired device (`wake.txt`),
//! and its Wake button sends the magic packet: six 0xFF bytes, then the
//! address sixteen times, broadcast on UDP ports 9 and 7.
//!
//! Whether it wakes is the sleeping machine's settings: reliable over
//! Ethernet with Wake on LAN on in the adapter's settings; most PCs can't
//! wake over Wi-Fi, and a Mac on Wi-Fi only through a Bonjour Sleep Proxy.
//! Glass never changes those settings; it says where they are.

use crate::identity::{fingerprint_hex, Device, Fingerprint};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Mutex;

/// The most adapters sent.
pub const WAKE_MAX: usize = 4;
/// Adapter kinds.
pub const WAKE_WIRED: u8 = 1;
pub const WAKE_WIFI: u8 = 2;

/// One adapter: its hardware (MAC) address and kind (`WAKE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WakeAddr {
    pub mac: [u8; 6],
    pub kind: u8,
}

static OWN: Mutex<Vec<WakeAddr>> = Mutex::new(Vec::new());

/// This machine's adapters, set by the app (core has no platform network
/// APIs): sent to each viewer that connects.
pub fn set_own(addrs: &[WakeAddr]) {
    let mut o = OWN.lock().unwrap_or_else(|e| e.into_inner());
    o.clear();
    o.extend(addrs.iter().copied().take(WAKE_MAX));
}

/// What `set_own` was given.
pub fn own() -> Vec<WakeAddr> {
    OWN.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What's known for waking a paired device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeInfo {
    /// Its address when last connected (for the subnet's broadcast).
    pub last_ip: Ipv4Addr,
    pub addrs: Vec<WakeAddr>,
}

impl WakeInfo {
    /// Whether any adapter is wired (the one that reliably wakes).
    pub fn has_wired(&self) -> bool {
        self.addrs.iter().any(|a| a.kind == WAKE_WIRED)
    }
}

fn mac_text(m: &[u8; 6]) -> String {
    m.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut m = [0u8; 6];
    let mut parts = s.split(':');
    for b in m.iter_mut() {
        *b = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(m)
}

/// `wake.txt`: one line per device, `fingerprint ip mac/kind,mac/kind`.
fn parse(text: &str) -> Vec<(String, WakeInfo)> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let fp = f.next()?.to_string();
            let last_ip = f.next()?.parse().ok()?;
            let addrs = f
                .next()?
                .split(',')
                .filter_map(|a| {
                    let (m, k) = a.split_once('/')?;
                    Some(WakeAddr {
                        mac: parse_mac(m)?,
                        kind: k.parse().ok()?,
                    })
                })
                .collect();
            Some((fp, WakeInfo { last_ip, addrs }))
        })
        .collect()
}

fn format(list: &[(String, WakeInfo)]) -> String {
    let mut s = String::new();
    for (fp, w) in list {
        let addrs: Vec<String> = w
            .addrs
            .iter()
            .map(|a| format!("{}/{}", mac_text(&a.mac), a.kind))
            .collect();
        s.push_str(&format!("{fp} {} {}\n", w.last_ip, addrs.join(",")));
    }
    s
}

/// Keeps what a host sent (the viewer's side, on connect).
pub fn remember(device: &Device, fp: &Fingerprint, ip: Ipv4Addr, addrs: &[WakeAddr]) {
    let Some(path) = device.dir().map(|d| d.join("wake.txt")) else {
        return;
    };
    let mut list = parse(&std::fs::read_to_string(&path).unwrap_or_default());
    let key = fingerprint_hex(fp);
    list.retain(|(f, _)| f != &key);
    if !addrs.is_empty() {
        list.push((
            key,
            WakeInfo {
                last_ip: ip,
                addrs: addrs.to_vec(),
            },
        ));
    }
    let _ = std::fs::write(&path, format(&list));
}

/// What's known for waking `fp`, if anything.
pub fn info(device: &Device, fp: &Fingerprint) -> Option<WakeInfo> {
    let path = device.dir()?.join("wake.txt");
    let key = fingerprint_hex(fp);
    parse(&std::fs::read_to_string(path).ok()?)
        .into_iter()
        .find(|(f, _)| f == &key)
        .map(|(_, w)| w)
}

/// The magic packet for `mac`.
pub fn magic_packet(mac: &[u8; 6]) -> [u8; 102] {
    let mut p = [0xFFu8; 102];
    for i in 0..16 {
        p[6 + i * 6..12 + i * 6].copy_from_slice(mac);
    }
    p
}

/// Sends the magic packet for each of `w`'s adapters: to everyone on the
/// network and to its last subnet (/24), ports 9 and 7. Returns how many
/// went.
pub fn send(w: &WakeInfo) -> usize {
    let Ok(sock) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) else {
        return 0;
    };
    let _ = sock.set_broadcast(true);
    let o = w.last_ip.octets();
    let subnet = Ipv4Addr::new(o[0], o[1], o[2], 255);
    let mut sent = 0;
    for a in &w.addrs {
        let p = magic_packet(&a.mac);
        for dest in [Ipv4Addr::BROADCAST, subnet] {
            for port in [9, 7] {
                if sock.send_to(&p, SocketAddrV4::new(dest, port)).is_ok() {
                    sent += 1;
                }
            }
        }
    }
    sent
}

/// Sends the magic packet for paired device `fp`, if its addresses are
/// known. Returns how many packets went (0: nothing known or sent).
pub fn wake(device: &Device, fp: &Fingerprint) -> usize {
    info(device, fp).map_or(0, |w| send(&w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_layout() {
        let mac = [1, 2, 3, 4, 5, 6];
        let p = magic_packet(&mac);
        assert_eq!(&p[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&p[6 + i * 6..12 + i * 6], &mac);
        }
    }

    #[test]
    fn file_round_trip() {
        let list = vec![(
            "ab".repeat(32),
            WakeInfo {
                last_ip: Ipv4Addr::new(192, 168, 4, 32),
                addrs: vec![
                    WakeAddr {
                        mac: [0xde, 0xad, 0xbe, 0xef, 0, 1],
                        kind: WAKE_WIRED,
                    },
                    WakeAddr {
                        mac: [2, 3, 4, 5, 6, 7],
                        kind: WAKE_WIFI,
                    },
                ],
            },
        )];
        assert_eq!(parse(&format(&list)), list);
        assert!(list[0].1.has_wired());
    }

    #[test]
    fn remembered_per_device() {
        let dir = std::env::temp_dir().join(format!("glass-wake-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let d = Device::open(&dir, "t", None).unwrap();
        let fp = [7u8; 32];
        assert_eq!(info(&d, &fp), None);
        let a = [WakeAddr {
            mac: [1, 2, 3, 4, 5, 6],
            kind: WAKE_WIRED,
        }];
        remember(&d, &fp, Ipv4Addr::new(10, 0, 0, 5), &a);
        let w = info(&d, &fp).unwrap();
        assert_eq!(w.addrs, a);
        assert_eq!(w.last_ip, Ipv4Addr::new(10, 0, 0, 5));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
