//! Gear, cameras and warnings, read from the car's own data values over the system bus.
//!
//! The projection is an ordinary window on top of the car's screen, so it has to make room by itself. Everything here
//! fails towards "hide the window": no answer, an old answer or an unknown gear must never leave it over the reversing
//! camera.

use std::time::Duration;

use evui_media_bus::{HeadunitViewportLayout, VehicleGear, VehicleStateSnapshot, VehicleTelemetry};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use zbus::Connection;

use crate::evuios_feed::EvuiOsFeedState;

const SERVICE: &str = "com.tesla.Debug";
const PATH: &str = "/Debug";
const POLL: Duration = Duration::from_millis(200);
const ANSWER_TIMEOUT: Duration = Duration::from_millis(500);
/// Bridges single lost answers without flicker.
const TRUST_FOR: Duration = Duration::from_millis(1000);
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
}

/// Where the window may be. `preferred` is the driver's choice from the floating menu.
pub fn decide(reading: Option<&CarReading>, preferred: HeadunitViewportLayout) -> VehicleStateSnapshot {
    let gear = reading.map_or(VehicleGear::Unknown, |r| r.gear);
    let layout = match reading {
        Some(r) if !r.camera_showing && !r.ui_popup => match r.gear {
            VehicleGear::Park if !r.warning && !r.camera_on_the_left && !r.gear_strip => preferred,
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
pub async fn watch_car(out: watch::Sender<Option<CarReading>>, mut feed: watch::Receiver<EvuiOsFeedState>) {
    let mut tick = interval(POLL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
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
    let mut round = 0;
    let mut answered = Instant::now();
    let mut reported = false;
    let mut last_dbus_reading: Option<CarReading> = None;
    loop {
        let feed_woke = tokio::select! {
            _ = tick.tick() => false,
            Ok(()) = feed.changed() => true,
        };
        let feed_state = *feed.borrow_and_update();
        if feed_woke {
            if let Some(mut r) = last_dbus_reading.clone() {
                r.ui_popup = r.ui_popup || feed_state.ui_popup.unwrap_or(false);
                r.warning = r.warning || feed_state.driver_alert.unwrap_or(false);
                r.telemetry.gps = feed_state.gps;
                out.send_if_modified(|v| {
                    let new = v.as_ref() != Some(&r);
                    *v = Some(r);
                    new
                });
            }
            continue;
        }
        let asked = Instant::now();
        let reading = timeout(ANSWER_TIMEOUT, async {
            if bus.is_none() {
                bus = Some(zbus::Connection::system().await?);
            }
            let bus = bus.as_ref().expect("connected above");
            if round % SLOW_EVERY == 0 {
                slow = slow_values(bus).await?;
            }
            fast_values(bus, &slow).await
        })
        .await;
        match reading {
            Ok(Ok(dbus_r)) => {
                answered = asked;
                round = round.wrapping_add(1);
                if std::mem::take(&mut reported) {
                    tracing::info!("the car answers again");
                }
                last_dbus_reading = Some(dbus_r.clone());
                let mut r = dbus_r;
                r.ui_popup = r.ui_popup || feed_state.ui_popup.unwrap_or(false);
                r.warning = r.warning || feed_state.driver_alert.unwrap_or(false);
                r.telemetry.gps = feed_state.gps;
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
                if answered.elapsed() >= TRUST_FOR {
                    last_dbus_reading = None;
                    if !std::mem::replace(&mut reported, true) {
                        let why = failed.map_or_else(|_| "timed out".to_owned(), |r| r.map_or_else(|e| e.to_string(), |_| String::new()));
                        tracing::warn!("the car's gear cannot be read ({why}); the window stays hidden");
                    }
                    out.send_if_modified(|v| v.take().is_some());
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
        let (soc, rated_mi, charging, full_kwh, buf_kwh, cur_kwh, out_c, in_c, in_valid) = tokio::join!(
            optional_f32(bus, "VAPI_usableBatteryLevel"),
            optional_f32(bus, "VAPI_ratedRange"),
            optional_bool(bus, "VAPI_isCharging"),
            optional_f32(bus, "VAPI_fullPackEnergykWh"),
            optional_f32(bus, "VAPI_energyBufferkWh"),
            optional_f32(bus, "VAPI_currentEnergykWh"),
            optional_f32(bus, "HVAC_outsideTemp"),
            optional_f32(bus, "HVAC_insideTemp"),
            optional_bool(bus, "HVAC_insideTempValid"),
        );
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
    let (gear, power, a, b, blind_spot, strip, speed_mps, fast_popup, fast_warning) =
        tokio::try_join!(read(bus, "VAPI_shiftState"), power, a, b, flag(bus, BLIND_SPOT), strip, speed, fast_popups, fast_warnings)?;
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("gear strip: {strip:?}"));
    let resolved_gear = gear_with(&gear, &power);
    let mut telemetry = slow.telemetry;
    telemetry.gear = resolved_gear;
    telemetry.speed_mps = speed_mps;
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
        }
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
