//! The car's own hotspot: an extra access point interface next to the car's Wi-Fi connection.
//!
//! - The name `ve-evui0` is on ConnMan's `NetworkInterfaceBlacklist`, so the car's network manager leaves it alone.
//! - Whenever the car sleeps or resets Wi-Fi it unloads the driver, which takes this interface with it. [`run`]
//!   therefore watches the hotspot and builds it again for as long as the daemon runs.
//! - Phones may reach DHCP and the CarPlay port only; everything else on the car is closed to them.

mod dhcp;
mod radio;
mod supplicant;

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, timeout};
use zbus::Connection;

pub const SOFTAP_IFACE: &str = "ve-evui0";
pub const SOFTAP_IPV4: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 1);
/// Firewall-allowed dynamic port span above `carplay_port` (TCP + UDP) for AirPlay event/video/timing/keepalive/audio.
pub const CARPLAY_PORT_SPAN: u16 = 19;
const STATION_IFACE: &str = "wlan0";
const FIREWALL_CHAIN: &str = "EVUI_AP";

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// The BCM4359 driver needs up to 10 s before it reports that beaconing failed.
const RADIO_TIMEOUT: Duration = Duration::from_secs(12);
const CHECK_INTERVAL: Duration = Duration::from_secs(3);
const RETRY_DELAYS: [u64; 5] = [3, 5, 10, 30, 60];

#[derive(Clone, Debug)]
pub struct HotspotConfig {
    pub ssid: String,
    pub passphrase: String,
    pub carplay_port: u16,
}

impl HotspotConfig {
    pub fn check(&self) -> Result<(), &'static str> {
        if !(1..=32).contains(&self.ssid.len()) {
            return Err("the hotspot name must be 1 to 32 bytes long");
        }
        if !(8..=63).contains(&self.passphrase.len()) || !self.passphrase.bytes().all(|b| (0x20..0x7F).contains(&b)) {
            return Err("the hotspot password must be 8 to 63 ASCII characters");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HotspotStatus {
    /// Not wanted.
    #[default]
    Off,
    Starting,
    Ready { ssid: String, passphrase: String, channel: u8 },
    /// Comes back by itself, e.g. when the car switches its Wi-Fi on again. The text is for the driver.
    Waiting(String),
    /// This car cannot do it.
    Unsupported(String),
}

#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error("the car's Wi-Fi is off")]
    WifiOff,
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("no channel is free for a hotspot")]
    NoChannel,
    #[error("{0}")]
    Failed(String),
}

impl From<zbus::Error> for StartError {
    fn from(e: zbus::Error) -> Self {
        Self::Failed(format!("wpa_supplicant: {e}"))
    }
}

impl From<std::io::Error> for StartError {
    fn from(e: std::io::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotspotControl {
    SetEnabled(bool),
    SetShareCellular(bool),
}

/// Keeps the built-in car hotspot up while enabled, reacting to live enable/disable control requests,
/// and removes every trace of it when disabled or when `stop` turns true.
pub async fn run(
    cfg: HotspotConfig,
    leases: watch::Sender<BTreeSet<Ipv4Addr>>,
    status: watch::Sender<HotspotStatus>,
    mut control_rx: mpsc::UnboundedReceiver<HotspotControl>,
    mut stop: watch::Receiver<bool>,
) {
    let fixed = leases.borrow().clone();
    let mut enabled = true;
    loop {
        if *stop.borrow() {
            break;
        }
        if enabled {
            let mut next_enabled = enabled;
            tokio::select! {
                () = keep_up(&cfg, &leases, &status) => {
                    // Unsupported hardware returned early; wait for explicit stop or re-enable.
                    enabled = false;
                    continue;
                }
                ctrl = control_rx.recv() => {
                    if let Some(HotspotControl::SetEnabled(v)) = ctrl {
                        next_enabled = v;
                    }
                }
                _ = stop.wait_for(|s| *s) => break,
            }
            if !next_enabled {
                remove_everything().await;
                leases.send_if_modified(|cur| std::mem::replace(cur, fixed.clone()) != fixed);
                status.send_if_modified(|cur| std::mem::replace(cur, HotspotStatus::Off) != HotspotStatus::Off);
            }
            enabled = next_enabled;
        } else {
            tokio::select! {
                ctrl = control_rx.recv() => {
                    match ctrl {
                        Some(HotspotControl::SetEnabled(true)) => enabled = true,
                        Some(HotspotControl::SetEnabled(false) | HotspotControl::SetShareCellular(_)) => {}
                        None => break,
                    }
                }
                _ = stop.wait_for(|s| *s) => break,
            }
        }
    }
    remove_everything().await;
}

#[derive(Deserialize)]
struct ExternalHotspotState {
    pid: u32,
    state: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    ssid: String,
    #[serde(default)]
    passphrase: String,
    #[serde(default)]
    channel: u8,
    #[serde(default)]
    share_cellular_active: bool,
    #[serde(default)]
    control_path: String,
    #[serde(default)]
    leases: Vec<Ipv4Addr>,
}

fn read_external_hotspot(path: &Path) -> Option<ExternalHotspotState> {
    let raw = std::fs::read(path).ok()?;
    let st: ExternalHotspotState = serde_json::from_slice(&raw).ok()?;
    if st.pid == 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    if !Path::new(&format!("/proc/{}", st.pid)).exists() {
        return None;
    }
    Some(st)
}

fn is_allowed_control_path(path: &Path, data_dir: &Path) -> bool {
    use std::path::Component;
    if !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || path.file_name().and_then(|n| n.to_str()) != Some("request.json")
    {
        return false;
    }
    path.starts_with(Path::new("/run/evuios/hotspot"))
        || data_dir.parent().is_some_and(|parent| path.starts_with(parent))
}

fn resolve_external_control_path(advertised: Option<&Path>, data_dir: &Path) -> Option<PathBuf> {
    if let Some(p) = advertised.filter(|p| !p.as_os_str().is_empty()) {
        if is_allowed_control_path(p, data_dir) {
            return Some(p.to_path_buf());
        }
        tracing::warn!(path = %p.display(), "ignoring out-of-scope advertised hotspot control_path");
    }
    // Backward compatibility with `evui.hotspot` 1.0.0/1.0.1 which only polls `$EVUIOS_DATA_DIR/files/request.json`.
    let parent = data_dir.parent()?;
    let entries = std::fs::read_dir(parent).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == "evui.hotspot" || name.starts_with("evui.hotspot@") {
            let path = entry.path().join("files/request.json");
            return Some(path);
        }
    }
    None
}

fn write_external_hotspot_request(target: &Path, ctrl: HotspotControl) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = target.with_extension("json.new");
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&tmp).map_err(|e| format!("open {}: {e}", tmp.display()))?;
    let payload = match ctrl {
        HotspotControl::SetEnabled(enabled) => format!(r#"{{"do":"set_enabled","enabled":{enabled}}}"#),
        HotspotControl::SetShareCellular(enabled) => format!(r#"{{"do":"set_share_cellular","enabled":{enabled}}}"#),
    };
    f.write_all(payload.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, target).map_err(|e| format!("rename {}: {e}", target.display()))?;
    Ok(())
}

/// Follows a standalone EvuiOS hotspot service (`evui.hotspot`) via its shared runtime JSON
/// (`/run/evuios/hotspot/state.json`), reusing its AP credentials, channel, cellular-share state, and DHCP leases
/// without touching `ve-evui0` or `EVUI_AP`, and forwarding enable/disable and cellular-share requests cleanly.
pub async fn follow_external(
    state_path: PathBuf,
    data_dir: PathBuf,
    leases: watch::Sender<BTreeSet<Ipv4Addr>>,
    status: watch::Sender<HotspotStatus>,
    share_cellular: watch::Sender<Option<bool>>,
    mut control_rx: mpsc::UnboundedReceiver<HotspotControl>,
    mut stop: watch::Receiver<bool>,
) {
    let fixed = leases.borrow().clone();
    let mut advertised_control: Option<PathBuf> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let (next_status, next_leases, next_share) = match read_external_hotspot(&state_path) {
            Some(ext) => {
                if !ext.control_path.is_empty() {
                    advertised_control = Some(PathBuf::from(ext.control_path));
                }
                let mut merged = fixed.clone();
                for ip in ext.leases {
                    merged.insert(ip);
                }
                let st = match ext.state.as_str() {
                    "ready" if !ext.ssid.is_empty() && !ext.passphrase.is_empty() => HotspotStatus::Ready {
                        ssid: ext.ssid,
                        passphrase: ext.passphrase,
                        channel: if ext.channel > 0 { ext.channel } else { 149 },
                    },
                    "starting" => HotspotStatus::Starting,
                    "waiting" => HotspotStatus::Waiting(ext.message),
                    "failed" => HotspotStatus::Unsupported(ext.message),
                    _ => HotspotStatus::Off,
                };
                (st, merged, Some(ext.share_cellular_active))
            }
            None => (HotspotStatus::Off, fixed.clone(), None),
        };
        status.send_if_modified(|cur| std::mem::replace(cur, next_status.clone()) != next_status);
        leases.send_if_modified(|cur| std::mem::replace(cur, next_leases.clone()) != next_leases);
        share_cellular.send_if_modified(|cur| std::mem::replace(cur, next_share) != next_share);

        let next_ctrl = tokio::select! {
            _ = tick.tick() => None,
            ctrl = control_rx.recv() => ctrl,
            _ = stop.wait_for(|s| *s) => return,
        };
        if let Some(ctrl) = next_ctrl {
            let Some(target) = resolve_external_control_path(advertised_control.as_deref(), &data_dir) else {
                tracing::warn!(?ctrl, "failed to control external car hotspot: 未找到车机热点控制通道（evui.hotspot）");
                continue;
            };
            // `evui.hotspot` polls & deletes `request.json` every 250 ms; wait briefly if an earlier
            // command is still pending so rapid back-to-back toggles don't clobber each other.
            let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(600);
            while target.exists() && tokio::time::Instant::now() < wait_deadline {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(30)) => {}
                    _ = stop.wait_for(|s| *s) => return,
                }
            }
            match write_external_hotspot_request(&target, ctrl) {
                Ok(()) => tracing::info!(?ctrl, path = %target.display(), "forwarded hotspot control to evui.hotspot"),
                Err(e) => tracing::warn!(?ctrl, "failed to control external car hotspot: {e}"),
            }
        }
    }
}

async fn keep_up(cfg: &HotspotConfig, leases: &watch::Sender<BTreeSet<Ipv4Addr>>, status: &watch::Sender<HotspotStatus>) {
    let fixed = leases.borrow().clone();
    let pool = Arc::new(Mutex::new(dhcp::RouterlessDhcpPool::new()));
    let mut failures = 0;
    status.send_replace(HotspotStatus::Starting);
    loop {
        let mut wait = Duration::from_secs(RETRY_DELAYS[failures.min(RETRY_DELAYS.len() - 1)]);
        match start(cfg).await {
            Ok((ap, sock, channel)) => {
                let since = Instant::now();
                status.send_replace(HotspotStatus::Ready {
                    ssid: cfg.ssid.clone(),
                    passphrase: cfg.passphrase.clone(),
                    channel,
                });
                let reason = tokio::select! {
                    r = ap.lost() => r.to_owned(),
                    r = dhcp::serve(sock, pool.clone(), leases.clone()) => format!("DHCP stopped: {r:?}"),
                };
                tracing::warn!("car hotspot went away ({reason}); building it again");
                leases.send_if_modified(|set| std::mem::replace(set, fixed.clone()) != fixed);
                failures = if since.elapsed() > Duration::from_secs(60) { 0 } else { failures + 1 };
                status.send_replace(HotspotStatus::Starting);
                wait = Duration::from_secs(1);
                if failures > 1 {
                    wait = Duration::from_secs(RETRY_DELAYS[failures.min(RETRY_DELAYS.len() - 1)]);
                }
            }
            Err(e) => {
                let text = match &e {
                    StartError::Unsupported(why) => {
                        tracing::error!("car hotspot is not possible on this car: {why}");
                        status.send_replace(HotspotStatus::Unsupported((*why).to_owned()));
                        return remove_everything().await;
                    }
                    StartError::WifiOff => "车机 Wi-Fi 没有打开。打开后热点会自动恢复",
                    StartError::NoChannel => "车机连接的 Wi-Fi 占用了热点不能使用的信道。断开它或换一个 Wi-Fi 后会自动恢复",
                    StartError::Failed(_) => "热点没有开起来，正在重试",
                };
                match e {
                    // Normal while the car sleeps: no growing delay, so the hotspot is back soon after waking up.
                    StartError::WifiOff => wait = CHECK_INTERVAL,
                    _ => {
                        tracing::error!("car hotspot failed to start: {e}");
                        failures += 1;
                    }
                }
                status.send_if_modified(|s| {
                    let next = HotspotStatus::Waiting(text.to_owned());
                    std::mem::replace(s, next) != *s
                });
            }
        }
        sleep(wait).await;
    }
}

struct LiveAp {
    supplicant: supplicant::AccessPoint,
    index: u32,
}

impl LiveAp {
    /// Returns why the hotspot is gone.
    async fn lost(&self) -> &'static str {
        let mut doubts = 0;
        loop {
            sleep(CHECK_INTERVAL).await;
            if interface_index() != Some(self.index) {
                return "the interface was removed";
            }
            match self.supplicant.is_up().await {
                Ok(true) => doubts = 0,
                // One look may fall into a channel switch or a busy bus.
                _ => doubts += 1,
            }
            if doubts == 3 {
                return "wpa_supplicant no longer runs it";
            }
        }
    }
}

async fn start(cfg: &HotspotConfig) -> Result<(LiveAp, tokio::net::UdpSocket, u8), StartError> {
    if Path::new("/sys/bus/platform/devices/TCU0001:00").exists() {
        return Err(StartError::Unsupported("这台车的 Wi-Fi 由通信模块控制，暂时不能开车机热点，请改用手机热点"));
    }
    let phy = wireless_phy().ok_or(StartError::WifiOff)?;
    let bus = supplicant::system_bus().await?;
    let owner = supplicant::owner(&bus).await?.ok_or(StartError::WifiOff)?;
    remove_everything().await;

    let candidates = frequencies(&phy).await?;
    install_firewall(cfg.carplay_port).await?;
    let mut last = StartError::NoChannel;
    for frequency in candidates {
        match start_on(cfg, &bus, &owner, &phy, frequency).await {
            Ok(live) => return Ok(live),
            Err(e) => {
                tracing::warn!("no hotspot on {frequency} MHz: {e}");
                remove_interface(Some(&bus)).await;
                last = e;
            }
        }
    }
    remove_everything().await;
    Err(last)
}

async fn frequencies(phy: &str) -> Result<Vec<u32>, StartError> {
    let station = command("iw", &["dev", STATION_IFACE, "link"]).await?;
    let info = command("iw", &["phy", phy, "info"]).await?;
    radio::plan(&station, &info).map_err(|e| match e {
        radio::PlanError::NoConcurrency => StartError::Unsupported("这台车的 Wi-Fi 芯片不能同时开热点，请改用手机热点"),
        radio::PlanError::NoChannel => StartError::NoChannel,
    })
}

async fn start_on(
    cfg: &HotspotConfig,
    bus: &Connection,
    owner: &str,
    phy: &str,
    frequency: u32,
) -> Result<(LiveAp, tokio::net::UdpSocket, u8), StartError> {
    // The BCM4359 driver never starts beaconing on an interface created as an access point; wpa_supplicant has to
    // switch an ordinary one over.
    let kind = if is_bcm4359() { "managed" } else { "__ap" };
    command("iw", &["phy", phy, "interface", "add", SOFTAP_IFACE, "type", kind]).await?;
    let index = interface_index().ok_or_else(|| StartError::Failed("the new interface disappeared".into()))?;
    // The firewall covers IPv4 only.
    if let Err(e) = std::fs::write(format!("/proc/sys/net/ipv6/conf/{SOFTAP_IFACE}/disable_ipv6"), "1") {
        tracing::warn!("IPv6 could not be switched off on {SOFTAP_IFACE}: {e}");
    }
    // Drivers run out of addresses of their own once wpa_supplicant has made its Wi-Fi Direct device, and hand out the
    // station's a second time. Two interfaces with one address cannot be up together.
    if let (Some(own), Some(station)) = (mac_address(SOFTAP_IFACE), mac_address(STATION_IFACE))
        && own == station
    {
        command("ip", &["link", "set", "dev", SOFTAP_IFACE, "address", &sibling_mac(station)]).await?;
    }
    command("ip", &["link", "set", "dev", SOFTAP_IFACE, "up"]).await?;
    command("ip", &["addr", "replace", "192.168.49.1/24", "broadcast", "192.168.49.255", "dev", SOFTAP_IFACE]).await?;

    let ap = supplicant::AccessPoint::request(bus, owner.to_owned(), SOFTAP_IFACE, &cfg.ssid, &cfg.passphrase, frequency).await?;
    let deadline = Instant::now() + RADIO_TIMEOUT;
    while !ap.is_up().await? {
        if Instant::now() >= deadline {
            return Err(StartError::Failed("the radio did not start in time".into()));
        }
        sleep(Duration::from_millis(200)).await;
    }
    let info = command("iw", &["dev", SOFTAP_IFACE, "info"]).await?;
    if !info.lines().any(|l| l.trim() == "type AP") {
        return Err(StartError::Failed("the driver did not switch the interface to an access point".into()));
    }
    let sock = dhcp::open_socket()?;
    // The driver may have moved the hotspot to the station's channel.
    let channel_line = info.lines().map(str::trim).find(|l| l.starts_with("channel ")).unwrap_or("channel unknown");
    let channel = parse_iw_channel(channel_line).unwrap_or_else(|| freq_mhz_to_channel(frequency));
    tracing::info!(ssid = %cfg.ssid, asked_mhz = frequency, channel, "car hotspot is up on {channel_line}");
    Ok((LiveAp { supplicant: ap, index }, sock, channel))
}

fn parse_iw_channel(line: &str) -> Option<u8> {
    line.strip_prefix("channel ")?.split_whitespace().next()?.parse().ok()
}

fn freq_mhz_to_channel(mhz: u32) -> u8 {
    match mhz {
        2412..=2472 => ((mhz - 2407) / 5) as u8,
        2484 => 14,
        5180..=5885 => ((mhz - 5000) / 5) as u8,
        _ => 149,
    }
}

/// For the readiness probe: what the hotspot would use right now.
pub async fn describe_hardware() -> Result<String, String> {
    let phy = wireless_phy().ok_or("no wireless hardware, or the car's Wi-Fi is off")?;
    let list = frequencies(&phy).await.map_err(|e| e.to_string())?;
    Ok(format!("SoftAP supported=true phy={phy} iface={SOFTAP_IFACE} frequencies_mhz={list:?} subnet={SOFTAP_IPV4}/24"))
}

fn wireless_phy() -> Option<String> {
    let target = std::fs::read_link(format!("/sys/class/net/{STATION_IFACE}/phy80211")).ok()?;
    target.file_name().and_then(|n| n.to_str()).map(str::to_owned)
}

fn is_bcm4359() -> bool {
    std::fs::read_to_string("/var/lib/wifi-bt-module-name").is_ok_and(|s| s.trim() == "BCM4359")
}

fn interface_index() -> Option<u32> {
    std::fs::read_to_string(format!("/sys/class/net/{SOFTAP_IFACE}/ifindex")).ok()?.trim().parse().ok()
}

fn mac_address(iface: &str) -> Option<[u8; 6]> {
    let text = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    let mut parts = text.trim().split(':').map(|p| u8::from_str_radix(p, 16).ok());
    let mut mac = [0; 6];
    for byte in &mut mac {
        *byte = parts.next()??;
    }
    Some(mac)
}

/// A locally administered address that stays the same for this car and differs from the Wi-Fi Direct one, for which
/// drivers set the bits 0x02 or 0x40.
fn sibling_mac(mut mac: [u8; 6]) -> String {
    mac[0] = (mac[0] | 0x02) ^ 0x20;
    mac.map(|b| format!("{b:02x}")).join(":")
}

async fn command(program: &str, args: &[&str]) -> Result<String, StartError> {
    let what = || format!("{program} {}", args.join(" "));
    // Service managers often leave the `sbin` directories out.
    let path = format!("/usr/sbin:/sbin:/usr/bin:/bin:{}", std::env::var("PATH").unwrap_or_default());
    let run = Command::new(program).args(args).env("PATH", path).stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let out = timeout(COMMAND_TIMEOUT, run).await.map_err(|_| StartError::Failed(format!("{} timed out", what())))??;
    if !out.status.success() {
        return Err(StartError::Failed(format!("{}: {}", what(), String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `-w`: other services on the car change rules too, and without waiting for the lock `iptables` just fails.
async fn iptables(args: &[&str]) -> Result<String, StartError> {
    command("iptables", &[&["-w", "3"], args].concat()).await
}

async fn install_firewall(carplay_port: u16) -> Result<(), StartError> {
    let port_end = carplay_port.saturating_add(CARPLAY_PORT_SPAN);
    let port_range = format!("{carplay_port}:{port_end}");
    let rules: [&[&str]; 9] = [
        &["-N", FIREWALL_CHAIN],
        &["-A", FIREWALL_CHAIN, "-p", "udp", "--dport", "67", "-j", "ACCEPT"],
        // mDNS discovery for Wireless CarPlay (`_airplay._tcp.local.` / `_carplay-ctrl._tcp.local.`).
        &["-A", FIREWALL_CHAIN, "-p", "udp", "--dport", "5353", "-j", "ACCEPT"],
        // CarPlay AirPlay RTSP (:7000) + dynamic TCP event/video streams (:7001..:7019).
        &["-A", FIREWALL_CHAIN, "-p", "tcp", "--dport", &port_range, "-j", "ACCEPT"],
        // CarPlay AirPlay UDP NTP timing, keepalive, and RTP/RTCP audio streams (:7000..:7019).
        &["-A", FIREWALL_CHAIN, "-p", "udp", "--dport", &port_range, "-j", "ACCEPT"],
        // Replies to connections the car opened towards the phone (EVUI :8787, CarLife :7240). Matching the TCP flag
        // instead of connection state works without the conntrack module.
        &["-A", FIREWALL_CHAIN, "-p", "tcp", "!", "--syn", "-j", "ACCEPT"],
        &["-A", FIREWALL_CHAIN, "-p", "icmp", "-j", "ACCEPT"],
        &["-A", FIREWALL_CHAIN, "-j", "DROP"],
        &["-I", "INPUT", "1", "-i", SOFTAP_IFACE, "-j", FIREWALL_CHAIN],
    ];
    for rule in rules {
        iptables(rule).await?;
    }
    Ok(())
}

async fn remove_firewall() {
    // `ACCEPT` is the rule earlier versions installed. More than one can be left after crashes.
    for target in [FIREWALL_CHAIN, "ACCEPT"] {
        while iptables(&["-D", "INPUT", "-i", SOFTAP_IFACE, "-j", target]).await.is_ok() {}
    }
    let _ = iptables(&["-F", FIREWALL_CHAIN]).await;
    let _ = iptables(&["-X", FIREWALL_CHAIN]).await;
}

async fn remove_interface(bus: Option<&Connection>) {
    if let Some(bus) = bus
        && let Err(e) = supplicant::forget_interface(bus, SOFTAP_IFACE).await
    {
        tracing::warn!("wpa_supplicant kept {SOFTAP_IFACE}: {e}");
    }
    if interface_index().is_none() {
        return;
    }
    if is_bcm4359() {
        // This driver refuses to delete an interface that is not an access point.
        let _ = command("ip", &["link", "set", "dev", SOFTAP_IFACE, "down"]).await;
        let _ = command("iw", &["dev", SOFTAP_IFACE, "set", "type", "__ap"]).await;
    }
    if let Err(e) = command("iw", &["dev", SOFTAP_IFACE, "del"]).await {
        tracing::warn!("{SOFTAP_IFACE} could not be removed: {e}");
    }
}

/// Works from names alone, so it also cleans up after a run that was killed.
async fn remove_everything() {
    remove_interface(supplicant::system_bus().await.ok().as_ref()).await;
    if interface_index().is_none() {
        remove_firewall().await;
    } else {
        tracing::error!("{SOFTAP_IFACE} is still there; its firewall stays in place");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sibling_mac_is_local_unicast_and_differs() {
        assert_eq!(super::sibling_mac([0x4C, 0xFC, 0xAA, 1, 2, 3]), "6e:fc:aa:01:02:03");
        assert_eq!(super::sibling_mac([0x02, 0, 0, 0, 0, 0]), "22:00:00:00:00:00");
    }

    #[test]
    fn parses_iw_channel_and_maps_5ghz_frequencies() {
        assert_eq!(super::parse_iw_channel("channel 149 (5745 MHz), width: 20 MHz"), Some(149));
        assert_eq!(super::parse_iw_channel("channel 36 (5180 MHz), width: 40 MHz"), Some(36));
        assert_eq!(super::parse_iw_channel("channel unknown"), None);
        assert_eq!(super::freq_mhz_to_channel(5745), 149);
        assert_eq!(super::freq_mhz_to_channel(5180), 36);
        assert_eq!(super::freq_mhz_to_channel(2437), 6);
    }

    #[tokio::test]
    async fn follow_external_tracks_shared_hotspot_state_and_leases() {
        let root = std::env::temp_dir().join(format!("evui-ext-hs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let connect_dir = root.join("evui.connect@abc");
        let hotspot_dir = root.join("evui.hotspot@abc");
        std::fs::create_dir_all(&connect_dir).unwrap();
        std::fs::create_dir_all(&hotspot_dir).unwrap();
        let path = root.join("state.json");
        let ctrl_file = root.join("request.json");
        let (leases_tx, mut leases_rx) = super::watch::channel(super::BTreeSet::new());
        let (status_tx, mut status_rx) = super::watch::channel(super::HotspotStatus::Off);
        let (share_tx, mut share_rx) = super::watch::channel(None);
        let (ctrl_tx, ctrl_rx) = super::mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = super::watch::channel(false);

        let task = tokio::spawn(super::follow_external(path.clone(), connect_dir.clone(), leases_tx, status_tx, share_tx, ctrl_rx, stop_rx));
        let pid = std::process::id();

        // Fallback sibling control path works even before advertised control_path is present.
        ctrl_tx.send(super::HotspotControl::SetEnabled(true)).unwrap();
        let fallback_req = hotspot_dir.join("files/request.json");
        for _ in 0..40 {
            if fallback_req.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(std::fs::read_to_string(&fallback_req).unwrap(), r#"{"do":"set_enabled","enabled":true}"#);

        std::fs::write(
            &path,
            format!(
                r#"{{"pid":{pid},"state":"ready","ssid":"EVUI-EXT","passphrase":"1234567890","channel":149,"share_cellular_active":true,"control_path":"{}","leases":["192.168.49.10"]}}"#,
                ctrl_file.display()
            ),
        )
        .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), status_rx.wait_for(|s| matches!(s, super::HotspotStatus::Ready { .. })))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            *status_rx.borrow(),
            super::HotspotStatus::Ready { ssid: "EVUI-EXT".into(), passphrase: "1234567890".into(), channel: 149 }
        );
        assert_eq!(*share_rx.borrow_and_update(), Some(true));
        assert!(leases_rx.borrow_and_update().contains(&super::Ipv4Addr::new(192, 168, 49, 10)));

        // Once control_path is advertised by evui.hotspot >= 1.0.2, toggle & cellular share requests go there.
        ctrl_tx.send(super::HotspotControl::SetShareCellular(false)).unwrap();
        for _ in 0..40 {
            if ctrl_file.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(std::fs::read_to_string(&ctrl_file).unwrap(), r#"{"do":"set_share_cellular","enabled":false}"#);
        let _ = std::fs::remove_file(&ctrl_file);
        ctrl_tx.send(super::HotspotControl::SetEnabled(false)).unwrap();
        for _ in 0..40 {
            if ctrl_file.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(std::fs::read_to_string(&ctrl_file).unwrap(), r#"{"do":"set_enabled","enabled":false}"#);

        std::fs::remove_file(&path).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), status_rx.wait_for(|s| *s == super::HotspotStatus::Off))
            .await
            .unwrap()
            .unwrap();
        stop_tx.send_replace(true);
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn advertised_control_path_rejects_traversal_and_foreign_paths() {
        let data_dir = std::path::Path::new("/opt/games/usr/evuios/data/evui.connect");
        assert!(super::is_allowed_control_path(
            std::path::Path::new("/run/evuios/hotspot/request.json"),
            data_dir
        ));
        assert!(super::is_allowed_control_path(
            std::path::Path::new("/opt/games/usr/evuios/data/evui.hotspot/files/request.json"),
            data_dir
        ));
        assert!(!super::is_allowed_control_path(
            std::path::Path::new("/run/evuios/hotspot/../../etc/request.json"),
            data_dir
        ));
        assert!(!super::is_allowed_control_path(
            std::path::Path::new("/etc/cron.d/request.json"),
            data_dir
        ));
        assert!(!super::is_allowed_control_path(
            std::path::Path::new("/run/evuios/hotspot/other.json"),
            data_dir
        ));
    }
}
