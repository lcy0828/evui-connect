//! Gear, cameras and warnings, read from the car's own data values over the system bus.
//!
//! The projection is an ordinary window on top of the car's screen, so it has to make room by itself. Everything here
//! fails towards "hide the window": no answer, an old answer or an unknown gear must never leave it over the reversing
//! camera.

use std::time::Duration;

use evui_media_bus::{HeadunitViewportLayout, VehicleGear, VehicleStateSnapshot, VehicleTelemetry};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout};
use zbus::Connection;

use crate::evuios_feed::EvuiOsFeedState;

const SERVICE: &str = "com.tesla.Debug";
const PATH: &str = "/Debug";
/// Active safety & speed-heartbeat poll rate while projecting, visible on screen, or viewing the app page.
const FAST_POLL: Duration = Duration::from_millis(150);
/// Low-overhead standby poll rate when no session is active and the projection window is minimized/hidden.
const IDLE_POLL: Duration = Duration::from_millis(1500);
const ANSWER_TIMEOUT: Duration = Duration::from_millis(500);
/// Bridges single lost answers without flicker.
const TRUST_FOR: Duration = Duration::from_millis(1000);
const IDLE_TRUST_FOR: Duration = Duration::from_millis(3500);
/// Speed heartbeat fail-safe: if speed telemetry is missing/stale for > 1 s while driving,
/// full-width / side-cluster modes MUST yield back to `RightSplit` so the native Tesla cluster is exposed.
const SPEED_STALE_AFTER: Duration = Duration::from_secs(1);
/// Warnings and day mode may lag a little; asking for everything every time would keep the car's UI thread busy.
const SLOW_EVERY: u32 = 4;

const CAMERAS: [&str; 2] = ["GUI_backupCameraShowing", "GUI_frontFasciaCameraShowing"];
/// What the driver picks a gear on in a car without a stalk. It comes out at the left edge of the screen with the foot on
/// the brake, or when it is pulled out. The car's own view says here whether it can be seen.
const GEAR_STRIP: &str = "GUI_gearStripShowingRequest";
/// Whether the motors have power. They get it once the driver steps on the brake. Before that nobody reports a gear.
const DRIVE_POWER: &str = "VAPI_driveRailOn";
const BLIND_SPOT: &str = "GUI_blindspotCameraShowing";
/// Where the driver has put the blind spot picture, one entry per driving mode.
const BLIND_SPOT_POSITIONS: &str = "GUI_blindSpotCamPositions";
/// Fast safety warnings polled every 200 ms so FCW / ADDW / DDAW / Park Assist shrink to RightSplit immediately.
const WARNINGS: [&str; 5] = [
    "GUI_parkAssistActive",
    "PARK_AP_parkAssistActive",
    "GUI_showingAlertImageContextMessage",
    "GUI_autopilotNotificationTakeover",
    "GUI_centerDisplayTakeOverNow",
];
const LONG_COLLISION_WARNING: &str = "DAS_longCollisionWarning";
const ADDW_STATUS: &str = "APP_ADDWSystemStatus";
const DDAW_STATUS: &str = "APP_DDAWSystemStatus";
const ADDW_ENABLED: &str = "GUI_driverDistractionWarningEnabled";
const DDAW_ENABLED: &str = "GUI_driverDrowsinessWarningEnabled";
/// Native Tesla UI popups checked on every fast poll (200 ms) so the projection yields immediately.
const FAST_POPUPS: [&str; 5] = [
    "GUI_hvacPopupActive",
    "GUI_controlsDrawerVizVisible",
    "GUI_assistantViewOpen",
    "GUI_carAssistViewOpen",
    "GUI_voiceCommandViewOpen",
];
const VOICE_REC_STATE: &str = "GUI_voiceRecState";
/// Secondary Tesla popups checked on the slow poll (800 ms).
const SLOW_POPUPS: [&str; 5] = [
    "GUI_bugReportPopupShowing",
    "GUI_ponrPopupActive",
    "GUI_mirrorsPopupVisibility",
    "GUI_seatsPopupVisibility",
    "GUI_ambientColorizerPopupOpen",
];

/// The car's own number for "sound from a phone over Bluetooth", from `MediaSourceUtils`. Its own card that offers to
/// switch to the phone compares with it.
const PHONE_SOURCE: &str = "8";
/// The sources that have a name instead of a number, from the same table.
const NAMED_SOURCES: [&str; 21] = [
    "TuneIn", "Stingray", "SiriusXM", "Tidal", "QQ Music", "QQ Music 2", "Ximalaya", "XimalayaWeb", "QQMusicWeb", "Spotify",
    "ApplePodcasts", "Audible", "AmazonMusic", "YouTubeMusic", "TuneInWeb", "SiriusXMWeb", "Caraoke", "NetEaseMusicWeb",
    "Yunting", "Kugou", "AppleMusic",
];
const SCREEN: &str = "com.tesla.CenterDisplayDbus";
const SCREEN_PATH: &str = "/CenterDisplayDbus";

/// What the car plays, in the car's own words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Unknown,
    /// Whatever the phone plays is heard.
    Phone,
    /// Radio, a streaming service, a film.
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sound {
    pub source: Source,
    /// The phone says over Bluetooth that it is playing something. Spoken directions do not count as that.
    pub phone_plays: bool,
    /// Native Tesla media playback (`MEDIA_playbackState` == Playing) so cabin media can avoid double audio.
    pub native_playing: bool,
}

/// The car's Bluetooth link that carries a phone's sound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bluetooth {
    Unknown,
    Off,
    Connecting,
    /// With the name of the phone, which need not be the one on the screen.
    On(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CarReading {
    pub gear: VehicleGear,
    /// A picture the window would cover, wherever the window is.
    pub camera_showing: bool,
    /// The blind spot picture, in the part of the screen the split view leaves free.
    pub camera_on_the_left: bool,
    /// The strip to pick a gear on, at the left edge.
    pub gear_strip: bool,
    /// Something on the left of the screen the driver has to see.
    pub warning: bool,
    /// Native Tesla popup / HVAC / Controls / Voice overlay that the projection must yield to.
    pub ui_popup: bool,
    pub dark_mode: bool,
    pub right_hand_drive: bool,
    pub bluetooth: Bluetooth,
    pub sound: Sound,
    pub telemetry: VehicleTelemetry,
    /// True when vehicle speed telemetry has been confirmed within [`SPEED_STALE_AFTER`] (or car is in Park).
    /// Required for driving full-width / side-cluster modes so a stale speedometer never covers the native cluster.
    pub speed_fresh: bool,
}

/// Where the window may be. `preferred` is the driver's choice from the settings page or cluster controls.
pub fn decide(reading: Option<&CarReading>, preferred: HeadunitViewportLayout) -> VehicleStateSnapshot {
    let gear = reading.map_or(VehicleGear::Unknown, |r| r.gear);
    let layout = match reading {
        Some(r) if !r.camera_showing && !r.ui_popup => match r.gear {
            VehicleGear::Park if !r.warning && !r.camera_on_the_left && !r.gear_strip => preferred,
            // While driving (or in Neutral), allow SideCluster / FullWidth ONLY when safety alerts, blind spot,
            // and gear strip are all clear AND live speed telemetry heartbeat is fresh (< 1 s).
            VehicleGear::Drive | VehicleGear::Neutral
                if !r.warning
                    && !r.camera_on_the_left
                    && !r.gear_strip
                    && r.speed_fresh
                    && preferred != HeadunitViewportLayout::RightSplit =>
            {
                preferred
            }
            // The left part shows speed and surroundings, and is where a gear is picked.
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

/// Runs for the life of the daemon. `None` means the gear is not known right now.
///
/// Automatically scales between [`FAST_POLL`] (`150 ms` full safety + speed heartbeat while `active_poll` is `true`)
/// and [`IDLE_POLL`] (`1500 ms` minimal gear/theme check while idle in the background, cutting D-Bus RPC load by >95%).
/// Wakes in `0 ms` for an immediate full poll whenever `active_poll` transitions from `false` to `true`.
pub async fn watch_car(
    out: watch::Sender<Option<CarReading>>,
    mut feed: watch::Receiver<EvuiOsFeedState>,
    mut active_poll: watch::Receiver<bool>,
) {
    let mut bus = None;
    let mut slow = Slow {
        hands_on_warning: false,
        addw_enabled: true,
        ddaw_enabled: true,
        slow_popup: false,
        dark_mode: true,
        right_hand_drive: false,
        blind_spot_on_the_left: false,
        bluetooth: Bluetooth::Unknown,
        sound: Sound::default(),
        telemetry: VehicleTelemetry::default(),
    };
    let mut round = 0u32;
    let mut answered = Instant::now();
    let mut last_dbus_speed_at: Option<Instant> = None;
    let mut last_feed_speed_at: Option<Instant> = None;
    let mut reported = false;
    let mut last_dbus_reading: Option<CarReading> = None;
    let mut next_due = Instant::now();
    let fresh_within = |ts: Option<Instant>| ts.is_some_and(|t| t.elapsed() < SPEED_STALE_AFTER);
    loop {
        let mut fast = *active_poll.borrow_and_update();
        let feed_woke = tokio::select! {
            () = tokio::time::sleep_until(next_due) => false,
            Ok(()) = active_poll.changed() => {
                fast = *active_poll.borrow_and_update();
                if fast {
                    // Wake immediately into a full slow + fast D-Bus poll when entering active projection/UI.
                    round = 0;
                    false
                } else {
                    next_due = Instant::now() + IDLE_POLL;
                    continue;
                }
            }
            Ok(()) = feed.changed() => true,
        };
        let feed_state = *feed.borrow_and_update();
        if feed_woke {
            if feed_state.speed_kph.is_some() {
                last_feed_speed_at = Some(Instant::now());
            } else if !feed_state.connected {
                last_feed_speed_at = None;
            }
            if let Some(mut r) = last_dbus_reading.clone() {
                r.ui_popup = r.ui_popup || feed_state.ui_popup.unwrap_or(false);
                r.warning = r.warning || feed_state.driver_alert.unwrap_or(false);
                r.telemetry.gps = feed_state.gps;
                if let Some(kph) = feed_state.speed_kph.filter(|_| fresh_within(last_feed_speed_at)) {
                    r.telemetry.speed_mps = Some(f32::from(kph) / 3.6);
                }
                let has_fresh_speed = fresh_within(last_dbus_speed_at) || fresh_within(last_feed_speed_at);
                r.speed_fresh = r.gear == VehicleGear::Park || (r.telemetry.speed_mps.is_some() && has_fresh_speed);
                out.send_if_modified(|v| {
                    let new = v.as_ref() != Some(&r);
                    *v = Some(r);
                    new
                });
            }
            continue;
        }
        next_due = Instant::now() + if fast { FAST_POLL } else { IDLE_POLL };
        let asked = Instant::now();
        let reading = timeout(ANSWER_TIMEOUT, async {
            if bus.is_none() {
                bus = Some(zbus::Connection::system().await?);
            }
            let bus = bus.as_ref().expect("connected above");
            if fast {
                if round % SLOW_EVERY == 0 {
                    slow = slow_values(bus).await?;
                }
                fast_values(bus, &slow).await
            } else {
                idle_values(bus, &mut slow).await
            }
        })
        .await;
        match reading {
            Ok(Ok(dbus_r)) => {
                answered = asked;
                round = round.wrapping_add(1);
                if std::mem::take(&mut reported) {
                    tracing::info!("the car answers again");
                }
                if dbus_r.telemetry.speed_mps.is_some() {
                    last_dbus_speed_at = Some(Instant::now());
                } else if !fast {
                    last_dbus_speed_at = None;
                }
                last_dbus_reading = Some(dbus_r.clone());
                let mut r = dbus_r;
                r.ui_popup = r.ui_popup || feed_state.ui_popup.unwrap_or(false);
                r.warning = r.warning || feed_state.driver_alert.unwrap_or(false);
                r.telemetry.gps = feed_state.gps;
                // Only borrow EvuiOS feed speed when the feed itself pushed a fresh sample within 1 s.
                if r.telemetry.speed_mps.is_none()
                    && fresh_within(last_feed_speed_at)
                    && let Some(kph) = feed_state.speed_kph
                {
                    r.telemetry.speed_mps = Some(f32::from(kph) / 3.6);
                }
                let has_fresh_speed = fresh_within(last_dbus_speed_at) || fresh_within(last_feed_speed_at);
                r.speed_fresh = r.gear == VehicleGear::Park || (r.telemetry.speed_mps.is_some() && has_fresh_speed);
                out.send_if_modified(|v| {
                    let new = v.as_ref() != Some(&r);
                    *v = Some(r);
                    new
                });
            }
            failed => {
                // Ask for everything again, on a new connection in case the bus itself was the problem.
                round = 0;
                bus = None;
                let trust_for = if fast { TRUST_FOR } else { IDLE_TRUST_FOR };
                if answered.elapsed() >= trust_for {
                    last_dbus_reading = None;
                    last_dbus_speed_at = None;
                    if !std::mem::replace(&mut reported, true) {
                        let why = failed.map_or_else(|_| "timed out".to_owned(), |r| r.map_or_else(|e| e.to_string(), |_| String::new()));
                        tracing::warn!("the car's gear cannot be read ({why}); the window stays hidden");
                    }
                    out.send_if_modified(|v| v.take().is_some());
                } else if !fresh_within(last_dbus_speed_at)
                    && !fresh_within(last_feed_speed_at)
                    && let Some(mut r) = last_dbus_reading.clone()
                {
                    r.speed_fresh = r.gear == VehicleGear::Park;
                    out.send_if_modified(|v| {
                        let new = v.as_ref() != Some(&r);
                        *v = Some(r);
                        new
                    });
                }
            }
        }
    }
}

struct Slow {
    hands_on_warning: bool,
    addw_enabled: bool,
    ddaw_enabled: bool,
    slow_popup: bool,
    dark_mode: bool,
    right_hand_drive: bool,
    blind_spot_on_the_left: bool,
    bluetooth: Bluetooth,
    sound: Sound,
    telemetry: VehicleTelemetry,
}

async fn optional_f32(bus: &Connection, name: &str) -> Option<f32> {
    read(bus, name).await.ok()?.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

async fn optional_bool(bus: &Connection, name: &str) -> Option<bool> {
    let raw = read(bus, name).await.ok()?;
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
        Some(false)
    } else {
        None
    }
}

async fn slow_values(bus: &Connection) -> zbus::Result<Slow> {
    // Not every software version has to know this one, so a failure only means "unknown".
    let positions = async { read(bus, BLIND_SPOT_POSITIONS).await.unwrap_or_default() };
    let hands_on = async {
        let state = read(bus, "DAS_autopilotHandsOnState").await.ok().and_then(|v| v.trim().parse::<i32>().ok());
        matches!(state, Some(3..=7 | 9..=10))
    };
    let addw_en_fut = async { optional_bool(bus, ADDW_ENABLED).await != Some(false) };
    let ddaw_en_fut = async { optional_bool(bus, DDAW_ENABLED).await != Some(false) };
    let dark_mode_fut = async {
        if let Some(day) = optional_bool(bus, "GUI_dayMode").await {
            !day
        } else if let Some(night) = optional_bool(bus, "VAPI_isNighttime").await {
            night
        } else {
            true
        }
    };
    let rhd_fut = async { optional_bool(bus, "VAPI_rightHandDrive").await.unwrap_or(false) };
    let slow_popups_fut = async {
        let [p0, p1, p2, p3, p4] = SLOW_POPUPS.map(|name| optional_bool(bus, name));
        let (p0, p1, p2, p3, p4) = tokio::join!(p0, p1, p2, p3, p4);
        p0 == Some(true) || p1 == Some(true) || p2 == Some(true) || p3 == Some(true) || p4 == Some(true)
    };
    let telemetry_fut = async {
        let (
            soc,
            rated_mi,
            charging,
            full_kwh,
            buf_kwh,
            cur_kwh,
            out_c,
            in_c,
            in_valid,
            ap_das,
            ap_vapi,
            cruise_gui,
            cruise_vapi,
            limit_gui,
            limit_das,
            pwr_hv,
            pwr_vapi,
            dist_units,
        ) = tokio::join!(
            optional_f32(bus, "VAPI_usableBatteryLevel"),
            optional_f32(bus, "VAPI_ratedRange"),
            optional_bool(bus, "VAPI_isCharging"),
            optional_f32(bus, "VAPI_fullPackEnergykWh"),
            optional_f32(bus, "VAPI_energyBufferkWh"),
            optional_f32(bus, "VAPI_currentEnergykWh"),
            optional_f32(bus, "HVAC_outsideTemp"),
            optional_f32(bus, "HVAC_insideTemp"),
            optional_bool(bus, "HVAC_insideTempValid"),
            read(bus, "DAS_autopilotState"),
            read(bus, "VAPI_autopilotState"),
            optional_f32(bus, "GUI_cruiseSetSpeed"),
            optional_f32(bus, "VAPI_cruiseSetSpeed"),
            optional_f32(bus, "GUI_speedLimit"),
            optional_f32(bus, "DAS_speedLimit"),
            optional_f32(bus, "VAPI_hvBatteryPower"),
            optional_f32(bus, "VAPI_power"),
            read(bus, "GUI_distanceUnits"),
        );
        let speed_unit_mph = dist_units
            .ok()
            .is_some_and(|u| u.trim().eq_ignore_ascii_case("Miles") || u.trim().eq_ignore_ascii_case("MPH"));
        let autopilot_active = ap_das
            .ok()
            .is_some_and(|v| is_autopilot_active(&v))
            || ap_vapi.ok().is_some_and(|v| is_autopilot_active(&v));
        let cruise_set_kph = resolve_speed_kph(cruise_gui, cruise_vapi, speed_unit_mph, 1.0, 260.0);
        let speed_limit_kph = resolve_speed_kph(limit_gui, limit_das, speed_unit_mph, 5.0, 250.0);
        let power_kw = pwr_hv
            .or(pwr_vapi)
            .filter(|&v| (-200.0..=600.0).contains(&v))
            .map(|v| v.round() as i16);
        let (energy_wh, capacity_wh) = match (full_kwh, buf_kwh) {
            (Some(full), Some(buf)) if buf >= 0.0 && buf < full && full <= 300.0 => {
                let cap = Some((full - buf) * 1000.0);
                let energy = cur_kwh
                    .filter(|&cur| cur >= 0.0 && cur <= full)
                    .map(|cur| (cur - buf).max(0.0) * 1000.0);
                (energy, cap)
            }
            _ => (None, None),
        };
        VehicleTelemetry {
            gear: VehicleGear::Unknown,
            speed_mps: None,
            soc_percent: soc.filter(|&s| (0.0..=100.0).contains(&s)),
            rated_range_km: rated_mi.filter(|&m| m >= 0.0).map(|m| m * 1.609344),
            energy_wh,
            capacity_wh,
            charging,
            outside_c: out_c,
            inside_c: if in_valid == Some(true) { in_c } else { None },
            gps: None,
            left_turn_signal: false,
            right_turn_signal: false,
            autopilot_active,
            cruise_set_kph,
            speed_limit_kph,
            power_kw,
            speed_unit_mph,
        }
    };
    let sound = async {
        let (bluetooth, sound) = tokio::join!(bluetooth(bus), sound(bus));
        (bluetooth, sound)
    };
    let (hands, addw_enabled, ddaw_enabled, slow_popup, dark_mode, right_hand_drive, positions, telemetry, (bluetooth, sound)) =
        tokio::join!(hands_on, addw_en_fut, ddaw_en_fut, slow_popups_fut, dark_mode_fut, rhd_fut, positions, telemetry_fut, sound);
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("blind spot picture position: {positions:?}"));
    Ok(Slow {
        hands_on_warning: hands,
        addw_enabled,
        ddaw_enabled,
        slow_popup,
        dark_mode,
        right_hand_drive,
        blind_spot_on_the_left: on_the_left(&positions),
        bluetooth,
        sound,
        telemetry,
    })
}

/// Only a nicety: no answer here must not take the gear with it.
async fn bluetooth(bus: &Connection) -> Bluetooth {
    let state = read(bus, "BLUETOOTH_A2DPState").await.unwrap_or_default();
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("bluetooth sound: {state:?}"));
    match parse_bluetooth(&state) {
        Bluetooth::On(_) => Bluetooth::On(match read(bus, "BLUETOOTH_A2DPSourceName").await {
            Ok(name) if name != "<invalid>" => name,
            _ => String::new(),
        }),
        other => other,
    }
}

/// `BTServiceConnectionState`, whose names the car also takes with a "BT" in front.
fn parse_bluetooth(state: &str) -> Bluetooth {
    match state.strip_prefix("BT").unwrap_or(state) {
        "Disconnected" => Bluetooth::Off,
        "AttemptingConnect" => Bluetooth::Connecting,
        "Connected" => Bluetooth::On(String::new()),
        _ => Bluetooth::Unknown,
    }
}

/// Like `bluetooth`, only a nicety.
async fn sound(bus: &Connection) -> Sound {
    let (source, player, media_state) = tokio::join!(
        read(bus, "GUI_mediaNowPlayingSource"),
        read(bus, "PARROT_playerState"),
        read(bus, "MEDIA_playbackState"),
    );
    let source = source.unwrap_or_default();
    let player = player.unwrap_or_default();
    let media_state = media_state.unwrap_or_default();
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| {
        tracing::info!("the car plays source {source:?}, native state {media_state:?}, phone player {player:?}")
    });
    Sound {
        source: parse_source(&source),
        phone_plays: player == "Play" || player == "2",
        native_playing: is_native_media_playing(&media_state),
    }
}

fn is_native_media_playing(raw: &str) -> bool {
    let t = raw.trim();
    t.eq_ignore_ascii_case("Playing") || t.eq_ignore_ascii_case("Play") || t == "2"
}

/// Safely pause Tesla's native media player ONLY when `MEDIA_playbackState` positively reports playing
/// on a non-Bluetooth source (`Source::Other`). Never invokes a toggle method that could accidentally unpause.
pub async fn pause_native_media(mut requests: mpsc::UnboundedReceiver<()>) {
    while requests.recv().await.is_some() {
        let _ = timeout(Duration::from_secs(2), async {
            let Ok(bus) = Connection::system().await else { return };
            let src = read(&bus, "GUI_mediaNowPlayingSource").await.unwrap_or_default();
            let state = read(&bus, "MEDIA_playbackState").await.unwrap_or_default();
            if parse_source(&src) != Source::Other || !is_native_media_playing(&state) {
                return;
            }
            // Try explicit non-toggling `Pause` methods only.
            let candidates: [(&str, &str, &str, &str); 2] = [
                ("com.tesla.Media", "/Media", "com.tesla.Media", "Pause"),
                ("org.mpris.MediaPlayer2.tesla", "/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player", "Pause"),
            ];
            for (dest, path, iface, method) in candidates {
                if bus.call_method(Some(dest), path, Some(iface), method, &()).await.is_ok() {
                    tracing::info!(dest, method, "paused Tesla native media before cabin projection playback");
                    return;
                }
            }
            tracing::debug!(source = %src, "native Tesla media is playing alongside cabin media; no non-toggling D-Bus Pause endpoint responded");
        })
        .await;
    }
}

/// Most are numbers, the newer ones names. A value that is not known is not trusted to be another source.
fn parse_source(source: &str) -> Source {
    match source {
        PHONE_SOURCE => Source::Phone,
        s if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => Source::Other,
        s if NAMED_SOURCES.contains(&s) => Source::Other,
        _ => Source::Unknown,
    }
}

/// Makes the car play what the phone plays, once per request. The car's media view does the same when Bluetooth is
/// picked there, and starts playing. Whether it worked shows in `Sound::source`.
pub async fn switch_to_phone(mut requests: mpsc::UnboundedReceiver<()>) {
    while requests.recv().await.is_some() {
        let asked = timeout(Duration::from_secs(2), async {
            let bus = Connection::system().await?;
            bus.call_method(Some(SCREEN), SCREEN_PATH, Some(SCREEN), "handleBrowseMediaSourceChanged", &PHONE_SOURCE).await
        });
        match asked.await {
            Ok(Ok(_)) => tracing::info!("asked the car to play the phone"),
            Ok(Err(e)) => tracing::warn!("the car would not play the phone: {e}"),
            Err(_) => tracing::warn!("the car would not play the phone: timed out"),
        }
    }
}

/// Minimal standby poll (~4 D-Bus calls/sec at `1500 ms` intervals) used while no phone is connected and the
/// projection window is minimized/hidden.
async fn idle_values(bus: &Connection, slow: &mut Slow) -> zbus::Result<CarReading> {
    let [a, b] = CAMERAS.map(|name| flag(bus, name));
    let power = async { Ok(read(bus, DRIVE_POWER).await.unwrap_or_default()) };
    let dark_fut = async {
        let dark = if let Some(day) = optional_bool(bus, "GUI_dayMode").await {
            !day
        } else {
            slow.dark_mode
        };
        Ok::<bool, zbus::Error>(dark)
    };
    let (gear, power, a, b, blind_spot, dark_mode) =
        tokio::try_join!(read(bus, "VAPI_shiftState"), power, a, b, flag(bus, BLIND_SPOT), dark_fut)?;
    slow.dark_mode = dark_mode;
    let resolved_gear = gear_with(&gear, &power);
    let mut telemetry = slow.telemetry;
    telemetry.gear = resolved_gear;
    telemetry.speed_mps = None;
    Ok(CarReading {
        gear: resolved_gear,
        camera_showing: a || b || (blind_spot && !slow.blind_spot_on_the_left),
        camera_on_the_left: blind_spot && slow.blind_spot_on_the_left,
        gear_strip: false,
        warning: false,
        ui_popup: false,
        dark_mode,
        right_hand_drive: slow.right_hand_drive,
        bluetooth: slow.bluetooth.clone(),
        sound: slow.sound,
        telemetry,
        speed_fresh: resolved_gear == VehicleGear::Park,
    })
}

async fn fast_values(bus: &Connection, slow: &Slow) -> zbus::Result<CarReading> {
    let [a, b] = CAMERAS.map(|name| flag(bus, name));
    // A car with a stalk need not know it, and that must not take the gear with it.
    let strip = async { Ok(read(bus, GEAR_STRIP).await.unwrap_or_default()) };
    // No answer is not a "no".
    let power = async { Ok(read(bus, DRIVE_POWER).await.unwrap_or_default()) };
    let speed = async {
        Ok(optional_f32(bus, "VAPI_vehicleSpeed")
            .await
            .filter(|&mph| (0.0..=250.0).contains(&mph))
            .map(|mph| mph * 0.44704))
    };
    let fast_popups = async {
        let [p0, p1, p2, p3, p4] = FAST_POPUPS.map(|name| optional_bool(bus, name));
        let vr = read(bus, VOICE_REC_STATE);
        let (p0, p1, p2, p3, p4, vr) = tokio::join!(p0, p1, p2, p3, p4, vr);
        let voice_active = vr
            .ok()
            .is_some_and(|v| !matches!(v.trim(), "" | "Inactive" | "None" | "0" | "<invalid>" | "@invalid"));
        Ok(p0 == Some(true)
            || p1 == Some(true)
            || p2 == Some(true)
            || p3 == Some(true)
            || p4 == Some(true)
            || voice_active)
    };
    let fast_warnings = async {
        let [w0, w1, w2, w3, w4] = WARNINGS.map(|name| optional_bool(bus, name));
        let fcw = read(bus, LONG_COLLISION_WARNING);
        let addw = read(bus, ADDW_STATUS);
        let ddaw = read(bus, DDAW_STATUS);
        let (w0, w1, w2, w3, w4, fcw, addw, ddaw) = tokio::join!(w0, w1, w2, w3, w4, fcw, addw, ddaw);
        let fcw_on = fcw.ok().is_some_and(|v| is_collision_warning_active(&v));
        let addw_on = addw.ok().is_some_and(|v| is_addw_active(&v, slow.addw_enabled));
        let ddaw_on = ddaw.ok().is_some_and(|v| is_ddaw_active(&v, slow.ddaw_enabled));
        Ok(w0 == Some(true)
            || w1 == Some(true)
            || w2 == Some(true)
            || w3 == Some(true)
            || w4 == Some(true)
            || fcw_on
            || addw_on
            || ddaw_on)
    };
    let turn_signals = async {
        let (l_gui, r_gui, l_vapi, r_vapi) = tokio::join!(
            optional_bool(bus, "GUI_leftTurnSignal"),
            optional_bool(bus, "GUI_rightTurnSignal"),
            optional_bool(bus, "VAPI_turnSignalLeft"),
            optional_bool(bus, "VAPI_turnSignalRight"),
        );
        Ok((
            l_gui == Some(true) || l_vapi == Some(true),
            r_gui == Some(true) || r_vapi == Some(true),
        ))
    };
    let (gear, power, a, b, blind_spot, strip, speed_mps, fast_popup, fast_warning, (left_turn, right_turn)) =
        tokio::try_join!(read(bus, "VAPI_shiftState"), power, a, b, flag(bus, BLIND_SPOT), strip, speed, fast_popups, fast_warnings, turn_signals)?;
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("gear strip: {strip:?}"));
    let resolved_gear = gear_with(&gear, &power);
    let mut telemetry = slow.telemetry;
    telemetry.gear = resolved_gear;
    telemetry.speed_mps = speed_mps;
    telemetry.left_turn_signal = left_turn;
    telemetry.right_turn_signal = right_turn;
    Ok(CarReading {
        gear: resolved_gear,
        camera_showing: a || b || (blind_spot && !slow.blind_spot_on_the_left),
        camera_on_the_left: blind_spot && slow.blind_spot_on_the_left,
        gear_strip: is_true(&strip),
        warning: slow.hands_on_warning || fast_warning,
        ui_popup: fast_popup || slow.slow_popup,
        dark_mode: slow.dark_mode,
        right_hand_drive: slow.right_hand_drive,
        bluetooth: slow.bluetooth.clone(),
        sound: slow.sound,
        telemetry,
        speed_fresh: resolved_gear == VehicleGear::Park || speed_mps.is_some(),
    })
}

/// 0 and 1 are the bottom and top of the left part; 2 is above the map, where the split view is. Whatever cannot be read
/// as a plain list of those two counts as "in the way".
fn on_the_left(positions: &str) -> bool {
    if positions.contains(|c: char| !c.is_ascii_digit() && !matches!(c, ',' | ';' | ' ' | '[' | ']' | '(' | ')' | '"')) {
        return false;
    }
    let mut numbers = positions.split(|c: char| !c.is_ascii_digit()).filter(|n| !n.is_empty()).peekable();
    numbers.peek().is_some() && numbers.all(|n| n == "0" || n == "1")
}

/// The call behind the car's own `lv` command.
async fn read(bus: &Connection, name: &str) -> zbus::Result<String> {
    let reply = bus.call_method(Some(SERVICE), PATH, Some(SERVICE), "get_data_value", &name).await?;
    let (found, value): (bool, String) = reply.body().deserialize()?;
    if found { Ok(value) } else { Err(zbus::Error::Failure(format!("{name} does not exist"))) }
}

async fn flag(bus: &Connection, name: &str) -> zbus::Result<bool> {
    Ok(is_true(&read(bus, name).await?))
}

/// `DAS_longCollisionWarning`: 1..=12 are active collision warning levels; 0 (None), 15 (SNA), `<invalid>` are idle.
fn is_collision_warning_active(raw: &str) -> bool {
    let t = raw.trim();
    if let Ok(code) = t.parse::<i32>() {
        return (1..=12).contains(&code);
    }
    !matches!(t, "" | "None" | "NONE" | "SNA" | "<invalid>" | "@invalid" | "false" | "Off" | "Inactive")
}

/// `APP_ADDWSystemStatus`: 2 = distraction warning active (suppressed only when user explicitly disabled it).
fn is_addw_active(raw: &str, enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    let t = raw.trim();
    t.parse::<i32>().ok() == Some(2) || t.eq_ignore_ascii_case("Warning") || t.eq_ignore_ascii_case("Active")
}

/// `APP_DDAWSystemStatus`: 1 = drowsiness warning active (suppressed only when user explicitly disabled it).
fn is_ddaw_active(raw: &str, enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    let t = raw.trim();
    t.parse::<i32>().ok() == Some(1) || t.eq_ignore_ascii_case("Warning") || t.eq_ignore_ascii_case("Active")
}

/// Convert a GUI display-unit speed or internal imperial (`VAPI_*` / `DAS_*`, always mph) fallback to km/h.
fn resolve_speed_kph(gui: Option<f32>, vapi_mph: Option<f32>, speed_unit_mph: bool, min_val: f32, max_kph: f32) -> Option<u16> {
    if let Some(v) = gui.filter(|&v| v.is_finite() && v >= min_val && v <= max_kph) {
        let kph = if speed_unit_mph { v * 1.609344 } else { v };
        if kph <= max_kph {
            return Some(kph.round() as u16);
        }
    }
    vapi_mph
        .filter(|&v| v.is_finite() && v >= min_val && v * 1.609344 <= max_kph)
        .map(|v| (v * 1.609344).round() as u16)
}

/// `DAS_autopilotState` / `VAPI_autopilotState`: active when Autosteer / TACC / FSD is engaged.
fn is_autopilot_active(raw: &str) -> bool {
    let t = raw.trim();
    if let Ok(code) = t.parse::<i32>() {
        return matches!(code, 2..=6);
    }
    let lower = t.to_ascii_lowercase();
    lower.contains("active") || lower.contains("autosteer") || lower.contains("tacc") || lower.contains("engaged")
}

/// "<invalid>" counts as false: some of these are only set once the feature was used.
fn is_true(value: &str) -> bool {
    value.eq_ignore_ascii_case("true") || value == "1"
}

fn parse_gear(value: &str) -> VehicleGear {
    match value {
        "P" => VehicleGear::Park,
        "R" => VehicleGear::Reverse,
        "N" => VehicleGear::Neutral,
        "D" => VehicleGear::Drive,
        // Includes "SNA" and "<invalid>" while the motors have no power.
        _ => VehicleGear::Unknown,
    }
}

/// Without power for the motors the car cannot be in reverse, however long it has been standing there with the screen
/// on. Only a clear "no" counts, and only where no gear is reported at all.
fn gear_with(gear: &str, drive_power: &str) -> VehicleGear {
    match (gear, drive_power) {
        ("<invalid>" | "SNA", "false") => VehicleGear::Park,
        _ => parse_gear(gear),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HeadunitViewportLayout::{FullWidth, Hidden, RightSplit};

    fn car(gear: &str) -> CarReading {
        CarReading {
            gear: parse_gear(gear),
            camera_showing: false,
            camera_on_the_left: false,
            gear_strip: false,
            warning: false,
            ui_popup: false,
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
        use HeadunitViewportLayout::{FullWidth, Hidden, RightSplit, SideCluster};
        let driving_fresh = CarReading {
            speed_fresh: true,
            telemetry: VehicleTelemetry { gear: VehicleGear::Drive, speed_mps: Some(23.9), ..VehicleTelemetry::default() },
            ..car("D")
        };
        let driving_stale = CarReading { speed_fresh: false, ..driving_fresh.clone() };

        // With fresh speed heartbeat (< 1s), both SideCluster and FullWidth are allowed in Drive.
        assert_eq!(decide(Some(&driving_fresh), SideCluster).layout, SideCluster);
        assert_eq!(decide(Some(&driving_fresh), FullWidth).layout, FullWidth);
        assert_eq!(decide(Some(&driving_fresh), RightSplit).layout, RightSplit);

        // Speed heartbeat timeout (> 1s) immediately falls back to RightSplit so native speedometer is exposed.
        assert_eq!(decide(Some(&driving_stale), SideCluster).layout, RightSplit);
        assert_eq!(decide(Some(&driving_stale), FullWidth).layout, RightSplit);

        // Blind spot, ADAS warning, gear strip, popup, and Reverse unconditionally yield even with fresh speed.
        assert_eq!(decide(Some(&CarReading { camera_on_the_left: true, ..driving_fresh.clone() }), SideCluster).layout, RightSplit);
        assert_eq!(decide(Some(&CarReading { warning: true, ..driving_fresh.clone() }), SideCluster).layout, RightSplit);
        assert_eq!(decide(Some(&CarReading { gear_strip: true, ..driving_fresh.clone() }), FullWidth).layout, RightSplit);
        assert_eq!(decide(Some(&CarReading { ui_popup: true, ..driving_fresh.clone() }), SideCluster).layout, Hidden);
        assert_eq!(decide(Some(&CarReading { gear: VehicleGear::Reverse, ..driving_fresh }), SideCluster).layout, Hidden);

        // Autopilot parser checks
        assert!(is_autopilot_active("ACTIVE_NOMINAL"));
        assert!(is_autopilot_active("Autosteer"));
        assert!(is_autopilot_active("3"));
        assert!(!is_autopilot_active("0"));
        assert!(!is_autopilot_active("DISABLED"));
        assert!(!is_autopilot_active("<invalid>"));

        // GUI (display-unit) vs VAPI (always mph) conversion
        assert_eq!(resolve_speed_kph(Some(90.0), Some(56.0), false, 1.0, 260.0), Some(90));
        assert_eq!(resolve_speed_kph(None, Some(56.0), false, 1.0, 260.0), Some(90));
        assert_eq!(resolve_speed_kph(Some(55.0), None, true, 1.0, 260.0), Some(89));
    }

    #[test]
    fn the_window_gives_way() {
        for preferred in [FullWidth, RightSplit] {
            let layout = |r: Option<CarReading>| decide(r.as_ref(), preferred).layout;
            assert_eq!(layout(None), Hidden);
            for gear in ["R", "SNA", "<invalid>", "", "p"] {
                assert_eq!(layout(Some(car(gear))), Hidden, "{gear}");
            }
            for gear in ["P", "N", "D"] {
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
        for no_strip in ["", "<invalid>", "false", "0"] {
            assert!(!is_true(no_strip), "{no_strip}");
        }
    }

    #[test]
    fn a_car_without_power_for_the_motors_is_parked() {
        for gear in ["<invalid>", "SNA"] {
            assert_eq!(gear_with(gear, "false"), VehicleGear::Park);
            for unsure in ["true", "", "<invalid>", "0", "False"] {
                assert_eq!(gear_with(gear, unsure), VehicleGear::Unknown, "{gear} {unsure}");
            }
        }
        assert_eq!(gear_with("R", "false"), VehicleGear::Reverse);
        assert_eq!(gear_with("", "false"), VehicleGear::Unknown);
        assert_eq!(gear_with("D", "true"), VehicleGear::Drive);
    }

    #[test]
    fn only_a_clear_answer_says_the_sound_is_not_in_the_car() {
        assert_eq!(parse_source("8"), Source::Phone);
        for other in ["0", "13", "QQMusicWeb", "Spotify"] {
            assert_eq!(parse_source(other), Source::Other, "{other}");
        }
        for unknown in ["", "<invalid>", "false", "Bluetooth", "-1", "\"8\""] {
            assert_eq!(parse_source(unknown), Source::Unknown, "{unknown}");
        }
        assert_eq!(parse_bluetooth("Disconnected"), Bluetooth::Off);
        assert_eq!(parse_bluetooth("BTDisconnected"), Bluetooth::Off);
        assert_eq!(parse_bluetooth("Connected"), Bluetooth::On(String::new()));
        for unknown in ["", "<invalid>", "false", "0", "disconnected"] {
            assert_eq!(parse_bluetooth(unknown), Bluetooth::Unknown, "{unknown}");
        }
    }

    #[test]
    fn only_a_known_position_on_the_left_leaves_the_window_open() {
        for left in ["1", "0", "1,1,1", "[1, 0, 1]", "(\"1\", \"1\")"] {
            assert!(on_the_left(left), "{left}");
        }
        for unknown in ["", "[]", "2", "1,2,1", "10", "-1", "<invalid>", "QVariantList(1 items)", "true"] {
            assert!(!on_the_left(unknown), "{unknown}");
        }
    }

    #[test]
    fn adas_fcw_addw_ddaw_alert_rules_match_tesla_enums() {
        for active in ["1", "2", "7", "12", "ForwardCollision"] {
            assert!(is_collision_warning_active(active), "{active}");
        }
        for idle in ["0", "13", "15", "", "None", "SNA", "<invalid>"] {
            assert!(!is_collision_warning_active(idle), "{idle}");
        }
        assert!(is_addw_active("2", true));
        assert!(!is_addw_active("2", false));
        assert!(!is_addw_active("1", true));
        assert!(is_ddaw_active("1", true));
        assert!(!is_ddaw_active("1", false));
        assert!(!is_ddaw_active("0", true));
    }
}
