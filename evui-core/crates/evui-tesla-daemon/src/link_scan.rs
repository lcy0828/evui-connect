//! Finds phones that can project: every address leased on the car hotspot, plus the gateway of the Wi-Fi the car
//! joined (the phone itself, when the car uses the phone's hotspot).
//!
//! Probing repeats for as long as the phone stays reachable, because people usually join the Wi-Fi first and open
//! the EVUI app later.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use evui_carlife::PORT_COMMAND;
use evui_media_bus::ProtocolKind;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

pub const EVUI_DISCOVERY_PORT: u16 = 8786;
const PROBE_INTERVAL: Duration = Duration::from_millis(2500);
/// Right after a phone joined, while its driver waits for the picture.
const EAGER_INTERVAL: Duration = Duration::from_millis(1000);
const EAGER_FOR: Duration = Duration::from_secs(30);
/// A phone uses its new address a moment after it got it.
const ADDRESS_SETTLES: Duration = Duration::from_millis(300);
const PROBE_TIMEOUT: Duration = Duration::from_millis(900);
const MAX_RESPONSE_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundPhone {
    pub ip: Ipv4Addr,
    pub protocol: ProtocolKind,
    pub device_id: String,
    pub name: String,
    pub signal_port: u16,
    /// `false` while the phone has not switched casting on; connecting would only be refused.
    pub casting_enabled: bool,
    pub clock_offset_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub phones: Vec<FoundPhone>,
    /// Someone is on the car hotspot, whether or not an app answers there yet.
    pub joined: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    product: String,
    device_id: String,
    device_name: String,
    endpoint: String,
    casting_enabled: Option<bool>,
}

/// `leases` is the live set of hotspot clients. While `busy` is true (a session is running) nothing is probed.
pub async fn run_link_scan(
    mut leases: watch::Receiver<BTreeSet<Ipv4Addr>>,
    busy: watch::Receiver<bool>,
    found: mpsc::Sender<Scan>,
) {
    let mut eager_until = Instant::now() + EAGER_FOR;
    let mut next = Instant::now();
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(next) => {}
            Ok(()) = leases.changed() => {
                eager_until = Instant::now() + EAGER_FOR;
                tokio::time::sleep(ADDRESS_SETTLES).await;
            }
        }
        next = Instant::now() + if Instant::now() < eager_until { EAGER_INTERVAL } else { PROBE_INTERVAL };
        if *busy.borrow() {
            continue;
        }
        let leased = leases.borrow().clone();
        let mut candidates = leased.clone();
        candidates.extend(wifi_gateways());
        let probes: Vec<_> = candidates
            .into_iter()
            .map(|ip| tokio::spawn(probe_phone(ip, leased.contains(&ip))))
            .collect();
        let mut phones = Vec::new();
        for p in probes {
            if let Ok(Some(phone)) = p.await {
                phones.push(phone);
            }
        }
        // Leases stay after a phone has left. Probing just made the kernel look for each one, so its table is current.
        let neighbours = std::fs::read_to_string("/proc/net/arp").unwrap_or_default();
        let joined = parse_neighbours(&neighbours).iter().any(|ip| leased.contains(ip));
        if found.send(Scan { phones, joined }).await.is_err() {
            return;
        }
    }
}

async fn probe_phone(ip: Ipv4Addr, on_hotspot: bool) -> Option<FoundPhone> {
    if let Some(phone) = probe_evui(ip, EVUI_DISCOVERY_PORT).await {
        return Some(phone);
    }
    // Only a phone that joined our own hotspot is asked for CarLife; a Wi-Fi gateway may be someone's router.
    let addr = SocketAddr::new(IpAddr::V4(ip), PORT_COMMAND);
    if on_hotspot && matches!(tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(addr)).await, Ok(Ok(_))) {
        return Some(FoundPhone {
            ip,
            protocol: ProtocolKind::CarLife,
            device_id: format!("carlife-{ip}"),
            name: "CarLife 手机".to_owned(),
            signal_port: PORT_COMMAND,
            casting_enabled: true,
            clock_offset_ms: 0,
        });
    }
    None
}

pub async fn probe_evui(ip: Ipv4Addr, port: u16) -> Option<FoundPhone> {
    let raw = tokio::time::timeout(PROBE_TIMEOUT, async {
        let mut sock = TcpStream::connect((ip, port)).await.ok()?;
        let req = format!("GET /api/discovery HTTP/1.1\r\nHost: {ip}:{port}\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.ok()?;
        let mut raw = Vec::new();
        sock.take(MAX_RESPONSE_BYTES).read_to_end(&mut raw).await.ok()?;
        Some(raw)
    })
    .await
    .ok()??;
    parse_discovery(ip, &raw, evui_proto::now_epoch_ms())
}

fn parse_discovery(ip: Ipv4Addr, raw: &[u8], car_now_ms: u64) -> Option<FoundPhone> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    if head.split(' ').nth(1) != Some("200") {
        return None;
    }
    let manifest: Manifest = serde_json::from_slice(&raw[split + 4..]).ok()?;
    if manifest.product != "EVUI" || manifest.device_id.is_empty() {
        return None;
    }
    // Only the port is taken from the manifest: the host must stay the address that answered.
    let signal_port = manifest
        .endpoint
        .strip_prefix("ws://")
        .and_then(|rest| rest.split('/').next())
        .and_then(|authority| authority.rsplit_once(':'))
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(8787);
    let phone_now_ms = head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case("date").then(|| parse_http_date_ms(value.trim()))?
    });
    // `Date` has one-second resolution, so anything below two seconds is noise rather than drift.
    let clock_offset_ms = phone_now_ms
        .map(|p| p as i64 - car_now_ms as i64)
        .filter(|d| d.abs() > 2_000)
        .unwrap_or(0);
    let name: String = manifest.device_name.chars().filter(|c| !c.is_control()).take(40).collect();
    Some(FoundPhone {
        ip,
        protocol: ProtocolKind::Evui,
        device_id: manifest.device_id,
        name: if name.trim().is_empty() { "Android 手机".to_owned() } else { name },
        signal_port,
        casting_enabled: manifest.casting_enabled.unwrap_or(true),
        clock_offset_ms,
    })
}

/// `Sat, 26 Dec 2026 02:43:00 GMT` (RFC 9110 IMF-fixdate).
fn parse_http_date_ms(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace().skip(1);
    let day: i64 = parts.next()?.parse().ok()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|m| Some(*m) == value.split_whitespace().nth(2))? as i64
        + 1;
    let year: i64 = parts.nth(1)?.parse().ok()?;
    let mut hms = parts.next()?.split(':').map(|v| v.parse::<i64>().ok());
    let (h, m, s) = (hms.next()??, hms.next()??, hms.next()??);
    // Days since 1970-01-01 in the proleptic Gregorian calendar, counting years from March.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from((days * 86_400 + h * 3600 + m * 60 + s) * 1000).ok()
}

/// Default gateways reached through Wi-Fi interfaces, from `/proc/net/route`.
fn wifi_gateways() -> Vec<Ipv4Addr> {
    std::fs::read_to_string("/proc/net/route").map(|t| parse_wifi_gateways(&t)).unwrap_or_default()
}

fn parse_wifi_gateways(table: &str) -> Vec<Ipv4Addr> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 4 || !f[0].starts_with("wl") {
                return None;
            }
            // The kernel prints the address in host byte order (little-endian on this hardware).
            let gw = Ipv4Addr::from(u32::from_str_radix(f[2], 16).ok()?.to_le_bytes());
            (gw.is_private() || gw.is_link_local()).then_some(gw)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Addresses that answered the kernel's last ARP request, from `/proc/net/arp`.
fn parse_neighbours(table: &str) -> Vec<Ipv4Addr> {
    const COMPLETE: u32 = 0x2;
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let ip = fields.next()?.parse().ok()?;
            let flags = u32::from_str_radix(fields.nth(1)?.strip_prefix("0x")?, 16).ok()?;
            (flags & COMPLETE != 0).then_some(ip)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 10);

    fn response(date: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{date}Connection: close\r\n\r\n{body}").into_bytes()
    }

    #[test]
    fn reads_the_manifest_the_phone_serves() {
        let body = r#"{"product":"EVUI","schemaVersion":1,"deviceId":"d-1","deviceName":"小米 17","protocolVersion":1,
            "pairingMode":"phone-confirmation","castingEnabled":false,"endpoint":"ws://10.0.0.9:8787/ws/signal",
            "webUrl":"http://10.0.0.9:8786"}"#;
        // Phone clock 02:43:00, car clock two minutes behind.
        let raw = response("Date: Sat, 26 Dec 2026 02:43:00 GMT\r\n", body);
        let p = parse_discovery(IP, &raw, 1_798_252_980_000 - 120_000).unwrap();
        assert_eq!((p.ip, p.signal_port, p.name.as_str(), p.casting_enabled), (IP, 8787, "小米 17", false));
        assert_eq!(p.clock_offset_ms, 120_000);
        // Older phone builds send no Date header.
        assert_eq!(parse_discovery(IP, &response("", body), 5).unwrap().clock_offset_ms, 0);
    }

    #[test]
    fn ignores_routers_and_other_web_servers() {
        assert!(parse_discovery(IP, &response("", "<html></html>"), 0).is_none());
        assert!(parse_discovery(IP, b"HTTP/1.1 404 Not Found\r\n\r\n{}", 0).is_none());
        assert!(parse_discovery(IP, b"", 0).is_none());
    }

    #[tokio::test]
    async fn a_phone_that_joins_is_looked_for_at_once() {
        let (leases, seen) = watch::channel(BTreeSet::new());
        let (_busy, busy) = watch::channel(false);
        let (found, mut scans) = mpsc::channel(1);
        tokio::spawn(run_link_scan(seen, busy, found));
        scans.recv().await.unwrap();
        for _ in 0..2 {
            // The second time it comes back to the address it had.
            let joined = Instant::now();
            leases.send_modify(|set| {
                set.insert(Ipv4Addr::LOCALHOST);
            });
            scans.recv().await.unwrap();
            assert!(joined.elapsed() < Duration::from_millis(900), "{:?}", joined.elapsed());
        }
    }

    #[test]
    fn a_phone_that_left_is_no_neighbour() {
        let table = "IP address       HW type     Flags       HW address            Mask     Device\n\
            192.168.49.10    0x1         0x2         3a:11:22:33:44:55     *        ve-evui0\n\
            192.168.49.11    0x1         0x0         00:00:00:00:00:00     *        ve-evui0\n";
        assert_eq!(parse_neighbours(table), [IP]);
        assert!(parse_neighbours("").is_empty());
    }

    #[test]
    fn finds_the_phone_hotspot_gateway_and_skips_cellular() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
            eth0.2\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\n\
            wlan0\t00000000\t012BA8C0\t0003\t0\t0\t0\t00000000\n\
            wlan0\t002BA8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n";
        assert_eq!(parse_wifi_gateways(table), [Ipv4Addr::new(192, 168, 43, 1)]);
    }
}
