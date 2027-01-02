//! Finds phones that can project: every address leased on the car hotspot, plus the gateway of the Wi-Fi the car
//! joined (the phone itself, when the car uses the phone's hotspot).
//!
//! Probing repeats for as long as the phone stays reachable, because people usually join the Wi-Fi first and open
//! the EVUI app later.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use evui_carlife::{PORT_COMMAND, PORT_DISCOVERY_UDP, is_carlife_discovery_beacon};
use evui_media_bus::ProtocolKind;
use serde::Deserialize;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::store::ProjectionMode;

pub const EVUI_DISCOVERY_PORT: u16 = 8786;
const PROBE_INTERVAL: Duration = Duration::from_millis(2500);
/// Right after a phone joined, while its driver waits for the picture.
const EAGER_INTERVAL: Duration = Duration::from_millis(1000);
const EAGER_FOR: Duration = Duration::from_secs(30);
/// A phone uses its new address a moment after it got it.
const ADDRESS_SETTLES: Duration = Duration::from_millis(300);
const PROBE_TIMEOUT: Duration = Duration::from_millis(900);
const MAX_RESPONSE_BYTES: u64 = 16 * 1024;
/// How long a passive UDP `:7999` `"CarlifeHost"` beacon keeps a CarLife peer fresh without touching TCP `:7240`.
const CARLIFE_BEACON_TTL: Duration = Duration::from_secs(12);
/// Backoff before re-probing TCP `:7240` if a previous pre-connected socket went unused (e.g. phone dismissed or backing off).
const UNADOPTED_TCP_COOLDOWN: Duration = Duration::from_secs(15);

/// Holds a fallback-probed CarLife `:7240` `TcpStream` so `Hub::start` can adopt it directly
/// instead of closing `:7240` (which tears down single-accept CarLife listeners on the phone).
#[derive(Clone, Default)]
pub struct PreconnectedSocket(Arc<Mutex<Option<TcpStream>>>);

impl PreconnectedSocket {
    pub fn new(stream: TcpStream) -> Self {
        Self(Arc::new(Mutex::new(Some(stream))))
    }

    pub fn take(&self) -> Option<TcpStream> {
        self.0.lock().ok().and_then(|mut g| g.take())
    }

    pub fn is_present(&self) -> bool {
        self.0.lock().ok().is_some_and(|g| g.is_some())
    }
}

impl std::fmt::Debug for PreconnectedSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has = self.0.lock().ok().is_some_and(|g| g.is_some());
        f.debug_tuple("PreconnectedSocket").field(&has).finish()
    }
}

impl PartialEq for PreconnectedSocket {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for PreconnectedSocket {}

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
    pub preconnected_cmd: PreconnectedSocket,
}

impl FoundPhone {
    pub fn take_preconnected_cmd(&self) -> Option<TcpStream> {
        self.preconnected_cmd.take()
    }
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

async fn sync_beacon_listener(
    carlife_on: bool,
    force_rebind: bool,
    task: &mut Option<JoinHandle<()>>,
    beacon_tx: &mpsc::UnboundedSender<Ipv4Addr>,
) {
    if force_rebind || !carlife_on {
        if let Some(h) = task.take() {
            h.abort();
            let _ = h.await;
        }
    }
    if carlife_on && task.is_none() {
        *task = Some(tokio::spawn(listen_carlife_beacons(beacon_tx.clone())));
    }
}

/// `leases` is the live set of hotspot clients. While `busy` is true (a session is running) nothing is probed.
/// Probing and UDP `:7999` CarLife listening are strictly gated by `mode` so disabled protocols stay completely idle;
/// bumping `restart` resets cached beacons, cleanly awaits + rebinds UDP `:7999` with `SO_REUSEADDR`, and triggers an immediate rescan.
pub async fn run_link_scan(
    mut leases: watch::Receiver<BTreeSet<Ipv4Addr>>,
    busy: watch::Receiver<bool>,
    mut mode: watch::Receiver<ProjectionMode>,
    mut restart: watch::Receiver<u64>,
    suppress_carlife_tcp: watch::Receiver<BTreeSet<Ipv4Addr>>,
    found: mpsc::Sender<Scan>,
) {
    let (beacon_tx, mut beacon_rx) = mpsc::unbounded_channel::<Ipv4Addr>();
    let mut beacon_task: Option<JoinHandle<()>> = None;

    let init_mode = *mode.borrow();
    sync_beacon_listener(
        init_mode.allows_phone(ProtocolKind::CarLife),
        false,
        &mut beacon_task,
        &beacon_tx,
    )
    .await;

    let mut carlife_beacons: HashMap<Ipv4Addr, Instant> = HashMap::new();
    let mut known_carlife_tcp: BTreeSet<Ipv4Addr> = BTreeSet::new();
    let mut prev_preconnected: HashMap<Ipv4Addr, PreconnectedSocket> = HashMap::new();
    let mut tcp_cooldown_until: HashMap<Ipv4Addr, Instant> = HashMap::new();
    let mut eager_until = Instant::now() + EAGER_FOR;
    let mut next = Instant::now();

    let close_unadopted = |map: &mut HashMap<Ipv4Addr, PreconnectedSocket>| {
        for (_, sock) in map.drain() {
            if sock.is_present() {
                let _ = sock.take();
            }
        }
    };

    loop {
        let cur_mode = *mode.borrow();
        let evui_on = cur_mode.allows_phone(ProtocolKind::Evui);
        let carlife_on = cur_mode.allows_phone(ProtocolKind::CarLife);

        if !evui_on && !carlife_on {
            carlife_beacons.clear();
            known_carlife_tcp.clear();
            close_unadopted(&mut prev_preconnected);
            tcp_cooldown_until.clear();
            while beacon_rx.try_recv().is_ok() {}
            let leased = leases.borrow().clone();
            let neighbours = std::fs::read_to_string("/proc/net/arp").unwrap_or_default();
            let joined = parse_neighbours(&neighbours).iter().any(|ip| leased.contains(ip));
            if found.send(Scan { phones: Vec::new(), joined }).await.is_err() {
                if let Some(h) = beacon_task.take() {
                    h.abort();
                    let _ = h.await;
                }
                return;
            }
            tokio::select! {
                r = mode.changed() => {
                    if r.is_err() { break; }
                    let m = *mode.borrow_and_update();
                    sync_beacon_listener(m.allows_phone(ProtocolKind::CarLife), false, &mut beacon_task, &beacon_tx).await;
                    eager_until = Instant::now() + EAGER_FOR;
                    next = Instant::now();
                }
                r = restart.changed() => {
                    if r.is_err() { break; }
                    let _ = restart.borrow_and_update();
                    let m = *mode.borrow();
                    sync_beacon_listener(m.allows_phone(ProtocolKind::CarLife), true, &mut beacon_task, &beacon_tx).await;
                    eager_until = Instant::now() + EAGER_FOR;
                    next = Instant::now();
                }
                r = leases.changed() => {
                    if r.is_err() { break; }
                }
            }
            continue;
        }

        tokio::select! {
            () = tokio::time::sleep_until(next) => {}
            Ok(()) = leases.changed() => {
                eager_until = Instant::now() + EAGER_FOR;
                tokio::time::sleep(ADDRESS_SETTLES).await;
            }
            Ok(()) = mode.changed() => {
                let m = *mode.borrow_and_update();
                sync_beacon_listener(m.allows_phone(ProtocolKind::CarLife), false, &mut beacon_task, &beacon_tx).await;
                if !m.allows_phone(ProtocolKind::CarLife) {
                    carlife_beacons.clear();
                    known_carlife_tcp.clear();
                    close_unadopted(&mut prev_preconnected);
                    tcp_cooldown_until.clear();
                    while beacon_rx.try_recv().is_ok() {}
                }
                eager_until = Instant::now() + EAGER_FOR;
            }
            Ok(()) = restart.changed() => {
                let _ = restart.borrow_and_update();
                carlife_beacons.clear();
                known_carlife_tcp.clear();
                close_unadopted(&mut prev_preconnected);
                tcp_cooldown_until.clear();
                while beacon_rx.try_recv().is_ok() {}
                let m = *mode.borrow();
                sync_beacon_listener(m.allows_phone(ProtocolKind::CarLife), true, &mut beacon_task, &beacon_tx).await;
                eager_until = Instant::now() + EAGER_FOR;
            }
            Some(ip) = beacon_rx.recv(), if carlife_on => {
                let is_new = !carlife_beacons.contains_key(&ip);
                carlife_beacons.insert(ip, Instant::now());
                while let Ok(more_ip) = beacon_rx.try_recv() {
                    carlife_beacons.insert(more_ip, Instant::now());
                }
                if !is_new && Instant::now() < next {
                    continue;
                }
                eager_until = Instant::now() + EAGER_FOR;
            }
        }
        let cur_mode = *mode.borrow();
        let evui_on = cur_mode.allows_phone(ProtocolKind::Evui);
        let carlife_on = cur_mode.allows_phone(ProtocolKind::CarLife);
        if !evui_on && !carlife_on {
            continue;
        }
        if carlife_on {
            while let Ok(ip) = beacon_rx.try_recv() {
                carlife_beacons.insert(ip, Instant::now());
            }
            let now = Instant::now();
            carlife_beacons.retain(|_, seen| now.duration_since(*seen) <= CARLIFE_BEACON_TTL);
        } else {
            carlife_beacons.clear();
            known_carlife_tcp.clear();
            close_unadopted(&mut prev_preconnected);
            tcp_cooldown_until.clear();
            while beacon_rx.try_recv().is_ok() {}
        }

        let now = Instant::now();
        next = now + if now < eager_until { EAGER_INTERVAL } else { PROBE_INTERVAL };
        if *busy.borrow() {
            close_unadopted(&mut prev_preconnected);
            continue;
        }
        // If a previous TCP :7240 fallback socket was NOT adopted by Hub, close it and stop hammering :7240
        // during cooldown while still keeping the phone visible in `known_carlife_tcp` for Hub/UI state.
        for (ip, sock) in prev_preconnected.drain() {
            if sock.is_present() {
                let _ = sock.take();
                tcp_cooldown_until.insert(ip, now + UNADOPTED_TCP_COOLDOWN);
            }
        }
        tcp_cooldown_until.retain(|_, until| *until > now);
        let suppressed_tcp = suppress_carlife_tcp.borrow().clone();

        let leased = leases.borrow().clone();
        let pre_arp = parse_neighbours(&std::fs::read_to_string("/proc/net/arp").unwrap_or_default());
        known_carlife_tcp.retain(|ip| leased.contains(ip) && (pre_arp.is_empty() || pre_arp.contains(ip)));
        let mut candidates = leased.clone();
        if evui_on {
            candidates.extend(wifi_gateways());
        }
        if carlife_on {
            candidates.extend(carlife_beacons.keys().copied());
        }
        let probes: Vec<_> = candidates
            .into_iter()
            .map(|ip| {
                let has_beacon = carlife_on && carlife_beacons.contains_key(&ip);
                let on_hotspot = leased.contains(&ip);
                let allow_carlife_tcp = carlife_on
                    && on_hotspot
                    && !suppressed_tcp.contains(&ip)
                    && !tcp_cooldown_until.contains_key(&ip);
                let assume_known_carlife_tcp = carlife_on && on_hotspot && known_carlife_tcp.contains(&ip);
                tokio::spawn(probe_phone(
                    ip,
                    has_beacon,
                    evui_on,
                    carlife_on,
                    allow_carlife_tcp,
                    assume_known_carlife_tcp,
                ))
            })
            .collect();
        let mut phones = Vec::new();
        for p in probes {
            if let Ok(found_list) = p.await {
                for phone in found_list {
                    if phone.protocol == ProtocolKind::CarLife && phone.preconnected_cmd.is_present() {
                        known_carlife_tcp.insert(phone.ip);
                        prev_preconnected.insert(phone.ip, phone.preconnected_cmd.clone());
                    }
                    phones.push(phone);
                }
            }
        }
        // Leases stay after a phone has left. Probing just made the kernel look for each one, so its table is current.
        let neighbours = std::fs::read_to_string("/proc/net/arp").unwrap_or_default();
        let post_arp = parse_neighbours(&neighbours);
        if !post_arp.is_empty() {
            known_carlife_tcp.retain(|ip| leased.contains(ip) && post_arp.contains(ip));
        }
        let joined = post_arp.iter().any(|ip| leased.contains(ip))
            || (carlife_on && !carlife_beacons.is_empty());
        if found.send(Scan { phones, joined }).await.is_err() {
            break;
        }
    }
    if let Some(h) = beacon_task.take() {
        h.abort();
        let _ = h.await;
    }
}

fn bind_carlife_udp_socket() -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    sock.set_broadcast(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), PORT_DISCOVERY_UDP).into())?;
    UdpSocket::from_std(sock.into())
}

async fn listen_carlife_beacons(out: mpsc::UnboundedSender<Ipv4Addr>) {
    const BACKOFF_SECS: [u64; 5] = [1, 2, 5, 15, 30];
    let mut attempt = 0usize;
    let mut last_err = String::new();
    let sock = loop {
        match bind_carlife_udp_socket() {
            Ok(s) => break s,
            Err(e) => {
                let delay = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
                attempt = attempt.saturating_add(1);
                let err_str = e.to_string();
                if err_str != last_err {
                    tracing::warn!(port = PORT_DISCOVERY_UDP, delay_s = delay, "CarLife UDP discovery bind failed ({err_str}); backing off");
                    last_err = err_str;
                } else {
                    tracing::debug!(port = PORT_DISCOVERY_UDP, delay_s = delay, "CarLife UDP discovery bind retry failed ({err_str})");
                }
                tokio::time::sleep(Duration::from_secs(delay)).await;
                if out.is_closed() {
                    return;
                }
            }
        }
    };
    let mut buf = [0u8; 512];
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, SocketAddr::V4(peer))) => {
                let ip = *peer.ip();
                if (ip.is_private() || ip.is_link_local())
                    && !ip.is_loopback()
                    && is_carlife_discovery_beacon(&buf[..n])
                    && out.send(ip).is_err()
                {
                    return;
                }
            }
            Ok(_) => {}
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

fn carlife_found_phone(ip: Ipv4Addr, preconnected_cmd: PreconnectedSocket) -> FoundPhone {
    FoundPhone {
        ip,
        protocol: ProtocolKind::CarLife,
        device_id: format!("carlife-{ip}"),
        name: "CarLife / CarWith 手机".to_owned(),
        signal_port: PORT_COMMAND,
        casting_enabled: true,
        clock_offset_ms: 0,
        preconnected_cmd,
    }
}

async fn probe_phone(
    ip: Ipv4Addr,
    has_carlife_beacon: bool,
    evui_on: bool,
    carlife_on: bool,
    allow_carlife_tcp: bool,
    assume_known_carlife_tcp: bool,
) -> Vec<FoundPhone> {
    let mut out = Vec::new();
    // When a passive UDP `:7999` `"CarlifeHost"` beacon was just observed from `ip`, avoid stalling
    // for the full 900ms EVUI probe timeout AND never let an idle EVUI app (`casting_enabled == false`)
    // shadow active CarWith / CarLife discovery on the same phone.
    if carlife_on && has_carlife_beacon {
        let carlife = carlife_found_phone(ip, PreconnectedSocket::default());
        if evui_on
            && let Ok(Some(evui)) =
                tokio::time::timeout(Duration::from_millis(180), probe_evui(ip, EVUI_DISCOVERY_PORT)).await
        {
            if evui.casting_enabled {
                // Only emit EVUI when EVUI casting is actively enabled on the same IP so Hub auto-connect
                // and manual disconnect hold-back stay consistent with the non-beacon path.
                out.push(evui);
            } else {
                out.push(carlife);
                out.push(evui);
            }
            return out;
        }
        out.push(carlife);
        return out;
    }

    let evui = if evui_on {
        probe_evui(ip, EVUI_DISCOVERY_PORT).await
    } else {
        None
    };
    if let Some(ref e) = evui
        && e.casting_enabled
    {
        out.push(e.clone());
        return out;
    }

    // Fallback for hotspot clients that suppress UDP broadcasts: only connect `:7240` when not suppressed/backing off,
    // and retain previously confirmed `:7240` phones as non-preconnected entries while suppressed/in cooldown so Hub's
    // hold-back, retry backoff, and manual Connect/Retry keep working without hammering `:7240`.
    if allow_carlife_tcp {
        let addr = SocketAddr::new(IpAddr::V4(ip), PORT_COMMAND);
        if let Ok(Ok(stream)) = tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(addr)).await {
            out.push(carlife_found_phone(ip, PreconnectedSocket::new(stream)));
        }
    } else if carlife_on && assume_known_carlife_tcp {
        out.push(carlife_found_phone(ip, PreconnectedSocket::default()));
    }
    if let Some(e) = evui {
        out.push(e);
    }
    out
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
        preconnected_cmd: PreconnectedSocket::default(),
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
        let (mode_tx, mode_rx) = watch::channel(ProjectionMode::Auto);
        let (restart_tx, restart_rx) = watch::channel(0u64);
        let (_suppress_tx, suppress_rx) = watch::channel(BTreeSet::new());
        let (found, mut scans) = mpsc::channel(2);
        tokio::spawn(run_link_scan(seen, busy, mode_rx, restart_rx, suppress_rx, found));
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
        // Switching to CarPlay pauses active probing and emits an empty scan cleanly.
        mode_tx.send_replace(ProjectionMode::CarPlay);
        let paused = tokio::time::timeout(Duration::from_secs(2), scans.recv()).await.unwrap().unwrap();
        assert!(paused.phones.is_empty());
        // Switching back to EVUI and triggering restart immediately triggers a fresh scan.
        mode_tx.send_replace(ProjectionMode::Evui);
        let _ = tokio::time::timeout(Duration::from_secs(2), scans.recv()).await.unwrap().unwrap();
        restart_tx.send_modify(|g| *g += 1);
        let _ = tokio::time::timeout(Duration::from_secs(2), scans.recv()).await.unwrap().unwrap();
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
