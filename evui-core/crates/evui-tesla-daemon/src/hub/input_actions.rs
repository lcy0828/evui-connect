//! Presenter client events, EvuiOS Web page requests, UI action dispatch, and authoritative vehicle safety layout.

use std::sync::atomic::Ordering;

use evui_media_bus::{HeadunitViewportLayout, TouchPhase, VehicleGear, VehicleStateSnapshot};
use tokio::time::Instant;

use crate::AudioRoutingPolicy;
use crate::carplay_bt::CarPlayBtControl;
use crate::fanout::ClientEvent;
use crate::ipc::{PresenterInboundEvent, SURFACE_EDGE, SURFACE_OVERLAY};
use crate::softap::{HotspotControl, HotspotStatus};
use crate::status::Request;
use crate::store::{CarPlayScale, DrivingLayoutMode, ProjectionMode, UiStyle};
use crate::ui::{self, Silence, Switch, UiAction, Width};
use crate::vehicle::decide;

use super::{BAR_TIMEOUT, FULL_WIDTH_AFTER, Hub, Phase, SWITCH_TAKES};

impl Hub {
    pub(super) fn on_client(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::Connected => {}
            ClientEvent::Gone => {
                self.upright = false;
                self.router.cancel_touches();
                self.lift_keys();
            }
            ClientEvent::NeedKeyFrame => self.router.request_keyframe(),
            ClientEvent::OsMinimize => self.on_action(UiAction::Minimize),
            ClientEvent::OsRestore => self.minimized = false,
            ClientEvent::Input(ev) => match ev {
                PresenterInboundEvent::Touch(t) => {
                    if t.phase == TouchPhase::Down {
                        self.bar_until = None; // The driver went on with the phone; that tap counts there.
                        self.asked_disconnect = false;
                    }
                    self.router.touch(t);
                }
                PresenterInboundEvent::UiPull { smaller } => self.on_pull(smaller),
                PresenterInboundEvent::TabMoved { y } => {
                    self.store.set_tab_y(y);
                    if self.minimized {
                        self.store.set_knows_tab();
                    }
                }
                PresenterInboundEvent::KeyboardTouch { down: true, slot, x, y } => {
                    if let (Some(UiAction::Key(key)), Some(k)) = (ui::hit(&self.keyboard_hits, x, y), &mut self.keyboard) {
                        let commands = k.finger_down(slot, key);
                        self.typed(key, commands);
                    }
                }
                PresenterInboundEvent::KeyboardTouch { down: false, slot, .. } => {
                    if let Some(k) = &mut self.keyboard {
                        k.finger_up(slot);
                        if !k.deleting() {
                            self.delete_again = None;
                        }
                    }
                }
                PresenterInboundEvent::Upright(upright) => {
                    self.upright = upright;
                    self.apply_car();
                }
                PresenterInboundEvent::VideoDone { .. } | PresenterInboundEvent::Hello => {}
                PresenterInboundEvent::MicFrame(frame) => self.router.mic_frame(frame),
                PresenterInboundEvent::Key(k) => self.router.key(k),
                PresenterInboundEvent::RequestKeyFrame => self.router.request_keyframe(),
                PresenterInboundEvent::WindowSize { width, height } => self.window = (width, height),
                PresenterInboundEvent::UiTap { surface, x, y } => {
                    let hits = match surface {
                        SURFACE_EDGE => &self.edge_hits,
                        SURFACE_OVERLAY => &self.overlay_hits,
                        _ => &self.full_hits,
                    };
                    if let Some(action) = ui::hit(hits, x, y) {
                        self.on_action(action);
                    }
                }
            },
        }
    }

    /// Single authoritative layout & driving-safety evaluator (`vehicle.rs` + `evuios_feed.rs`).
    pub(super) fn apply_car(&mut self) {
        if let Some(reading) = self.cfg.car.borrow().as_ref() {
            self.telemetry_tx.send_if_modified(|cur| {
                let changed = *cur != reading.telemetry;
                *cur = reading.telemetry;
                changed
            });
        }
        // Turned sideways it may have the whole width again at once: the car did not change.
        let slim = self.slim();
        if std::mem::replace(&mut self.was_slim, slim) && !slim {
            self.full_width_at = Some(Instant::now());
        }
        let preferred = if slim {
            HeadunitViewportLayout::RightSplit
        } else {
            self.store.driving_layout().to_layout()
        };
        let mut wanted = decide(self.cfg.car.borrow().as_ref(), preferred);
        let wanted_wide = matches!(
            wanted.layout,
            HeadunitViewportLayout::FullWidth | HeadunitViewportLayout::SideCluster
        );
        if !wanted_wide {
            self.full_width_at = None;
        } else if self.vehicle.layout != wanted.layout && self.vehicle.gear != VehicleGear::Unknown {
            let now = Instant::now();
            if now < *self.full_width_at.get_or_insert(now + FULL_WIDTH_AFTER) {
                wanted.layout = HeadunitViewportLayout::RightSplit;
            }
        }
        self.on_vehicle(wanted);
    }

    pub(super) fn on_vehicle(&mut self, v: VehicleStateSnapshot) {
        let prev = std::mem::replace(&mut self.vehicle, v);
        if v.layout != prev.layout {
            if v.layout == HeadunitViewportLayout::Hidden {
                self.router.cancel_touches();
                self.lift_keys();
                self.bar_until = None;
                self.asked_disconnect = false;
            }
            self.router.layout(v.layout);
        }
        if v.dark_mode != prev.dark_mode {
            self.router.dark_mode(v.dark_mode);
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
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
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
                    // CarPlay negotiates AirPlay `audioFormats` & microphone at `/info` connect time;
                    // cleanly bounce the active CarPlay session and immediately re-trigger so the new audio route takes effect.
                    if prev_cabin != cabin
                        && self.active.as_ref().is_some_and(|a| a.phone.protocol == evui_media_bus::ProtocolKind::CarPlay)
                    {
                        self.router.disconnect();
                        if let Some(active) = self.active.take() {
                            active.task.abort();
                            self.release_session();
                        }
                        let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                    }
                }
                return;
            }
            Request::SetProjectionMode(mode) => {
                if let Some(parsed) = ProjectionMode::parse(&mode) {
                    self.store.set_projection_mode(parsed);
                    self.cfg.carplay_enabled.send_replace(parsed.allows_carplay());
                    if self.active.is_none() {
                        self.connect_automatically();
                    }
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
                    self.asked_disconnect = false;
                    self.bar_until = None;
                    if layout != HeadunitViewportLayout::RightSplit {
                        self.full_width_at = Some(Instant::now());
                    }
                    self.apply_car();
                }
                return;
            }
            Request::SetCarplayScale(val) => {
                if let Some(scale) = CarPlayScale::parse(&val) {
                    self.store.set_carplay_scale(scale);
                }
                return;
            }
            Request::SetUiStyle(val) => {
                if let Some(style) = UiStyle::parse(&val) {
                    self.store.set_ui_style(style);
                }
                return;
            }
            Request::Key(k) => {
                self.router.key(k);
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
                self.store.set_knows_controls();
                if let Some(mode) = DrivingLayoutMode::from_layout(layout) {
                    self.store.set_driving_layout(mode);
                }
                self.full_width_at = Some(Instant::now()); // The driver does not have to wait.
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
        if self.vehicle.driver_alert_active {
            Width::WhenParked
        } else if car.as_ref().is_some_and(|r| r.gear_strip) {
            Width::WhenBrakeReleased
        } else if self.slim() {
            Width::WhenSideways
        } else if self.vehicle.gear == VehicleGear::Park
            || (matches!(self.vehicle.gear, VehicleGear::Drive | VehicleGear::Neutral)
                && car.as_ref().is_some_and(|r| r.speed_fresh))
        {
            Width::Free
        } else {
            Width::WhenParked
        }
    }
}
