//! Robust multi-interface LAN auto-discovery for Windows (works even with Tailscale / Hyper-V / VPNs).
//! Combines:
//!   1. Receiver UDP responder + periodic subnet broadcast beacon across ALL active IPv4 adapters.
//!   2. Sender per-adapter directed broadcast probing + passive beacon listening.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

use crate::protocol::DISCOVERY_PORT;

pub const PROBE_MSG: &[u8] = b"LANCAM_DISCOVER_V2";
pub const BEACON_PREFIX: &str = "LANCAM_HOST_V2:";

#[derive(Debug, Clone)]
pub struct LocalIpv4Iface {
    pub ip: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    pub prefix_len: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub addr: SocketAddr,
    pub hostname: String,
}

pub fn local_hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "LanCam-PC".to_string())
}

/// Enumerate all active, non-loopback, non-link-local IPv4 addresses and their directed broadcast IPs.
pub fn enumerate_ipv4_interfaces() -> Vec<LocalIpv4Iface> {
    let mut results = Vec::new();
    let mut buf_len: u32 = 16 * 1024;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;

    for _ in 0..3 {
        let mut buf = vec![0u8; buf_len as usize];
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut buf_len,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if ret != NO_ERROR.0 {
            break;
        }

        let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            unsafe {
                let a = &*adapter;
                // OperStatus == 1 means IfOperStatusUp
                if a.OperStatus.0 == 1 {
                    let mut uni = a.FirstUnicastAddress;
                    while !uni.is_null() {
                        let u = &*uni;
                        let sa = u.Address.lpSockaddr;
                        if !sa.is_null() && (*sa).sa_family == AF_INET {
                            let sin = &*(sa as *const SOCKADDR_IN);
                            let ip_raw = u32::from_be(sin.sin_addr.S_un.S_addr.to_be());
                            let octets = sin.sin_addr.S_un.S_addr.to_ne_bytes();
                            let ip = Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3]);
                            let prefix = u.OnLinkPrefixLength.min(32);

                            if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                                let ip_u32 = u32::from(ip);
                                let mask = if prefix == 0 {
                                    0u32
                                } else {
                                    !0u32 << (32 - prefix)
                                };
                                let bcast = if prefix >= 31 {
                                    Ipv4Addr::BROADCAST
                                } else {
                                    Ipv4Addr::from((ip_u32 & mask) | !mask)
                                };
                                let _ = ip_raw;
                                results.push(LocalIpv4Iface {
                                    ip,
                                    broadcast: bcast,
                                    prefix_len: prefix,
                                });
                            }
                        }
                        uni = u.Next;
                    }
                }
                adapter = a.Next;
            }
        }
        break;
    }

    // Prioritize RFC1918 private LAN addresses (192.168.x.x, 10.x.x.x, 172.16-31.x.x) ahead of CGNAT/Tailscale (100.64.x.x)
    results.sort_by_key(|iface| {
        let o = iface.ip.octets();
        let rank = if o[0] == 192 && o[1] == 168 {
            0
        } else if o[0] == 10 {
            1
        } else if o[0] == 172 && (16..=31).contains(&o[1]) {
            2
        } else {
            3
        };
        (rank, iface.ip)
    });
    results
}

/// Return the best LAN IPv4 address for display (prefers 192.168.x.x / 10.x.x.x / 172.16-31.x.x).
pub fn best_lan_ipv4() -> Option<Ipv4Addr> {
    enumerate_ipv4_interfaces().into_iter().next().map(|i| i.ip)
}

fn bind_reusable_udp(port: u16) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_reuse_address(true);
    let _ = sock.set_broadcast(true);
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

fn parse_host_packet(data: &[u8], peer_ip: IpAddr) -> Option<DiscoveredHost> {
    let text = std::str::from_utf8(data).ok()?.trim();
    // V2 format: LANCAM_HOST_V2:<port>:<hostname>
    if let Some(rest) = text.strip_prefix(BEACON_PREFIX) {
        let mut parts = rest.splitn(2, ':');
        let port = parts.next()?.parse::<u16>().ok()?;
        let hostname = parts.next().unwrap_or("LanCam-PC").trim().to_string();
        return Some(DiscoveredHost {
            addr: SocketAddr::new(peer_ip, port),
            hostname,
        });
    }
    // Backward-compatible V1 format: LANCAM_HERE_V1:<port>
    if let Some(rest) = text.strip_prefix("LANCAM_HERE_V1:") {
        let port = rest.trim().parse::<u16>().ok()?;
        return Some(DiscoveredHost {
            addr: SocketAddr::new(peer_ip, port),
            hostname: peer_ip.to_string(),
        });
    }
    None
}

/// Start BOTH:
///   1) UDP responder replying to `LANCAM_DISCOVER_V2` / `LANCAM_DISCOVER_V1` probes.
///   2) Periodic multi-interface UDP beacon every 1.2s so tablets find the desktop instantly
///      even when Windows firewall/router drops inbound broadcast probes on one side.
pub fn spawn_host_beacon_and_responder(tcp_port: u16, stop_flag: Arc<AtomicBool>) -> io::Result<()> {
    spawn_host_beacon_and_responder_on(tcp_port, DISCOVERY_PORT, stop_flag)
}

pub fn spawn_host_beacon_and_responder_on(
    tcp_port: u16,
    disc_port: u16,
    stop_flag: Arc<AtomicBool>,
) -> io::Result<()> {
    let sock = bind_reusable_udp(disc_port)?;
    sock.set_read_timeout(Some(Duration::from_millis(250)))?;
    let hostname = local_hostname();
    let payload_v2 = format!("{BEACON_PREFIX}{tcp_port}:{hostname}");

    std::thread::Builder::new()
        .name("lancam-host-disc".into())
        .spawn(move || {
            let mut buf = [0u8; 256];
            let mut last_beacon = Instant::now() - Duration::from_secs(10);

            while !stop_flag.load(Ordering::Relaxed) {
                match sock.recv_from(&mut buf) {
                    Ok((n, peer)) => {
                        let msg = &buf[..n];
                        if msg == PROBE_MSG || msg == b"LANCAM_DISCOVER_V1" {
                            let _ = sock.send_to(payload_v2.as_bytes(), peer);
                        }
                    }
                    Err(_) => {}
                }

                if last_beacon.elapsed() >= Duration::from_millis(1200) {
                    last_beacon = Instant::now();
                    let ifaces = enumerate_ipv4_interfaces();
                    let mut sent_targets = BTreeSet::new();
                    for iface in &ifaces {
                        if iface.prefix_len >= 31 {
                            continue;
                        }
                        if sent_targets.insert((iface.ip, iface.broadcast)) {
                            if let Ok(s) = UdpSocket::bind(SocketAddrV4::new(iface.ip, 0)) {
                                let _ = s.set_broadcast(true);
                                let _ = s.send_to(
                                    payload_v2.as_bytes(),
                                    SocketAddrV4::new(iface.broadcast, disc_port),
                                );
                            }
                        }
                    }
                    let _ = sock.send_to(
                        payload_v2.as_bytes(),
                        SocketAddrV4::new(Ipv4Addr::BROADCAST, disc_port),
                    );
                }
            }
        })?;
    Ok(())
}

/// Actively probe ALL local IPv4 LAN subnets AND passively listen for host beacons.
/// Works reliably even when Tailscale / Hyper-V / virtual adapters are installed!
pub fn discover_host_multi_iface(
    timeout: Duration,
    stop_flag: &AtomicBool,
) -> Option<DiscoveredHost> {
    discover_host_multi_iface_on(DISCOVERY_PORT, timeout, stop_flag)
}

pub fn discover_host_multi_iface_on(
    disc_port: u16,
    timeout: Duration,
    stop_flag: &AtomicBool,
) -> Option<DiscoveredHost> {
    let deadline = Instant::now() + timeout;

    let ifaces = enumerate_ipv4_interfaces();
    let mut probe_sockets: Vec<(UdpSocket, Ipv4Addr)> = Vec::new();
    for iface in &ifaces {
        if iface.prefix_len >= 31 {
            continue;
        }
        if let Ok(s) = UdpSocket::bind(SocketAddrV4::new(iface.ip, 0)) {
            let _ = s.set_broadcast(true);
            let _ = s.set_nonblocking(true);
            probe_sockets.push((s, iface.broadcast));
        }
    }
    if let Ok(s) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) {
        let _ = s.set_broadcast(true);
        let _ = s.set_nonblocking(true);
        probe_sockets.push((s, Ipv4Addr::BROADCAST));
    }

    let beacon_listener = bind_reusable_udp(disc_port).ok();
    if let Some(ref b) = beacon_listener {
        let _ = b.set_nonblocking(true);
    }

    let mut buf = [0u8; 256];
    let mut last_probe = Instant::now() - Duration::from_secs(10);

    while Instant::now() < deadline && !stop_flag.load(Ordering::Relaxed) {
        if last_probe.elapsed() >= Duration::from_millis(350) {
            last_probe = Instant::now();
            for (sock, bcast) in &probe_sockets {
                let _ = sock.send_to(PROBE_MSG, SocketAddrV4::new(*bcast, disc_port));
                let _ = sock.send_to(b"LANCAM_DISCOVER_V1", SocketAddrV4::new(*bcast, disc_port));
                if *bcast != Ipv4Addr::BROADCAST {
                    let _ = sock.send_to(
                        PROBE_MSG,
                        SocketAddrV4::new(Ipv4Addr::BROADCAST, disc_port),
                    );
                }
            }
        }

        for (sock, _) in &probe_sockets {
            while let Ok((n, peer)) = sock.recv_from(&mut buf) {
                if let Some(host) = parse_host_packet(&buf[..n], peer.ip()) {
                    return Some(host);
                }
            }
        }

        if let Some(ref b) = beacon_listener {
            while let Ok((n, peer)) = b.recv_from(&mut buf) {
                if let Some(host) = parse_host_packet(&buf[..n], peer.ip()) {
                    return Some(host);
                }
            }
        }

        std::thread::sleep(Duration::from_millis(25));
    }
    None
}
