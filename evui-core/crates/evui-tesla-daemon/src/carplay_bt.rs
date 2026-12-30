//! Pure BlueZ `Profile1` & Wireless CarPlay iAP2 RFCOMM client (`carplay_bt.rs`).
//!
//! Platform boundary:
//! - Hardware Bluetooth stack management & reversible RAM-only BlueZ switching (`qca`/`qca-tcu` <-> `bluez-*`)
//!   belong exclusively to `EvuiOS` (`BluetoothManager::switch_native_bluez` via `/run/evuios/vehicle-feed.sock`).
//! - This module contains ZERO `mount`, `sv`, `gpio`, or `HCIDEVDOWN` calls: it simply registers `org.bluez.Profile1`
//!   endpoints (`WIRELESS_IAP_UUID`, `CARPLAY_UUID`, `PHONE_IAP_UUID`) when BlueZ is available, delegates user-requested
//!   stack switches to `EvuiOS`, and drives `evui_carplay::iap2::run_wireless_carplay_trigger`.

#[cfg(target_os = "linux")]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::io;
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

use crate::evuios_feed::{EvuiOsBtStackState, EvuiOsCommand};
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
    pub os_bt: watch::Receiver<EvuiOsBtStackState>,
    pub os_cmd_tx: mpsc::UnboundedSender<EvuiOsCommand>,
}

/// Read-only BlueZ & MFi readiness summary for `--check-carplay`.
pub async fn describe_carplay_readiness(mfi: Option<&dyn MfiAuthenticator>) -> String {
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
        Ok((path, mac)) => {
            format!("CarPlay hci={hcis:?} bluez=ready adapter={path} mac={mac} mfi=({mfi_desc})")
        }
        Err(why) => format!("CarPlay hci={hcis:?} bluez=unavailable ({why}) mfi=({mfi_desc})"),
    }
}

/// Long-running background task keeping BlueZ iAP2 profiles registered and triggering Wireless CarPlay
/// whenever a paired iPhone connects over Bluetooth while the `EvuiOS` car hotspot and MFi identity are ready.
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
    let mut os_bt_rx = cfg.os_bt.clone();

    loop {
        if *stop.borrow() {
            return;
        }
        let os_bt = os_bt_rx.borrow_and_update().clone();
        let bt_type = if os_bt.bt_type.is_empty() {
            "unknown".to_owned()
        } else {
            os_bt.bt_type.clone()
        };
        let can_switch_bluez = os_bt.can_switch_bluez;
        let bt_overridden = os_bt.bt_overridden;

        if let Some(enabling) = os_bt.switching {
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
                active_stage: "switching".to_owned(),
                detail: if enabling {
                    "正在由 EvuiOS 无损内存切换至特斯拉内置 BlueZ 蓝牙栈（约 6 秒）…".to_owned()
                } else {
                    "正在由 EvuiOS 恢复特斯拉原厂蓝牙栈（约 4 秒）…".to_owned()
                },
            });
            tokio::select! {
                _ = stop.changed() => { if *stop.borrow() { return; } }
                _ = os_bt_rx.changed() => {}
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            continue;
        }

        let mut pending_ctrl: Option<CarPlayBtControl> = None;

        match probe_bluez_adapter().await {
            Ok((adapter_path, mac)) => {
                let _ = bt_mac_tx.send_if_modified(|v| {
                    let changed = v.as_deref() != Some(mac.as_str());
                    *v = Some(mac.clone());
                    changed
                });
                let detail = if let Some(err) = &os_bt.last_error {
                    err.clone()
                } else if mfi_ready {
                    format!("蓝牙 {mac} 与 MFi ({mfi_source}) 就绪，在原车蓝牙连上 iPhone 后自动拉起无线 CarPlay")
                } else {
                    format!("蓝牙 {mac} 就绪，但缺少 MFi 认证（未检测到车载芯片或 mfi/ 证书文件）")
                };
                let stage = if os_bt.last_error.is_some() { "switch_error" } else { "ready" };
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
                    active_stage: stage.to_owned(),
                    detail,
                });

                match serve_bluez_session(
                    &cfg,
                    &adapter_path,
                    &mac,
                    &mfi_source,
                    &status_tx,
                    &mut os_bt_rx,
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
                let (active_stage, detail) = if let Some(err) = &os_bt.last_error {
                    ("switch_error".to_owned(), err.clone())
                } else if can_switch_bluez {
                    (
                        "unavailable".to_owned(),
                        format!(
                            "原车蓝牙为 {bt_type}（非 BlueZ）；车载 MFi 认证{}，可调用 EvuiOS 一键切换至内置 BlueZ 开启无线 CarPlay",
                            if mfi_ready { "已就绪" } else { "未就绪" }
                        ),
                    )
                } else {
                    ("unavailable".to_owned(), format!("BlueZ 蓝牙暂不可用：{why}"))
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
                    active_stage,
                    detail,
                });

                tokio::select! {
                    _ = stop.changed() => {
                        if *stop.borrow() {
                            return;
                        }
                    }
                    _ = os_bt_rx.changed() => {}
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
            let _ = cfg.os_cmd_tx.send(EvuiOsCommand::SetBluezStack(enabling));
            let cur = os_bt_rx.borrow().clone();
            status_tx.send_replace(CarPlayBtStatus {
                bt_type: if cur.bt_type.is_empty() { "unknown".into() } else { cur.bt_type },
                bluez_ready: false,
                can_switch_bluez: cur.can_switch_bluez,
                bt_overridden: cur.bt_overridden,
                bt_mac: None,
                mfi_source: mfi_source.clone(),
                mfi_ready,
                connected_phone: None,
                held_back: false,
                active_stage: "switching".to_owned(),
                detail: if enabling {
                    "正在由 EvuiOS 无损内存切换至特斯拉内置 BlueZ 蓝牙栈（约 6 秒）…".to_owned()
                } else {
                    "正在由 EvuiOS 恢复特斯拉原厂蓝牙栈（约 4 秒）…".to_owned()
                },
            });
        }
    }
}

#[cfg(target_os = "linux")]
struct SharedProfileState {
    cfg: CarPlayBtConfig,
    bt_mac: String,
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
                let os = state.cfg.os_bt.borrow().clone();
                state.status_tx.send_replace(CarPlayBtStatus {
                    bt_type: if os.bt_type.is_empty() { "bluez".into() } else { os.bt_type },
                    bluez_ready: true,
                    can_switch_bluez: os.can_switch_bluez,
                    bt_overridden: os.bt_overridden,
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
    mfi_source: &str,
    status_tx: &watch::Sender<CarPlayBtStatus>,
    os_bt_rx: &mut watch::Receiver<EvuiOsBtStackState>,
    control_rx: &mut mpsc::UnboundedReceiver<CarPlayBtControl>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Option<CarPlayBtControl>, String> {
    use zbus::{ObjectPath, Variant};

    let state = Arc::new(SharedProfileState {
        cfg: cfg.clone(),
        bt_mac: bt_mac.to_owned(),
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
            Ok(()) = os_bt_rx.changed() => {
                let os = os_bt_rx.borrow_and_update().clone();
                if os.switching.is_some() {
                    break;
                }
                status_tx.send_if_modified(|st| {
                    let next_bt = if os.bt_type.is_empty() { st.bt_type.clone() } else { os.bt_type.clone() };
                    let changed = st.bt_type != next_bt
                        || st.can_switch_bluez != os.can_switch_bluez
                        || st.bt_overridden != os.bt_overridden;
                    st.bt_type = next_bt;
                    st.can_switch_bluez = os.can_switch_bluez;
                    st.bt_overridden = os.bt_overridden;
                    changed
                });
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
        for (dev_path, dev_mac, _alias) in devices {
            if state.has_active_worker(&dev_path) || state.is_held_back(&dev_path) || state.is_held_back("*") {
                continue;
            }
            tracing::info!(device = %dev_path, mac = %dev_mac, "proactively initiating Wireless CarPlay iAP2");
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
    _mfi_source: &str,
    _status_tx: &watch::Sender<CarPlayBtStatus>,
    os_bt_rx: &mut watch::Receiver<EvuiOsBtStackState>,
    control_rx: &mut mpsc::UnboundedReceiver<CarPlayBtControl>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Option<CarPlayBtControl>, String> {
    tokio::select! {
        _ = stop.wait_for(|s| *s) => Ok(None),
        _ = os_bt_rx.changed() => Ok(None),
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
