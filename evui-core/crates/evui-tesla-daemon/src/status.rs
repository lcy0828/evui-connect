//! The EvuiOS page of this app: `status.json` tells it what to show, and a request file brings back what was tapped.

#[cfg(feature = "runtime")]
use std::path::{Path, PathBuf};
#[cfg(feature = "runtime")]
use std::time::Duration;

use evui_media_bus::{NowPlayingSnapshot, RouteGuidanceSnapshot, SemanticKey};
use qrcodegen::{QrCode, QrCodeEcc};
use serde::{Deserialize, Serialize};

use crate::softap::{HotspotStatus, SOFTAP_IPV4};
use crate::ui::{UiAction, wifi_qr_payload};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppState {
    Ready,
    Projecting,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MfiUploadSessionInfo {
    pub url: String,
    pub qr: String,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CarPlayIphoneInfo {
    pub mac: String,
    pub name: String,
    pub connected: bool,
    pub active: bool,
    pub auto_connect: bool,
    pub held_back: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CarPlayInfo {
    pub bt_type: String,
    pub bluez_ready: bool,
    pub can_switch_bluez: bool,
    pub bt_overridden: bool,
    pub bt_mac: Option<String>,
    pub mfi_source: String,
    pub mfi_ready: bool,
    pub mfi_policy: &'static str,
    pub mfi_chip_available: bool,
    pub mfi_custom_installed: bool,
    pub mfi_cert_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mfi_cert_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mfi_notice: Option<String>,
    pub mfi_notice_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mfi_upload: Option<MfiUploadSessionInfo>,
    pub fps: u32,
    pub hevc: bool,
    pub dpi: u32,
    pub dock_position: &'static str,
    pub night_mode: &'static str,
    pub gps_mode: &'static str,
    pub iphones: Vec<CarPlayIphoneInfo>,
    pub hotspot_ready: bool,
    pub ready: bool,
    pub connected_phone: Option<String>,
    pub held_back: bool,
    pub paired_count: usize,
    pub stage: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AndroidAutoInfo {
    pub bluez_ready: bool,
    pub can_switch_bluez: bool,
    pub hotspot_ready: bool,
    pub ready: bool,
    pub connected_phone: Option<String>,
    pub stage: String,
    pub detail: String,
    pub tcp_port: u16,
    pub ap_bssid: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ErrorReportStatus {
    pub enabled: bool,
    pub endpoint_host: String,
    pub pending_count: usize,
    pub uploaded_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_uploaded_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_report_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub uploading: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AppStatus {
    pub state: AppState,
    pub message: String,
    pub projection_mode: &'static str,
    pub auto_hotspot: bool,
    pub audio_mode: &'static str,
    /// User's preferred viewport layout (`right_split`, `side_cluster`, or `full_width`).
    pub default_layout: &'static str,
    /// Currently effective on-screen layout (`hidden`, `right_split`, `side_cluster`, or `full_width`).
    /// EvuiOS's top status bar reads `state == "projecting" && active_layout == "full_width"` to show its driving speed pill.
    pub active_layout: &'static str,
    /// Optional human-readable notice when driving fullscreen temporarily yielded (e.g. speed heartbeat timeout).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout_note: Option<String>,
    pub fixed_size: bool,
    pub auto_restore: bool,
    pub restore_delay_secs: u8,
    pub debug_hud: bool,
    pub carplay_scale: &'static str,
    pub ui_style: &'static str,
    pub hotspot: HotspotInfo,
    pub phone: PhoneInfo,
    pub devices: Vec<DeviceInfo>,
    pub page: Page,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carplay: Option<CarPlayInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub android_auto: Option<AndroidAutoInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<RouteGuidanceSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now_playing: Option<NowPlayingSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics_exported_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_notice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_notice_ms: Option<u64>,
    pub error_report: ErrorReportStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Page {
    pub title: String,
    pub body: String,
    pub note: String,
    /// The note is about something the driver has to do.
    pub warning: bool,
    pub steps: Vec<&'static str>,
    pub done: usize,
    /// Show the hotspot's code.
    pub code: bool,
    pub buttons: Vec<PageButton>,
    pub phones: Vec<PagePhone>,
    /// When the picture first came, for the page to count the minutes.
    pub since_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PageButton {
    pub label: &'static str,
    pub primary: bool,
    /// The page asks once more, with this on the button.
    pub confirm: Option<&'static str>,
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PagePhone {
    pub name: String,
    pub status: String,
    pub button: Option<PageButton>,
}

/// What the page can ask for. It sends back the request it found on the button.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", content = "phone", rename_all = "snake_case")]
pub enum Request {
    Open,
    Hide,
    Disconnect,
    Cancel,
    Dismiss,
    HearPhone,
    Connect(String),
    Forget(String),
    EnableCarplayBt,
    RestoreStockBt,
    ReconnectCarplay,
    ReconnectAndroidAuto,
    ClearCarplayPairings,
    SetAudioMode(String),
    SetProjectionMode(String),
    RestartProtocol(String),
    SetHotspotEnabled(String),
    SetShareCellular(String),
    SetAutoHotspot(String),
    SetDefaultLayout(String),
    SetFixedSize(String),
    SetAutoRestore(String),
    SetRestoreDelay(String),
    SetDebugHud(String),
    SetCarplayScale(String),
    SetCarplayDpi(String),
    SetCarplayDock(String),
    SetCarplayFps(String),
    SetCarplayCodec(String),
    SetCarplayNightMode(String),
    SetCarplayGpsMode(String),
    SelectCarplayPhone(String),
    SetCarplayPhoneAuto(String),
    ForgetCarplayPhone(String),
    SetUiStyle(String),
    SetMfiPolicy(String),
    ImportMfiCert,
    ImportMfiUsb,
    StartMfiUpload,
    StopMfiUpload,
    ClearMfiCert,
    ExportDiagnostics,
    SetAutoErrorUpload(String),
    UploadDiagnostics,
    ToggleQuickSettings,
    Key(SemanticKey),
}

impl Request {
    pub fn of(action: &UiAction) -> Option<Self> {
        Some(match action {
            UiAction::Connect(id) => Self::Connect(id.clone()),
            UiAction::Forget(id) => Self::Forget(id.clone()),
            UiAction::Cancel => Self::Cancel,
            UiAction::Dismiss => Self::Dismiss,
            UiAction::HearPhone => Self::HearPhone,
            UiAction::Disconnect => Self::Disconnect,
            UiAction::Minimize => Self::Hide,
            UiAction::Restore => Self::Open,
            UiAction::EnableHotspot => Self::SetHotspotEnabled("on".into()),
            UiAction::OpenBar
            | UiAction::CloseBar
            | UiAction::Key(_)
            | UiAction::SetLayout(_)
            | UiAction::AskDisconnect
            | UiAction::KnowSilence
            | UiAction::CloseDebugHud
            | UiAction::ToggleQuickSettings
            | UiAction::CloseQuickSettings
            | UiAction::SetNightMode(_)
            | UiAction::SetCarplayDpi(_)
            | UiAction::SetCarplayDock(_)
            | UiAction::ReconnectCarplay => return None,
        })
    }
}

#[cfg(feature = "runtime")]
const PAGE_FORGOTTEN_AFTER: Duration = Duration::from_secs(90);

#[cfg(feature = "runtime")]
#[derive(Deserialize)]
struct PageSeen {
    open: bool,
}

/// EvuiOS lets the page write files into the app's data directory, and moves them into place whole.
#[cfg(feature = "runtime")]
#[derive(Clone)]
pub struct RequestFile(PathBuf);

#[cfg(feature = "runtime")]
impl RequestFile {
    pub fn new(path: PathBuf) -> Self {
        let _ = std::fs::remove_file(&path); // Tapped before a restart; nobody waits for it any more.
        Self(path)
    }

    /// Spawns a non-blocking background watcher on `spawn_blocking` so `Hub`'s main event loop never performs
    /// synchronous filesystem syscalls when polling `request.json` and `page.json`.
    pub fn spawn_poller(
        self,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<Request>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        let (req_tx, req_rx) = tokio::sync::mpsc::unbounded_channel();
        let initial_open = self.page_is_open();
        let (open_tx, open_rx) = tokio::sync::watch::channel(initial_open);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(120));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if req_tx.is_closed() {
                    return;
                }
                let rf = self.clone();
                let Ok((is_open, taken)) = tokio::task::spawn_blocking(move || {
                    let is_open = rf.page_is_open();
                    let mut items = Vec::new();
                    while let Some(r) = rf.take() {
                        items.push(r);
                    }
                    (is_open, items)
                })
                .await
                else {
                    return;
                };
                open_tx.send_if_modified(|cur| {
                    let changed = *cur != is_open;
                    *cur = is_open;
                    changed
                });
                for req in taken {
                    if req_tx.send(req).is_err() {
                        return;
                    }
                }
            }
        });
        (req_rx, open_rx)
    }

    /// Whether the driver has the page in front of them. It says so once a minute, as it may go without a goodbye.
    pub fn page_is_open(&self) -> bool {
        let said = self.0.with_file_name("page.json");
        let fresh = std::fs::metadata(&said)
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < PAGE_FORGOTTEN_AFTER));
        fresh && std::fs::read(&said).is_ok_and(|raw| serde_json::from_slice::<PageSeen>(&raw).is_ok_and(|p| p.open))
    }

    pub fn take(&self) -> Option<Request> {
        // Moved aside first: the next request may arrive while this one is read.
        let mine = self.0.with_extension("taken");
        std::fs::rename(&self.0, &mine).ok()?;
        let small = std::fs::metadata(&mine).is_ok_and(|m| m.len() <= 4096);
        let raw = small.then(|| std::fs::read(&mine).ok()).flatten();
        let _ = std::fs::remove_file(&mine);
        let request = serde_json::from_slice(&raw?);
        request.inspect_err(|e| tracing::warn!("request from the page is unreadable: {e}")).ok()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HotspotInfo {
    state: &'static str,
    ssid: String,
    passphrase: String,
    ip: String,
    message: String,
    /// The Wi-Fi code for the page to draw: rows of 0 and 1, one line per row, without the quiet border.
    qr: String,
    /// Whether this daemon can toggle the car 5 GHz hotspot (either via standalone `evui.hotspot` or built-in SoftAP).
    can_toggle: bool,
    /// True when reusing standalone EvuiOS `evui.hotspot`.
    external: bool,
    /// Active cellular-sharing state when reported by standalone `evui.hotspot` (`None` when unavailable).
    share_cellular: Option<bool>,
    /// True when at least one phone/client has joined the car hotspot (ARP/lease detected).
    joined: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PhoneInfo {
    pub name: String,
    pub connected: bool,
    pub protocol: &'static str,
    /// Fine-grained live connection stage: `idle`, `retrying`, `connecting`, `approval`, `waiting_picture`, `playing`, or `failed`.
    pub phase: &'static str,
    /// Whether the projection overlay window is currently tucked away on the edge.
    pub minimized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub name: String,
    pub protocol: &'static str,
    pub present: bool,
    pub casting_enabled: bool,
    pub remembered: bool,
}

impl HotspotInfo {
    pub fn from_status(
        s: &HotspotStatus,
        can_toggle: bool,
        external: bool,
        share_cellular: Option<bool>,
        joined: bool,
    ) -> Self {
        let base = |state| Self {
            state,
            ip: SOFTAP_IPV4.to_string(),
            can_toggle,
            external,
            share_cellular,
            joined,
            ..Self::default()
        };
        match s {
            HotspotStatus::Off => base("off"),
            HotspotStatus::Starting => base("starting"),
            HotspotStatus::Ready { ssid, passphrase, .. } => Self {
                ssid: ssid.clone(),
                passphrase: passphrase.clone(),
                qr: qr_rows(ssid, passphrase),
                ..base("ready")
            },
            HotspotStatus::Waiting(m) => Self { message: m.clone(), ..base("waiting") },
            HotspotStatus::Unsupported(m) => Self {
                message: m.clone(),
                can_toggle: false,
                ..base("failed")
            },
        }
    }
}

impl From<&HotspotStatus> for HotspotInfo {
    fn from(s: &HotspotStatus) -> Self {
        Self::from_status(s, false, false, None, false)
    }
}

fn qr_rows(ssid: &str, passphrase: &str) -> String {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Option<(String, String, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = cache.lock()
        && let Some((c_ssid, c_pass, c_qr)) = g.as_ref()
        && c_ssid == ssid
        && c_pass == passphrase
    {
        return c_qr.clone();
    }
    let Ok(code) = QrCode::encode_text(&wifi_qr_payload(ssid, passphrase), QrCodeEcc::Medium) else {
        return String::new();
    };
    let row = |y| (0..code.size()).map(|x| if code.get_module(x, y) { '1' } else { '0' }).collect::<String>();
    let qr = (0..code.size()).map(row).collect::<Vec<_>>().join("\n");
    if let Ok(mut g) = cache.lock() {
        *g = Some((ssid.to_owned(), passphrase.to_owned(), qr.clone()));
    }
    qr
}

/// Writes only what changed. The file holds the hotspot password, so nobody but root may read it.
///
/// Inside a Tokio runtime, updates are coalesced over a non-blocking `watch` channel and flushed on a background
/// `spawn_blocking` worker so storage latency never stalls the `Hub` event loop.
#[cfg(feature = "runtime")]
pub struct StatusFile {
    path: PathBuf,
    written: Option<AppStatus>,
    async_tx: Option<tokio::sync::watch::Sender<Option<AppStatus>>>,
}

#[cfg(feature = "runtime")]
impl StatusFile {
    pub fn new(path: PathBuf) -> Self {
        let async_tx = tokio::runtime::Handle::try_current().ok().map(|handle| {
            let (tx, mut rx) = tokio::sync::watch::channel::<Option<AppStatus>>(None);
            let worker_path = path.clone();
            handle.spawn(async move {
                while rx.changed().await.is_ok() {
                    let next = rx.borrow_and_update().clone();
                    if let Some(status) = next {
                        let p = worker_path.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Err(e) = write(&p, &status) {
                                tracing::warn!("status file {}: {e}", p.display());
                            }
                        })
                        .await;
                    }
                }
            });
            tx
        });
        Self { path, written: None, async_tx }
    }

    pub fn update(&mut self, status: AppStatus) {
        if self.written.as_ref() == Some(&status) {
            return;
        }
        if let Some(tx) = &self.async_tx {
            tx.send_replace(Some(status.clone()));
        } else if let Err(e) = write(&self.path, &status) {
            tracing::warn!("status file {}: {e}", self.path.display());
        }
        self.written = Some(status);
    }
}

#[cfg(feature = "runtime")]
fn write(path: &Path, status: &AppStatus) -> std::io::Result<()> {
    use std::io::Write;
    let partial = path.with_extension("json.new");
    let _ = std::fs::remove_file(&partial);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)] // `preview.rs` builds this file for the browser too.
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut f = options.open(&partial)?;
    f.write_all(&serde_json::to_vec(status)?)?;
    std::fs::rename(partial, path)
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use super::*;
    use crate::store::scratch_dir;

    #[test]
    fn a_request_is_taken_once_and_old_ones_are_dropped() {
        let dir = scratch_dir("request");
        let path = dir.join("request.json");
        std::fs::write(&path, r#"{"do":"disconnect"}"#).unwrap();
        let requests = RequestFile::new(path.clone());
        assert_eq!(requests.take(), None);
        std::fs::write(&path, r#"{"do":"connect","phone":"a"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::Connect("a".into())));
        assert_eq!(requests.take(), None);
        std::fs::write(&path, r#"{"do":"enable_carplay_bt"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::EnableCarplayBt));
        std::fs::write(&path, r#"{"do":"restore_stock_bt"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::RestoreStockBt));
        std::fs::write(&path, r#"{"do":"set_projection_mode","phone":"carplay"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetProjectionMode("carplay".into())));
        std::fs::write(&path, r#"{"do":"set_hotspot_enabled","phone":"on"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetHotspotEnabled("on".into())));
        std::fs::write(&path, r#"{"do":"set_auto_hotspot","phone":"off"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetAutoHotspot("off".into())));
        std::fs::write(&path, r#"{"do":"set_share_cellular","phone":"on"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetShareCellular("on".into())));
        std::fs::write(&path, r#"{"do":"set_default_layout","phone":"right_split"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetDefaultLayout("right_split".into())));
        std::fs::write(&path, r#"{"do":"set_fixed_size","phone":"on"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetFixedSize("on".into())));
        std::fs::write(&path, r#"{"do":"set_auto_restore","phone":"off"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetAutoRestore("off".into())));
        std::fs::write(&path, r#"{"do":"set_restore_delay","phone":"3"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetRestoreDelay("3".into())));
        std::fs::write(&path, r#"{"do":"set_debug_hud","phone":"on"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetDebugHud("on".into())));
        std::fs::write(&path, r#"{"do":"set_carplay_scale","phone":"large"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetCarplayScale("large".into())));
        std::fs::write(&path, r#"{"do":"set_ui_style","phone":"studio"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::SetUiStyle("studio".into())));
        std::fs::write(&path, r#"{"do":"clear_carplay_pairings"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::ClearCarplayPairings));
        std::fs::write(&path, r#"{"do":"reconnect_carplay"}"#).unwrap();
        assert_eq!(requests.take(), Some(Request::ReconnectCarplay));
        std::fs::write(&path, r#"{"do":"format"}"#).unwrap();
        assert_eq!(requests.take(), None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_page_that_stopped_talking_counts_as_closed() {
        let dir = scratch_dir("page");
        let requests = RequestFile::new(dir.join("request.json"));
        assert!(!requests.page_is_open());
        let said = dir.join("page.json");
        std::fs::write(&said, r#"{"open":true}"#).unwrap();
        assert!(requests.page_is_open());
        let old = std::time::SystemTime::now() - PAGE_FORGOTTEN_AFTER;
        std::fs::File::options().write(true).open(&said).unwrap().set_modified(old).unwrap();
        assert!(!requests.page_is_open());
        std::fs::write(&said, r#"{"open":false}"#).unwrap();
        assert!(!requests.page_is_open());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
