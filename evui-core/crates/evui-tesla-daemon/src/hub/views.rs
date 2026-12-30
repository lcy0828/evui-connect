//! View-model projection, UI bitmap rendering, and `status.json` snapshot construction.

use evui_media_bus::{HeadunitViewportLayout, LinkHealth, ProtocolKind, VehicleGear, VehicleTelemetry};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::AudioRoutingPolicy;
use crate::ipc::{
    SURFACE_EDGE, SURFACE_FULL, SURFACE_KEYBOARD, SURFACE_OVERLAY, encode_ui_surface_ipc,
    encode_window_ipc_rhd,
};
use crate::link_scan::FoundPhone;
use crate::softap::HotspotStatus;
use crate::status::{
    AppState, AppStatus, CarPlayInfo, HotspotInfo, Page, PageButton, PhoneInfo, Request,
};
use crate::store::DrivingLayoutMode;
use crate::trouble::Trouble;
use crate::ui::{
    self, Bar, Disconnect, EdgeView, Effort, FullView, Lamp, OverlayView, PhoneRow, Rendered,
    SideCluster, Silence, Switch, Wait,
};
use crate::vehicle::Bluetooth;

use super::{
    Hub, PICTURE_OVERDUE, Phase, STRUGGLING_FROM, TAB_FAILED, TAB_IDLE, TAB_NO_PICTURE,
    TAB_PROJECTING, TAB_SETTLES, TAB_STOPPED, TROUBLE_NOTICE,
};

impl Hub {
    /// The phone whose dropped link is about to be retried, while it is waiting for its turn.
    pub(super) fn retrying_phone(&self) -> Option<&FoundPhone> {
        self.phones.iter().find(|p| self.retries.contains_key(&p.device_id))
    }

    pub(super) fn effort(&self, device_id: &str) -> Effort {
        match self.retries.get(device_id) {
            None => Effort::First,
            Some(r) if r.attempts < STRUGGLING_FROM => Effort::Again,
            Some(_) => Effort::Struggling,
        }
    }

    pub(super) fn full_view(&mut self) -> FullView {
        if !self.minimized {
            self.tab_label = None; // Put away again, it starts wide: that is where the window went.
            return self.page();
        }
        if self.page_open {
            // The page has the same words and more; a wide tab would only lie on top of them.
            return match self.page() {
                FullView::Guide { .. } => FullView::Gone,
                FullView::Hidden => FullView::ThinTab(Lamp::Projecting),
                FullView::Failed { .. }
                | FullView::WaitingPicture { wait: Wait::Trouble(_) | Wait::Overdue(_), .. } => {
                    FullView::ThinTab(Lamp::Trouble)
                }
                _ => FullView::ThinTab(Lamp::Off),
            };
        }
        let view = self.tab();
        let FullView::Tab(label) = view else { return view };
        let since = match self.tab_label {
            Some((shown, since)) if shown == label => since,
            _ => self.tab_label.insert((label, Instant::now())).1,
        };
        if since.elapsed() >= TAB_SETTLES {
            // With nothing going on, the page is the way in, and the screen belongs to the car.
            if label == TAB_IDLE && self.has_page {
                return FullView::Gone;
            }
            return FullView::ThinTab(match label {
                TAB_PROJECTING => Lamp::Projecting,
                TAB_NO_PICTURE | TAB_STOPPED | TAB_FAILED => Lamp::Trouble,
                _ => Lamp::Off,
            });
        }
        let introduce = |title: &str| FullView::Notice {
            title: title.into(),
            detail: "点一下打开，按住可上下移动".into(),
        };
        match label {
            TAB_IDLE if self.has_page => {
                if self.store.knows_tab() || !self.store.phones().is_empty() {
                    return view;
                }
                FullView::Notice {
                    title: "EVUI 已准备好".into(),
                    detail: "手机连上后，画面会自动出现".into(),
                }
            }
            TAB_IDLE if !self.store.knows_tab() => introduce("EVUI 在这里"),
            TAB_PROJECTING if !self.store.knows_tab() => introduce("投屏收在这里"),
            _ => view,
        }
    }

    /// Put away, the tab still says what the driver has to know, most of all that the phone is waiting for an answer.
    pub(super) fn tab(&self) -> FullView {
        let notice = |title: &str, detail: &str| FullView::Notice {
            title: title.to_owned(),
            detail: detail.to_owned(),
        };
        let explain = |trouble: &Trouble, name: &str| notice(&trouble.advice(name).title, "点这里看怎么办");
        match self.page() {
            FullView::Hidden => FullView::Tab(TAB_PROJECTING),
            FullView::Approval { name } => notice("请在手机上点“允许连接”", &name),
            FullView::Connecting { name, effort: Effort::First } => notice("正在连接", &name),
            FullView::Connecting { .. } => FullView::Tab("重连中"),
            FullView::WaitingPicture { name, wait: Wait::Trouble(t) }
                if self.active.as_ref().is_some_and(|a| a.since.elapsed() < TROUBLE_NOTICE) =>
            {
                explain(&t, &name)
            }
            FullView::WaitingPicture { wait: Wait::Trouble(_) | Wait::Overdue(_), .. } => {
                FullView::Tab(TAB_NO_PICTURE)
            }
            FullView::WaitingPicture { .. }
                if self
                    .active
                    .as_ref()
                    .is_some_and(|a| self.retries.contains_key(&a.phone.device_id)) =>
            {
                FullView::Tab("重连中")
            }
            FullView::WaitingPicture { name, .. } => notice("正在连接", &name),
            FullView::Failed { name, trouble, .. }
                if self.failure.as_ref().is_some_and(|f| f.at.elapsed() < TROUBLE_NOTICE) =>
            {
                explain(&trouble, &name)
            }
            FullView::Failed { trouble, .. } => {
                FullView::Tab(if trouble.ended_casting() { TAB_STOPPED } else { TAB_FAILED })
            }
            _ => FullView::Tab(TAB_IDLE),
        }
    }

    pub(super) fn page(&self) -> FullView {
        if let Some(a) = &self.active {
            let name = a.phone.name.clone();
            return match a.phase {
                Phase::Connecting => FullView::Connecting {
                    name,
                    effort: self.effort(&a.phone.device_id),
                },
                Phase::Approval => FullView::Approval { name },
                Phase::WaitingPicture => {
                    let known = self.phones.iter().any(|p| p.device_id == a.phone.device_id);
                    let wait = match &a.trouble {
                        Some(t) => Wait::Trouble(t.clone()),
                        None if a.since.elapsed() < PICTURE_OVERDUE => Wait::Soon,
                        None => Wait::Overdue(known.then(|| a.phone.device_id.clone())),
                    };
                    FullView::WaitingPicture { name, wait }
                }
                Phase::Playing => FullView::Hidden,
            };
        }
        if let Some(f) = &self.failure {
            return FullView::Failed {
                device_id: f.device_id.clone(),
                name: f.name.clone(),
                trouble: f.trouble.clone(),
            };
        }
        if let Some(p) = self.retrying_phone() {
            return FullView::Connecting {
                name: p.name.clone(),
                effort: self.effort(&p.device_id),
            };
        }
        let mut rows: Vec<PhoneRow> = self
            .phones
            .iter()
            .map(|p| PhoneRow {
                device_id: p.device_id.clone(),
                name: p.name.clone(),
                status: if p.casting_enabled {
                    "已连上车机"
                } else {
                    "请在手机上点“开始投屏”"
                }
                .to_owned(),
                present: true,
                can_connect: p.casting_enabled,
                can_forget: false,
            })
            .collect();
        for k in self.store.phones() {
            // CarLife phones have no identity to remember, so every stored entry is an EVUI phone.
            if !self.phones.iter().any(|p| p.device_id == k.device_id) {
                rows.push(PhoneRow {
                    device_id: k.device_id.clone(),
                    name: k.name.clone(),
                    status: "未连上车机".to_owned(),
                    present: false,
                    can_connect: false,
                    can_forget: true,
                });
            }
        }
        FullView::Guide {
            hotspot: self.cfg.hotspot.borrow().clone(),
            phones: rows,
            joined: self.joined,
        }
    }

    pub(super) fn overlay_view(&self) -> OverlayView {
        match (self.switch, self.silence()) {
            _ if self.minimized => OverlayView::Hidden,
            // It is in the middle, where it would lie on the bar. That says the same.
            _ if self.link() == LinkHealth::Silent => {
                if self.bar_until.is_some() {
                    OverlayView::Hidden
                } else {
                    OverlayView::NoAnswer
                }
            }
            (Some((switch, _)), _) => OverlayView::Switch(switch),
            (None, Some(silence)) if self.silence_until.is_some() => OverlayView::Silence(silence),
            _ => OverlayView::Hidden,
        }
    }

    pub(super) fn side_cluster_view(&self) -> SideCluster {
        let car = self.cfg.car.borrow();
        let (rhd, t) = car
            .as_ref()
            .map(|r| (r.right_hand_drive, r.telemetry))
            .unwrap_or_else(|| (false, VehicleTelemetry::default()));
        let speed = t.speed_mps.filter(|v| v.is_finite() && *v >= 0.0).map(|mps| {
            let scaled = if t.speed_unit_mph { mps / 0.44704 } else { mps * 3.6 };
            scaled.round().clamp(0.0, 999.0) as u16
        });
        let convert_kph = |kph: u16| -> u16 {
            if t.speed_unit_mph {
                (f32::from(kph) / 1.609344).round() as u16
            } else {
                kph
            }
        };
        SideCluster {
            gear: self.vehicle.gear,
            speed,
            speed_unit_mph: t.speed_unit_mph,
            left_turn_signal: t.left_turn_signal,
            right_turn_signal: t.right_turn_signal,
            autopilot_active: t.autopilot_active,
            cruise_set: t.cruise_set_kph.map(convert_kph),
            speed_limit: t.speed_limit_kph.map(convert_kph),
            soc_percent: t.soc_percent.map(|s| s.round().clamp(0.0, 100.0) as u8),
            rated_range_km: t.rated_range_km.map(|km| {
                let display = if t.speed_unit_mph { km / 1.609344 } else { km };
                display.round().clamp(0.0, 9999.0) as u16
            }),
            charging: t.charging.unwrap_or(false),
            power_kw: t.power_kw,
            right_hand_drive: rhd,
            disconnect: match &self.active {
                Some(a) if a.phase == Phase::Playing => {
                    if self.asked_disconnect {
                        Disconnect::Asked
                    } else {
                        Disconnect::Offered
                    }
                }
                _ => Disconnect::Unavailable,
            },
            link_weak: self.link() == LinkHealth::Weak,
        }
    }

    pub(super) fn edge_view(&self) -> EdgeView {
        if self.minimized {
            return EdgeView::Hidden;
        }
        if self.vehicle.layout == HeadunitViewportLayout::SideCluster {
            return EdgeView::Cluster(self.side_cluster_view());
        }
        if self.bar_until.is_none() {
            return if self.hint_until.is_some() && self.link() != LinkHealth::Silent {
                EdgeView::Hint
            } else {
                EdgeView::Grip
            };
        }
        EdgeView::Bar(Bar {
            layout: self.vehicle.layout,
            width: self.width(),
            disconnect: match &self.active {
                // The other screens have their own button for it.
                Some(a) if a.phase == Phase::Playing => {
                    if self.asked_disconnect {
                        Disconnect::Asked
                    } else {
                        Disconnect::Offered
                    }
                }
                _ => Disconnect::Unavailable,
            },
            hint: match (self.link(), self.silence()) {
                (LinkHealth::Silent, _) => Some(ui::HINT_NO_ANSWER),
                _ if !self.store.knows_controls() => Some(ui::HINT_DRAG),
                (_, Some(silence)) => Some(silence.words()[2]),
                (LinkHealth::Weak, None) => Some(ui::HINT_WEAK),
                (LinkHealth::Good, None) => None,
            },
            hint_switches: self.store.knows_controls()
                && self.link() != LinkHealth::Silent
                && self.silence() == Some(Silence::OtherSource),
        })
    }

    pub(super) fn refresh_screen(&mut self) {
        let publish = |channel: &watch::Sender<bytes::Bytes>, surface: u8, r: &Rendered| {
            let next = encode_ui_surface_ipc(surface, r.width, r.height, &r.pixels);
            channel.send_if_modified(|cur| {
                if *cur == next {
                    false
                } else {
                    *cur = next;
                    true
                }
            });
        };
        let (view, dark) = (self.full_view(), self.vehicle.dark_mode);
        let layout = if view == FullView::Gone {
            HeadunitViewportLayout::Hidden
        } else {
            self.vehicle.layout
        };
        let (rhd, no_raise) = self
            .cfg
            .car
            .borrow()
            .as_ref()
            .map_or((false, false), |r| (r.right_hand_drive, r.os_overlay));
        let place = encode_window_ipc_rhd(
            layout,
            ui::tab_size(&view),
            self.store.tab_y(),
            ui::backdrop(dark),
            self.link() == LinkHealth::Silent,
            rhd,
            no_raise,
        );
        if self.shown_window.as_ref() != Some(&place) {
            // Until the presenter reports the new size, draw for the size it was asked for.
            if let (false, Some((w, h))) = (self.minimized, self.vehicle.layout.dimensions()) {
                self.window = (w as u16, h as u16);
            }
            self.fanout.presenter_layout.send_replace(Some(place.clone()));
            self.shown_window = Some(place);
        }
        let full = (view, self.window, dark);
        if full.0 != FullView::Gone && self.shown_full.as_ref() != Some(&full) {
            let r = ui::render_full(&full.0, full.1.0, full.1.1, full.2);
            publish(&self.fanout.full, SURFACE_FULL, &r);
            self.full_hits = r.hits;
            self.shown_full = Some(full);
        }
        let overlay = (self.overlay_view(), dark);
        if self.shown_overlay != Some(overlay) {
            let r = ui::render_overlay(overlay.0, dark);
            publish(&self.fanout.overlay, SURFACE_OVERLAY, &r);
            self.overlay_hits = r.hits;
            self.shown_overlay = Some(overlay);
        }
        let edge = (self.edge_view(), dark);
        if self.shown_edge != Some(edge) {
            let r = ui::render_edge(edge.0, dark);
            publish(&self.fanout.edge, SURFACE_EDGE, &r);
            self.edge_hits = r.hits;
            self.shown_edge = Some(edge);
        }
        let keyboard = self.keyboard_view().map(|k| (k, dark));
        if self.shown_keyboard != keyboard {
            let r = keyboard
                .as_ref()
                .map_or_else(Rendered::empty, |(k, _)| ui::keyboard::render_keyboard(k, dark));
            publish(&self.fanout.keyboard, SURFACE_KEYBOARD, &r);
            self.keyboard_hits = r.hits;
            self.shown_keyboard = keyboard;
        }
        if self.cfg.status_file.is_some() {
            let status = self.app_status();
            self.cfg.status_file.as_mut().expect("checked").update(status);
        }
    }

    pub(super) fn status_page(&self, blind: bool) -> Page {
        if blind {
            return Page {
                title: "读不到车辆挡位".into(),
                body: "为了不挡住倒车影像，投屏窗口暂时隐藏。读到后会自动显示，踩一下刹车通常就能读到。".into(),
                ..Page::default()
            };
        }
        if let Some(page) = ui::page(&self.page()) {
            return page;
        }
        let button = |label, primary, confirm, request| PageButton {
            label,
            primary,
            confirm,
            request,
        };
        let active = self.active.as_ref();
        let other_source = self.silence() == Some(Silence::OtherSource);
        Page {
            title: active.map(|a| a.phone.name.clone()).unwrap_or_default(),
            body: "正在投屏".into(),
            warning: self.silence().is_some() || self.link() != LinkHealth::Good,
            note: match (self.silence(), self.bluetooth()) {
                _ if self.link() == LinkHealth::Silent => format!("{}。", ui::NO_ANSWER.join("。")),
                _ if self.switch.is_some_and(|(s, _)| s != Switch::Done) => self
                    .switch
                    .map(|(s, _)| s.words().join("。") + "。")
                    .unwrap_or_default(),
                (Some(silence), _) => {
                    let [title, detail, _] = silence.words();
                    format!("{title}。{detail}。")
                }
                _ if self.link() == LinkHealth::Weak => format!("{}。", ui::HINT_WEAK),
                (None, Bluetooth::On(name)) if !name.is_empty() => {
                    format!("声音走车机蓝牙，来自“{name}”。")
                }
                _ => String::new(),
            },
            since_ms: active.and_then(|a| a.picture_since_ms),
            buttons: [
                other_source.then(|| button("切到手机声音", true, None, Request::HearPhone)),
                Some(if self.minimized {
                    button("显示画面", !other_source, None, Request::Open)
                } else {
                    button("收起画面", false, None, Request::Hide)
                }),
                Some(button("断开", false, Some("确认断开"), Request::Disconnect)),
            ]
            .into_iter()
            .flatten()
            .collect(),
            ..Page::default()
        }
    }

    pub(super) fn app_status(&self) -> AppStatus {
        let playing = self.active.as_ref().is_some_and(|a| a.phase == Phase::Playing);
        let blind = self.vehicle.gear == VehicleGear::Unknown;
        let message = match (self.page(), &self.active) {
            _ if blind => "读不到车辆挡位，为了不挡住倒车影像，投屏窗口暂时隐藏".to_owned(),
            (
                FullView::Failed { name, trouble, .. }
                | FullView::WaitingPicture { name, wait: Wait::Trouble(trouble) },
                _,
            ) => {
                let advice = trouble.advice(&name);
                format!("{}。{}", advice.title, advice.body)
            }
            (_, Some(a)) => match a.phase {
                Phase::Playing => "正在投屏".to_owned(),
                Phase::Approval => "请在手机上允许连接".to_owned(),
                Phase::Connecting => "正在连接手机".to_owned(),
                Phase::WaitingPicture => "正在等待手机画面".to_owned(),
            },
            (FullView::Guide { phones, joined, .. }, _) if joined || phones.iter().any(|p| p.present) => {
                "手机已连上，在 EVUI 里点“开始投屏”".to_owned()
            }
            _ => "等待手机接入".to_owned(),
        };
        let hotspot_now = self.cfg.hotspot.borrow().clone();
        let hotspot_ready = matches!(hotspot_now, HotspotStatus::Ready { .. });
        let mode = self.store.projection_mode();
        let mode_allows_carplay = mode.allows_carplay();
        let bt = self.cfg.carplay_bt_status.borrow();
        let paired_count = self.cfg.carplay_pairings.count();
        let carplay = (!bt.bt_type.is_empty()).then(|| {
            let ready = bt.bluez_ready && bt.mfi_ready && hotspot_ready && mode_allows_carplay && !bt.held_back;
            let (stage, detail) = if !bt.bluez_ready
                || bt.active_stage == "switching"
                || bt.active_stage == "switch_error"
            {
                (bt.active_stage.clone(), bt.detail.clone())
            } else if !bt.mfi_ready {
                ("need_mfi".to_owned(), bt.detail.clone())
            } else if !hotspot_ready {
                let why = match &hotspot_now {
                    HotspotStatus::Off => "蓝牙与 MFi 芯片已就绪；请先开启车机 5 GHz 热点，开启后用 iPhone 连原车蓝牙即可自动拉起无线 CarPlay（无需手机开热点或扫码）".to_owned(),
                    HotspotStatus::Starting => "蓝牙与 MFi 芯片已就绪，正在等待车机 5 GHz 热点启动…".to_owned(),
                    HotspotStatus::Waiting(w) => format!("蓝牙与 MFi 芯片已就绪，但车机 5 GHz 热点暂不可用：{w}"),
                    HotspotStatus::Unsupported(w) => format!("无线 CarPlay 依赖车机 5 GHz 热点：{w}"),
                    HotspotStatus::Ready { .. } => unreachable!(),
                };
                ("need_hotspot".to_owned(), why)
            } else if !mode_allows_carplay {
                (
                    "paused_by_mode".to_owned(),
                    "当前已锁定为其他投屏模式；切回「无线 CarPlay」或「自动识别」即可自动拉起".to_owned(),
                )
            } else if bt.held_back {
                (
                    "held_back".to_owned(),
                    "已手动断开无线 CarPlay，不会自动弹回；点「重新拉起无线 CarPlay」可立刻重连".to_owned(),
                )
            } else {
                (bt.active_stage.clone(), bt.detail.clone())
            };
            CarPlayInfo {
                bt_type: bt.bt_type.clone(),
                bluez_ready: bt.bluez_ready,
                can_switch_bluez: bt.can_switch_bluez,
                bt_overridden: bt.bt_overridden,
                bt_mac: bt.bt_mac.clone(),
                mfi_source: bt.mfi_source.clone(),
                mfi_ready: bt.mfi_ready,
                hotspot_ready,
                ready,
                connected_phone: bt.connected_phone.clone(),
                held_back: bt.held_back,
                paired_count,
                stage,
                detail,
            }
        });
        let audio_mode = match self.effective_audio_policy() {
            AudioRoutingPolicy::CabinPipeWire => "cabin_pipewire",
            AudioRoutingPolicy::BluetoothSafe => "bluetooth_safe",
        };
        let pref_layout = self.store.driving_layout();
        let default_layout = pref_layout.as_str();
        let active_layout = if self.minimized {
            "hidden"
        } else {
            self.vehicle.layout.as_str()
        };
        let layout_note = if pref_layout != DrivingLayoutMode::RightSplit
            && self.vehicle.layout == HeadunitViewportLayout::RightSplit
            && matches!(self.vehicle.gear, VehicleGear::Drive | VehicleGear::Neutral)
        {
            let car = self.cfg.car.borrow();
            if car.as_ref().is_some_and(|r| r.warning || r.camera_on_the_left || r.gear_strip) {
                Some("盲区/告警避让中，已暂时缩回原车分屏".to_owned())
            } else if !car.as_ref().is_some_and(|r| r.speed_fresh) {
                Some("车速心跳暂未就绪，已安全退回原车分屏".to_owned())
            } else {
                None
            }
        } else {
            None
        };
        let active_protocol = self.active.as_ref().map_or("", |a| match a.phone.protocol {
            ProtocolKind::CarPlay => "carplay",
            ProtocolKind::Evui => "evui",
            ProtocolKind::CarLife => "carlife",
        });
        AppStatus {
            state: match (blind, playing) {
                (true, _) => AppState::Error,
                (false, true) => AppState::Projecting,
                (false, false) => AppState::Ready,
            },
            message,
            projection_mode: mode.as_str(),
            auto_hotspot: self.store.auto_hotspot(),
            audio_mode,
            default_layout,
            active_layout,
            layout_note,
            carplay_scale: self.store.carplay_scale().as_str(),
            ui_style: self.store.ui_style().as_str(),
            hotspot: HotspotInfo::from_status(
                &hotspot_now,
                self.cfg.hotspot_control.is_some(),
                self.cfg.external_hotspot,
                *self.cfg.hotspot_share_cellular.borrow(),
            ),
            phone: PhoneInfo {
                name: self.active.as_ref().map(|a| a.phone.name.clone()).unwrap_or_default(),
                connected: self.active.is_some(),
                protocol: active_protocol,
            },
            page: self.status_page(blind),
            carplay,
            guidance: self.guidance.clone(),
        }
    }
}
