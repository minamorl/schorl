//! Zero-config LAN Wi-Fi discovery beacon and probe responder for `schorl-native`.
//!
//! Enables Quest 3 to seamlessly discover the Linux host on the local Wi-Fi
//! network without a USB cable while coexisting cleanly with `127.0.0.1:27189`
//! (`adb reverse`) wired mode:
//! - Host periodically broadcasts `SCHORL_BEACON_V1 port=<P> host=<H> mode=<M> panels=<N>`
//!   every 1 second to `255.255.255.255:27190` (works even if host inbound UDP
//!   port 27190 is blocked by the host firewall!).
//! - Host also listens on `0.0.0.0:27190` and immediately unicast-replies to
//!   `SCHORL_DISCOVER_V1` probes from Quest 3 for sub-10ms discovery when UDP
//!   27190 is open on the LAN interface.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Default UDP port for Quest 3 <-> host LAN discovery beacons and probes.
pub const DEFAULT_DISCOVERY_PORT: u16 = 27190;
/// Prefix identifying a valid v1 host announcement beacon.
pub const BEACON_PREFIX: &str = "SCHORL_BEACON_V1";
/// Payload sent by Quest 3 to actively probe for hosts on the LAN.
pub const DISCOVER_MAGIC: &str = "SCHORL_DISCOVER_V1";

/// Parsed fields from a [`BEACON_PREFIX`] UDP announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeaconInfo {
    /// TCP port where `schorl-native` accepts SCNL connections.
    pub tcp_port: u16,
    /// Hostname advertised by the Linux host.
    pub hostname: String,
    /// Host mode (`mirror` or `compositor`).
    pub mode: String,
    /// Number of active virtual panels/windows.
    pub panels: usize,
}

/// Returns `true` when `bind_addr` is reachable over LAN (i.e. not loopback-only).
pub fn should_advertise_lan(bind_addr: &str) -> bool {
    let trimmed = bind_addr.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return !sock.ip().is_loopback();
    }
    let host = trimmed
        .rsplit_once(':')
        .map_or(trimmed, |(h, _)| h)
        .trim_matches(|c| c == '[' || c == ']');
    !(host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1")
}

/// Format a v1 UDP beacon payload.
pub fn format_beacon_payload(tcp_port: u16, hostname: &str, mode: &str, panels: usize) -> String {
    let clean_host: String = hostname
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(48)
        .collect();
    let host_label = if clean_host.is_empty() {
        "schorl-host"
    } else {
        clean_host.as_str()
    };
    let clean_mode: String = mode
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(24)
        .collect();
    let mode_label = if clean_mode.is_empty() {
        "mirror"
    } else {
        clean_mode.as_str()
    };
    format!(
        "{BEACON_PREFIX} port={tcp_port} host={host_label} mode={mode_label} panels={panels}\n"
    )
}

/// Parse a v1 UDP beacon payload. Returns `None` for malformed packets.
pub fn parse_beacon_payload(raw: &str) -> Option<BeaconInfo> {
    let mut parts = raw.split_whitespace();
    if parts.next()? != BEACON_PREFIX {
        return None;
    }
    let mut tcp_port: Option<u16> = None;
    let mut hostname = String::from("schorl-host");
    let mut mode = String::from("mirror");
    let mut panels: usize = 1;
    for tok in parts {
        if let Some((k, v)) = tok.split_once('=') {
            match k {
                "port" => {
                    let p: u16 = v.parse().ok()?;
                    if p == 0 {
                        return None;
                    }
                    tcp_port = Some(p);
                }
                "host" => {
                    if !v.is_empty() {
                        hostname = v.to_owned();
                    }
                }
                "mode" => {
                    if !v.is_empty() {
                        mode = v.to_owned();
                    }
                }
                "panels" => {
                    panels = v.parse().ok()?;
                }
                _ => {}
            }
        }
    }
    Some(BeaconInfo {
        tcp_port: tcp_port?,
        hostname,
        mode,
        panels,
    })
}

fn read_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "nixos".to_owned())
}

/// Background LAN discovery beacon and probe responder.
#[derive(Debug)]
pub struct LanDiscoveryBeacon {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LanDiscoveryBeacon {
    /// Start the UDP beacon + probe responder thread.
    pub fn spawn(
        tcp_port: u16,
        discovery_port: u16,
        mode: &'static str,
        panel_count: Arc<AtomicUsize>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let (sock, listening) = match UdpSocket::bind(("0.0.0.0", discovery_port)) {
                Ok(s) => (s, true),
                Err(e) => {
                    eprintln!(
                        "[schorl-native] LAN discovery bind 0.0.0.0:{discovery_port} failed ({e}); falling back to broadcast-only"
                    );
                    match UdpSocket::bind(("0.0.0.0", 0)) {
                        Ok(s) => (s, false),
                        Err(e2) => {
                            eprintln!("[schorl-native] LAN discovery UDP unavailable: {e2}");
                            return;
                        }
                    }
                }
            };
            let _ = sock.set_broadcast(true);
            let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
            let hostname = read_hostname();
            let bcast_addr = SocketAddr::from(([255, 255, 255, 255], discovery_port));
            eprintln!(
                "[schorl-native] LAN Wi-Fi discovery active: udp/{discovery_port} (listen={listening}, beacon->tcp/{tcp_port}, host={hostname})"
            );

            let mut last_bcast = Instant::now() - Duration::from_secs(5);
            let mut buf = [0u8; 256];
            while !stop_bg.load(Ordering::Relaxed) {
                if last_bcast.elapsed() >= Duration::from_secs(1) {
                    let payload = format_beacon_payload(
                        tcp_port,
                        &hostname,
                        mode,
                        panel_count.load(Ordering::Relaxed),
                    );
                    let _ = sock.send_to(payload.as_bytes(), bcast_addr);
                    last_bcast = Instant::now();
                }
                if listening {
                    if let Ok((n, src)) = sock.recv_from(&mut buf)
                        && let Ok(text) = std::str::from_utf8(&buf[..n])
                        && text.trim_start().starts_with(DISCOVER_MAGIC)
                    {
                        let payload = format_beacon_payload(
                            tcp_port,
                            &hostname,
                            mode,
                            panel_count.load(Ordering::Relaxed),
                        );
                        let _ = sock.send_to(payload.as_bytes(), src);
                    }
                } else {
                    thread::sleep(Duration::from_millis(200));
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for LanDiscoveryBeacon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_advertisement_skips_loopback_and_enables_wildcard_or_lan() {
        assert!(!should_advertise_lan("127.0.0.1:27189"));
        assert!(!should_advertise_lan("localhost:27189"));
        assert!(!should_advertise_lan("[::1]:27189"));
        assert!(should_advertise_lan("0.0.0.0:27189"));
        assert!(should_advertise_lan("192.168.11.10:27189"));
        assert!(should_advertise_lan("[::]:27189"));
    }

    #[test]
    fn beacon_payload_roundtrip_and_invalid_rejection() {
        let formatted = format_beacon_payload(27189, "nixos", "mirror", 3);
        let parsed = parse_beacon_payload(&formatted).expect("valid beacon");
        assert_eq!(
            parsed,
            BeaconInfo {
                tcp_port: 27189,
                hostname: "nixos".to_owned(),
                mode: "mirror".to_owned(),
                panels: 3,
            }
        );

        assert!(parse_beacon_payload("WRONG_PREFIX port=27189").is_none());
        assert!(parse_beacon_payload("SCHORL_BEACON_V1 port=0 host=nixos").is_none());
        assert!(parse_beacon_payload("SCHORL_BEACON_V1 host=nixos").is_none());
        assert!(parse_beacon_payload("").is_none());
    }
}
