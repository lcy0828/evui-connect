//! Tesla INFOZ BlueZ & Wireless CarPlay iAP2 Manager (`carplay_bt.rs`).
//!
//! Responsibilities:
//! 1. Probes Tesla Bluetooth topology (`/usr/bin/bt-type`, `/var/run/btd/bt-front`, `/sys/class/bluetooth/hci*`, `org.bluez`).
//! 2. Optional opt-in RAM-only BlueZ switch (`switch_native_bluez`, never invoked automatically unless requested) for
//!    `qca` / `qca-tcu` Synergy vehicles, preserving OEM pairing files and safely detaching powered UART `hci*`.
//! 3. Registers `org.bluez.Profile1` endpoints (`WIRELESS_IAP_UUID`, `CARPLAY_UUID`, `PHONE_IAP_UUID`) on system D-Bus
//!    so iPhones can dial inbound RFCOMM AND the daemon can initiate outbound RFCOMM to connected paired iPhones
//!    (via BlueZ `ConnectProfile` or pure-Rust L2CAP SDP + `AF_BLUETOOTH` `BTPROTO_RFCOMM`).
//! 4. Drives `evui_carplay::iap2::run_wireless_carplay_trigger` using the active car SoftAP credentials/channel + MFi
//!    authenticator, keeping the iAP2 heartbeat alive while CarPlay AirPlay `:7000` runs.

#[cfg(target_os = "linux")]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
use std::time::Duration;

use evui_carplay::crypto::AccessoryIdentity;
#[cfg(target_os = "linux")]
use evui_carplay::iap2::{
    CARPLAY_UUID, PHONE_IAP_UUID, TriggerStage, WIRELESS_IAP_UUID, WirelessTriggerConfig,
    run_wireless_carplay_trigger,
};
use evui_carplay::mfi::MfiAuthenticator;
use serde::Serialize;
use tokio::sync::{mpsc, watch};

use crate::softap::HotspotStatus;
#[cfg(target_os = "linux")]
use crate::softap::SOFTAP_IPV4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CarPlayBtControl {
    EnableNativeBluez,
    RestoreStockBt,
    /// Suppress auto-retriggering currently connected Bluetooth iPhone(s) after a manual user disconnect.
    HoldBack,
    /// Clear manual holdback and immediately re-trigger Wireless CarPlay for connected paired iPhones.
    ReconnectNow,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CarPlayBtStatus {
    pub bt_type: String,
    pub bluez_ready: bool,
    pub can_switch_bluez: bool,
    pub bt_overridden: bool,
    pub bt_mac: Option<String>,
    pub mfi_source: String,
    pub mfi_ready: bool,
    pub connected_phone: Option<String>,
    pub held_back: bool,
    pub active_stage: String,
    pub detail: String,
}

#[derive(Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct CarPlayBtConfig {
    pub identity: AccessoryIdentity,
    pub mfi: Option<Arc<dyn MfiAuthenticator>>,
    pub carplay_port: u16,
    pub hotspot: watch::Receiver<HotspotStatus>,
    pub carplay_enabled: watch::Receiver<bool>,
    pub airplay_connected: Arc<AtomicBool>,
    pub allow_bt_switch: bool,
}

/// Read-only hardware & BlueZ readiness description for `--check-carplay`.
pub async fn describe_carplay_readiness(mfi: Option<&dyn MfiAuthenticator>) -> String {
    let bt_type = read_bt_type();
    let hcis = list_hci_adapters();
    let bluez = probe_bluez_adapter().await;
    let mfi_desc = match mfi {
        Some(m) => format!(
            "source={} cert_bytes={}",
            m.source_kind().as_str(),
            m.certificate_der().map_or(0, |c| c.len())
        ),
        None => "source=none (no onboard MFi chip or identity.pk8+certificate.p7b)".to_owned(),
    };
    match bluez {
        Ok((path, mac)) => format!(
            "CarPlay bt_type={bt_type} hci={hcis:?} bluez=ready adapter={path} mac={mac} mfi=({mfi_desc})"
        ),
        Err(why) => format!(
            "CarPlay bt_type={bt_type} hci={hcis:?} bluez=unavailable ({why}) mfi=({mfi_desc})"
        ),
    }
}

/// Public runtime switcher for CLI (`--switch-carplay-bt on|off`) and EvuiOS control page.
pub fn switch_native_bluez(enable: bool) -> Result<String, String> {
    if enable {
        enable_native_bluez_ram_bind()
    } else {
        restore_stock_bt_ram_unbind()
    }
}

/// Long-running background task keeping BlueZ iAP2 profiles registered and triggering Wireless CarPlay
/// whenever a paired iPhone connects over Bluetooth while the car hotspot and MFi identity are ready.
pub async fn run(
    cfg: CarPlayBtConfig,
    bt_mac_tx: watch::Sender<Option<String>>,
    status_tx: watch::Sender<CarPlayBtStatus>,
    mut control_rx: mpsc::UnboundedReceiver<CarPlayBtControl>,
    mut stop: watch::Receiver<bool>,
) {
    let mfi_source = cfg
        .mfi
        .as_ref()
        .map_or_else(|| "none".to_owned(), |m| m.source_kind().as_str().to_owned());
    let mfi_ready = cfg.mfi.is_some();

    if cfg.allow_bt_switch {
        let bt_type = read_bt_type();
        if matches!(bt_type.as_str(), "qca" | "qca-tcu") && probe_bluez_adapter().await.is_err() {
            tracing::info!(%bt_type, "attempting opt-in RAM-only BlueZ switch for Wireless CarPlay");
            match tokio::task::spawn_blocking(enable_native_bluez_ram_bind).await {
                Ok(Ok(msg)) => tracing::info!("BlueZ switch succeeded: {msg}"),
                Ok(Err(e)) => tracing::warn!("BlueZ switch skipped/failed: {e}"),
                Err(e) => tracing::warn!("BlueZ switch join error: {e}"),
            }
        }
    }

    loop {
        if *stop.borrow() {
            return;
        }
        let bt_type = read_bt_type();
        let can_switch_bluez = can_switch_native_bluez(&bt_type);
        let bt_overridden = is_bt_type_bind_mounted();
        let mut pending_ctrl: Option<CarPlayBtControl> = None;

        match probe_bluez_adapter().await {
            Ok((adapter_path, mac)) => {
                let _ = bt_mac_tx.send_if_modified(|v| {
                    let changed = v.as_deref() != Some(mac.as_str());
                    *v = Some(mac.clone());
                    changed
                });
                let detail = if mfi_ready {
                    format!("蓝牙 {mac} 与 MFi ({mfi_source}) 就绪，在原车蓝牙连上 iPhone 后自动拉起无线 CarPlay")
                } else {
                    format!("蓝牙 {mac} 就绪，但缺少 MFi 认证（未检测到车载芯片或 mfi/ 证书文件）")
                };
                status_tx.send_replace(CarPlayBtStatus {
                    bt_type: bt_type.clone(),
                    bluez_ready: true,
                    can_switch_bluez,
                    bt_overridden,
                    bt_mac: Some(mac.clone()),
                    mfi_source: mfi_source.clone(),
                    mfi_ready,
                    connected_phone: None,
                    held_back: false,
                    active_stage: "ready".to_owned(),
                    detail,
                });

                match serve_bluez_session(
                    &cfg,
                    &adapter_path,
                    &mac,
                    &bt_type,
                    can_switch_bluez,
                    bt_overridden,
                    &mfi_source,
                    &status_tx,
                    &mut control_rx,
                    &mut stop,
                )
                .await
                {
                    Ok(ctrl) => pending_ctrl = ctrl,
                    Err(e) => tracing::warn!("BlueZ CarPlay session loop ended ({e}); retrying in 5s"),
                }
            }
            Err(why) => {
                let _ = bt_mac_tx.send_if_modified(|v| {
                    let had = v.is_some();
                    *v = None;
                    had
                });
                let detail = if can_switch_bluez {
                    format!(
                        "原车蓝牙为 {bt_type}（非 BlueZ）；车载 MFi 认证{}，可一键内存切换至特斯拉内置 BlueZ 开启无线 CarPlay",
                        if mfi_ready { "已就绪" } else { "未就绪" }
                    )
                } else {
                    format!("BlueZ 蓝牙暂不可用：{why}")
                };
                status_tx.send_replace(CarPlayBtStatus {
                    bt_type,
                    bluez_ready: false,
                    can_switch_bluez,
                    bt_overridden,
                    bt_mac: None,
                    mfi_source: mfi_source.clone(),
                    mfi_ready,
                    connected_phone: None,
                    held_back: false,
                    active_stage: "unavailable".to_owned(),
                    detail,
                });

                tokio::select! {
                    _ = stop.changed() => {
                        if *stop.borrow() {
                            return;
                        }
                    }
                    ctrl = control_rx.recv() => {
                        pending_ctrl = ctrl;
                    }
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }

        if let Some(ctrl) = pending_ctrl {
            let enabling = match ctrl {
                CarPlayBtControl::EnableNativeBluez => true,
                CarPlayBtControl::RestoreStockBt => false,
                CarPlayBtControl::HoldBack | CarPlayBtControl::ReconnectNow => continue,
            };
            let bt_now = read_bt_type();
            status_tx.send_replace(CarPlayBtStatus {
                bt_type: bt_now.clone(),
                bluez_ready: false,
                can_switch_bluez: can_switch_native_bluez(&bt_now),
                bt_overridden: is_bt_type_bind_mounted(),
                bt_mac: None,
                mfi_source: mfi_source.clone(),
                mfi_ready,
                connected_phone: None,
                held_back: false,
                active_stage: "switching".to_owned(),
                detail: if enabling {
                    "正在无损内存切换至特斯拉内置 BlueZ 蓝牙栈（约 6 秒）…".to_owned()
                } else {
                    "正在恢复特斯拉原厂蓝牙栈（约 4 秒）…".to_owned()
                },
            });
            match tokio::task::spawn_blocking(move || switch_native_bluez(enabling)).await {
                Ok(Ok(msg)) => tracing::info!(enabling, "CarPlay BT switch completed: {msg}"),
                Ok(Err(e)) => {
                    tracing::warn!(enabling, "CarPlay BT switch failed: {e}");
                    let bt_after = read_bt_type();
                    status_tx.send_replace(CarPlayBtStatus {
                        bt_type: bt_after.clone(),
                        bluez_ready: false,
                        can_switch_bluez: can_switch_native_bluez(&bt_after),
                        bt_overridden: is_bt_type_bind_mounted(),
                        bt_mac: None,
                        mfi_source: mfi_source.clone(),
                        mfi_ready,
                        connected_phone: None,
                        held_back: false,
                        active_stage: "switch_error".to_owned(),
                        detail: e,
                    });
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                Err(e) => tracing::warn!(enabling, "CarPlay BT switch join error: {e}"),
            }
            continue;
        }
    }
}

#[cfg(target_os = "linux")]
struct SharedProfileState {
    cfg: CarPlayBtConfig,
    bt_mac: String,
    bt_type: String,
    can_switch_bluez: bool,
    bt_overridden: bool,
    mfi_source: String,
    status_tx: watch::Sender<CarPlayBtStatus>,
    stop_rx: watch::Receiver<bool>,
    workers: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Devices suppressed after manual user disconnect until Bluetooth reconnects or explicit `ReconnectNow`.
    held_back: Mutex<HashSet<String>>,
    /// Latest Bluetooth device alias seen (`dev_path -> alias`).
    device_names: Mutex<HashMap<String, String>>,
}

#[cfg(target_os = "linux")]
impl SharedProfileState {
    fn is_held_back(&self, device: &str) -> bool {
        self.held_back.lock().unwrap().contains(device)
    }

    fn has_any_held_back(&self) -> bool {
        !self.held_back.lock().unwrap().is_empty()
    }

    fn current_connected_phone(&self) -> Option<String> {
        self.device_names.lock().unwrap().values().find(|n| !n.is_empty()).cloned()
    }

    fn spawn_rfcomm_fd(self: &Arc<Self>, device: String, fd: std::os::fd::OwnedFd) -> Result<(), String> {
        if !*self.cfg.carplay_enabled.borrow() {
            return Err("CarPlay paused by active projection mode".to_owned());
        }
        if self.is_held_back(&device) {
            tracing::info!(%device, "ignoring CarPlay iAP2 while device is held back after manual disconnect");
            return Err("CarPlay held back after manual disconnect".to_owned());
        }
        let Some(mfi) = self.cfg.mfi.clone() else {
            return Err("MFi identity unavailable".to_owned());
        };
        let HotspotStatus::Ready { ssid, passphrase, channel } = self.cfg.hotspot.borrow().clone() else {
            return Err("car hotspot not ready".to_owned());
        };

        let mut workers = self.workers.lock().unwrap();
        workers.retain(|_, h| !h.is_finished());
        if workers.contains_key(&device) {
            tracing::info!(%device, "iAP2 worker already running for device; ignoring duplicate connection");
            return Ok(());
        }

        let stream = AsyncRfcommStream::from_owned_fd(fd).map_err(|e| format!("wrap RFCOMM fd: {e}"))?;
        let trigger_cfg = WirelessTriggerConfig::for_evui_tesla(
            self.bt_mac.clone(),
            ssid,
            passphrase,
            channel,
            SOFTAP_IPV4,
            self.cfg.carplay_port,
            self.cfg.identity.device_id.clone(),
            self.cfg.identity.public_key_hex(),
            mfi,
        );
        let airplay_connected = self.cfg.airplay_connected.clone();
        let stop_rx = self.stop_rx.clone();
        let state = self.clone();
        let dev_key = device.clone();

        let handle = tokio::spawn(async move {
            tracing::info!(device = %dev_key, "starting Wireless CarPlay iAP2 trigger worker");
            let res = run_wireless_carplay_trigger(stream, trigger_cfg, airplay_connected, stop_rx, |stage| {
                let (st_str, zh) = match stage {
                    TriggerStage::Starting => ("iap2_starting", "正在与 iPhone 建立蓝牙 iAP2 链接"),
                    TriggerStage::Identified => ("iap2_identified", "iPhone 已识别车机"),
                    TriggerStage::Authenticated => ("iap2_authenticated", "MFi 配件认证已通过"),
                    TriggerStage::WifiConfigSent => ("wifi_sent", "已向 iPhone 下发车机 5 GHz 热点凭证"),
                    TriggerStage::StartSessionSent => ("carplay_started", "已通知 iPhone 启动无线 CarPlay"),
                };
                state.status_tx.send_replace(CarPlayBtStatus {
                    bt_type: state.bt_type.clone(),
                    bluez_ready: true,
                    can_switch_bluez: state.can_switch_bluez,
                    bt_overridden: state.bt_overridden,
                    bt_mac: Some(state.bt_mac.clone()),
                    mfi_source: state.mfi_source.clone(),
                    mfi_ready: true,
                    connected_phone: state.current_connected_phone(),
                    held_back: state.has_any_held_back(),
                    active_stage: st_str.to_owned(),
                    detail: zh.to_owned(),
                });
            })
            .await;
            match res {
                Ok(started) => tracing::info!(device = %dev_key, started, "iAP2 trigger worker finished"),
                Err(e) => tracing::warn!(device = %dev_key, "iAP2 trigger worker error: {e}"),
            }
            state.workers.lock().unwrap().remove(&dev_key);
        });
        workers.insert(device, handle.abort_handle());
        Ok(())
    }

    fn disconnect_device(&self, device: &str) {
        if let Some(h) = self.workers.lock().unwrap().remove(device) {
            h.abort();
        }
    }

    fn stop_all(&self) {
        let mut g = self.workers.lock().unwrap();
        for (_, h) in g.drain() {
            h.abort();
        }
    }

    fn has_active_worker(&self, device: &str) -> bool {
        let mut g = self.workers.lock().unwrap();
        g.retain(|_, h| !h.is_finished());
        g.contains_key(device)
    }
}

#[cfg(target_os = "linux")]
struct BluezIap2Profile {
    state: Arc<SharedProfileState>,
}

#[cfg(target_os = "linux")]
#[zbus::interface(name = "org.bluez.Profile1")]
impl BluezIap2Profile {
    async fn release(&self) {
        tracing::info!("BlueZ released CarPlay Profile1 registration");
        self.state.stop_all();
    }

    async fn new_connection(
        &self,
        device: zbus::OwnedObjectPath,
        fd: zbus::OwnedFd,
        _fd_properties: HashMap<String, zbus::OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        let dev_str = device.to_string();
        tracing::info!(device = %dev_str, "BlueZ Profile1.NewConnection received");
        let std_fd: std::os::fd::OwnedFd = fd.into();
        self.state
            .spawn_rfcomm_fd(dev_str, std_fd)
            .map_err(zbus::fdo::Error::Failed)
    }

    async fn request_disconnection(&self, device: zbus::OwnedObjectPath) -> zbus::fdo::Result<()> {
        let dev_str = device.to_string();
        tracing::info!(device = %dev_str, "BlueZ Profile1.RequestDisconnection");
        self.state.disconnect_device(&dev_str);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn serve_bluez_session(
    cfg: &CarPlayBtConfig,
    adapter_path: &str,
    bt_mac: &str,
    bt_type: &str,
    can_switch_bluez: bool,
    bt_overridden: bool,
    mfi_source: &str,
    status_tx: &watch::Sender<CarPlayBtStatus>,
    control_rx: &mut mpsc::UnboundedReceiver<CarPlayBtControl>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Option<CarPlayBtControl>, String> {
    use zbus::{ObjectPath, Variant};

    let state = Arc::new(SharedProfileState {
        cfg: cfg.clone(),
        bt_mac: bt_mac.to_owned(),
        bt_type: bt_type.to_owned(),
        can_switch_bluez,
        bt_overridden,
        mfi_source: mfi_source.to_owned(),
        status_tx: status_tx.clone(),
        stop_rx: stop.clone(),
        workers: Mutex::new(HashMap::new()),
        held_back: Mutex::new(HashSet::new()),
        device_names: Mutex::new(HashMap::new()),
    });

    const PROFILES: [(&str, &str, &str, u16); 3] = [
        ("/cn/evui/profile/iap2", WIRELESS_IAP_UUID, "Wireless iAP", 3),
        ("/cn/evui/profile/carplay", CARPLAY_UUID, "CarPlay", 4),
        ("/cn/evui/profile/phone", PHONE_IAP_UUID, "Wireless iAP Phone", 0),
    ];

    let mut builder = zbus::connection::Builder::system().method_timeout(Duration::from_secs(5));
    for (path, _, _, _) in PROFILES {
        builder = builder.serve_at(path, BluezIap2Profile { state: state.clone() });
    }
    let conn = builder.build().await.map_err(|e| format!("connect system dbus: {e}"))?;

    let mut registered = Vec::new();
    for (path, uuid, name, channel) in PROFILES {
        let mut opts: HashMap<&str, Variant<'_>> = HashMap::new();
        opts.insert("Name", Variant::from(name));
        if channel == 0 {
            opts.insert("Role", Variant::from("client"));
            opts.insert("RequireAuthentication", Variant::from(true));
            opts.insert("AutoConnect", Variant::from(false));
        } else {
            opts.insert("Role", Variant::from("server"));
            opts.insert("Channel", Variant::from(channel));
            opts.insert("AutoConnect", Variant::from(true));
        }
        let obj_path = ObjectPath::try_from(path).unwrap();
        match conn
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.ProfileManager1"),
                "RegisterProfile",
                &(obj_path, uuid, opts),
            )
            .await
        {
            Ok(_) => {
                tracing::info!(path, uuid, channel, "registered BlueZ CarPlay/iAP2 profile");
                registered.push(path);
            }
            Err(e) => {
                tracing::warn!(path, uuid, "RegisterProfile failed: {e}");
            }
        }
    }

    let mut poll = tokio::time::interval(Duration::from_secs(5));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hotspot_rx = cfg.hotspot.clone();
    let mut enabled_rx = cfg.carplay_enabled.clone();
    let mut pending_ctrl = None;

    loop {
        let mut try_trigger = false;
        tokio::select! {
            _ = stop.changed() => {
                if *stop.borrow() {
                    break;
                }
            }
            ctrl = control_rx.recv() => {
                match ctrl {
                    Some(CarPlayBtControl::HoldBack) => {
                        state.stop_all();
                        let current: Vec<String> = state.device_names.lock().unwrap().keys().cloned().collect();
                        {
                            let mut hb = state.held_back.lock().unwrap();
                            if current.is_empty() {
                                hb.insert("*".to_owned());
                            } else {
                                for d in current {
                                    hb.insert(d);
                                }
                            }
                        }
                        status_tx.send_modify(|st| {
                            st.held_back = true;
                            st.active_stage = "held_back".to_owned();
                            st.detail = "已手动断开无线 CarPlay；点「重新拉起」可立刻重连，或下次蓝牙重连后自动恢复".to_owned();
                        });
                    }
                    Some(CarPlayBtControl::ReconnectNow) => {
                        // Stop any lingering iAP2 RFCOMM heartbeat worker so a fresh StartSession is dialed immediately.
                        state.stop_all();
                        state.held_back.lock().unwrap().clear();
                        status_tx.send_modify(|st| {
                            st.held_back = false;
                            if matches!(st.active_stage.as_str(), "held_back" | "carplay_started" | "wifi_sent") {
                                st.active_stage = "ready".to_owned();
                                st.detail = "正在重新拉起无线 CarPlay…".to_owned();
                            }
                        });
                        try_trigger = true;
                    }
                    Some(other) => {
                        pending_ctrl = Some(other);
                        break;
                    }
                    None => break,
                }
            }
            Ok(()) = hotspot_rx.changed() => {
                if matches!(*hotspot_rx.borrow(), HotspotStatus::Ready { .. }) {
                    try_trigger = true;
                }
            }
            Ok(()) = enabled_rx.changed() => {
                if *enabled_rx.borrow() {
                    try_trigger = true;
                } else {
                    state.stop_all();
                }
            }
            _ = poll.tick() => {
                if probe_bluez_adapter().await.is_err() {
                    break;
                }
                try_trigger = true;
            }
        }
        if !try_trigger {
            continue;
        }
        // Always refresh connected BlueZ iAP2 devices so UI shows the real iPhone name and
        // releases manual holdback automatically once the phone disconnects from Bluetooth.
        let devices = list_connected_iap2_devices(&conn, adapter_path).await.unwrap_or_default();
        let connected_paths: HashSet<&str> = devices.iter().map(|(p, _, _)| p.as_str()).collect();
        {
            let mut names = state.device_names.lock().unwrap();
            names.clear();
            for (path, _, alias) in &devices {
                names.insert(path.clone(), alias.clone());
            }
        }
        {
            let mut hb = state.held_back.lock().unwrap();
            hb.retain(|p| p == "*" && !devices.is_empty() || connected_paths.contains(p.as_str()));
            if devices.is_empty() {
                hb.clear();
            }
        }
        let connected_phone = state.current_connected_phone();
        let held_back_now = state.has_any_held_back();
        status_tx.send_if_modified(|st| {
            let mut changed = false;
            if st.connected_phone != connected_phone {
                st.connected_phone = connected_phone.clone();
                changed = true;
            }
            if st.held_back != held_back_now {
                st.held_back = held_back_now;
                if !held_back_now && st.active_stage == "held_back" {
                    st.active_stage = "ready".to_owned();
                    st.detail = format!("蓝牙 {bt_mac} 与 MFi ({mfi_source}) 就绪，在原车蓝牙连上 iPhone 后自动拉起无线 CarPlay");
                }
                changed = true;
            }
            changed
        });
        if !*cfg.carplay_enabled.borrow()
            || cfg.mfi.is_none()
            || cfg.airplay_connected.load(Ordering::Acquire)
            || !matches!(*cfg.hotspot.borrow(), HotspotStatus::Ready { .. })
        {
            continue;
        }
        // Check for paired & connected iPhones advertising iAP2 that have not dialed inbound yet.
        for (dev_path, dev_mac, _alias) in devices {
            if state.has_active_worker(&dev_path) || state.is_held_back(&dev_path) || state.is_held_back("*") {
                continue;
            }
            tracing::info!(device = %dev_path, mac = %dev_mac, "proactively initiating Wireless CarPlay iAP2");
            // First try BlueZ ConnectProfile (invokes our registered Profile1.NewConnection)
            if conn
                .call_method(
                    Some("org.bluez"),
                    dev_path.as_str(),
                    Some("org.bluez.Device1"),
                    "ConnectProfile",
                    &(PHONE_IAP_UUID,),
                )
                .await
                .is_ok()
            {
                continue;
            }
            // Fallback: direct L2CAP SDP lookup + raw AF_BLUETOOTH RFCOMM socket
            let mac_clone = dev_mac.clone();
            if let Ok(Ok(fd)) = tokio::task::spawn_blocking(move || connect_rfcomm_direct(&mac_clone)).await {
                let _ = state.spawn_rfcomm_fd(dev_path, fd);
            }
        }
    }

    state.stop_all();
    for path in registered {
        if let Ok(obj_path) = ObjectPath::try_from(path) {
            let _ = conn
                .call_method(
                    Some("org.bluez"),
                    "/org/bluez",
                    Some("org.bluez.ProfileManager1"),
                    "UnregisterProfile",
                    &(obj_path,),
                )
                .await;
        }
    }
    Ok(pending_ctrl)
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
async fn serve_bluez_session(
    _cfg: &CarPlayBtConfig,
    _adapter_path: &str,
    _bt_mac: &str,
    _bt_type: &str,
    _can_switch_bluez: bool,
    _bt_overridden: bool,
    _mfi_source: &str,
    _status_tx: &watch::Sender<CarPlayBtStatus>,
    control_rx: &mut mpsc::UnboundedReceiver<CarPlayBtControl>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Option<CarPlayBtControl>, String> {
    tokio::select! {
        _ = stop.wait_for(|s| *s) => Ok(None),
        ctrl = control_rx.recv() => Ok(ctrl),
    }
}

#[cfg(target_os = "linux")]
async fn list_connected_iap2_devices(
    conn: &zbus::Connection,
    adapter_path: &str,
) -> Result<Vec<(String, String, String)>, String> {
    use zbus::{OwnedObjectPath, OwnedVariant};

    let reply = conn
        .call_method(
            Some("org.bluez"),
            "/",
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let objs: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>> = reply
        .body()
        .deserialize()
        .map_err(|e| e.to_string())?;
    let prefix = format!("{adapter_path}/");
    let mut out = Vec::new();
    for (path, ifaces) in objs {
        if !path.as_str().starts_with(&prefix) {
            continue;
        }
        let Some(props) = ifaces.get("org.bluez.Device1") else {
            continue;
        };
        let paired = props.get("Paired").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
        let connected = props.get("Connected").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
        let blocked = props.get("Blocked").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
        if !paired || !connected || blocked {
            continue;
        }
        let has_iap2 = props
            .get("UUIDs")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| Vec::<String>::try_from(v).ok())
            .is_some_and(|uuids| uuids.iter().any(|u| u.eq_ignore_ascii_case(PHONE_IAP_UUID)));
        if !has_iap2 {
            continue;
        }
        if let Some(mac) = props.get("Address").and_then(|v| <&str>::try_from(v).ok()) {
            let alias = props
                .get("Alias")
                .or_else(|| props.get("Name"))
                .and_then(|v| <&str>::try_from(v).ok())
                .map(|s| s.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            out.push((path.to_string(), mac.to_owned(), alias));
        }
    }
    Ok(out)
}

async fn probe_bluez_adapter() -> Result<(String, String), String> {
    #[cfg(not(target_os = "linux"))]
    {
        Err("BlueZ is Linux-only".to_owned())
    }
    #[cfg(target_os = "linux")]
    {
        use zbus::{OwnedObjectPath, OwnedVariant};
        let conn = zbus::connection::Builder::system()
            .method_timeout(Duration::from_secs(3))
            .build()
            .await
            .map_err(|e| format!("D-Bus: {e}"))?;
        let reply = conn
            .call_method(
                Some("org.bluez"),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .await
            .map_err(|e| format!("BlueZ GetManagedObjects: {e}"))?;
        let objs: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>> = reply
            .body()
            .deserialize()
            .map_err(|e| format!("BlueZ deserialize: {e}"))?;

        let preferred = front_adapter_path();
        let mut fallback = None;
        for (path, ifaces) in objs {
            let Some(props) = ifaces.get("org.bluez.Adapter1") else {
                continue;
            };
            let Some(addr) = props.get("Address").and_then(|v| <&str>::try_from(v).ok()) else {
                continue;
            };
            let p = path.to_string();
            if preferred.as_deref() == Some(p.as_str()) {
                return Ok((p, addr.to_owned()));
            }
            if fallback.is_none() {
                fallback = Some((p, addr.to_owned()));
            }
        }
        fallback.ok_or_else(|| "no BlueZ Adapter1 found".to_owned())
    }
}

#[cfg(target_os = "linux")]
fn front_adapter_path() -> Option<String> {
    let raw = std::fs::read_to_string("/var/run/btd/bt-front").ok()?;
    let idx: u32 = raw.trim().strip_prefix("hci")?.parse().ok()?;
    Some(format!("/org/bluez/hci{idx}"))
}

fn read_bt_type() -> String {
    Command::new("/usr/bin/bt-type")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn list_hci_adapters() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/sys/class/bluetooth") {
        for e in rd.flatten() {
            if let Some(name) = e.file_name().to_str()
                && name.starts_with("hci")
            {
                out.push(name.to_owned());
            }
        }
    }
    out.sort();
    out
}

fn can_switch_native_bluez(bt_type: &str) -> bool {
    matches!(bt_type, "qca" | "qca-tcu")
        || bt_type.starts_with("bluez-")
        || std::path::Path::new("/sys/bus/platform/devices/BTQC6595:00").exists()
}

fn is_mountpoint(target: &str) -> bool {
    std::fs::read_to_string("/proc/mounts")
        .is_ok_and(|m| m.lines().any(|l| l.split_whitespace().nth(1) == Some(target)))
}

fn is_bt_type_bind_mounted() -> bool {
    is_mountpoint("/usr/bin/bt-type")
}

#[cfg(target_os = "linux")]
fn run_quiet(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "linux")]
fn run_sv(args: &[&str]) -> bool {
    let bin = ["/sbin/sv", "/usr/bin/sv", "/bin/sv"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("sv");
    run_quiet(bin, args)
}

#[cfg(target_os = "linux")]
fn list_uart_hci_adapters() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/sys/class/bluetooth") else {
        return out;
    };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with("hci") {
            continue;
        }
        let target = std::fs::read_link(e.path())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if target.contains("/virtual/") || target.contains("/usb") {
            continue;
        }
        out.push(name);
    }
    out.sort();
    out
}

/// Safely brings down and detaches UART `hci*` adapters WHILE `BMP-BT-REG-ON=1` (powered ON)
/// before cutting chip power, avoiding Linux 5.4 `hci_uart` D-state deadlocks.
#[cfg(target_os = "linux")]
fn safe_detach_uart_hci_while_powered() -> Result<(), String> {
    const AF_BLUETOOTH: libc::c_int = 31;
    const BTPROTO_HCI: libc::c_int = 1;
    const HCIDEVDOWN: libc::Ioctl = 0x4004_48CAu32 as libc::Ioctl;

    let _ = run_sv(&["stop", "qtcar-bluetooth"]);
    let _ = run_sv(&["force-stop", "btd", "obexd", "dbus-session-btd", "btd-helper", "bluetoothd"]);

    let uart_hcis = list_uart_hci_adapters();
    if uart_hcis.is_empty() {
        let _ = run_sv(&["force-stop", "btattach"]);
        return Ok(());
    }

    let gpio = ["/usr/bin/gpio", "/bin/gpio", "/sbin/gpio"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("gpio");
    let _ = run_quiet(gpio, &["BMP-BT-REG-ON", "1"]);

    let hs = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
    if hs >= 0 {
        for name in &uart_hcis {
            if let Some(idx) = name.strip_prefix("hci").and_then(|s| s.parse::<libc::c_int>().ok()) {
                let _ = unsafe { libc::ioctl(hs, HCIDEVDOWN, idx) };
            }
        }
        unsafe { libc::close(hs) };
    }
    std::thread::sleep(Duration::from_millis(250));
    let _ = run_sv(&["force-stop", "btattach"]);

    for _ in 0..24 {
        if list_uart_hci_adapters().is_empty() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("内核蓝牙驱动 hci0 未能安全卸载，请重启车机屏幕后重试".to_owned())
}

/// Bind-mounts a RAM-only safety wrapper over `/usr/bin/bt-power-mcu` so car sleep / `bt-power cycle`
/// always stops `bluetoothd` + `btattach` and waits for `hci0` to vanish BEFORE cutting `BMP-BT-REG-ON`.
#[cfg(target_os = "linux")]
fn stage_and_bind_bt_power_guard() {
    use std::os::unix::fs::PermissionsExt;
    const STAGE_POWER: &str = "/run/evui-tesla/bt-power-mcu-bluez";

    if !Path::new("/usr/bin/bt-power-mcu").exists() || is_mountpoint("/usr/bin/bt-power-mcu") {
        return;
    }
    let Ok(orig) = std::fs::read_to_string("/usr/bin/bt-power-mcu") else {
        return;
    };
    let needle = "gpio BMP-BT-REG-ON 0;";
    if !orig.contains(needle) {
        return;
    }
    let guard = concat!(
        "if is_bluez_bt && [ -d /sys/class/bluetooth/hci0 ]; then\n",
        "        /sbin/sv force-stop bluetoothd >/dev/null 2>&1 || true;\n",
        "        /sbin/sv force-stop btattach >/dev/null 2>&1 || true;\n",
        "        _w=0;\n",
        "        while [ \"$_w\" -lt 25 ] && [ -d /sys/class/bluetooth/hci0 ]; do\n",
        "            sleep 0.2;\n",
        "            _w=$((_w + 1));\n",
        "        done;\n",
        "    fi;\n",
        "    gpio BMP-BT-REG-ON 0;"
    );
    let patched = orig.replacen(needle, guard, 1);
    let _ = std::fs::create_dir_all("/run/evui-tesla");
    if std::fs::write(STAGE_POWER, patched).is_ok()
        && std::fs::set_permissions(STAGE_POWER, std::fs::Permissions::from_mode(0o755)).is_ok()
    {
        let _ = run_quiet("/bin/mount", &["--bind", STAGE_POWER, "/usr/bin/bt-power-mcu"])
            || run_quiet("mount", &["--bind", STAGE_POWER, "/usr/bin/bt-power-mcu"]);
    }
}

/// Optional RAM-only `/usr/bin/bt-type` switch (`qca` / `qca-tcu` -> `bluez-qca` / `bluez-tcu`),
/// reversible at runtime or automatically on reboot. Never writes to read-only RootFS.
fn enable_native_bluez_ram_bind() -> Result<String, String> {
    #[cfg(not(target_os = "linux"))]
    {
        Err("Linux-only".to_owned())
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;

        const STAGE_TYPE: &str = "/run/evui-tesla/bt-type-bluez";
        safe_detach_uart_hci_while_powered()?;

        let _ = std::fs::create_dir_all("/run/evui-tesla");
        let script = concat!(
            "#!/bin/sh\n",
            "if [ -f /usr/bin/is-tcu-available ] && is-tcu-available; then\n",
            "    MODEM_TYPE=$(modem-type)\n",
            "    case \"$MODEM_TYPE\" in\n",
            "        tcu) echo bluez-tcu ;;\n",
            "        *)   echo qca-\"$MODEM_TYPE\" ;;\n",
            "    esac\n",
            "else\n",
            "    if [ -d /sys/bus/platform/devices/BTQC6595:00 ]; then\n",
            "        echo bluez-qca\n",
            "    else\n",
            "        echo bluez-bcm\n",
            "    fi\n",
            "fi\n"
        );
        std::fs::write(STAGE_TYPE, script).map_err(|e| format!("write {STAGE_TYPE}: {e}"))?;
        std::fs::set_permissions(STAGE_TYPE, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {STAGE_TYPE}: {e}"))?;
        let _ = std::fs::remove_file("/var/run/btd/bt-front");

        if !is_bt_type_bind_mounted()
            && !run_quiet("/bin/mount", &["--bind", STAGE_TYPE, "/usr/bin/bt-type"])
            && !run_quiet("mount", &["--bind", STAGE_TYPE, "/usr/bin/bt-type"])
        {
            let _ = restore_stock_bt_ram_unbind();
            return Err("内存挂载 /usr/bin/bt-type 失败（已恢复原厂蓝牙）".to_owned());
        }
        stage_and_bind_bt_power_guard();

        let _ = run_quiet("/usr/bin/bt-power", &["cycle"]);

        let mut found_hci: Option<String> = None;
        for step in 0..60 {
            let list = list_uart_hci_adapters();
            if let Some(first) = list.into_iter().next() {
                found_hci = Some(first.clone());
                let front_ok = std::fs::read_to_string("/var/run/btd/bt-front")
                    .is_ok_and(|s| !s.trim().is_empty());
                if front_ok {
                    break;
                }
                if step >= 12 {
                    let _ = std::fs::create_dir_all("/var/run/btd");
                    let _ = std::fs::write("/var/run/btd/bt-front", format!("{first}\n"));
                    let _ = run_quiet("/bin/chown", &["bt:bt", "/var/run/btd/bt-front"]);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }

        let Some(hci_name) = found_hci else {
            let _ = restore_stock_bt_ram_unbind();
            return Err("原车蓝牙芯片未能在 15 秒内切换至 BlueZ HCI（已自动回滚原厂蓝牙）".to_owned());
        };

        // Allow QCA UART firmware download (`gnbtfw20.tlv` + `gnnv20.bin`) to settle before bluetoothd starts.
        std::thread::sleep(Duration::from_millis(2200));
        let _ = run_sv(&["start", "bluetoothd"]);
        let _ = run_sv(&["start", "qtcar-bluetooth"]);
        let _ = run_sv(&["up", "btd"]);
        Ok(format!("switched bt-type={} hci={hci_name}", read_bt_type()))
    }
}

/// Cleanly restores Tesla's stock Bluetooth stack by unmounting RAM overlays and restarting `qtcar-bluetooth`.
fn restore_stock_bt_ram_unbind() -> Result<String, String> {
    #[cfg(not(target_os = "linux"))]
    {
        Err("Linux-only".to_owned())
    }
    #[cfg(target_os = "linux")]
    {
        let detach_res = safe_detach_uart_hci_while_powered();
        for target in ["/usr/bin/bt-power-mcu", "/usr/bin/bt-type"] {
            for _ in 0..5 {
                if !is_mountpoint(target) {
                    break;
                }
                let _ = run_quiet("/bin/umount", &["-l", target]) || run_quiet("umount", &["-l", target]);
                std::thread::sleep(Duration::from_millis(120));
            }
        }
        let _ = std::fs::remove_file("/var/run/btd/bt-front");
        let _ = std::fs::remove_file("/run/evui-tesla/bt-type-bluez");
        let _ = std::fs::remove_file("/run/evui-tesla/bt-power-mcu-bluez");
        if detach_res.is_ok() {
            let _ = run_quiet("/usr/bin/bt-power", &["cycle"]);
            let _ = run_sv(&["start", "qtcar-bluetooth"]);
        }
        detach_res?;
        Ok(format!("restored bt-type={}", read_bt_type()))
    }
}

// ---------------------------------------------------------------------------
// Linux AF_BLUETOOTH RFCOMM Async Wrapper & Pure-Rust L2CAP SDP Lookup
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
struct AsyncRfcommStream {
    inner: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "linux")]
impl AsyncRfcommStream {
    fn from_owned_fd(fd: std::os::fd::OwnedFd) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let raw = fd.as_raw_fd();
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            // SAFETY: `fd` is an exclusively owned non-blocking RFCOMM socket fd kept alive inside `AsyncFd`.
            inner: unsafe { tokio::io::unix::AsyncFd::register(fd)? },
        })
    }
}

#[cfg(target_os = "linux")]
impl tokio::io::AsyncRead for AsyncRfcommStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::os::fd::AsRawFd;
        loop {
            let mut guard = match self.inner.poll_read_ready(cx) {
                std::task::Poll::Ready(Ok(g)) => g,
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            };
            let unfilled = buf.initialize_unfilled();
            let rc = unsafe {
                libc::read(
                    self.inner.as_raw_fd(),
                    unfilled.as_mut_ptr().cast(),
                    unfilled.len(),
                )
            };
            if rc >= 0 {
                buf.advance(rc as usize);
                return std::task::Poll::Ready(Ok(()));
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                guard.clear_ready();
                continue;
            }
            return std::task::Poll::Ready(Err(err));
        }
    }
}

#[cfg(target_os = "linux")]
impl tokio::io::AsyncWrite for AsyncRfcommStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        use std::os::fd::AsRawFd;
        loop {
            let mut guard = match self.inner.poll_write_ready(cx) {
                std::task::Poll::Ready(Ok(g)) => g,
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            };
            let rc = unsafe {
                libc::send(
                    self.inner.as_raw_fd(),
                    buf.as_ptr().cast(),
                    buf.len(),
                    libc::MSG_NOSIGNAL,
                )
            };
            if rc >= 0 {
                return std::task::Poll::Ready(Ok(rc as usize));
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                guard.clear_ready();
                continue;
            }
            return std::task::Poll::Ready(Err(err));
        }
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        use std::os::fd::AsRawFd;
        unsafe { libc::shutdown(self.inner.as_raw_fd(), libc::SHUT_RDWR) };
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(target_os = "linux")]
fn connect_rfcomm_direct(mac: &str) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;

    const AF_BLUETOOTH: libc::c_int = 31;
    const BTPROTO_L2CAP: libc::c_int = 0;
    const BTPROTO_RFCOMM: libc::c_int = 3;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BdAddr {
        b: [u8; 6],
    }
    #[repr(C)]
    struct SockAddrRc {
        rc_family: libc::sa_family_t,
        rc_bdaddr: BdAddr,
        rc_channel: u8,
    }
    #[repr(C)]
    struct SockAddrL2 {
        l2_family: libc::sa_family_t,
        l2_psm: u16,
        l2_bdaddr: BdAddr,
        l2_cid: u16,
        l2_bdaddr_type: u8,
    }

    let parts: Vec<&str> = mac.split(':').collect();
    if parts.len() != 6 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad BT MAC"));
    }
    let mut b = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        b[5 - i] = u8::from_str_radix(p, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad BT MAC hex"))?;
    }
    let bdaddr = BdAddr { b };

    // Pure-Rust L2CAP PSM=1 SDP ServiceSearchAttribute query for PHONE_IAP_UUID
    const IAP2_UUID_BYTES: [u8; 16] = [
        0x00, 0x00, 0x00, 0x00, 0xDE, 0xCA, 0xFA, 0xDE,
        0xDE, 0xCA, 0xDE, 0xAF, 0xDE, 0xCA, 0xCA, 0xFE,
    ];
    let channel = (|| -> Option<u8> {
        let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, BTPROTO_L2CAP) };
        if fd < 0 {
            return None;
        }
        let _guard = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let tv = libc::timeval { tv_sec: 4, tv_usec: 0 };
        unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVTIMEO, (&raw const tv).cast(), std::mem::size_of::<libc::timeval>() as libc::socklen_t);
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDTIMEO, (&raw const tv).cast(), std::mem::size_of::<libc::timeval>() as libc::socklen_t);
        }
        let addr = SockAddrL2 {
            l2_family: AF_BLUETOOTH as libc::sa_family_t,
            l2_psm: 1u16.to_le(),
            l2_bdaddr: bdaddr,
            l2_cid: 0,
            l2_bdaddr_type: 0,
        };
        if unsafe { libc::connect(fd, (&raw const addr).cast(), std::mem::size_of::<SockAddrL2>() as libc::socklen_t) } != 0 {
            return None;
        }
        let mut params = vec![0x35, 17, 0x1C];
        params.extend_from_slice(&IAP2_UUID_BYTES);
        params.extend_from_slice(&1024u16.to_be_bytes());
        params.extend_from_slice(&[0x35, 0x03, 0x09, 0x00, 0x04, 0x00]);
        let mut req = Vec::with_capacity(5 + params.len());
        req.push(0x06);
        req.extend_from_slice(&1u16.to_be_bytes());
        req.extend_from_slice(&(params.len() as u16).to_be_bytes());
        req.extend_from_slice(&params);
        if unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) } <= 0 {
            return None;
        }
        let mut resp = [0u8; 2048];
        let n = unsafe { libc::recv(fd, resp.as_mut_ptr().cast(), resp.len(), 0) };
        if n <= 7 || resp[0] != 0x07 {
            return None;
        }
        resp[7..n as usize]
            .windows(5)
            .find(|w| w[0] == 0x19 && w[1] == 0x00 && w[2] == 0x03 && w[3] == 0x08 && (1..=30).contains(&w[4]))
            .map(|w| w[4])
    })()
    .unwrap_or(1);

    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, BTPROTO_RFCOMM) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let addr = SockAddrRc {
        rc_family: AF_BLUETOOTH as libc::sa_family_t,
        rc_bdaddr: bdaddr,
        rc_channel: channel,
    };
    if unsafe { libc::connect(fd, (&raw const addr).cast(), std::mem::size_of::<SockAddrRc>() as libc::socklen_t) } != 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err);
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}
