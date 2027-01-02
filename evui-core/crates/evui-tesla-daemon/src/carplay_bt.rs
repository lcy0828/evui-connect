//! Pure BlueZ `Profile1` & Wireless CarPlay iAP2 RFCOMM client (`carplay_bt.rs`).
//!
//! Platform boundary:
//! - Hardware Bluetooth stack management & reversible RAM-only BlueZ switching (`qca`/`qca-tcu` <-> `bluez-*`)
//!   belong exclusively to `EvuiOS` (`BluetoothManager::switch_native_bluez` via `/run/evuios/vehicle-feed.sock`).
//! - This module contains ZERO `mount`, `sv`, `gpio`, or `HCIDEVDOWN` calls: it simply registers `org.bluez.Profile1`
//!   endpoints (`WIRELESS_IAP_UUID`, `CARPLAY_UUID`, `PHONE_IAP_UUID`) when BlueZ is available, delegates user-requested
//!   stack switches to `EvuiOS`, and drives `evui_carplay::iap2::run_wireless_carplay_trigger`.

use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
use std::time::Duration;

#[cfg(target_os = "linux")]
use evui_android_auto::{
    ANDROID_AUTO_RFCOMM_UUID, AaTriggerStage, WirelessAaTriggerConfig, run_wireless_aa_trigger,
};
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
use crate::mfi_manager::SharedMfi;
use crate::softap::HotspotStatus;
#[cfg(target_os = "linux")]
use crate::softap::{SOFTAP_IPV4, read_ap_bssid};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CarPlayBtControl {
    EnableNativeBluez,
    RestoreStockBt,
    /// Suppress auto-retriggering currently connected Bluetooth iPhone(s) after a manual user disconnect.
    HoldBack,
    /// Clear manual holdback and immediately re-trigger Wireless CarPlay for connected paired iPhones.
    ReconnectNow,
    /// Explicitly switch/connect Wireless CarPlay to the paired iPhone with the given Bluetooth MAC.
    ConnectPhone(String),
    /// Remove a paired iPhone from BlueZ so it no longer auto-connects.
    ForgetPhone(String),
    /// Suppress auto-retriggering Wireless Android Auto after a manual user disconnect.
    HoldBackAndroidAuto,
    /// Clear manual holdback and re-trigger Wireless Android Auto for connected paired Android phones.
    ReconnectAndroidAuto,
    /// Fully restart CarPlay Bluetooth iAP2 profile registration and clear holdback.
    RestartCarPlay,
    /// Fully restart Android Auto Bluetooth RFCOMM profile registration and clear holdback.
    RestartAndroidAuto,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CarPlayBtPhone {
    pub path: String,
    pub mac: String,
    pub name: String,
    pub connected: bool,
    pub held_back: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AaBtStatus {
    pub connected_phone: Option<String>,
    pub held_back: bool,
    pub active_stage: String,
    pub detail: String,
    pub ap_bssid: Option<String>,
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
    pub iphones: Vec<CarPlayBtPhone>,
}

#[derive(Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct CarPlayBtConfig {
    pub identity: AccessoryIdentity,
    pub mfi: SharedMfi,
    pub carplay_port: u16,
    pub android_auto_port: u16,
    pub hotspot: watch::Receiver<HotspotStatus>,
    pub carplay_enabled: watch::Receiver<bool>,
    pub android_auto_enabled: watch::Receiver<bool>,
    pub carplay_no_auto_macs: watch::Receiver<HashSet<String>>,
    pub airplay_connected: Arc<AtomicBool>,
    pub android_auto_connected: Arc<AtomicBool>,
    pub os_bt: watch::Receiver<EvuiOsBtStackState>,
    pub os_cmd_tx: mpsc::UnboundedSender<EvuiOsCommand>,
    pub mdns_nudge_tx: watch::Sender<u64>,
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
    aa_status_tx: watch::Sender<AaBtStatus>,
    mut control_rx: mpsc::UnboundedReceiver<CarPlayBtControl>,
    mut stop: watch::Receiver<bool>,
) {
    let mut os_bt_rx = cfg.os_bt.clone();
    let mut mfi_rx = cfg.mfi.subscribe();

    loop {
        if *stop.borrow() {
            return;
        }
        let mfi_now = mfi_rx.borrow_and_update().clone();
        let mfi_source = mfi_now.source;
        let mfi_ready = mfi_now.ready;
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
                iphones: Vec::new(),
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
                    iphones: Vec::new(),
                });

                aa_status_tx.send_replace(AaBtStatus {
                    connected_phone: None,
                    held_back: false,
                    active_stage: "ready".to_owned(),
                    detail: format!("蓝牙 {mac} 已就绪，连上安卓手机蓝牙后自动拉起无线 Android Auto"),
                    ap_bssid: crate::softap::read_ap_bssid(),
                });

                match serve_bluez_session(
                    &cfg,
                    &adapter_path,
                    &mac,
                    &status_tx,
                    &aa_status_tx,
                    &mut os_bt_rx,
                    &mut mfi_rx,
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
                aa_status_tx.send_replace(AaBtStatus {
                    connected_phone: None,
                    held_back: false,
                    active_stage: active_stage.clone(),
                    detail: if can_switch_bluez {
                        format!("原车蓝牙为 {bt_type}（非 BlueZ）；启用兼容蓝牙栈即可自动拉起无线 Android Auto")
                    } else {
                        detail.clone()
                    },
                    ap_bssid: crate::softap::read_ap_bssid(),
                });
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
                    iphones: Vec::new(),
                });

                tokio::select! {
                    _ = stop.changed() => {
                        if *stop.borrow() {
                            return;
                        }
                    }
                    _ = os_bt_rx.changed() => {}
                    _ = mfi_rx.changed() => {}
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
                CarPlayBtControl::HoldBack
                | CarPlayBtControl::ReconnectNow
                | CarPlayBtControl::ConnectPhone(_)
                | CarPlayBtControl::ForgetPhone(_)
                | CarPlayBtControl::HoldBackAndroidAuto
                | CarPlayBtControl::ReconnectAndroidAuto
                | CarPlayBtControl::RestartCarPlay
                | CarPlayBtControl::RestartAndroidAuto => continue,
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
                iphones: Vec::new(),
            });
        }
    }
}

#[cfg(target_os = "linux")]
struct CarPlayWorker {
    id: u64,
    abort: tokio::task::AbortHandle,
    waiting: bool,
}

#[cfg(target_os = "linux")]
struct SharedProfileState {
    cfg: CarPlayBtConfig,
    bt_mac: String,
    status_tx: watch::Sender<CarPlayBtStatus>,
    aa_status_tx: watch::Sender<AaBtStatus>,
    stop_rx: watch::Receiver<bool>,
    next_worker_id: std::sync::atomic::AtomicU64,
    workers: Mutex<HashMap<String, CarPlayWorker>>,
    aa_workers: Mutex<HashMap<String, (u64, tokio::task::AbortHandle)>>,
    /// Devices currently executing a blocking `connect_rfcomm_direct` call (prevents overlapping poll spawns).
    direct_connecting: Mutex<HashSet<String>>,
    /// Devices suppressed after manual user disconnect until Bluetooth reconnects or explicit `ReconnectNow`.
    held_back: Mutex<HashSet<String>>,
    /// Explicit one-shot target iPhone MAC requested by the driver with expiry window
    /// (overrides `carplay_no_auto_macs` across BlueZ `ConnectProfile` -> `NewConnection` callback).
    forced_mac: Mutex<Option<(String, std::time::Instant)>>,
    aa_held_back: Mutex<HashSet<String>>,
    /// Latest Bluetooth device alias seen (`dev_path -> alias`).
    device_names: Mutex<HashMap<String, String>>,
    /// Latest paired iPhone BT MAC seen (`dev_path -> uppercase MAC`).
    device_macs: Mutex<HashMap<String, String>>,
    aa_device_names: Mutex<HashMap<String, String>>,
}

#[cfg(target_os = "linux")]
impl SharedProfileState {
    fn is_forced_mac(&self, mac: &str) -> bool {
        let mut g = self.forced_mac.lock().unwrap();
        match g.as_ref() {
            Some((m, expires)) if std::time::Instant::now() < *expires => m.eq_ignore_ascii_case(mac),
            Some(_) => {
                *g = None;
                false
            }
            None => false,
        }
    }

    fn is_held_back(&self, device: &str) -> bool {
        self.held_back.lock().unwrap().contains(device)
    }

    fn has_any_held_back(&self) -> bool {
        !self.held_back.lock().unwrap().is_empty()
    }

    fn current_connected_phone(&self) -> Option<String> {
        self.device_names.lock().unwrap().values().find(|n| !n.is_empty()).cloned()
    }

    fn current_aa_phone(&self) -> Option<String> {
        self.aa_device_names.lock().unwrap().values().find(|n| !n.is_empty()).cloned()
    }

    fn is_aa_held_back(&self, device: &str) -> bool {
        self.aa_held_back.lock().unwrap().contains(device)
    }

    fn has_any_aa_held_back(&self) -> bool {
        !self.aa_held_back.lock().unwrap().is_empty()
    }

    fn has_active_aa_worker(&self, device: &str) -> bool {
        let mut g = self.aa_workers.lock().unwrap();
        g.retain(|_, (_, h)| !h.is_finished());
        g.contains_key(device)
    }

    fn stop_all_aa(&self) {
        let mut g = self.aa_workers.lock().unwrap();
        for (_, (_, h)) in g.drain() {
            h.abort();
        }
    }

    fn spawn_aa_rfcomm_fd(self: &Arc<Self>, device: String, fd: std::os::fd::OwnedFd) -> Result<(), String> {
        if !*self.cfg.android_auto_enabled.borrow() {
            return Err("Android Auto paused by active projection mode".to_owned());
        }
        if self.is_aa_held_back(&device) || self.is_aa_held_back("*") {
            tracing::info!(%device, "ignoring Android Auto RFCOMM while device is held back after manual disconnect");
            return Err("Android Auto held back after manual disconnect".to_owned());
        }
        let HotspotStatus::Ready { ssid, passphrase, .. } = self.cfg.hotspot.borrow().clone() else {
            return Err("car hotspot not ready".to_owned());
        };
        let bssid = read_ap_bssid().unwrap_or_else(|| self.bt_mac.clone());
        let mut workers = self.aa_workers.lock().unwrap();
        workers.retain(|_, (_, h)| !h.is_finished());
        if workers.contains_key(&device) {
            return Ok(());
        }
        let stream = AsyncRfcommStream::from_owned_fd(fd).map_err(|e| format!("wrap AA RFCOMM fd: {e}"))?;
        let trigger_cfg = WirelessAaTriggerConfig {
            headunit_ip: SOFTAP_IPV4,
            tcp_port: self.cfg.android_auto_port,
            ssid,
            passphrase,
            bssid: bssid.clone(),
        };
        let stop_rx = self.stop_rx.clone();
        let state = self.clone();
        let dev_key = device.clone();
        let worker_id = self.next_worker_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let handle = tokio::spawn(async move {
            tracing::info!(device = %dev_key, "starting Wireless Android Auto RFCOMM Wi-Fi bootstrap");
            let res = run_wireless_aa_trigger(stream, trigger_cfg, stop_rx, |stage| {
                let (st_str, zh) = match stage {
                    AaTriggerStage::Starting => ("aa_starting", "正在通过蓝牙向安卓手机发起无线 Android Auto"),
                    AaTriggerStage::WifiRequested => ("aa_wifi_requested", "手机正在请求车机 5 GHz 热点信息"),
                    AaTriggerStage::WifiSent => ("aa_wifi_sent", "已向手机下发车机 5 GHz 热点凭证"),
                    AaTriggerStage::StartAccepted => ("aa_start_accepted", "手机已确认启动无线 Android Auto"),
                    AaTriggerStage::WifiConnected => ("aa_wifi_connected", "手机已连入车机热点，正在建立投屏画面"),
                };
                state.aa_status_tx.send_replace(AaBtStatus {
                    connected_phone: state.current_aa_phone(),
                    held_back: state.has_any_aa_held_back(),
                    active_stage: st_str.to_owned(),
                    detail: zh.to_owned(),
                    ap_bssid: Some(bssid.clone()),
                });
            })
            .await;
            match res {
                Ok(started) => tracing::info!(device = %dev_key, started, "Android Auto RFCOMM bootstrap finished"),
                Err(e) => tracing::warn!(device = %dev_key, "Android Auto RFCOMM bootstrap error: {e}"),
            }
            let mut g = state.aa_workers.lock().unwrap();
            if g.get(&dev_key).is_some_and(|(id, _)| *id == worker_id) {
                g.remove(&dev_key);
            }
        });
        workers.insert(device, (worker_id, handle.abort_handle()));
        Ok(())
    }

    fn spawn_rfcomm_fd(
        self: &Arc<Self>,
        device: String,
        fd: std::os::fd::OwnedFd,
        replace_if_waiting: bool,
    ) -> Result<(), String> {
        if !*self.cfg.carplay_enabled.borrow() {
            return Err("CarPlay paused by active projection mode".to_owned());
        }
        if self.is_held_back(&device) {
            tracing::info!(%device, "ignoring CarPlay iAP2 while device is held back after manual disconnect");
            return Err("CarPlay held back after manual disconnect".to_owned());
        }
        if let Some(mac) = self.device_macs.lock().unwrap().get(&device).cloned() {
            let forced = self.is_forced_mac(&mac);
            if !forced && self.cfg.carplay_no_auto_macs.borrow().contains(&mac) {
                tracing::info!(%device, %mac, "ignoring CarPlay iAP2 because phone is marked manual-only");
                return Err("CarPlay auto-connect disabled for this iPhone".to_owned());
            }
        }
        let Some(mfi) = self.cfg.mfi.current() else {
            return Err("MFi identity unavailable".to_owned());
        };
        let HotspotStatus::Ready { ssid, passphrase, channel } = self.cfg.hotspot.borrow().clone() else {
            return Err("car hotspot not ready".to_owned());
        };

        let mut workers = self.workers.lock().unwrap();
        workers.retain(|_, w| !w.abort.is_finished());
        if let Some(existing) = workers.get(&device) {
            if replace_if_waiting && existing.waiting {
                tracing::info!(%device, "replacing WaitingPhone iAP2 worker with incoming iPhone RFCOMM connection");
                if let Some(old) = workers.remove(&device) {
                    old.abort.abort();
                }
            } else {
                tracing::info!(%device, "iAP2 worker already running for device; ignoring duplicate connection");
                return Ok(());
            }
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
        let worker_id = self.next_worker_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);

        let handle = tokio::spawn(async move {
            tracing::info!(device = %dev_key, "starting Wireless CarPlay iAP2 trigger worker");
            let res = run_wireless_carplay_trigger(stream, trigger_cfg, airplay_connected, stop_rx, |stage| {
                let (st_str, zh) = match stage {
                    TriggerStage::Starting => ("iap2_starting", "正在与 iPhone 建立蓝牙 iAP2 链接"),
                    TriggerStage::Identified => ("iap2_identified", "iPhone 已识别车机"),
                    TriggerStage::Authenticated => ("iap2_authenticated", "MFi 配件认证已通过"),
                    TriggerStage::WifiConfigSent => {
                        state.cfg.mdns_nudge_tx.send_modify(|n| *n = n.wrapping_add(1));
                        ("wifi_sent", "已向 iPhone 下发车机 5 GHz 热点凭证")
                    }
                    TriggerStage::StartSessionSent => {
                        state.cfg.mdns_nudge_tx.send_modify(|n| *n = n.wrapping_add(1));
                        ("carplay_started", "已通知 iPhone 启动无线 CarPlay")
                    }
                    TriggerStage::WaitingPhone => {
                        if let Some(w) = state.workers.lock().unwrap().get_mut(&dev_key)
                            && w.id == worker_id
                        {
                            w.waiting = true;
                        }
                        state.cfg.mdns_nudge_tx.send_modify(|n| *n = n.wrapping_add(1));
                        (
                            "carplay_waiting_phone",
                            "已下发 CarPlay，若未弹出请在 iPhone「设置 → 通用 → CarPlay 车载」确认或点重连",
                        )
                    }
                };
                let os = state.cfg.os_bt.borrow().clone();
                let mfi_now = state.cfg.mfi.status();
                let prev_iphones = state.status_tx.borrow().iphones.clone();
                state.status_tx.send_replace(CarPlayBtStatus {
                    bt_type: if os.bt_type.is_empty() { "bluez".into() } else { os.bt_type },
                    bluez_ready: true,
                    can_switch_bluez: os.can_switch_bluez,
                    bt_overridden: os.bt_overridden,
                    bt_mac: Some(state.bt_mac.clone()),
                    mfi_source: mfi_now.source,
                    mfi_ready: mfi_now.ready,
                    connected_phone: state.current_connected_phone(),
                    held_back: state.has_any_held_back(),
                    active_stage: st_str.to_owned(),
                    detail: zh.to_owned(),
                    iphones: prev_iphones,
                });
            })
            .await;
            match res {
                Ok(started) => tracing::info!(device = %dev_key, started, "iAP2 trigger worker finished"),
                Err(e) => tracing::warn!(device = %dev_key, "iAP2 trigger worker error: {e}"),
            }
            let mut g = state.workers.lock().unwrap();
            if g.get(&dev_key).is_some_and(|w| w.id == worker_id) {
                g.remove(&dev_key);
            }
        });
        workers.insert(
            device,
            CarPlayWorker {
                id: worker_id,
                abort: handle.abort_handle(),
                waiting: false,
            },
        );
        Ok(())
    }

    fn disconnect_carplay_device(&self, device: &str) {
        if let Some(w) = self.workers.lock().unwrap().remove(device) {
            w.abort.abort();
        }
    }

    fn disconnect_aa_device(&self, device: &str) {
        if let Some((_, h)) = self.aa_workers.lock().unwrap().remove(device) {
            h.abort();
        }
    }

    fn disconnect_device(&self, device: &str) {
        self.disconnect_carplay_device(device);
        self.disconnect_aa_device(device);
    }

    fn stop_all_carplay(&self) {
        let mut g = self.workers.lock().unwrap();
        for (_, w) in g.drain() {
            w.abort.abort();
        }
    }

    fn stop_all(&self) {
        self.stop_all_carplay();
        self.stop_all_aa();
    }

    fn has_active_worker(&self, device: &str) -> bool {
        let mut g = self.workers.lock().unwrap();
        g.retain(|_, w| !w.abort.is_finished());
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
        self.state.stop_all_carplay();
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
            .spawn_rfcomm_fd(dev_str, std_fd, true)
            .map_err(zbus::fdo::Error::Failed)
    }

    async fn request_disconnection(&self, device: zbus::OwnedObjectPath) -> zbus::fdo::Result<()> {
        let dev_str = device.to_string();
        tracing::info!(device = %dev_str, "BlueZ Profile1.RequestDisconnection");
        self.state.disconnect_carplay_device(&dev_str);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
struct BluezAaProfile {
    state: Arc<SharedProfileState>,
}

#[cfg(target_os = "linux")]
#[zbus::interface(name = "org.bluez.Profile1")]
impl BluezAaProfile {
    async fn release(&self) {
        tracing::info!("BlueZ released Android Auto Profile1 registration");
        self.state.stop_all_aa();
    }

    async fn new_connection(
        &self,
        device: zbus::OwnedObjectPath,
        fd: zbus::OwnedFd,
        _fd_properties: HashMap<String, zbus::OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        let dev_str = device.to_string();
        tracing::info!(device = %dev_str, "BlueZ Android Auto Profile1.NewConnection received");
        let std_fd: std::os::fd::OwnedFd = fd.into();
        self.state
            .spawn_aa_rfcomm_fd(dev_str, std_fd)
            .map_err(zbus::fdo::Error::Failed)
    }

    async fn request_disconnection(&self, device: zbus::OwnedObjectPath) -> zbus::fdo::Result<()> {
        let dev_str = device.to_string();
        tracing::info!(device = %dev_str, "BlueZ Android Auto Profile1.RequestDisconnection");
        self.state.disconnect_aa_device(&dev_str);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn serve_bluez_session(
    cfg: &CarPlayBtConfig,
    adapter_path: &str,
    bt_mac: &str,
    status_tx: &watch::Sender<CarPlayBtStatus>,
    aa_status_tx: &watch::Sender<AaBtStatus>,
    os_bt_rx: &mut watch::Receiver<EvuiOsBtStackState>,
    mfi_rx: &mut watch::Receiver<crate::mfi_manager::MfiStatusSummary>,
    control_rx: &mut mpsc::UnboundedReceiver<CarPlayBtControl>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Option<CarPlayBtControl>, String> {
    use zbus::ObjectPath;

    let state = Arc::new(SharedProfileState {
        cfg: cfg.clone(),
        bt_mac: bt_mac.to_owned(),
        status_tx: status_tx.clone(),
        aa_status_tx: aa_status_tx.clone(),
        stop_rx: stop.clone(),
        next_worker_id: std::sync::atomic::AtomicU64::new(0),
        workers: Mutex::new(HashMap::new()),
        aa_workers: Mutex::new(HashMap::new()),
        direct_connecting: Mutex::new(HashSet::new()),
        held_back: Mutex::new(HashSet::new()),
        forced_mac: Mutex::new(None),
        aa_held_back: Mutex::new(HashSet::new()),
        device_names: Mutex::new(HashMap::new()),
        device_macs: Mutex::new(HashMap::new()),
        aa_device_names: Mutex::new(HashMap::new()),
    });

    const PROFILES: [(&str, &str, &str, u16, bool); 4] = [
        ("/cn/evui/profile/iap2", WIRELESS_IAP_UUID, "Wireless iAP", 3, false),
        ("/cn/evui/profile/carplay", CARPLAY_UUID, "CarPlay", 4, false),
        ("/cn/evui/profile/phone", PHONE_IAP_UUID, "Wireless iAP Phone", 0, false),
        ("/cn/evui/profile/android_auto", ANDROID_AUTO_RFCOMM_UUID, "Android Auto Wireless", 8, true),
    ];

    let mut builder = zbus::connection::Builder::system().method_timeout(Duration::from_secs(5));
    for (path, _, _, _, is_aa) in PROFILES {
        if is_aa {
            builder = builder.serve_at(path, BluezAaProfile { state: state.clone() });
        } else {
            builder = builder.serve_at(path, BluezIap2Profile { state: state.clone() });
        }
    }
    let conn = builder.build().await.map_err(|e| format!("connect system dbus: {e}"))?;

    async fn register_group(conn: &zbus::Connection, profiles: &[(&'static str, &str, &str, u16, bool)], want_aa: bool) -> Vec<&'static str> {
        use zbus::{ObjectPath, Variant};
        let mut out = Vec::new();
        for &(path, uuid, name, channel, is_aa) in profiles {
            if is_aa != want_aa {
                continue;
            }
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
                    tracing::info!(path, uuid, channel, "registered BlueZ projection profile");
                    out.push(path);
                }
                Err(e) => {
                    tracing::warn!(path, uuid, "RegisterProfile failed: {e}");
                }
            }
        }
        out
    }

    async fn unregister_group(conn: &zbus::Connection, paths: &mut Vec<&'static str>) {
        use zbus::ObjectPath;
        for path in paths.drain(..) {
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
                tracing::info!(path, "unregistered BlueZ projection profile");
            }
        }
    }

    let mut cp_registered = if *cfg.carplay_enabled.borrow() {
        register_group(&conn, &PROFILES, false).await
    } else {
        Vec::new()
    };
    let mut aa_registered = if *cfg.android_auto_enabled.borrow() {
        register_group(&conn, &PROFILES, true).await
    } else {
        Vec::new()
    };

    let mut poll = tokio::time::interval(Duration::from_secs(5));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hotspot_rx = cfg.hotspot.clone();
    let mut enabled_rx = cfg.carplay_enabled.clone();
    let mut aa_enabled_rx = cfg.android_auto_enabled.clone();
    let mut no_auto_rx = cfg.carplay_no_auto_macs.clone();
    let mut pending_ctrl = None;
    let mut consecutive_dbus_errors: u8 = 0;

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
            Ok(()) = mfi_rx.changed() => {
                let mfi_now = mfi_rx.borrow_and_update().clone();
                status_tx.send_if_modified(|st| {
                    let changed = st.mfi_source != mfi_now.source || st.mfi_ready != mfi_now.ready;
                    st.mfi_source = mfi_now.source.clone();
                    st.mfi_ready = mfi_now.ready;
                    if st.active_stage == "ready" || st.active_stage == "need_mfi" {
                        st.detail = if mfi_now.ready {
                            format!(
                                "蓝牙 {bt_mac} 与 MFi ({}) 就绪，在原车蓝牙连上 iPhone 后自动拉起无线 CarPlay",
                                mfi_now.source
                            )
                        } else {
                            format!("蓝牙 {bt_mac} 就绪，但缺少 MFi 认证（未检测到车载芯片或自定义证书）")
                        };
                    }
                    changed
                });
                if mfi_now.ready {
                    try_trigger = true;
                }
            }
            ctrl = control_rx.recv() => {
                match ctrl {
                    Some(CarPlayBtControl::HoldBack) => {
                        state.stop_all_carplay();
                        *state.forced_mac.lock().unwrap() = None;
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
                        state.stop_all_carplay();
                        state.held_back.lock().unwrap().clear();
                        *state.forced_mac.lock().unwrap() = None;
                        status_tx.send_modify(|st| {
                            st.held_back = false;
                            if matches!(
                                st.active_stage.as_str(),
                                "held_back" | "carplay_started" | "carplay_waiting_phone" | "wifi_sent"
                            ) {
                                st.active_stage = "ready".to_owned();
                                st.detail = "正在重新拉起无线 CarPlay…".to_owned();
                            }
                        });
                        try_trigger = true;
                    }
                    Some(CarPlayBtControl::ConnectPhone(target_mac)) => {
                        let norm_mac = target_mac.trim().to_ascii_uppercase();
                        state.stop_all_carplay();
                        *state.forced_mac.lock().unwrap() =
                            Some((norm_mac.clone(), std::time::Instant::now() + Duration::from_secs(30)));
                        let mut target_path = None;
                        {
                            let macs = state.device_macs.lock().unwrap();
                            let mut hb = state.held_back.lock().unwrap();
                            hb.clear();
                            for (path, mac) in macs.iter() {
                                if mac.eq_ignore_ascii_case(&norm_mac) {
                                    target_path = Some(path.clone());
                                } else {
                                    hb.insert(path.clone());
                                }
                            }
                        }
                        if let Some(dev_path) = target_path {
                            let _ = conn
                                .call_method(
                                    Some("org.bluez"),
                                    dev_path.as_str(),
                                    Some("org.bluez.Device1"),
                                    "Connect",
                                    &(),
                                )
                                .await;
                        }
                        status_tx.send_modify(|st| {
                            st.held_back = false;
                            st.active_stage = "ready".to_owned();
                            st.detail = "正在切换到所选 iPhone 并拉起无线 CarPlay…".to_owned();
                        });
                        try_trigger = true;
                    }
                    Some(CarPlayBtControl::ForgetPhone(target_mac)) => {
                        let norm_mac = target_mac.trim().to_ascii_uppercase();
                        let dev_path = state
                            .device_macs
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|(_, m)| m.eq_ignore_ascii_case(&norm_mac))
                            .map(|(p, _)| p.clone());
                        if let Some(path) = dev_path {
                            state.disconnect_device(&path);
                            if let Ok(obj_path) = ObjectPath::try_from(path.as_str()) {
                                let _ = conn
                                    .call_method(
                                        Some("org.bluez"),
                                        adapter_path,
                                        Some("org.bluez.Adapter1"),
                                        "RemoveDevice",
                                        &(obj_path,),
                                    )
                                    .await;
                            }
                        }
                        try_trigger = true;
                    }
                    Some(CarPlayBtControl::HoldBackAndroidAuto) => {
                        state.stop_all_aa();
                        let current: Vec<String> = state.aa_device_names.lock().unwrap().keys().cloned().collect();
                        {
                            let mut hb = state.aa_held_back.lock().unwrap();
                            if current.is_empty() {
                                hb.insert("*".to_owned());
                            } else {
                                for d in current {
                                    hb.insert(d);
                                }
                            }
                        }
                        aa_status_tx.send_modify(|st| {
                            st.held_back = true;
                            st.active_stage = "held_back".to_owned();
                            st.detail = "已手动断开无线 Android Auto；点「重新拉起」可立即重连".to_owned();
                        });
                    }
                    Some(CarPlayBtControl::ReconnectAndroidAuto) => {
                        state.stop_all_aa();
                        state.aa_held_back.lock().unwrap().clear();
                        aa_status_tx.send_modify(|st| {
                            st.held_back = false;
                            st.active_stage = "ready".to_owned();
                            st.detail = "正在重新拉起无线 Android Auto…".to_owned();
                        });
                        try_trigger = true;
                    }
                    Some(CarPlayBtControl::RestartCarPlay) => {
                        tracing::info!("restarting Wireless CarPlay BlueZ iAP2 profile registration");
                        state.stop_all_carplay();
                        state.held_back.lock().unwrap().clear();
                        *state.forced_mac.lock().unwrap() = None;
                        unregister_group(&conn, &mut cp_registered).await;
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        if *enabled_rx.borrow() {
                            cp_registered = register_group(&conn, &PROFILES, false).await;
                        }
                        status_tx.send_modify(|st| {
                            st.held_back = false;
                            st.active_stage = "ready".to_owned();
                            st.detail = "无线 CarPlay 蓝牙 iAP2 服务已重启".to_owned();
                        });
                        try_trigger = true;
                    }
                    Some(CarPlayBtControl::RestartAndroidAuto) => {
                        tracing::info!("restarting Wireless Android Auto BlueZ RFCOMM profile registration");
                        state.stop_all_aa();
                        state.aa_held_back.lock().unwrap().clear();
                        unregister_group(&conn, &mut aa_registered).await;
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        if *aa_enabled_rx.borrow() {
                            aa_registered = register_group(&conn, &PROFILES, true).await;
                        }
                        aa_status_tx.send_modify(|st| {
                            st.held_back = false;
                            st.active_stage = "ready".to_owned();
                            st.detail = "无线 Android Auto 蓝牙 RFCOMM 服务已重启".to_owned();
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
                if *enabled_rx.borrow_and_update() {
                    if cp_registered.is_empty() {
                        cp_registered = register_group(&conn, &PROFILES, false).await;
                    }
                    try_trigger = true;
                } else {
                    state.stop_all_carplay();
                    unregister_group(&conn, &mut cp_registered).await;
                }
            }
            Ok(()) = aa_enabled_rx.changed() => {
                if *aa_enabled_rx.borrow_and_update() {
                    if aa_registered.is_empty() {
                        aa_registered = register_group(&conn, &PROFILES, true).await;
                    }
                    try_trigger = true;
                } else {
                    state.stop_all_aa();
                    unregister_group(&conn, &mut aa_registered).await;
                }
            }
            Ok(()) = no_auto_rx.changed() => {
                let _ = no_auto_rx.borrow_and_update();
                try_trigger = true;
            }
            _ = poll.tick() => {
                // Reuse existing system D-Bus connection instead of opening a fresh connection every 5s,
                // and tolerate transient D-Bus slowdowns (require 3 consecutive failures before tearing down).
                try_trigger = true;
            }
        }
        if !try_trigger {
            continue;
        }
        let (paired_iphones, aa_devices) = match list_bt_devices(&conn, adapter_path).await {
            Ok(v) => {
                consecutive_dbus_errors = 0;
                v
            }
            Err(e) => {
                consecutive_dbus_errors = consecutive_dbus_errors.saturating_add(1);
                tracing::warn!(attempt = consecutive_dbus_errors, "BlueZ GetManagedObjects failed: {e}");
                if consecutive_dbus_errors >= 3 {
                    break;
                }
                continue;
            }
        };
        let connected_iphones: Vec<&(String, String, String, bool)> =
            paired_iphones.iter().filter(|(_, _, _, c)| *c).collect();
        let connected_paths: HashSet<&str> = connected_iphones.iter().map(|(p, _, _, _)| p.as_str()).collect();
        let aa_connected_paths: HashSet<&str> = aa_devices.iter().map(|(p, _, _, _)| p.as_str()).collect();
        {
            let mut names = state.device_names.lock().unwrap();
            let mut macs = state.device_macs.lock().unwrap();
            names.clear();
            macs.clear();
            for (path, mac, alias, connected) in &paired_iphones {
                macs.insert(path.clone(), mac.to_ascii_uppercase());
                if *connected {
                    names.insert(path.clone(), alias.clone());
                }
            }
        }
        {
            let mut names = state.aa_device_names.lock().unwrap();
            names.clear();
            for (path, _, alias, _) in &aa_devices {
                names.insert(path.clone(), alias.clone());
            }
        }
        {
            let mut hb = state.held_back.lock().unwrap();
            hb.retain(|p| (p == "*" && !connected_iphones.is_empty()) || connected_paths.contains(p.as_str()));
            if connected_iphones.is_empty() {
                hb.clear();
            }
        }
        {
            let mut hb = state.aa_held_back.lock().unwrap();
            hb.retain(|p| p == "*" && !aa_devices.is_empty() || aa_connected_paths.contains(p.as_str()));
            if aa_devices.is_empty() {
                hb.clear();
            }
        }
        let iphone_list: Vec<CarPlayBtPhone> = paired_iphones
            .iter()
            .map(|(path, mac, alias, connected)| CarPlayBtPhone {
                path: path.clone(),
                mac: mac.to_ascii_uppercase(),
                name: if alias.is_empty() { mac.clone() } else { alias.clone() },
                connected: *connected,
                held_back: state.is_held_back(path) || state.is_held_back("*"),
            })
            .collect();
        let connected_phone = state.current_connected_phone();
        let held_back_now = state.has_any_held_back();
        status_tx.send_if_modified(|st| {
            let mut changed = false;
            if st.connected_phone != connected_phone {
                st.connected_phone = connected_phone.clone();
                changed = true;
            }
            if st.iphones != iphone_list {
                st.iphones = iphone_list.clone();
                changed = true;
            }
            if st.held_back != held_back_now {
                st.held_back = held_back_now;
                if !held_back_now && st.active_stage == "held_back" {
                    let mfi_now = cfg.mfi.status();
                    st.active_stage = "ready".to_owned();
                    st.detail = format!(
                        "蓝牙 {bt_mac} 与 MFi ({}) 就绪，在原车蓝牙连上 iPhone 后自动拉起无线 CarPlay",
                        mfi_now.source
                    );
                }
                changed = true;
            }
            changed
        });
        let aa_phone = state.current_aa_phone();
        let aa_hb_now = state.has_any_aa_held_back();
        let ap_bssid = read_ap_bssid();
        aa_status_tx.send_if_modified(|st| {
            let mut changed = false;
            if st.connected_phone != aa_phone {
                st.connected_phone = aa_phone.clone();
                changed = true;
            }
            if st.ap_bssid != ap_bssid {
                st.ap_bssid = ap_bssid.clone();
                changed = true;
            }
            if st.held_back != aa_hb_now {
                st.held_back = aa_hb_now;
                if !aa_hb_now && st.active_stage == "held_back" {
                    st.active_stage = "ready".to_owned();
                    st.detail = format!("蓝牙 {bt_mac} 已就绪，连上安卓手机蓝牙后自动拉起无线 Android Auto");
                }
                changed = true;
            }
            changed
        });

        let hotspot_ready = matches!(*cfg.hotspot.borrow(), HotspotStatus::Ready { .. });
        if *cfg.android_auto_enabled.borrow()
            && !cfg.android_auto_connected.load(Ordering::Acquire)
            && hotspot_ready
        {
            for (dev_path, _dev_mac, _alias, has_aa_uuid) in &aa_devices {
                if !*has_aa_uuid
                    || state.has_active_aa_worker(dev_path)
                    || state.is_aa_held_back(dev_path)
                    || state.is_aa_held_back("*")
                {
                    continue;
                }
                tracing::info!(device = %dev_path, "proactively initiating Wireless Android Auto RFCOMM");
                let _ = conn
                    .call_method(
                        Some("org.bluez"),
                        dev_path.as_str(),
                        Some("org.bluez.Device1"),
                        "ConnectProfile",
                        &(ANDROID_AUTO_RFCOMM_UUID,),
                    )
                    .await;
            }
        }

        if cfg.airplay_connected.load(Ordering::Acquire) {
            *state.forced_mac.lock().unwrap() = None;
        }
        if !*cfg.carplay_enabled.borrow()
            || cfg.mfi.current().is_none()
            || cfg.airplay_connected.load(Ordering::Acquire)
            || !hotspot_ready
        {
            continue;
        }
        let no_auto = cfg.carplay_no_auto_macs.borrow().clone();
        for (dev_path, dev_mac, _alias, _) in connected_iphones {
            let upper = dev_mac.to_ascii_uppercase();
            let is_forced = state.is_forced_mac(&upper);
            if state.has_active_worker(dev_path)
                || state.is_held_back(dev_path)
                || state.is_held_back("*")
                || (!is_forced && no_auto.contains(&upper))
            {
                continue;
            }
            // Keep `forced_mac` active across `ConnectProfile` -> BlueZ `NewConnection` callback!
            // It expires automatically after 30s or as soon as AirPlay connects.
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
            if !state.direct_connecting.lock().unwrap().insert(dev_path.clone()) {
                continue;
            }
            let mac_clone = dev_mac.clone();
            let st_clear = state.clone();
            let path_clear = dev_path.clone();
            if let Ok(Ok(Ok(fd))) = tokio::time::timeout(
                Duration::from_secs(6),
                tokio::task::spawn_blocking(move || {
                    let res = connect_rfcomm_direct(&mac_clone);
                    st_clear.direct_connecting.lock().unwrap().remove(&path_clear);
                    res
                }),
            )
            .await
            {
                let _ = state.spawn_rfcomm_fd(dev_path.clone(), fd, false);
            }
        }
    }

    state.stop_all();
    unregister_group(&conn, &mut cp_registered).await;
    unregister_group(&conn, &mut aa_registered).await;
    Ok(pending_ctrl)
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
async fn serve_bluez_session(
    _cfg: &CarPlayBtConfig,
    _adapter_path: &str,
    _bt_mac: &str,
    _status_tx: &watch::Sender<CarPlayBtStatus>,
    _aa_status_tx: &watch::Sender<AaBtStatus>,
    os_bt_rx: &mut watch::Receiver<EvuiOsBtStackState>,
    mfi_rx: &mut watch::Receiver<crate::mfi_manager::MfiStatusSummary>,
    control_rx: &mut mpsc::UnboundedReceiver<CarPlayBtControl>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Option<CarPlayBtControl>, String> {
    tokio::select! {
        _ = stop.wait_for(|s| *s) => Ok(None),
        _ = os_bt_rx.changed() => Ok(None),
        _ = mfi_rx.changed() => Ok(None),
        ctrl = control_rx.recv() => Ok(ctrl),
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::type_complexity)]
async fn list_bt_devices(
    conn: &zbus::Connection,
    adapter_path: &str,
) -> Result<(Vec<(String, String, String, bool)>, Vec<(String, String, String, bool)>), String> {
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
    let mut adapter_present = false;
    let mut iphones = Vec::new();
    let mut androids = Vec::new();
    for (path, ifaces) in objs {
        if path.as_str() == adapter_path && ifaces.contains_key("org.bluez.Adapter1") {
            adapter_present = true;
            continue;
        }
        if !path.as_str().starts_with(&prefix) {
            continue;
        }
        let Some(props) = ifaces.get("org.bluez.Device1") else {
            continue;
        };
        let paired = props.get("Paired").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
        let connected = props.get("Connected").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
        let blocked = props.get("Blocked").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
        if !paired || blocked {
            continue;
        }
        let uuids = props
            .get("UUIDs")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| Vec::<String>::try_from(v).ok())
            .unwrap_or_default();
        let has_iap2 = uuids.iter().any(|u| u.eq_ignore_ascii_case(PHONE_IAP_UUID));
        let has_aa = uuids.iter().any(|u| u.eq_ignore_ascii_case(ANDROID_AUTO_RFCOMM_UUID));
        if let Some(mac) = props.get("Address").and_then(|v| <&str>::try_from(v).ok()) {
            let alias = props
                .get("Alias")
                .or_else(|| props.get("Name"))
                .and_then(|v| <&str>::try_from(v).ok())
                .map(|s| s.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            if has_iap2 {
                iphones.push((path.to_string(), mac.to_owned(), alias, connected));
            } else if connected {
                androids.push((path.to_string(), mac.to_owned(), alias, has_aa));
            }
        }
    }
    if !adapter_present {
        return Err(format!("BlueZ adapter {adapter_path} missing"));
    }
    iphones.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.2.cmp(&b.2)));
    Ok((iphones, androids))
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

    let overall_deadline = std::time::Instant::now() + Duration::from_millis(4500);

    let connect_with_deadline = |fd: libc::c_int, addr: *const libc::sockaddr, len: libc::socklen_t, deadline: std::time::Instant| -> io::Result<()> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let rc = unsafe { libc::connect(fd, addr, len) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(err);
            }
            let revents = loop {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Bluetooth connect timed out"));
                }
                let wait_ms = rem.as_millis().min(i32::MAX as u128).max(1) as libc::c_int;
                let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                let prc = unsafe { libc::poll(&raw mut pfd, 1, wait_ms) };
                if prc == 0 {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Bluetooth connect timed out"));
                }
                if prc < 0 {
                    let perr = io::Error::last_os_error();
                    if perr.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(perr);
                }
                break pfd.revents;
            };
            let mut so_err: libc::c_int = 0;
            let mut so_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            if unsafe {
                libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut so_err).cast(), &raw mut so_len)
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            if so_err != 0 {
                return Err(io::Error::from_raw_os_error(so_err));
            }
            if (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                || (revents & libc::POLLOUT) == 0
            {
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "Bluetooth connect closed"));
            }
        }
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
        Ok(())
    };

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
        let tv = libc::timeval { tv_sec: 1, tv_usec: 0 };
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
        let sdp_deadline = (std::time::Instant::now() + Duration::from_millis(1500)).min(overall_deadline);
        if connect_with_deadline(fd, (&raw const addr).cast(), std::mem::size_of::<SockAddrL2>() as libc::socklen_t, sdp_deadline).is_err() {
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
    if let Err(err) = connect_with_deadline(
        fd,
        (&raw const addr).cast(),
        std::mem::size_of::<SockAddrRc>() as libc::socklen_t,
        overall_deadline,
    ) {
        unsafe { libc::close(fd) };
        return Err(err);
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}
