//! Authoritative cabin safety & viewport layout policy for `evui.connect` running on `EvuiOS`.
//!
//! All raw Tesla telemetry (`com.tesla.Debug`, `libEvuiOsHubView.so`, `VizClient`) and media/Bluetooth D-Bus calls
//! are owned by `EvuiOS` and streamed over `/run/evuios/vehicle-feed.sock` (`evuios_feed.rs`).
//!
//! The projection is an ordinary window on top of the car's screen, so everything here fails towards hiding or
//! shrinking the window: no answer, a stale speed heartbeat, or an unknown gear never leaves it over the reversing
//! camera or native Tesla safety alerts.

use std::time::Duration;

use evui_media_bus::{HeadunitViewportLayout, VehicleGear, VehicleStateSnapshot, VehicleTelemetry};

/// Speed heartbeat fail-safe: if speed telemetry is missing/stale for > 1.2 s while driving
/// (`EvuiOS` emits a 450 ms driving heartbeat while `projection_active` is set),
/// full-width / side-cluster modes MUST yield back to `RightSplit` so the native Tesla cluster is exposed.
pub const SPEED_STALE_AFTER: Duration = Duration::from_millis(1200);

/// Tesla's numeric identifier for phone Bluetooth audio in `MediaSourceUtils`.
const PHONE_SOURCE: &str = "8";
/// Named Tesla native media sources from `MediaSourceUtils`.
const NAMED_SOURCES: [&str; 21] = [
    "TuneIn",
    "Stingray",
    "SiriusXM",
    "Tidal",
    "QQ Music",
    "QQ Music 2",
    "Ximalaya",
    "XimalayaWeb",
    "QQMusicWeb",
    "Spotify",
    "ApplePodcasts",
    "Audible",
    "AmazonMusic",
    "YouTubeMusic",
    "TuneInWeb",
    "SiriusXMWeb",
    "Caraoke",
    "NetEaseMusicWeb",
    "Yunting",
    "Kugou",
    "AppleMusic",
];

/// What the car's native media player currently selects as its audio source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Unknown,
    /// Phone Bluetooth audio (`GUI_mediaNowPlayingSource == "8"`).
    Phone,
    /// Radio, streaming music, or theater app.
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sound {
    pub source: Source,
    /// Phone reports active Bluetooth AVRCP playback (`GUI_bluetoothMediaPlaybackStatus == "Playing"`).
    pub phone_plays: bool,
    /// Native Tesla media playback (`MEDIA_playbackState == "Playing"`).
    pub native_playing: bool,
}

/// The car's Bluetooth A2DP link state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bluetooth {
    Unknown,
    Off,
    Connecting,
    /// Connected phone name (need not be the phone projecting on screen).
    On(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CarReading {
    pub gear: VehicleGear,
    /// Reversing or front-fascia camera that the projection window would cover anywhere.
    pub camera_showing: bool,
    /// Blind-spot camera positioned on the left half of the screen.
    pub camera_on_the_left: bool,
    /// Stalkless touch gear strip open at the left edge.
    pub gear_strip: bool,
    /// Active ADAS / FCW / Park Assist / ADDW / DDAW alert requiring the left cluster.
    pub warning: bool,
    /// Native Tesla popup / HVAC / Controls / Voice overlay that the projection must yield to.
    pub ui_popup: bool,
    /// True when an `EvuiOS` dropdown quick-control panel or web app window is open above us.
    pub os_overlay: bool,
    pub dark_mode: bool,
    pub right_hand_drive: bool,
    pub bluetooth: Bluetooth,
    pub sound: Sound,
    pub telemetry: VehicleTelemetry,
    /// True when vehicle speed telemetry has been confirmed within [`SPEED_STALE_AFTER`].
    pub speed_fresh: bool,
}

/// Decides where the projection window may be shown given the driver's `preferred` layout.
pub fn decide(reading: Option<&CarReading>, preferred: HeadunitViewportLayout) -> VehicleStateSnapshot {
    let gear = reading.map_or(VehicleGear::Unknown, |r| r.gear);
    let layout = match reading {
        Some(r) if !r.camera_showing && !r.ui_popup => match r.gear {
            VehicleGear::Park if !r.warning && !r.camera_on_the_left && !r.gear_strip => preferred,
            // While driving (or in Neutral), allow SideCluster / FullWidth ONLY when safety alerts, blind spot,
            // and gear strip are all clear AND live speed telemetry heartbeat is fresh.
            VehicleGear::Drive | VehicleGear::Neutral
                if !r.warning
                    && !r.camera_on_the_left
                    && !r.gear_strip
                    && r.speed_fresh
                    && preferred != HeadunitViewportLayout::RightSplit =>
            {
                preferred
            }
            VehicleGear::Park | VehicleGear::Neutral | VehicleGear::Drive => HeadunitViewportLayout::RightSplit,
            VehicleGear::Reverse | VehicleGear::Unknown => HeadunitViewportLayout::Hidden,
        },
        _ => HeadunitViewportLayout::Hidden,
    };
    VehicleStateSnapshot {
        gear,
        layout,
        dark_mode: reading.is_none_or(|r| r.dark_mode),
        driver_alert_active: reading.is_some_and(|r| r.warning),
        ..VehicleStateSnapshot::default()
    }
}

pub fn parse_gear(value: &str) -> VehicleGear {
    match value.trim() {
        "P" | "park" => VehicleGear::Park,
        "R" | "reverse" => VehicleGear::Reverse,
        "N" | "neutral" => VehicleGear::Neutral,
        "D" | "drive" => VehicleGear::Drive,
        _ => VehicleGear::Unknown,
    }
}

/// Without power on the drive rail (`drive_rail_on == Some(false)`), a parked Tesla waking up reports
/// no shift state (`None` / `"<invalid>"` / `"SNA"`). Only an explicit `Some(false)` counts as `Park`.
pub fn gear_for_cabin(gear: Option<&str>, drive_rail_on: Option<bool>) -> VehicleGear {
    match (gear.map(str::trim), drive_rail_on) {
        (None | Some("" | "<invalid>" | "SNA"), Some(false)) => VehicleGear::Park,
        (Some(g), _) => parse_gear(g),
        (None, _) => VehicleGear::Unknown,
    }
}

pub fn parse_source(raw: Option<&str>) -> Source {
    let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Source::Unknown;
    };
    match v {
        "phone" | PHONE_SOURCE => Source::Phone,
        "other" => Source::Other,
        "unknown" => Source::Unknown,
        _ if v.bytes().all(|b| b.is_ascii_digit()) || NAMED_SOURCES.contains(&v) => Source::Other,
        _ => Source::Unknown,
    }
}

pub fn parse_bluetooth(state: Option<&str>, name: Option<&str>) -> Bluetooth {
    match state.map(str::trim) {
        Some("off" | "Disconnected" | "BTDisconnected") => Bluetooth::Off,
        Some("connecting" | "Connecting" | "BTConnecting" | "AttemptingConnect" | "BTAttemptingConnect") => {
            Bluetooth::Connecting
        }
        Some("on" | "Connected" | "BTConnected") => {
            let clean = name.unwrap_or("").trim().trim_matches('"').to_owned();
            Bluetooth::On(clean)
        }
        _ => Bluetooth::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HeadunitViewportLayout::{FullWidth, Hidden, RightSplit, SideCluster};

    fn car(gear: &str) -> CarReading {
        CarReading {
            gear: parse_gear(gear),
            camera_showing: false,
            camera_on_the_left: false,
            gear_strip: false,
            warning: false,
            ui_popup: false,
            os_overlay: false,
            dark_mode: false,
            right_hand_drive: false,
            bluetooth: Bluetooth::Unknown,
            sound: Sound::default(),
            telemetry: VehicleTelemetry::default(),
            speed_fresh: false,
        }
    }

    #[test]
    fn driving_fullscreen_and_side_cluster_require_fresh_speed_and_yield_to_alerts() {
        let driving_fresh = CarReading {
            speed_fresh: true,
            telemetry: VehicleTelemetry {
                gear: VehicleGear::Drive,
                speed_mps: Some(23.9),
                ..VehicleTelemetry::default()
            },
            ..car("D")
        };
        let driving_stale = CarReading {
            speed_fresh: false,
            ..driving_fresh.clone()
        };

        assert_eq!(decide(Some(&driving_fresh), SideCluster).layout, SideCluster);
        assert_eq!(decide(Some(&driving_fresh), FullWidth).layout, FullWidth);
        assert_eq!(decide(Some(&driving_fresh), RightSplit).layout, RightSplit);

        assert_eq!(decide(Some(&driving_stale), SideCluster).layout, RightSplit);
        assert_eq!(decide(Some(&driving_stale), FullWidth).layout, RightSplit);

        assert_eq!(
            decide(Some(&CarReading { camera_on_the_left: true, ..driving_fresh.clone() }), SideCluster).layout,
            RightSplit
        );
        assert_eq!(
            decide(Some(&CarReading { warning: true, ..driving_fresh.clone() }), SideCluster).layout,
            RightSplit
        );
        assert_eq!(
            decide(Some(&CarReading { gear_strip: true, ..driving_fresh.clone() }), FullWidth).layout,
            RightSplit
        );
        assert_eq!(
            decide(Some(&CarReading { ui_popup: true, ..driving_fresh.clone() }), SideCluster).layout,
            Hidden
        );
        assert_eq!(
            decide(Some(&CarReading { gear: VehicleGear::Reverse, ..driving_fresh }), SideCluster).layout,
            Hidden
        );
    }

    #[test]
    fn the_window_gives_way() {
        for preferred in [FullWidth, RightSplit] {
            let layout = |r: Option<CarReading>| decide(r.as_ref(), preferred).layout;
            assert_eq!(layout(None), Hidden);
            for gear in ["R", "reverse", "SNA", "<invalid>", "", "p"] {
                assert_eq!(layout(Some(car(gear))), Hidden, "{gear}");
            }
            for gear in ["P", "park", "N", "neutral", "D", "drive"] {
                assert_eq!(layout(Some(CarReading { camera_showing: true, ..car(gear) })), Hidden);
                assert_eq!(layout(Some(CarReading { ui_popup: true, ..car(gear) })), Hidden);
            }
            assert_eq!(layout(Some(car("D"))), RightSplit);
            for gear in ["P", "D"] {
                assert_eq!(layout(Some(CarReading { camera_on_the_left: true, ..car(gear) })), RightSplit);
            }
            assert_eq!(layout(Some(CarReading { camera_on_the_left: true, ..car("R") })), Hidden);
            assert_eq!(layout(Some(CarReading { gear_strip: true, ..car("P") })), RightSplit);
            assert_eq!(layout(Some(CarReading { gear_strip: true, ..car("R") })), Hidden);
            assert_eq!(layout(Some(car("N"))), RightSplit);
            assert_eq!(layout(Some(CarReading { warning: true, ..car("P") })), RightSplit);
            assert_eq!(layout(Some(car("P"))), preferred);
        }
        assert!(!decide(None, FullWidth).parked_video_allowed());
    }

    #[test]
    fn a_car_without_power_for_the_motors_is_parked() {
        for gear in [None, Some("<invalid>"), Some("SNA"), Some("")] {
            assert_eq!(gear_for_cabin(gear, Some(false)), VehicleGear::Park);
            for unsure in [None, Some(true)] {
                assert_eq!(gear_for_cabin(gear, unsure), VehicleGear::Unknown, "{gear:?} {unsure:?}");
            }
        }
        assert_eq!(gear_for_cabin(Some("reverse"), Some(false)), VehicleGear::Reverse);
        assert_eq!(gear_for_cabin(Some("R"), Some(false)), VehicleGear::Reverse);
        assert_eq!(gear_for_cabin(Some("drive"), Some(true)), VehicleGear::Drive);
    }

    #[test]
    fn only_a_clear_answer_says_the_sound_is_not_in_the_car() {
        assert_eq!(parse_source(Some("phone")), Source::Phone);
        assert_eq!(parse_source(Some("8")), Source::Phone);
        for other in ["other", "0", "13", "QQMusicWeb", "Spotify"] {
            assert_eq!(parse_source(Some(other)), Source::Other, "{other}");
        }
        for unknown in [None, Some(""), Some("unknown"), Some("<invalid>"), Some("false"), Some("Bluetooth"), Some("-1"), Some("\"8\"")] {
            assert_eq!(parse_source(unknown), Source::Unknown, "{unknown:?}");
        }
        assert_eq!(parse_bluetooth(Some("off"), None), Bluetooth::Off);
        assert_eq!(parse_bluetooth(Some("Disconnected"), None), Bluetooth::Off);
        assert_eq!(parse_bluetooth(Some("BTDisconnected"), None), Bluetooth::Off);
        assert_eq!(parse_bluetooth(Some("connecting"), None), Bluetooth::Connecting);
        assert_eq!(parse_bluetooth(Some("BTAttemptingConnect"), None), Bluetooth::Connecting);
        assert_eq!(parse_bluetooth(Some("on"), Some("iPhone 17")), Bluetooth::On("iPhone 17".into()));
        assert_eq!(parse_bluetooth(Some("Connected"), Some("\"iPhone\"")), Bluetooth::On("iPhone".into()));
        for unknown in [None, Some(""), Some("unknown"), Some("<invalid>"), Some("false"), Some("0"), Some("disconnected")] {
            assert_eq!(parse_bluetooth(unknown, None), Bluetooth::Unknown, "{unknown:?}");
        }
    }
}
