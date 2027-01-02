//! Pure `EvuiOS` car hotspot follower (`evui.hotspot` via `/run/evuios/hotspot/state.json`).
//!
//! Platform boundary:
//! - Wi-Fi AP interface lifecycle (`ve-evui0`), `wpa_supplicant` D-Bus control, routerless DHCP (`192.168.49.1/24`),
//!   and `EVUI_AP` / cellular NAT firewall rules belong exclusively to `EvuiOS` (`evui.hotspot`).
//! - `evui.connect` never manipulates network interfaces or `iptables`; it observes `/run/evuios/hotspot/state.json`
//!   for AP credentials, 5 GHz channel, cellular-sharing status, and DHCP client leases, and forwards user toggle
//!   requests through `evui.hotspot`'s validated control file.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::{mpsc, watch};

pub const DEFAULT_EXTERNAL_HOTSPOT: &str = "/run/evuios/hotspot/state.json";
pub const SOFTAP_IFACE: &str = "ve-evui0";
pub const SOFTAP_IPV4: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 1);
/// Dynamic port span above `carplay_port` (7001..=7017) for AirPlay event/video/timing/keepalive/audio.
pub const CARPLAY_PORT_SPAN: u16 = 17;
/// On-demand local HTTP port inside `evui.hotspot`'s `EVUI_AP` (`7000:7019`) allowlist for phone QR MFi cert upload.
pub const DEFAULT_TESLA_MFI_UPLOAD_PORT: u16 = 7018;
/// TCP port inside `evui.hotspot`'s `EVUI_AP` (`7000:7019`) allowlist reserved for Wireless Android Auto.
pub const DEFAULT_TESLA_ANDROID_AUTO_PORT: u16 = 7019;

/// Reads the active SoftAP interface BSSID (`XX:XX:XX:XX:XX:XX`) from sysfs for Wireless Android Auto `WifiInfoResponse`.
pub fn read_ap_bssid() -> Option<String> {
    let raw = std::fs::read_to_string(format!("/sys/class/net/{SOFTAP_IFACE}/address")).ok()?;
    let trimmed = raw.trim().to_ascii_uppercase();
    (trimmed.len() == 17 && trimmed.split(':').count() == 6).then_some(trimmed)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HotspotStatus {
    #[default]
    Off,
    Starting,
    Ready {
        ssid: String,
        passphrase: String,
        channel: u8,
    },
    /// Temporarily waiting (e.g. car Wi-Fi sleeping); recovers automatically.
    Waiting(String),
    /// Hardware cannot run a concurrent SoftAP.
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotspotControl {
    SetEnabled(bool),
    SetShareCellular(bool),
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
    let parent = data_dir.parent()?;
    let entries = std::fs::read_dir(parent).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == "evui.hotspot" || name.starts_with("evui.hotspot@") {
            return Some(entry.path().join("files/request.json"));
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
        HotspotControl::SetShareCellular(enabled) => {
            format!(r#"{{"do":"set_share_cellular","enabled":{enabled}}}"#)
        }
    };
    f.write_all(payload.as_bytes())
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, target).map_err(|e| format!("rename {}: {e}", target.display()))?;
    Ok(())
}

/// Follows `EvuiOS`'s standalone hotspot service (`evui.hotspot`) via `/run/evuios/hotspot/state.json`,
/// reusing its AP credentials, channel, cellular-share state, and DHCP leases while forwarding toggle requests.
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
    let mut ctrl_open = true;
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
                    "ready" if !ext.ssid.is_empty() && !ext.passphrase.is_empty() => {
                        HotspotStatus::Ready {
                            ssid: ext.ssid,
                            passphrase: ext.passphrase,
                            channel: if ext.channel > 0 { ext.channel } else { 149 },
                        }
                    }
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
            ctrl = control_rx.recv(), if ctrl_open => {
                if ctrl.is_none() {
                    ctrl_open = false;
                }
                ctrl
            }
            _ = stop.wait_for(|s| *s) => return,
        };
        if let Some(ctrl) = next_ctrl {
            let Some(target) = resolve_external_control_path(advertised_control.as_deref(), &data_dir) else {
                tracing::warn!(?ctrl, "failed to control EvuiOS hotspot: 未找到车机热点控制通道（evui.hotspot）");
                continue;
            };
            let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(600);
            while target.exists() && tokio::time::Instant::now() < wait_deadline {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(30)) => {}
                    _ = stop.wait_for(|s| *s) => return,
                }
            }
            match write_external_hotspot_request(&target, ctrl) {
                Ok(()) => tracing::info!(?ctrl, path = %target.display(), "forwarded hotspot control to evui.hotspot"),
                Err(e) => tracing::warn!(?ctrl, "failed to control EvuiOS hotspot: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn follow_external_tracks_shared_hotspot_state_and_leases() {
        let root = std::env::temp_dir().join(format!("evui-ext-hs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let connect_dir = root.join("evui.connect@abc");
        let hotspot_dir = root.join("evui.hotspot@abc");
        std::fs::create_dir_all(&connect_dir).unwrap();
        std::fs::create_dir_all(&hotspot_dir).unwrap();
        let path = root.join("state.json");
        let ctrl_file = root.join("/run/evuios/hotspot/request.json");
        let _ = ctrl_file;
        let sibling_ctrl = hotspot_dir.join("files/request.json");
        let (leases_tx, mut leases_rx) = watch::channel(BTreeSet::new());
        let (status_tx, mut status_rx) = watch::channel(HotspotStatus::Off);
        let (share_tx, mut share_rx) = watch::channel(None);
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);

        let task = tokio::spawn(follow_external(
            path.clone(),
            connect_dir.clone(),
            leases_tx,
            status_tx,
            share_tx,
            ctrl_rx,
            stop_rx,
        ));
        let pid = std::process::id();

        ctrl_tx.send(HotspotControl::SetEnabled(true)).unwrap();
        for _ in 0..40 {
            if sibling_ctrl.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&sibling_ctrl).unwrap(),
            r#"{"do":"set_enabled","enabled":true}"#
        );
        let _ = std::fs::remove_file(&sibling_ctrl);

        std::fs::write(
            &path,
            format!(
                r#"{{"pid":{pid},"state":"ready","ssid":"EVUI-EXT","passphrase":"1234567890","channel":149,"share_cellular_active":true,"control_path":"{}","leases":["192.168.49.10"]}}"#,
                sibling_ctrl.display()
            ),
        )
        .unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            status_rx.wait_for(|s| matches!(s, HotspotStatus::Ready { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            *status_rx.borrow(),
            HotspotStatus::Ready {
                ssid: "EVUI-EXT".into(),
                passphrase: "1234567890".into(),
                channel: 149
            }
        );
        assert_eq!(*share_rx.borrow_and_update(), Some(true));
        assert!(leases_rx.borrow_and_update().contains(&Ipv4Addr::new(192, 168, 49, 10)));

        ctrl_tx.send(HotspotControl::SetShareCellular(false)).unwrap();
        for _ in 0..40 {
            if sibling_ctrl.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&sibling_ctrl).unwrap(),
            r#"{"do":"set_share_cellular","enabled":false}"#
        );
        let _ = std::fs::remove_file(&sibling_ctrl);

        ctrl_tx.send(HotspotControl::SetEnabled(false)).unwrap();
        for _ in 0..40 {
            if sibling_ctrl.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&sibling_ctrl).unwrap(),
            r#"{"do":"set_enabled","enabled":false}"#
        );

        std::fs::remove_file(&path).unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            status_rx.wait_for(|s| *s == HotspotStatus::Off),
        )
        .await
        .unwrap()
        .unwrap();
        stop_tx.send_replace(true);
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn advertised_control_path_rejects_traversal_and_foreign_paths() {
        let data_dir = Path::new("/opt/games/usr/evuios/data/evui.connect");
        assert!(is_allowed_control_path(
            Path::new("/run/evuios/hotspot/request.json"),
            data_dir
        ));
        assert!(is_allowed_control_path(
            Path::new("/opt/games/usr/evuios/data/evui.hotspot/files/request.json"),
            data_dir
        ));
        assert!(!is_allowed_control_path(
            Path::new("/run/evuios/hotspot/../../etc/request.json"),
            data_dir
        ));
        assert!(!is_allowed_control_path(
            Path::new("/etc/cron.d/request.json"),
            data_dir
        ));
        assert!(!is_allowed_control_path(
            Path::new("/run/evuios/hotspot/other.json"),
            data_dir
        ));
    }
}
