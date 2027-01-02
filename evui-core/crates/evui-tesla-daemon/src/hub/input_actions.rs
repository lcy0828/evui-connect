//! Presenter client events, EvuiOS Web page requests, UI action dispatch, and authoritative vehicle safety layout.

use std::sync::atomic::Ordering;

use evui_carplay::vehicle_telemetry::CarPlayGpsMode;
use evui_media_bus::{HeadunitViewportLayout, SemanticKey, TouchPhase, VehicleGear, VehicleStateSnapshot};
use evui_proto::now_epoch_ms;
use tokio::time::Instant;

use crate::AudioRoutingPolicy;
use crate::carplay_bt::CarPlayBtControl;
use crate::fanout::ClientEvent;
use crate::ipc::{PresenterInboundEvent, SURFACE_EDGE, SURFACE_OVERLAY};
use crate::softap::{HotspotControl, HotspotStatus};
use crate::status::Request;
use crate::store::{
    CarPlayDockPosition, CarPlayNightMode, CarPlayScale, DrivingLayoutMode, MfiPolicy,
    ProjectionMode, UiStyle,
};
use crate::ui::{self, Silence, Switch, UiAction, Width};
use crate::vehicle::{ALERT_CRITICAL_MASK, Bluetooth, LayoutPolicyOpts, Source, decide_with_opts};

use super::{BAR_TIMEOUT, BgResult, FULL_WIDTH_AFTER, Hub, Phase, QUICK_SETTINGS_TIMEOUT, SWITCH_TAKES};

impl Hub {
    /// Returns `true` if UI/status surfaces may have changed and need a `refresh_screen()` pass.
    /// High-rate touch-move and mic-frame hot paths return `false` to avoid 133 Hz status/QR recomputation.
    pub(super) fn on_client(&mut self, event: ClientEvent) -> bool {
        match event {
            ClientEvent::Connected => true,
            ClientEvent::Gone => {
                self.upright = false;
                self.router.cancel_touches();
                self.lift_keys();
                true
            }
            ClientEvent::NeedKeyFrame => {
                self.router.request_keyframe();
                false
            }
            ClientEvent::OsMinimize => {
                self.on_action(UiAction::Minimize);
                true
            }
            ClientEvent::OsRestore => {
                self.minimized = false;
                true
            }
            ClientEvent::Input(ev) => match ev {
                PresenterInboundEvent::Touch(t) => {
                    let mut ui_changed = false;
                    if t.phase == TouchPhase::Down {
                        let had_bar = self.bar_until.take().is_some();
                        let had_qs = self.quick_settings_until.take().is_some();
                        let had_ask = std::mem::take(&mut self.asked_disconnect);
                        ui_changed = had_bar || had_qs || had_ask;
                    }
                    self.router.touch(t);
                    ui_changed
                }
                PresenterInboundEvent::UiPull { smaller } => {
                    self.on_pull(smaller);
                    true
                }
                PresenterInboundEvent::TabMoved { y } => {
                    self.store.set_tab_y(y);
                    if self.minimized {
                        self.store.set_knows_tab();
                    }
                    true
                }
                PresenterInboundEvent::KeyboardTouch { down: true, slot, x, y } => {
                    if let (Some(UiAction::Key(key)), Some(k)) = (ui::hit(&self.keyboard_hits, x, y), &mut self.keyboard) {
                        let commands = k.finger_down(slot, key);
                        self.typed(key, commands);
                    }
                    true
                }
                PresenterInboundEvent::KeyboardTouch { down: false, slot, .. } => {
                    if let Some(k) = &mut self.keyboard {
                        k.finger_up(slot);
                        if !k.deleting() {
                            self.delete_again = None;
                        }
                    }
                    true
                }
                PresenterInboundEvent::Upright(upright) => {
                    self.upright = upright;
                    self.apply_car();
                    true
                }
                PresenterInboundEvent::VideoDone { .. } | PresenterInboundEvent::Hello => false,
                PresenterInboundEvent::MicFrame(frame) => {
                    self.router.mic_frame(frame);
                    false
                }
                PresenterInboundEvent::Key(k) => {
                    self.route_semantic_key(k, true);
                    false
                }
                PresenterInboundEvent::RequestKeyFrame => {
                    self.router.request_keyframe();
                    false
                }
                PresenterInboundEvent::WindowSize { width, height } => {
                    let changed = self.window != (width, height);
                    self.window = (width, height);
                    changed
                }
                PresenterInboundEvent::UiTap { surface, x, y } => {
                    let hits = match surface {
                        SURFACE_EDGE => &self.edge_hits,
                        SURFACE_OVERLAY => &self.overlay_hits,
                        _ => &self.full_hits,
                    };
                    if let Some(action) = ui::hit(hits, x, y) {
                        self.on_action(action);
                        true
                    } else {
                        false
                    }
                }
            },
        }
    }

    pub(super) fn route_semantic_key(&mut self, key: SemanticKey, from_wheel: bool) {
        let is_media_transport = matches!(
            key,
            SemanticKey::MediaNext
                | SemanticKey::MediaPrevious
                | SemanticKey::MediaPlayPause
                | SemanticKey::MediaPlay
                | SemanticKey::MediaPause
        );
        let is_wheel_duplicable = is_media_transport
            || matches!(
                key,
                SemanticKey::VoiceLongAssistant | SemanticKey::CallAccept | SemanticKey::CallReject
            );
        if is_wheel_duplicable {
            let now = Instant::now();
            // Deduplicate identical steering keys arriving via both `evuios_feed` and `index.html`
            // (500 ms covers the 120 ms `request.json` poller plus WebView IPC jitter).
            if let Some((prev_key, at)) = self.last_semantic_key
                && prev_key == key
                && now.duration_since(at) < std::time::Duration::from_millis(500)
            {
                return;
            }
            if is_media_transport && from_wheel {
                // Never hijack native Tesla media or fire track skips while minimized!
                let sound = self.sound();
                if self.active.is_none()
                    || self.minimized
                    || (sound.source == Source::Other && sound.native_playing)
                {
                    // Record suppression timestamp so a delayed `index.html` mirror (`from_wheel=false`)
                    // is also deduplicated instead of bypassing native-media protection.
                    self.last_semantic_key = Some((key, now));
                    return;
                }
                // In BluetoothSafe mode with phone BT connected, Tesla natively controls tracks via AVRCP;
                // forwarding again over CarPlay/AA/CarLife/EVUI would double-skip two tracks.
                if self.effective_audio_policy() == AudioRoutingPolicy::BluetoothSafe
                    && self.bluetooth() != Bluetooth::Off
                {
                    self.last_semantic_key = Some((key, now));
                    return;
                }
            }
            self.last_semantic_key = Some((key, now));
        }
        self.router.key(key);
    }

    /// Single authoritative layout & driving-safety evaluator (`vehicle.rs` + `evuios_feed.rs`).
    pub(super) fn apply_car(&mut self) {
        let raw_alert_mask = if let Some(reading) = self.cfg.car.borrow().as_ref() {
            self.telemetry_tx.send_if_modified(|cur| {
                let changed = *cur != reading.telemetry;
                *cur = reading.telemetry;
                changed
            });
            reading.effective_warning_mask()
        } else {
            0
        };
        // Automatically clear manually covered alert bits once those alerts stop firing.
        self.manual_covered_mask &= raw_alert_mask;

        // Turned sideways it may have the whole width again at once: the car did not change.
        let slim = self.slim();
        if std::mem::replace(&mut self.was_slim, slim) && !slim {
            self.full_width_at = Some(Instant::now());
        }
        let preferred = if slim || self.session_force_split {
            HeadunitViewportLayout::RightSplit
        } else {
            self.store.driving_layout().to_layout()
        };
        let opts = LayoutPolicyOpts {
            fixed_size: self.store.fixed_size(),
            manual_covered_mask: self.manual_covered_mask,
        };
        let mut wanted = decide_with_opts(self.cfg.car.borrow().as_ref(), preferred, opts);
        let wanted_wide = matches!(
            wanted.layout,
            HeadunitViewportLayout::FullWidth | HeadunitViewportLayout::SideCluster
        );
        let restore_delay = if cfg!(test) && self.store.restore_delay_secs() == 5 {
            FULL_WIDTH_AFTER
        } else {
            std::time::Duration::from_secs(u64::from(self.store.restore_delay_secs()))
        };
        if !wanted_wide {
            self.full_width_at = None;
        } else if self.vehicle.layout != wanted.layout && self.vehicle.gear != VehicleGear::Unknown {
            let now = Instant::now();
            if now < *self.full_width_at.get_or_insert(now + restore_delay) {
                wanted.layout = HeadunitViewportLayout::RightSplit;
            }
        }
        self.on_vehicle(wanted);
    }

    pub(super) fn effective_dark_mode(&self) -> bool {
        match self.store.carplay_night_mode() {
            CarPlayNightMode::Auto => self.vehicle.dark_mode,
            CarPlayNightMode::Light => false,
            CarPlayNightMode::Dark => true,
        }
    }

    pub(super) fn on_vehicle(&mut self, v: VehicleStateSnapshot) {
        let prev_effective_dark = self.effective_dark_mode();
        let prev = std::mem::replace(&mut self.vehicle, v);
        if v.layout != prev.layout {
            if v.layout == HeadunitViewportLayout::Hidden {
                self.router.cancel_touches();
                self.lift_keys();
                self.bar_until = None;
                self.asked_disconnect = false;
            }
            if let Some(a) = self.active.as_mut() {
                a.negotiated_layout = Some(v.layout);
            }
            self.router.layout(v.layout);
        }
        let next_effective_dark = self.effective_dark_mode();
        if next_effective_dark != prev_effective_dark {
            self.router.dark_mode(next_effective_dark);
        }
    }

    pub(super) fn on_request(&mut self, request: Request) {
        tracing::info!(?request, "from the page");
        self.on_action(match request {
            // Not `Restore`: that would count as having found the tab.
            Request::Open => {
                self.minimized = false;
                return;
            }
            Request::EnableCarplayBt => {
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::EnableNativeBluez);
                return;
            }
            Request::RestoreStockBt => {
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::RestoreStockBt);
                return;
            }
            Request::ReconnectCarplay => {
                self.failure = None;
                self.held_back.retain(|id| !id.starts_with("carplay-"));
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                return;
            }
            Request::ReconnectAndroidAuto => {
                self.failure = None;
                self.held_back.retain(|id| !id.starts_with("aa-"));
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectAndroidAuto);
                return;
            }
            Request::ClearCarplayPairings => {
                let removed = self.cfg.carplay_pairings.clear();
                tracing::info!(removed, "cleared persisted CarPlay controller pairings");
                return;
            }
            Request::SetAudioMode(mode) => {
                let next_cabin = match mode.as_str() {
                    "cabin_pipewire" | "cabin-pipewire" => Some(true),
                    "bluetooth_safe" | "bluetooth-safe" => Some(false),
                    _ => None,
                };
                if let Some(cabin) = next_cabin {
                    let prev_cabin = self.effective_audio_policy() == AudioRoutingPolicy::CabinPipeWire;
                    self.store.set_cabin_audio(cabin);
                    self.cabin_audio_live.store(cabin, Ordering::Release);
                    if !cabin {
                        self.fanout.stop_audio();
                    }
                    // CarPlay, Android Auto & CarLife negotiate audio routes at connect time;
                    // cleanly bounce the active session and re-trigger so the new audio route takes effect.
                    if prev_cabin != cabin
                        && let Some(active_phone) = self.active.as_ref().map(|a| a.phone.clone())
                    {
                        match active_phone.protocol {
                            evui_media_bus::ProtocolKind::CarPlay => {
                                self.stop_active_gracefully(false);
                                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                            }
                            evui_media_bus::ProtocolKind::AndroidAuto => {
                                self.stop_active_gracefully(false);
                                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectAndroidAuto);
                            }
                            evui_media_bus::ProtocolKind::CarLife => {
                                self.stop_active_gracefully(false);
                                let mut fresh = active_phone;
                                fresh.preconnected_cmd = Default::default();
                                self.start(fresh);
                            }
                            evui_media_bus::ProtocolKind::Evui => {}
                        }
                    }
                }
                return;
            }
            Request::SetProjectionMode(mode) => {
                if let Some(parsed) = ProjectionMode::parse(&mode) {
                    let prev_mode = self.store.projection_mode();
                    self.store.set_projection_mode(parsed);
                    self.cfg.carplay_enabled.send_replace(parsed.allows_carplay());
                    self.cfg
                        .android_auto_enabled
                        .send_replace(parsed.allows_android_auto());
                    self.cfg.scan_mode.send_replace(parsed);
                    // Stop any active session whose protocol is no longer allowed by the new mode.
                    if let Some(active_proto) = self.active.as_ref().map(|a| a.phone.protocol)
                        && !parsed.allows_phone(active_proto)
                    {
                        self.stop_active_gracefully(false);
                    }
                    // Drop stale discovered phones and clear holdback/retries for newly enabled protocols.
                    self.phones.retain(|p| parsed.allows_phone(p.protocol));
                    self.held_back.clear();
                    self.retries.clear();
                    self.failure = None;
                    if parsed != prev_mode {
                        self.protocol_notice = None;
                        self.protocol_notice_ms = None;
                        if parsed == ProjectionMode::CarPlay {
                            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                        } else if parsed == ProjectionMode::AndroidAuto {
                            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectAndroidAuto);
                        }
                    }
                    if self.active.is_none() {
                        self.connect_automatically();
                    }
                }
                return;
            }
            Request::RestartProtocol(raw) => {
                let norm = raw.trim().to_ascii_lowercase();
                let target = match norm.as_str() {
                    "carplay" => Some(evui_media_bus::ProtocolKind::CarPlay),
                    "android_auto" | "android-auto" | "aa" => Some(evui_media_bus::ProtocolKind::AndroidAuto),
                    "evui" => Some(evui_media_bus::ProtocolKind::Evui),
                    "carlife" | "carwith" => Some(evui_media_bus::ProtocolKind::CarLife),
                    _ => None,
                };
                if let Some(proto) = target {
                    // Gracefully stop active session if it belongs to the protocol being restarted.
                    if self.active.as_ref().is_some_and(|a| a.phone.protocol == proto) {
                        self.stop_active_gracefully(false);
                    }
                    self.held_back.clear();
                    self.retries.clear();
                    self.failure = None;
                    let notice = match proto {
                        evui_media_bus::ProtocolKind::CarPlay => {
                            self.cfg.carplay_restart.send_modify(|g| *g = g.wrapping_add(1));
                            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::RestartCarPlay);
                            "已重启无线 CarPlay 服务（mDNS 广播与蓝牙 iAP2 已重新注册）"
                        }
                        evui_media_bus::ProtocolKind::AndroidAuto => {
                            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::RestartAndroidAuto);
                            "已重启无线 Android Auto 服务（蓝牙 RFCOMM 通道已重新注册）"
                        }
                        evui_media_bus::ProtocolKind::Evui => {
                            self.phones.retain(|p| p.protocol != evui_media_bus::ProtocolKind::Evui);
                            self.cfg.scan_restart.send_modify(|g| *g = g.wrapping_add(1));
                            "已重启 EVUI 投屏扫描通道，正在重新探测设备"
                        }
                        evui_media_bus::ProtocolKind::CarLife => {
                            self.phones.retain(|p| p.protocol != evui_media_bus::ProtocolKind::CarLife);
                            self.cfg.scan_restart.send_modify(|g| *g = g.wrapping_add(1));
                            "已重启 CarLife / CarWith 无线通道（UDP 发现端口已重新监听）"
                        }
                    };
                    tracing::info!(?proto, "restarted protocol stack on user request");
                    self.protocol_notice = Some(notice.to_owned());
                    self.protocol_notice_ms = Some(now_epoch_ms());
                }
                return;
            }
            Request::SetHotspotEnabled(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let (Some(enabled), Some(tx)) = (enabled, &self.cfg.hotspot_control) {
                    let _ = tx.send(HotspotControl::SetEnabled(enabled));
                }
                return;
            }
            Request::SetShareCellular(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let (Some(enabled), Some(tx)) = (enabled, &self.cfg.hotspot_control) {
                    let _ = tx.send(HotspotControl::SetShareCellular(enabled));
                }
                return;
            }
            Request::SetAutoHotspot(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let Some(enabled) = enabled {
                    self.store.set_auto_hotspot(enabled);
                    if enabled
                        && matches!(*self.cfg.hotspot.borrow(), HotspotStatus::Off)
                        && let Some(tx) = &self.cfg.hotspot_control
                    {
                        let _ = tx.send(HotspotControl::SetEnabled(true));
                    }
                }
                return;
            }
            Request::SetDefaultLayout(val) => {
                if let Some(mode) = DrivingLayoutMode::parse(&val) {
                    let layout = mode.to_layout();
                    self.store.set_driving_layout(mode);
                    self.session_force_split = false;
                    self.asked_disconnect = false;
                    self.bar_until = None;
                    if layout != HeadunitViewportLayout::RightSplit {
                        self.full_width_at = Some(Instant::now());
                    }
                    self.apply_car();
                }
                return;
            }
            Request::SetFixedSize(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let Some(enabled) = enabled {
                    self.store.set_fixed_size(enabled);
                    self.full_width_at = Some(Instant::now());
                    self.apply_car();
                }
                return;
            }
            Request::SetAutoRestore(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let Some(enabled) = enabled {
                    self.store.set_auto_restore(enabled);
                    if enabled {
                        self.session_force_split = false;
                        self.apply_car();
                    }
                }
                return;
            }
            Request::SetRestoreDelay(val) => {
                if let Ok(secs) = val.trim().parse::<u8>() {
                    self.store.set_restore_delay_secs(secs);
                }
                return;
            }
            Request::SetDebugHud(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let Some(enabled) = enabled {
                    self.store.set_debug_hud(enabled);
                    if enabled {
                        self.hud_tracker.reset(self.fanout.hud_snapshot());
                    }
                }
                return;
            }
            Request::SetCarplayScale(val) => {
                if let Some(scale) = CarPlayScale::parse(&val) {
                    self.store.set_carplay_scale(scale);
                    self.quick_settings_reconnect_needed = true;
                }
                return;
            }
            Request::SetCarplayDpi(val) => {
                if let Ok(dpi) = val.trim().parse::<u32>() {
                    self.store.set_carplay_dpi(dpi);
                    self.quick_settings_reconnect_needed = true;
                }
                return;
            }
            Request::SetCarplayDock(val) => {
                if let Some(dock) = CarPlayDockPosition::parse(&val) {
                    self.store.set_carplay_dock(dock);
                    self.quick_settings_reconnect_needed = true;
                }
                return;
            }
            Request::SetCarplayFps(val) => {
                if let Ok(fps) = val.trim().parse::<u32>() {
                    self.store.set_carplay_fps(fps);
                }
                return;
            }
            Request::SetCarplayCodec(val) => {
                let hevc = match val.trim().to_ascii_lowercase().as_str() {
                    "hevc" | "h265" | "h.265" | "auto" => Some(true),
                    "h264" | "h.264" | "avc" => Some(false),
                    _ => None,
                };
                if let Some(hevc) = hevc {
                    self.store.set_carplay_hevc(hevc);
                }
                return;
            }
            Request::SetCarplayNightMode(val) => {
                if let Some(mode) = CarPlayNightMode::parse(&val) {
                    let prev_dark = self.effective_dark_mode();
                    self.store.set_carplay_night_mode(mode);
                    let next_dark = self.effective_dark_mode();
                    if next_dark != prev_dark {
                        self.router.dark_mode(next_dark);
                    }
                }
                return;
            }
            Request::SetCarplayGpsMode(val) => {
                if let Some(mode) = CarPlayGpsMode::parse(&val) {
                    self.store.set_carplay_gps_mode(mode);
                    self.carplay_gps_mode.send_replace(mode);
                }
                return;
            }
            Request::SelectCarplayPhone(mac) => {
                let mac = mac.trim().to_ascii_uppercase();
                if !mac.is_empty() {
                    // Disconnect active CarPlay/other session cleanly before pulling up the selected iPhone.
                    if self.active.is_some() {
                        self.stop_active_gracefully(false);
                    }
                    let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ConnectPhone(mac));
                }
                return;
            }
            Request::SetCarplayPhoneAuto(val) => {
                if let Some((mac, flag)) = val.rsplit_once(':') {
                    let allow = matches!(flag.trim().to_ascii_lowercase().as_str(), "on" | "true" | "1");
                    self.store.set_carplay_phone_auto(mac, allow);
                    self.cfg.carplay_no_auto_macs.send_replace(self.store.carplay_no_auto_macs());
                }
                return;
            }
            Request::ForgetCarplayPhone(mac) => {
                let mac = mac.trim().to_ascii_uppercase();
                if !mac.is_empty() {
                    self.store.remove_carplay_phone_pref(&mac);
                    self.cfg.carplay_no_auto_macs.send_replace(self.store.carplay_no_auto_macs());
                    let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ForgetPhone(mac));
                }
                return;
            }
            Request::ExportDiagnostics => {
                let status_snap = self.app_status();
                let logs = self.cfg.diagnostics_ring.snapshot();
                let upload_dir = self.cfg.upload_dir.clone();
                let runtime_dir = self.cfg.runtime_dir.clone();
                let bg_tx = self.bg_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let res = crate::diagnostics::export_sanitized_bundle(
                        &upload_dir,
                        runtime_dir.as_deref(),
                        &status_snap,
                        &logs,
                        env!("CARGO_PKG_VERSION"),
                    )
                    .map(|(_, bytes)| bytes);
                    let _ = bg_tx.send(BgResult::DiagnosticsExported(res));
                });
                return;
            }
            Request::SetAutoErrorUpload(val) => {
                let on = matches!(val.trim().to_ascii_lowercase().as_str(), "on" | "true" | "1");
                self.store.set_auto_error_upload(on);
                self.cfg.error_reporter.set_enabled(on);
                return;
            }
            Request::UploadDiagnostics => {
                let status_snap = self.app_status();
                self.cfg.error_reporter.trigger_manual_upload(&status_snap);
                return;
            }
            Request::ToggleQuickSettings => {
                self.on_action(UiAction::ToggleQuickSettings);
                return;
            }
            Request::SetUiStyle(val) => {
                if let Some(style) = UiStyle::parse(&val) {
                    self.store.set_ui_style(style);
                }
                return;
            }
            Request::SetMfiPolicy(val) => {
                if let Some(policy) = MfiPolicy::parse(&val) {
                    self.store.set_mfi_policy(policy);
                    self.cfg.carplay_mfi.set_policy(policy);
                }
                return;
            }
            Request::ImportMfiCert => {
                let mfi = self.cfg.carplay_mfi.clone();
                let bg_tx = self.bg_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let summary = mfi.import_staged_files();
                    let _ = bg_tx.send(BgResult::MfiImported(summary));
                });
                return;
            }
            Request::ImportMfiUsb => {
                let mfi = self.cfg.carplay_mfi.clone();
                let bg_tx = self.bg_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let summary = mfi.import_from_usb();
                    let _ = bg_tx.send(BgResult::MfiImported(summary));
                });
                return;
            }
            Request::StartMfiUpload => {
                // Close any stale session first, ensure hotspot is turning on if currently off, then bind :7018.
                self.mfi_upload = None;
                let hs = self.cfg.hotspot.borrow().clone();
                let ssid = match &hs {
                    HotspotStatus::Ready { ssid, .. } => Some(ssid.clone()),
                    HotspotStatus::Off => {
                        if let Some(tx) = &self.cfg.hotspot_control {
                            let _ = tx.send(HotspotControl::SetEnabled(true));
                        }
                        None
                    }
                    _ => None,
                };
                let using_car_hotspot = self.cfg.external_hotspot && cfg!(target_os = "linux");
                match crate::mfi_upload::start_upload_session(self.cfg.carplay_mfi.clone(), using_car_hotspot, ssid) {
                    Ok(handle) => {
                        tracing::info!(url = %handle.url, "started on-demand CarPlay MFi QR upload session");
                        self.mfi_upload = Some(handle);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to start CarPlay MFi QR upload session");
                        self.cfg
                            .carplay_mfi
                            .set_notice(format!("无法启动扫码上传服务：{e}"), true);
                    }
                }
                return;
            }
            Request::StopMfiUpload => {
                self.mfi_upload = None;
                return;
            }
            Request::ClearMfiCert => {
                self.cfg.carplay_mfi.clear_custom_files();
                return;
            }
            Request::Key(k) => {
                self.route_semantic_key(k, false);
                return;
            }
            Request::Hide => UiAction::Minimize,
            Request::Disconnect => UiAction::Disconnect,
            Request::Cancel => UiAction::Cancel,
            Request::Dismiss => UiAction::Dismiss,
            Request::HearPhone => UiAction::HearPhone,
            Request::Connect(id) => UiAction::Connect(id),
            Request::Forget(id) => UiAction::Forget(id),
        });
    }

    pub(super) fn on_action(&mut self, action: UiAction) {
        match action {
            UiAction::Connect(device_id) => {
                // Either the same phone once more, or another one instead.
                let failed_proto = self
                    .failure
                    .as_ref()
                    .filter(|f| f.device_id == device_id)
                    .map(|f| f.protocol);
                self.disconnect();
                self.failure = None;
                self.retries.remove(&device_id);
                self.held_back.remove(&device_id);
                if let Some(phone) = self
                    .phones
                    .iter()
                    .find(|p| p.device_id == device_id && p.casting_enabled)
                    .cloned()
                {
                    self.start(phone);
                } else if failed_proto == Some(evui_media_bus::ProtocolKind::CarPlay)
                    || device_id.starts_with("carplay-")
                {
                    let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                } else if failed_proto == Some(evui_media_bus::ProtocolKind::AndroidAuto)
                    || device_id.starts_with("aa-")
                {
                    let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectAndroidAuto);
                }
            }
            UiAction::Forget(device_id) => self.store.forget(&device_id),
            UiAction::Cancel | UiAction::Disconnect => {
                if let Some(id) = self.retrying_phone().map(|p| p.device_id.clone()) {
                    self.retries.remove(&id);
                    self.held_back.insert(id);
                }
                self.disconnect();
            }
            UiAction::Minimize => {
                self.bar_until = None;
                self.quick_settings_until = None;
                self.hint_until = None;
                self.router.cancel_touches();
                self.lift_keys();
                if let Some(k) = &mut self.keyboard {
                    let commands = k.stop_listening();
                    self.typed(crate::keyboard::Key::Type, commands);
                }
                self.minimized = true;
            }
            UiAction::Restore => {
                self.store.set_knows_tab();
                self.minimized = false;
            }
            UiAction::EnableHotspot => {
                if let Some(tx) = &self.cfg.hotspot_control {
                    let _ = tx.send(HotspotControl::SetEnabled(true));
                }
            }
            UiAction::CloseDebugHud => {
                self.store.set_debug_hud(false);
            }
            UiAction::ToggleQuickSettings => {
                self.bar_until = None;
                self.asked_disconnect = false;
                if self.quick_settings_until.is_some() {
                    self.quick_settings_until = None;
                } else if !self.minimized && self.active.is_some() {
                    self.quick_settings_until = Some(Instant::now() + QUICK_SETTINGS_TIMEOUT);
                }
            }
            UiAction::CloseQuickSettings => {
                self.quick_settings_until = None;
            }
            UiAction::SetNightMode(mode) => {
                let prev_dark = self.effective_dark_mode();
                self.store.set_carplay_night_mode(mode);
                let next_dark = self.effective_dark_mode();
                if next_dark != prev_dark {
                    self.router.dark_mode(next_dark);
                }
                if self.quick_settings_until.is_some() {
                    self.quick_settings_until = Some(Instant::now() + QUICK_SETTINGS_TIMEOUT);
                }
            }
            UiAction::SetCarplayDpi(dpi) => {
                self.store.set_carplay_dpi(dpi);
                self.quick_settings_reconnect_needed = true;
                if self.quick_settings_until.is_some() {
                    self.quick_settings_until = Some(Instant::now() + QUICK_SETTINGS_TIMEOUT);
                }
            }
            UiAction::SetCarplayDock(dock) => {
                self.store.set_carplay_dock(dock);
                self.quick_settings_reconnect_needed = true;
                if self.quick_settings_until.is_some() {
                    self.quick_settings_until = Some(Instant::now() + QUICK_SETTINGS_TIMEOUT);
                }
            }
            UiAction::ReconnectCarplay => {
                self.quick_settings_until = None;
                self.quick_settings_reconnect_needed = false;
                if self.active.as_ref().is_some_and(|a| a.phone.protocol == evui_media_bus::ProtocolKind::CarPlay) {
                    self.stop_active_gracefully(false);
                }
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
            }
            UiAction::Dismiss => self.failure = None,
            UiAction::HearPhone => {
                if self.silence() == Some(Silence::OtherSource) && self.switch.is_none_or(|(s, _)| s != Switch::Asked) {
                    let _ = self.cfg.switch_to_phone.send(());
                    self.bar_until = None;
                    self.silence_until = None;
                    self.switch = Some((Switch::Asked, Instant::now() + SWITCH_TAKES));
                }
            }
            UiAction::KnowSilence => {
                self.switch = None;
                self.silence_until = None;
                // A wrong setting is worth mentioning again; playing on the phone may be what the driver wants.
                if let (Some(Silence::OnThePhone), Some(active)) = (self.silence(), &self.active) {
                    self.store.set_silent_by_choice(&active.phone.device_id);
                }
            }
            UiAction::OpenBar => self.open_bar(),
            UiAction::CloseBar => {
                self.bar_until = None;
                self.asked_disconnect = false;
            }
            UiAction::Key(_) => {} // Keys come as `KeyboardTouch`.
            UiAction::AskDisconnect => {
                self.open_bar();
                self.asked_disconnect = true;
            }
            UiAction::SetLayout(layout) => {
                self.bar_until = None;
                self.asked_disconnect = false;
                self.session_force_split = false;
                self.store.set_knows_controls();
                if let Some(mode) = DrivingLayoutMode::from_layout(layout) {
                    self.store.set_driving_layout(mode);
                }
                if matches!(
                    layout,
                    HeadunitViewportLayout::FullWidth | HeadunitViewportLayout::SideCluster
                ) {
                    // Explicitly cover active non-critical alerts (never FCW / immediate takeover).
                    if let Some(r) = self.cfg.car.borrow().as_ref() {
                        let non_crit = r.effective_warning_mask() & !ALERT_CRITICAL_MASK;
                        if non_crit != 0 {
                            self.manual_covered_mask |= non_crit;
                        }
                    }
                }
                self.full_width_at = Some(Instant::now()); // The driver does not have to wait.
                if self.quick_settings_until.is_some() {
                    self.quick_settings_until = Some(Instant::now() + QUICK_SETTINGS_TIMEOUT);
                }
                self.apply_car();
            }
        }
    }

    pub(super) fn open_bar(&mut self) {
        self.silence_until = None;
        self.hint_until = None;
        self.asked_disconnect = false;
        self.bar_until = Some(Instant::now() + BAR_TIMEOUT);
    }

    /// The window has three sizes on one axis: full width, right split, put away. Each pull is one step.
    pub(super) fn on_pull(&mut self, smaller: bool) {
        let split = self.vehicle.layout == HeadunitViewportLayout::RightSplit;
        let action = match (smaller, self.minimized) {
            (true, true) => return,
            (true, false) if split => UiAction::Minimize,
            (true, false) => UiAction::SetLayout(HeadunitViewportLayout::RightSplit),
            (false, true) => UiAction::Restore,
            (false, false) if !split => return,
            (false, false) if self.width() == Width::Free => UiAction::SetLayout(HeadunitViewportLayout::FullWidth),
            // The bar says why nothing happens.
            (false, false) => UiAction::OpenBar,
        };
        self.store.set_knows_controls();
        self.hint_until = None;
        self.on_action(action);
    }

    /// A phone held upright only needs a strip at the right edge.
    pub(super) fn slim(&self) -> bool {
        self.upright && self.active.as_ref().is_some_and(|a| a.phase == Phase::Playing)
    }

    pub(super) fn width(&self) -> Width {
        let car = self.cfg.car.borrow();
        let critical_alert = car
            .as_ref()
            .is_some_and(|r| (r.effective_warning_mask() & ALERT_CRITICAL_MASK) != 0);
        let speed_ok = self.vehicle.gear == VehicleGear::Park
            || (matches!(self.vehicle.gear, VehicleGear::Drive | VehicleGear::Neutral)
                && car.as_ref().is_some_and(|r| r.speed_fresh));
        if self.slim() {
            Width::WhenSideways
        } else if critical_alert {
            Width::WhenAlertClear
        } else if car.as_ref().is_some_and(|r| r.gear_strip) {
            Width::WhenBrakeReleased
        } else if !speed_ok {
            Width::WhenParked
        } else if !self.store.fixed_size() && car.as_ref().is_some_and(|r| r.camera_on_the_left) {
            Width::WhenAlertClear
        } else {
            Width::Free
        }
    }
}
