//! Per-car state that survives restarts: this receiver's identity, paired phones, and hotspot credentials.

use std::io::Write;
use std::path::{Path, PathBuf};

use evui_carplay::vehicle_telemetry::CarPlayGpsMode;
use evui_media_bus::{HeadunitViewportLayout, ProtocolKind};
use serde::{Deserialize, Serialize};

const MAX_REMEMBERED_PHONES: usize = 16;
const MAX_SEARCHES: usize = 60;
/// The screen row for the grip and the tab until the driver moves one of them. Clear of the keyboard.
pub const TAB_Y: u16 = 484;

/// Active protocol filter chosen in the EvuiOS projection page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionMode {
    #[default]
    Auto,
    CarPlay,
    AndroidAuto,
    Evui,
    CarLife,
}

impl ProjectionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::CarPlay => "carplay",
            Self::AndroidAuto => "android_auto",
            Self::Evui => "evui",
            Self::CarLife => "carlife",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "carplay" => Some(Self::CarPlay),
            "android_auto" | "android-auto" | "androidauto" | "aa" => Some(Self::AndroidAuto),
            "evui" => Some(Self::Evui),
            "carlife" | "carwith" => Some(Self::CarLife),
            _ => None,
        }
    }

    pub fn allows_carplay(self) -> bool {
        matches!(self, Self::Auto | Self::CarPlay)
    }

    pub fn allows_android_auto(self) -> bool {
        matches!(self, Self::Auto | Self::AndroidAuto)
    }

    pub fn allows_phone(self, protocol: ProtocolKind) -> bool {
        match (self, protocol) {
            (Self::Auto, _) => true,
            (Self::CarPlay, ProtocolKind::CarPlay) => true,
            (Self::AndroidAuto, ProtocolKind::AndroidAuto) => true,
            (Self::Evui, ProtocolKind::Evui) => true,
            (Self::CarLife, ProtocolKind::CarLife) => true,
            _ => false,
        }
    }
}

/// User-selectable Web control-center visual & layout style (persisted across restarts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiStyle {
    /// Scheme HyperOS (Default): Airy HyperOS Split Stage matching EvuiOS Remote aesthetics.
    #[default]
    HyperOs,
    /// Scheme A: Tesla V12 OEM Minimalist (Left Device Stage + Right Visual Control Pod).
    Oem,
    /// Scheme B: Studio Dual-Card Stage + Floating Control Dock.
    Studio,
    /// Scheme C: Tactile Precision Automotive Instrument Matrix.
    Tactile,
}

impl UiStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HyperOs => "hyperos",
            Self::Oem => "oem",
            Self::Studio => "studio",
            Self::Tactile => "tactile",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hyperos" | "hyper" | "d" => Some(Self::HyperOs),
            "oem" | "a" | "tesla" => Some(Self::Oem),
            "studio" | "b" | "stage" => Some(Self::Studio),
            "tactile" | "c" | "instrument" | "bento" => Some(Self::Tactile),
            _ => None,
        }
    }
}

/// CarPlay day/night appearance strategy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarPlayNightMode {
    #[default]
    Auto,
    Light,
    Dark,
}

impl CarPlayNightMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "car" | "follow" => Some(Self::Auto),
            "light" | "day" => Some(Self::Light),
            "dark" | "night" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// CarPlay MFi authentication priority between Tesla onboard hardware chip and imported software certificates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MfiPolicy {
    /// Prefer Tesla onboard Apple Auth 3.0 chip; fall back to imported `identity.pk8` + `certificate.p7b`.
    #[default]
    Auto,
    /// Prefer imported software MFi certificate; fall back to onboard hardware chip when absent.
    CustomFirst,
}

impl MfiPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::CustomFirst => "custom_first",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "chip" | "chip_first" => Some(Self::Auto),
            "custom_first" | "custom" | "files" | "software" => Some(Self::CustomFirst),
            _ => None,
        }
    }
}

/// CarPlay virtual physical display size preset controlling iOS CarPlay icon/UI scaling (DPI).
/// Smaller reported physical mm yields higher computed DPI -> larger touch targets on the 15" display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarPlayScale {
    #[default]
    Standard,
    Large,
    Compact,
}

impl CarPlayScale {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Large => "large",
            Self::Compact => "compact",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" => Some(Self::Standard),
            "large" => Some(Self::Large),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }

    pub const fn default_dpi(self) -> u32 {
        match self {
            Self::Compact => 111,
            Self::Standard => 142,
            Self::Large => 200,
        }
    }

    pub const fn from_dpi(dpi: u32) -> Self {
        if dpi <= 124 {
            Self::Compact
        } else if dpi >= 165 {
            Self::Large
        } else {
            Self::Standard
        }
    }

    #[cfg(test)]
    pub const fn physical_mm(self) -> (u32, u32) {
        match self {
            Self::Standard => (344, 186),
            Self::Large => (244, 132),
            Self::Compact => (440, 238),
        }
    }
}

pub const MIN_CARPLAY_DPI: u32 = 100;
pub const MAX_CARPLAY_DPI: u32 = 220;

/// Converts a target CarPlay display density (`100..=220 DPI`) into virtual physical dimensions (mm)
/// preserving Tesla's `1920×1040` viewport aspect ratio.
pub const fn dpi_to_physical_mm(dpi: u32) -> (u32, u32) {
    let d = if dpi < MIN_CARPLAY_DPI {
        MIN_CARPLAY_DPI
    } else if dpi > MAX_CARPLAY_DPI {
        MAX_CARPLAY_DPI
    } else {
        dpi
    };
    let w_mm = (1920 * 254 + d * 5) / (d * 10);
    let h_mm = (1040 * 254 + d * 5) / (d * 10);
    (w_mm, h_mm)
}

/// User-selectable CarPlay Dock / sidebar placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarPlayDockPosition {
    /// Follow vehicle LHD/RHD configuration automatically.
    #[default]
    Auto,
    Left,
    Right,
    Bottom,
}

impl CarPlayDockPosition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Left => "left",
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "follow" => Some(Self::Auto),
            "left" | "lhd" => Some(Self::Left),
            "right" | "rhd" => Some(Self::Right),
            "bottom" | "down" => Some(Self::Bottom),
            _ => None,
        }
    }
}

/// Preferred viewport layout chosen by the driver (persisted across restarts).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrivingLayoutMode {
    /// Standard Tesla split (`1180x1040`), exposing the full native 3D cluster on the left.
    RightSplit,
    /// Widescreen (`1730x1040`) paired with a flush `190x1040` minimalist digital cluster strip.
    SideCluster,
    /// Pure full width (`1920x1040`), designed to pair with EvuiOS's top status bar speedometer.
    FullWidth,
}

impl DrivingLayoutMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RightSplit => "right_split",
            Self::SideCluster => "side_cluster",
            Self::FullWidth => "full_width",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "right_split" | "right-split" | "split" => Some(Self::RightSplit),
            "side_cluster" | "side-cluster" | "cluster" | "hud" => Some(Self::SideCluster),
            "full_width" | "full-width" | "full" | "pure" | "pure_fullscreen" => Some(Self::FullWidth),
            _ => None,
        }
    }

    pub fn to_layout(self) -> HeadunitViewportLayout {
        match self {
            Self::RightSplit => HeadunitViewportLayout::RightSplit,
            Self::SideCluster => HeadunitViewportLayout::SideCluster,
            Self::FullWidth => HeadunitViewportLayout::FullWidth,
        }
    }

    pub fn from_layout(layout: HeadunitViewportLayout) -> Option<Self> {
        match layout {
            HeadunitViewportLayout::RightSplit => Some(Self::RightSplit),
            HeadunitViewportLayout::SideCluster => Some(Self::SideCluster),
            HeadunitViewportLayout::FullWidth => Some(Self::FullWidth),
            HeadunitViewportLayout::Hidden => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedPhone {
    pub device_id: String,
    pub name: String,
    pub token: String,
    pub last_connected_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredState {
    client_id: String,
    hotspot_ssid: String,
    hotspot_passphrase: String,
    phones: Vec<RememberedPhone>,
    prefers_split: bool,
    knows_controls: bool,
    knows_tab: bool,
    tab_y: Option<u16>,
    /// Phones whose driver knows that their sound is not in the car.
    silent_by_choice: Vec<String>,
    /// What was searched for, with the app it was searched in; most recent first.
    searches: Vec<(String, String)>,
    /// Persisted audio routing preference (`Some(true)` = CabinPipeWire, `Some(false)` = BluetoothSafe).
    cabin_audio: Option<bool>,
    /// Preferred projection protocol (`auto` listens to CarPlay + EVUI + CarLife simultaneously).
    projection_mode: ProjectionMode,
    /// Whether starting `evui.connect` automatically requests enabling the car 5 GHz hotspot.
    auto_hotspot: bool,
    /// Preferred viewport layout (`right_split`, `side_cluster`, or `full_width`).
    /// When `None` (legacy config), falls back to `prefers_split`.
    driving_layout: Option<DrivingLayoutMode>,
    /// CarPlay display scaling preset (maps to AirPlay `widthPhysical`/`heightPhysical`).
    carplay_scale: CarPlayScale,
    /// Fine-grained custom CarPlay DPI (`100..=220`); when `None`, derives from `carplay_scale`.
    carplay_dpi: Option<u32>,
    /// CarPlay Dock bar position (`auto`, `left`, `right`, `bottom`).
    carplay_dock: CarPlayDockPosition,
    /// Preferred CarPlay frame rate (`30` or `60`; `0` in legacy files defaults to `60`).
    carplay_fps: u32,
    /// Whether CarPlay advertises H.265/HEVC (`None` defaults to `true`; `Some(false)` forces H.264).
    carplay_hevc: Option<bool>,
    /// CarPlay night mode policy (`auto` = follow car, `light`, `dark`).
    carplay_night_mode: CarPlayNightMode,
    /// CarPlay roof GPS forwarding & China GCJ-02 calibration policy.
    carplay_gps_mode: CarPlayGpsMode,
    /// Uppercase Bluetooth MACs of paired iPhones excluded from automatic CarPlay pull-up.
    carplay_no_auto_macs: Vec<String>,
    /// CarPlay MFi source preference (`auto` = chip first, `custom_first` = imported files first).
    mfi_policy: MfiPolicy,
    /// User-selected control page UI layout theme (`oem`, `studio`, or `tactile`).
    ui_style: UiStyle,
    /// Whether anonymized crash/error reports upload automatically to the EVUI backend (`None` defaults to `true`).
    auto_error_upload: Option<bool>,
    /// Keep user's chosen window size without auto-shrinking during alerts/driving (R-gear/camera/popup still yield).
    fixed_size: bool,
    /// Automatically restore user's saved layout (`full_width`/`side_cluster`/`right_split`) when a new ride starts (`None` defaults to `true`).
    auto_restore: Option<bool>,
    /// Seconds to wait after alert/camera clears before expanding back to wide layout (`1..=10`, default `5`).
    restore_delay_secs: Option<u8>,
    /// Show live top-right FPS / latency / decoder performance Debug HUD over projection video.
    debug_hud: bool,
}

pub struct DeviceStore {
    path: PathBuf,
    state: StoredState,
    async_tx: Option<tokio::sync::watch::Sender<StoredState>>,
    async_worker: Option<tokio::task::JoinHandle<()>>,
}

impl DeviceStore {
    /// A missing or damaged file starts fresh: the worst outcome is confirming the connection on the phone again.
    pub fn open(data_dir: &Path) -> Self {
        let path = data_dir.join("receiver.json");
        let mut state = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
                tracing::warn!("{} is unreadable ({e}); starting with no paired phones", path.display());
                StoredState::default()
            }),
            Err(_) => StoredState::default(),
        };
        let mut changed = false;
        // The phone keys its trust list by this ID, so two cars must never share one.
        if state.client_id.len() < 32 {
            state.client_id = format!("evui-tesla-{}", random_chars(32, b"0123456789abcdef"));
            changed = true;
        }
        if state.hotspot_ssid.is_empty() {
            state.hotspot_ssid = format!("EVUI-{}", random_chars(4, b"ABCDEFGHJKLMNPQRSTUVWXYZ"));
            changed = true;
        }
        if state.hotspot_passphrase.len() < 8 {
            // Digits only: easy to read off the screen and type while standing by the car.
            state.hotspot_passphrase = random_chars(10, b"0123456789");
            changed = true;
        }
        let store = Self { path, state, async_tx: None, async_worker: None };
        if changed {
            store.save();
        }
        store
    }

    /// Offloads subsequent `receiver.json` writes (`fsync` + atomic rename) to a coalescing background
    /// `spawn_blocking` task so `Hub` never blocks on flash/USB storage jitter.
    pub fn enable_async_flush(&mut self) {
        if self.async_tx.is_some() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (tx, mut rx) = tokio::sync::watch::channel(self.state.clone());
        let worker_path = self.path.clone();
        let worker = handle.spawn(async move {
            while rx.changed().await.is_ok() {
                let snapshot = rx.borrow_and_update().clone();
                let p = worker_path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = write_state_atomic(&p, &snapshot) {
                        tracing::error!("cannot save {}: {e}", p.display());
                    }
                })
                .await;
            }
        });
        self.async_tx = Some(tx);
        self.async_worker = Some(worker);
    }

    pub fn client_id(&self) -> &str {
        &self.state.client_id
    }

    #[cfg(test)]
    pub fn hotspot(&self) -> (&str, &str) {
        (&self.state.hotspot_ssid, &self.state.hotspot_passphrase)
    }

    #[cfg(test)]
    pub fn prefers_split(&self) -> bool {
        self.driving_layout() == DrivingLayoutMode::RightSplit
    }

    pub fn driving_layout(&self) -> DrivingLayoutMode {
        self.state.driving_layout.unwrap_or(if self.state.prefers_split {
            DrivingLayoutMode::RightSplit
        } else {
            DrivingLayoutMode::FullWidth
        })
    }

    pub fn set_driving_layout(&mut self, mode: DrivingLayoutMode) {
        let split = mode == DrivingLayoutMode::RightSplit;
        if self.state.driving_layout != Some(mode) || self.state.prefers_split != split {
            self.state.driving_layout = Some(mode);
            self.state.prefers_split = split;
            self.save();
        }
    }

    pub fn cabin_audio(&self) -> Option<bool> {
        self.state.cabin_audio
    }

    pub fn set_cabin_audio(&mut self, enabled: bool) {
        if self.state.cabin_audio != Some(enabled) {
            self.state.cabin_audio = Some(enabled);
            self.save();
        }
    }

    pub fn projection_mode(&self) -> ProjectionMode {
        self.state.projection_mode
    }

    pub fn set_projection_mode(&mut self, mode: ProjectionMode) {
        if self.state.projection_mode != mode {
            self.state.projection_mode = mode;
            self.save();
        }
    }

    pub fn auto_hotspot(&self) -> bool {
        self.state.auto_hotspot
    }

    pub fn set_auto_hotspot(&mut self, enabled: bool) {
        if self.state.auto_hotspot != enabled {
            self.state.auto_hotspot = enabled;
            self.save();
        }
    }

    pub fn carplay_scale(&self) -> CarPlayScale {
        self.state.carplay_scale
    }

    pub fn set_carplay_scale(&mut self, scale: CarPlayScale) {
        let dpi = scale.default_dpi();
        if self.state.carplay_scale != scale || self.state.carplay_dpi != Some(dpi) {
            self.state.carplay_scale = scale;
            self.state.carplay_dpi = Some(dpi);
            self.save();
        }
    }

    pub fn carplay_dpi(&self) -> u32 {
        self.state
            .carplay_dpi
            .unwrap_or_else(|| self.state.carplay_scale.default_dpi())
            .clamp(MIN_CARPLAY_DPI, MAX_CARPLAY_DPI)
    }

    pub fn set_carplay_dpi(&mut self, dpi: u32) {
        let clamped = dpi.clamp(MIN_CARPLAY_DPI, MAX_CARPLAY_DPI);
        let scale = CarPlayScale::from_dpi(clamped);
        if self.state.carplay_dpi != Some(clamped) || self.state.carplay_scale != scale {
            self.state.carplay_dpi = Some(clamped);
            self.state.carplay_scale = scale;
            self.save();
        }
    }

    pub fn carplay_physical_mm(&self) -> (u32, u32) {
        dpi_to_physical_mm(self.carplay_dpi())
    }

    pub fn carplay_dock(&self) -> CarPlayDockPosition {
        self.state.carplay_dock
    }

    pub fn set_carplay_dock(&mut self, dock: CarPlayDockPosition) {
        if self.state.carplay_dock != dock {
            self.state.carplay_dock = dock;
            self.save();
        }
    }

    pub fn carplay_fps(&self) -> u32 {
        match self.state.carplay_fps {
            30 => 30,
            _ => 60,
        }
    }

    pub fn set_carplay_fps(&mut self, fps: u32) {
        let clamped = if fps <= 30 { 30 } else { 60 };
        if self.carplay_fps() != clamped || self.state.carplay_fps != clamped {
            self.state.carplay_fps = clamped;
            self.save();
        }
    }

    pub fn carplay_hevc(&self) -> bool {
        self.state.carplay_hevc.unwrap_or(true)
    }

    pub fn set_carplay_hevc(&mut self, hevc: bool) {
        if self.state.carplay_hevc != Some(hevc) {
            self.state.carplay_hevc = Some(hevc);
            self.save();
        }
    }

    pub fn carplay_night_mode(&self) -> CarPlayNightMode {
        self.state.carplay_night_mode
    }

    pub fn set_carplay_night_mode(&mut self, mode: CarPlayNightMode) {
        if self.state.carplay_night_mode != mode {
            self.state.carplay_night_mode = mode;
            self.save();
        }
    }

    pub fn carplay_gps_mode(&self) -> CarPlayGpsMode {
        self.state.carplay_gps_mode
    }

    pub fn set_carplay_gps_mode(&mut self, mode: CarPlayGpsMode) {
        if self.state.carplay_gps_mode != mode {
            self.state.carplay_gps_mode = mode;
            self.save();
        }
    }

    pub fn carplay_no_auto_macs(&self) -> std::collections::HashSet<String> {
        self.state
            .carplay_no_auto_macs
            .iter()
            .map(|m| m.to_ascii_uppercase())
            .collect()
    }

    pub fn set_carplay_phone_auto(&mut self, mac: &str, allow_auto: bool) {
        let norm = mac.trim().to_ascii_uppercase();
        if norm.is_empty() {
            return;
        }
        let had = self.state.carplay_no_auto_macs.iter().any(|m| m.eq_ignore_ascii_case(&norm));
        if allow_auto {
            if had {
                self.state.carplay_no_auto_macs.retain(|m| !m.eq_ignore_ascii_case(&norm));
                self.save();
            }
        } else if !had {
            self.state.carplay_no_auto_macs.push(norm);
            self.save();
        }
    }

    pub fn remove_carplay_phone_pref(&mut self, mac: &str) {
        let before = self.state.carplay_no_auto_macs.len();
        self.state.carplay_no_auto_macs.retain(|m| !m.eq_ignore_ascii_case(mac.trim()));
        if self.state.carplay_no_auto_macs.len() != before {
            self.save();
        }
    }

    pub fn mfi_policy(&self) -> MfiPolicy {
        self.state.mfi_policy
    }

    pub fn set_mfi_policy(&mut self, policy: MfiPolicy) {
        if self.state.mfi_policy != policy {
            self.state.mfi_policy = policy;
            self.save();
        }
    }

    pub fn ui_style(&self) -> UiStyle {
        self.state.ui_style
    }

    pub fn set_ui_style(&mut self, style: UiStyle) {
        if self.state.ui_style != style {
            self.state.ui_style = style;
            self.save();
        }
    }

    /// The driver has changed the window's size once and needs no explanation any more.
    pub fn knows_controls(&self) -> bool {
        self.state.knows_controls
    }

    pub fn set_knows_controls(&mut self) {
        if !self.state.knows_controls {
            self.state.knows_controls = true;
            self.save();
        }
    }

    pub fn auto_error_upload(&self) -> bool {
        self.state.auto_error_upload.unwrap_or(true)
    }

    pub fn set_auto_error_upload(&mut self, enabled: bool) {
        if self.state.auto_error_upload != Some(enabled) {
            self.state.auto_error_upload = Some(enabled);
            self.save();
        }
    }

    pub fn fixed_size(&self) -> bool {
        self.state.fixed_size
    }

    pub fn set_fixed_size(&mut self, enabled: bool) {
        if self.state.fixed_size != enabled {
            self.state.fixed_size = enabled;
            self.save();
        }
    }

    pub fn auto_restore(&self) -> bool {
        self.state.auto_restore.unwrap_or(true)
    }

    pub fn set_auto_restore(&mut self, enabled: bool) {
        if self.state.auto_restore != Some(enabled) {
            self.state.auto_restore = Some(enabled);
            self.save();
        }
    }

    pub fn restore_delay_secs(&self) -> u8 {
        self.state.restore_delay_secs.unwrap_or(5).clamp(1, 10)
    }

    pub fn set_restore_delay_secs(&mut self, secs: u8) {
        let clamped = secs.clamp(1, 10);
        if self.state.restore_delay_secs != Some(clamped) {
            self.state.restore_delay_secs = Some(clamped);
            self.save();
        }
    }

    pub fn debug_hud(&self) -> bool {
        self.state.debug_hud
    }

    pub fn set_debug_hud(&mut self, enabled: bool) {
        if self.state.debug_hud != enabled {
            self.state.debug_hud = enabled;
            self.save();
        }
    }

    /// The driver has opened or moved the tab once.
    pub fn knows_tab(&self) -> bool {
        self.state.knows_tab
    }

    pub fn set_knows_tab(&mut self) {
        if !self.state.knows_tab {
            self.state.knows_tab = true;
            self.save();
        }
    }

    /// Screen row the tab is centred on: a little above the middle, until the driver moves it out of the way.
    pub fn tab_y(&self) -> u16 {
        self.state.tab_y.unwrap_or(TAB_Y)
    }

    pub fn set_tab_y(&mut self, y: u16) {
        self.state.tab_y = Some(y);
        self.save();
    }

    /// The driver does not want to hear again that this phone's sound is not in the car.
    pub fn is_silent_by_choice(&self, device_id: &str) -> bool {
        self.state.silent_by_choice.iter().any(|id| id == device_id)
    }

    pub fn set_silent_by_choice(&mut self, device_id: &str) {
        if !self.is_silent_by_choice(device_id) {
            self.state.silent_by_choice.insert(0, device_id.to_owned());
            self.state.silent_by_choice.truncate(MAX_REMEMBERED_PHONES);
            self.save();
        }
    }

    /// What this app was searched for, most recent first.
    pub fn searches(&self, app: &str) -> Vec<String> {
        self.state.searches.iter().filter(|(a, _)| a == app).map(|(_, text)| text.clone()).take(4).collect()
    }

    pub fn add_search(&mut self, app: &str, text: &str) {
        let entry = (app.to_owned(), text.to_owned());
        self.state.searches.retain(|e| *e != entry);
        self.state.searches.insert(0, entry);
        self.state.searches.truncate(MAX_SEARCHES);
        self.save();
    }

    /// Most recently used first.
    pub fn phones(&self) -> &[RememberedPhone] {
        &self.state.phones
    }

    pub fn token_for(&self, device_id: &str) -> Option<&str> {
        self.state.phones.iter().find(|p| p.device_id == device_id).map(|p| p.token.as_str())
    }

    /// The phone rotates the token on every connection, so this must reach disk before the next one.
    pub fn remember(&mut self, phone: RememberedPhone) {
        self.state.phones.retain(|p| p.device_id != phone.device_id);
        self.state.phones.insert(0, phone);
        self.state.phones.truncate(MAX_REMEMBERED_PHONES);
        self.save();
    }

    pub fn forget(&mut self, device_id: &str) {
        self.state.phones.retain(|p| p.device_id != device_id);
        self.state.silent_by_choice.retain(|id| id != device_id);
        self.save();
    }

    /// Cleanly drains any in-flight async flush worker and persists the latest in-memory state to disk
    /// (used on graceful SIGTERM shutdown so newly rotated EVUI session tokens are never lost or corrupted).
    pub async fn flush(&mut self) {
        self.async_tx.take();
        if let Some(worker) = self.async_worker.take() {
            let _ = worker.await;
        }
        let path = self.path.clone();
        let snapshot = self.state.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(e) = write_state_atomic(&path, &snapshot) {
                tracing::error!("cannot flush {}: {e}", path.display());
            }
        })
        .await;
    }

    fn save(&self) {
        if let Some(tx) = &self.async_tx {
            tx.send_replace(self.state.clone());
            return;
        }
        if let Err(e) = write_state_atomic(&self.path, &self.state) {
            tracing::error!("cannot save {}: {e}", self.path.display());
        }
    }
}

fn write_state_atomic(path: &Path, state: &StoredState) -> std::io::Result<()> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("receiver.json");
    let tmp = path.with_file_name(format!("{name}.tmp.{}.{seq}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(state)?)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn random_chars(len: usize, alphabet: &[u8]) -> String {
    // Rejection sampling keeps every character equally likely.
    let limit = 256 - 256 % alphabet.len();
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 32];
    while out.len() < len {
        getrandom::getrandom(&mut buf).expect("operating system randomness");
        for b in buf {
            if usize::from(b) < limit && out.len() < len {
                out.push(alphabet[usize::from(b) % alphabet.len()] as char);
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("evui-{tag}-{}", random_chars(12, b"abcdef0123456789")));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_and_paired_phones_survive_a_restart() {
        let dir = scratch_dir("store");
        let mut a = DeviceStore::open(&dir);
        let id = a.client_id().to_owned();
        // `LocalPairingRegistry.validClientId`: [A-Za-z0-9_-]{32,64}
        assert!((32..=64).contains(&id.len()));
        assert!(id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        let phone = |id: &str, token: &str| RememberedPhone {
            device_id: id.into(),
            name: "小米 17".into(),
            token: token.into(),
            last_connected_ms: 1,
        };
        a.remember(phone("p1", "old"));
        a.remember(phone("p2", "x"));
        a.remember(phone("p1", "new"));

        let mut b = DeviceStore::open(&dir);
        assert_eq!(b.client_id(), id);
        assert_eq!(b.hotspot(), a.hotspot());
        assert_eq!(b.token_for("p1"), Some("new"));
        assert_eq!(b.phones().iter().map(|p| p.device_id.as_str()).collect::<Vec<_>>(), ["p1", "p2"]);
        b.forget("p1");
        assert_eq!(DeviceStore::open(&dir).token_for("p1"), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("receiver.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn each_car_gets_its_own_identity_and_hotspot_password() {
        let (d1, d2) = (scratch_dir("a"), scratch_dir("b"));
        let (a, b) = (DeviceStore::open(&d1), DeviceStore::open(&d2));
        assert_ne!(a.client_id(), b.client_id());
        assert_ne!(a.hotspot().1, b.hotspot().1);
        std::fs::remove_dir_all(d1).unwrap();
        std::fs::remove_dir_all(d2).unwrap();
    }

    #[test]
    fn projection_mode_and_auto_hotspot_survive_a_restart() {
        let dir = scratch_dir("prefs");
        let mut a = DeviceStore::open(&dir);
        assert_eq!(a.projection_mode(), ProjectionMode::Auto);
        assert!(!a.auto_hotspot());
        assert!(ProjectionMode::Auto.allows_carplay());
        assert!(ProjectionMode::CarPlay.allows_carplay());
        assert!(!ProjectionMode::Evui.allows_carplay());
        assert!(!ProjectionMode::CarLife.allows_carplay());
        assert!(ProjectionMode::Evui.allows_phone(ProtocolKind::Evui));
        assert!(!ProjectionMode::Evui.allows_phone(ProtocolKind::CarLife));
        assert!(ProjectionMode::CarLife.allows_phone(ProtocolKind::CarLife));
        assert!(ProjectionMode::Auto.allows_android_auto());
        assert!(ProjectionMode::AndroidAuto.allows_android_auto());
        assert!(!ProjectionMode::CarPlay.allows_android_auto());
        assert_eq!(ProjectionMode::parse("android_auto"), Some(ProjectionMode::AndroidAuto));
        assert_eq!(ProjectionMode::parse("aa"), Some(ProjectionMode::AndroidAuto));
        assert_eq!(ProjectionMode::parse("carwith"), Some(ProjectionMode::CarLife));

        a.set_projection_mode(ProjectionMode::CarPlay);
        a.set_auto_hotspot(true);
        a.set_carplay_scale(CarPlayScale::Large);
        a.set_driving_layout(DrivingLayoutMode::SideCluster);
        a.set_ui_style(UiStyle::Tactile);
        assert!(!a.fixed_size());
        assert!(a.auto_restore());
        assert_eq!(a.restore_delay_secs(), 5);
        assert!(!a.debug_hud());
        a.set_fixed_size(true);
        a.set_auto_restore(false);
        a.set_restore_delay_secs(12);
        a.set_debug_hud(true);
        let b = DeviceStore::open(&dir);
        assert_eq!(b.projection_mode(), ProjectionMode::CarPlay);
        assert!(b.auto_hotspot());
        assert_eq!(b.carplay_scale(), CarPlayScale::Large);
        assert_eq!(b.driving_layout(), DrivingLayoutMode::SideCluster);
        assert_eq!(b.ui_style(), UiStyle::Tactile);
        assert!(b.fixed_size());
        assert!(!b.auto_restore());
        assert_eq!(b.restore_delay_secs(), 10);
        assert!(b.debug_hud());
        assert_eq!(UiStyle::default(), UiStyle::HyperOs);
        assert_eq!(UiStyle::parse("hyperos"), Some(UiStyle::HyperOs));
        assert_eq!(UiStyle::parse("studio"), Some(UiStyle::Studio));
        assert_eq!(UiStyle::parse("oem"), Some(UiStyle::Oem));
        assert!(!b.prefers_split());
        assert_eq!(DrivingLayoutMode::parse("side_cluster"), Some(DrivingLayoutMode::SideCluster));
        assert_eq!(DrivingLayoutMode::parse("full_width"), Some(DrivingLayoutMode::FullWidth));
        assert_eq!(DrivingLayoutMode::parse("right_split"), Some(DrivingLayoutMode::RightSplit));
        assert_eq!(CarPlayScale::Large.physical_mm(), (244, 132));
        assert_eq!(CarPlayScale::Standard.physical_mm(), (344, 186));
        assert_eq!(CarPlayScale::Compact.physical_mm(), (440, 238));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn async_flush_coalesces_burst_writes_without_blocking_caller() {
        let dir = scratch_dir("async-store");
        let mut a = DeviceStore::open(&dir);
        a.enable_async_flush();
        for y in 400..=720 {
            a.set_tab_y(y);
        }
        a.set_driving_layout(DrivingLayoutMode::SideCluster);
        for _ in 0..80 {
            let b = DeviceStore::open(&dir);
            if b.tab_y() == 720 && b.driving_layout() == DrivingLayoutMode::SideCluster {
                std::fs::remove_dir_all(dir).unwrap();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        panic!("async DeviceStore flush did not converge on disk");
    }
}
