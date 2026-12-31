//! Everything the driver sees when no video covers it: the connection guide, pairing and failure screens, and the
//! grip and buttons over the projection. Drawn here (not in the presenter) so it needs no font or toolkit on the car.

pub mod keyboard;

use std::sync::{LazyLock, OnceLock};

use evui_media_bus::{AutopilotMode, HeadunitViewportLayout, VehicleGear};
use fontdue::{Font, FontSettings};
use qrcodegen::{QrCode, QrCodeEcc};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, Path, PathBuilder, Pixmap, Point, Rect, SpreadMode, Stroke,
    Transform,
};

use crate::keyboard::Key;
use crate::softap::HotspotStatus;
use crate::status::{Page, PageButton, PagePhone, Request};
use crate::store::{CarPlayDockPosition, CarPlayNightMode, MAX_CARPLAY_DPI, MIN_CARPLAY_DPI};
use crate::trouble::{Advice, Trouble};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneRow {
    pub device_id: String,
    pub name: String,
    pub status: String,
    /// On the car's network right now.
    pub present: bool,
    pub can_connect: bool,
    pub can_forget: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FullView {
    /// Video is on screen.
    Hidden,
    /// Put away with nothing to say: no window at all.
    Gone,
    /// The projection is put away; the car's own screen is free except for this tab.
    Tab(&'static str),
    /// The tab once its label has been up for a while: it covers as little of the car's screen as a finger can hit.
    ThinTab(Lamp),
    /// The tab, grown for as long as it has something to say.
    Notice { title: String, detail: String },
    Guide {
        hotspot: HotspotStatus,
        phones: Vec<PhoneRow>,
        /// Someone is on the car hotspot.
        joined: bool,
    },
    Connecting { name: String, effort: Effort },
    Approval { name: String },
    WaitingPicture { name: String, wait: Wait },
    Failed { device_id: String, name: String, trouble: Trouble },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lamp {
    Off,
    Projecting,
    Trouble,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    First,
    /// The link broke a moment ago.
    Again,
    /// It has been failing long enough for the driver to look at the phone.
    Struggling,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wait {
    Soon,
    /// Holds the phone to connect again, if the car can do that.
    Overdue(Option<String>),
    Trouble(Trouble),
}

/// Live state rendered inside the flush `190×1040` minimalist digital side cluster strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SideCluster {
    pub gear: VehicleGear,
    pub speed: Option<u16>,
    pub speed_unit_mph: bool,
    pub left_turn_signal: bool,
    pub right_turn_signal: bool,
    pub autopilot_active: bool,
    pub autopilot_mode: AutopilotMode,
    pub cruise_set: Option<u16>,
    pub speed_limit: Option<u16>,
    pub soc_percent: Option<u8>,
    pub rated_range_km: Option<u16>,
    pub charging: bool,
    pub power_kw: Option<i16>,
    pub right_hand_drive: bool,
    pub disconnect: Disconnect,
    pub link_weak: bool,
}

/// At the left edge of the picture, the one that moves when the window changes its size. It is the driver's side, and the
/// phone's apps have the least to tap on there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeView {
    Hidden,
    Grip,
    /// What the grip is for, until the driver has used it.
    Hint,
    Bar(Bar),
    /// Flush `190×1040` minimalist digital cluster strip (Scheme D) replacing the floating grip.
    Cluster(SideCluster),
}

/// Live telemetry snapshot rendered onto the top-right `SURFACE_OVERLAY` Debug HUD card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DebugHudStats {
    pub fps: u8,
    pub latency_ms: u16,
    /// Bitrate in tenths of Mbps (e.g. `48` = `4.8 Mbps`).
    pub bitrate_tenths_mbps: u16,
    pub dropped_pct: u8,
    pub width: u16,
    pub height: u16,
    pub codec_hevc: bool,
    /// 0 = CarPlay, 1 = Android Auto, 2 = EVUI, 3 = CarLife.
    pub protocol: u8,
    /// 0 = Good, 1 = Weak, 2 = Silent.
    pub link_health: u8,
    /// Rolling 10s FPS history (20 × 500 ms buckets, oldest first).
    pub fps_hist: [u8; 20],
    /// Rolling 10s latency history in ms (clamped to `0..=255`, oldest first).
    pub lat_hist: [u8; 20],
}

/// Live state rendered inside the in-projection floating Quick Settings overlay (`SURFACE_OVERLAY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuickSettingsView {
    pub layout: HeadunitViewportLayout,
    pub width: Width,
    pub night_mode: CarPlayNightMode,
    pub dpi: u32,
    pub dock: CarPlayDockPosition,
    pub is_carplay: bool,
    pub reconnect_needed: bool,
}

/// Notes over the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayView {
    Hidden,
    Silence(Silence),
    Switch(Switch),
    /// The picture stands still because the phone does not answer.
    NoAnswer,
    /// Floating Quick Settings drawer directly over CarPlay/projection (no need to exit).
    QuickSettings(QuickSettingsView),
    /// Real-time FPS / latency / decoder performance HUD in the top-right corner.
    DebugHud(DebugHudStats),
}

/// Why the phone is not heard in the car.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Silence {
    /// It is not on the car's Bluetooth, so it plays through its own speaker.
    OnThePhone,
    /// It hands its sound to a browser and plays nothing itself.
    Muted,
    /// It plays over Bluetooth, but the car plays something else.
    OtherSource,
}

/// Making the car play the phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    Asked,
    Done,
    Failed,
}

impl Switch {
    /// What is going on, and what that means for the driver.
    pub fn words(self) -> [&'static str; 2] {
        match self {
            Self::Asked => ["正在切到手机的声音", "车机的媒体会换到蓝牙"],
            Self::Done => ["已切到手机的声音", "音量和切歌用方向盘就行"],
            Self::Failed => ["车机没有切过去", "点车机底部的媒体图标，在音源里选蓝牙"],
        }
    }
}

impl Silence {
    /// What is wrong, what to do, and both in one short line.
    pub fn words(self) -> [&'static str; 3] {
        match self {
            Self::OnThePhone => [
                "声音还在手机上",
                "在车机的蓝牙里连上这部手机，就从车上出声，方向盘也能切歌",
                "声音还在手机上，请在车机蓝牙里连上手机",
            ],
            // The setting's own words, from `PlaybackAudioOutput`.
            Self::Muted => [
                "现在听不到手机的声音",
                "手机设成了“仅浏览器”出声。在手机的 EVUI 里改成“仅手机 / 蓝牙”",
                "听不到声音，请在手机上改播放位置",
            ],
            Self::OtherSource => [
                "车机没在放手机的声音",
                "现在停在别的音源上",
                "车机没在放手机的声音，点这里切过来",
            ],
        }
    }
}

/// Whether the window may take the whole width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    Free,
    WhenParked,
    /// Parked, but about to go: the car shows its gears at the left.
    WhenBrakeReleased,
    /// The phone shows its own screen and is held upright: that needs no more than a strip.
    WhenSideways,
}

/// What the grip opens. Back and home are missing on purpose: the phone's own dock has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub layout: HeadunitViewportLayout,
    /// Full width is only for a parked car.
    pub width: Width,
    pub disconnect: Disconnect,
    pub hint: Option<&'static str>,
    /// The hint is a button that makes the car play the phone.
    pub hint_switches: bool,
}

/// What is wrong, and what happens next.
pub const NO_ANSWER: [&str; 2] = ["手机没有回应", "画面先停在这里，恢复后会自动继续"];
pub const HINT_NO_ANSWER: &str = "手机没有回应，恢复后会自动继续";
pub const HINT_WEAK: &str = "和手机之间的信号弱，画面会不够清楚";
/// Until the driver has done it once.
pub const HINT_DRAG: &str = "按住左边的把手左右拖，也能换大小";
const HINT_GRIP: [&str; 2] = ["左右拖，换大小", "点一下，收起或断开"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disconnect {
    Unavailable,
    Offered,
    /// One tap in a moving car must not end the navigation.
    Asked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiAction {
    Connect(String),
    Forget(String),
    Cancel,
    Dismiss,
    OpenBar,
    CloseBar,
    SetLayout(HeadunitViewportLayout),
    AskDisconnect,
    KnowSilence,
    HearPhone,
    Disconnect,
    Minimize,
    Restore,
    EnableHotspot,
    CloseDebugHud,
    ToggleQuickSettings,
    CloseQuickSettings,
    SetNightMode(CarPlayNightMode),
    SetCarplayDpi(u32),
    SetCarplayDock(CarPlayDockPosition),
    ReconnectCarplay,
    Key(Key),
}

pub struct Rendered {
    pub width: u16,
    pub height: u16,
    /// Premultiplied BGRA.
    pub pixels: Vec<u8>,
    pub hits: Vec<(Rect, UiAction)>,
}

impl Rendered {
    pub fn empty() -> Self {
        Self { width: 0, height: 0, pixels: Vec::new(), hits: Vec::new() }
    }
}

pub fn hit(hits: &[(Rect, UiAction)], x: u16, y: u16) -> Option<UiAction> {
    let (x, y) = (f32::from(x), f32::from(y));
    hits.iter()
        .find(|(r, _)| x >= r.left() && x < r.right() && y >= r.top() && y < r.bottom())
        .map(|(_, a)| a.clone())
}

/// The car's own day and night, for all of it: what floats over the picture and the car's screen as well.
struct Theme {
    background: Color,
    card: Color,
    text: Color,
    muted: Color,
    danger: Color,
    warning: Color,
    good: Color,
    /// A blue that can be read as text.
    blue: Color,
    keys: Keys,
}

/// Behind the keys, the keys that type, all others, and one under a finger.
struct Keys {
    board: Color,
    typing: Color,
    other: Color,
    pressed: Color,
}

static BRAND: LazyLock<Color> = LazyLock::new(|| rgb(0x2D, 0x6C, 0xDF));
static BRAND_END: LazyLock<Color> = LazyLock::new(|| rgb(0x23, 0x56, 0xB8));

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

fn theme(dark: bool) -> &'static Theme {
    if dark { &DARK } else { &LIGHT }
}

static DARK: LazyLock<Theme> = LazyLock::new(|| Theme {
    background: rgb(0x0E, 0x10, 0x14),
    card: rgb(0x18, 0x1B, 0x21),
    text: rgb(0xF3, 0xF4, 0xF6),
    muted: rgb(0x8E, 0x96, 0xA4),
    danger: rgb(0xF0, 0x65, 0x5B),
    warning: rgb(0xE5, 0x9A, 0x3C),
    good: rgb(0x2A, 0xC7, 0x69),
    blue: rgb(0x6E, 0xA3, 0xFF),
    keys: Keys { board: rgb(0x18, 0x1B, 0x21), typing: rgb(0x32, 0x38, 0x43), other: rgb(0x25, 0x2A, 0x33), pressed: rgb(0x64, 0x6F, 0x80) },
});
static LIGHT: LazyLock<Theme> = LazyLock::new(|| Theme {
    background: rgb(0xF2, 0xF4, 0xF7),
    card: rgb(0xFF, 0xFF, 0xFF),
    text: rgb(0x12, 0x15, 0x1B),
    muted: rgb(0x5E, 0x67, 0x75),
    danger: rgb(0xC8, 0x32, 0x28),
    warning: rgb(0xB8, 0x6B, 0x08),
    good: rgb(0x12, 0x80, 0x48),
    blue: rgb(0x1F, 0x5F, 0xD0),
    keys: Keys { board: rgb(0xD5, 0xDA, 0xE1), typing: rgb(0xFF, 0xFF, 0xFF), other: rgb(0xB9, 0xC0, 0xCB), pressed: rgb(0x94, 0xA0, 0xB0) },
});

fn font() -> &'static Font {
    static FONT: OnceLock<Font> = OnceLock::new();
    FONT.get_or_init(|| {
        Font::from_bytes(
            include_bytes!("../assets/NotoSansSC-Medium-GB2312.ttf") as &[u8],
            FontSettings { scale: 40.0, ..FontSettings::default() },
        )
        .expect("embedded font is valid")
    })
}

/// From the top of a line down to the middle of its Chinese characters, capitals and digits, in font sizes. The line as a
/// whole has its middle higher up, and words placed by that look too low in a button.
const MIDDLE: f32 = 0.78;

struct Canvas {
    map: Pixmap,
    hits: Vec<(Rect, UiAction)>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Self { map: Pixmap::new(w.max(1), h.max(1)).expect("non-zero size"), hits: Vec::new() }
    }

    fn finish(self) -> Rendered {
        let (width, height) = (self.map.width() as u16, self.map.height() as u16);
        let mut pixels = self.map.take();
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Rendered { width, height, pixels, hits: self.hits }
    }

    fn fill(&mut self, path: &Path, color: Color) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        self.map.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    fn stroke(&mut self, path: &Path, color: Color, width: f32) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Stroke::default()
        };
        self.map.stroke_path(path, &paint, &stroke, Transform::identity(), None);
    }

    fn fill_brand(&mut self, path: &Path) {
        let b = path.bounds();
        let paint = Paint {
            shader: LinearGradient::new(
                Point::from_xy(b.left(), b.top()),
                Point::from_xy(b.right(), b.bottom()),
                vec![GradientStop::new(0.0, *BRAND), GradientStop::new(1.0, *BRAND_END)],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .expect("two distinct stops"),
            anti_alias: true,
            ..Paint::default()
        };
        self.map.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    /// Draws one line with its top at `y`; returns the advance width.
    fn text(&mut self, s: &str, x: f32, y: f32, size: f32, color: Color) -> f32 {
        let f = font();
        let ascent = f.horizontal_line_metrics(size).map_or(size, |m| m.ascent);
        let baseline = y + ascent;
        let (w, h) = (self.map.width() as i32, self.map.height() as i32);
        let c = color.to_color_u8();
        let mut pen = x;
        for ch in s.chars() {
            let (m, coverage) = f.rasterize(ch, size);
            let (start, advance) = place(ch, &m, size);
            let left = (pen + start).round() as i32;
            let top = (baseline - m.height as f32 - m.ymin as f32).round() as i32;
            let data = self.map.data_mut();
            for row in 0..m.height as i32 {
                let py = top + row;
                if py < 0 || py >= h {
                    continue;
                }
                for col in 0..m.width as i32 {
                    let px = left + col;
                    let a = u32::from(coverage[(row * m.width as i32 + col) as usize]);
                    if a == 0 || px < 0 || px >= w {
                        continue;
                    }
                    let i = ((py * w + px) * 4) as usize;
                    for (k, src) in [c.red(), c.green(), c.blue(), 255].into_iter().enumerate() {
                        data[i + k] = ((u32::from(src) * a + u32::from(data[i + k]) * (255 - a) + 127) / 255) as u8;
                    }
                }
            }
            pen += advance;
        }
        pen - x
    }

    /// One line in the middle of a box: x, y, width and height.
    fn label(&mut self, s: &str, size: f32, [x, y, w, h]: [f32; 4], color: Color) {
        self.text(s, x + (w - text_width(s, size)) / 2.0, y + h / 2.0 - size * MIDDLE, size, color);
    }

    /// Wrapped paragraph; returns the y below the last line.
    #[allow(clippy::too_many_arguments)]
    fn paragraph(&mut self, s: &str, x: f32, y: f32, width: f32, size: f32, color: Color) -> f32 {
        let mut y = y;
        for line in wrap(s, size, width) {
            self.text(&line, x, y, size, color);
            y += size * 1.5;
        }
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn button(&mut self, label: &str, x: f32, y: f32, w: f32, h: f32, style: Button, theme: &Theme, action: UiAction) {
        self.button_sized(label, 30.0, x, y, w, h, style, theme, action);
    }

    #[allow(clippy::too_many_arguments)]
    fn button_sized(&mut self, label: &str, size: f32, x: f32, y: f32, w: f32, h: f32, style: Button, theme: &Theme, action: UiAction) {
        let path = rounded(x, y, w, h, 20.0);
        let color = match style {
            Button::Primary => {
                self.fill(&path, *BRAND);
                Color::WHITE
            }
            Button::Quiet => {
                self.fill(&path, with_alpha(theme.text, 0.10));
                theme.text
            }
        };
        self.label(label, size, [x, y, w, h], color);
        self.hits.push((Rect::from_xywh(x, y, w, h).expect("button size"), action));
    }

    fn mark(&mut self, x: f32, y: f32, size: f32) {
        // Same drawing as web-client/public/favicon.svg (64-unit grid).
        let k = size / 64.0;
        let r = |c: &mut Self, rx: f32, ry: f32, w: f32, h: f32, rad: f32, color: Color| {
            c.fill(&rounded(x + rx * k, y + ry * k, w * k, h * k, rad * k), color);
        };
        self.fill_brand(&rounded(x, y, size, size, 16.0 * k));
        let screen = rounded(x + 17.5 * k, y + 13.5 * k, 38.0 * k, 26.0 * k, 6.0 * k);
        self.stroke(&screen, Color::WHITE, 3.0 * k);
        r(self, 30.0, 19.0, 12.0, 15.0, 2.5, Color::WHITE);
        r(self, 44.0, 19.0, 6.0, 15.0, 2.5, with_alpha(Color::WHITE, 0.55));
        r(self, 7.0, 25.0, 22.0, 33.0, 7.0, rgb(0x28, 0x9C, 0xF6));
        r(self, 10.0, 28.0, 16.0, 27.0, 4.5, Color::WHITE);
        r(self, 15.0, 31.0, 6.0, 2.0, 1.0, rgb(0x2A, 0x9A, 0xF5));
    }

    /// 52 x 44.
    fn glyph(&mut self, glyph: Glyph, x: f32, y: f32, color: Color) {
        let line = 3.5;
        let screen = rounded(x + 3.0, y + 4.0, 46.0, 36.0, 7.0);
        match glyph {
            Glyph::Full => self.fill(&rounded(x + 1.0, y + 2.0, 50.0, 40.0, 8.0), color),
            Glyph::Cluster => {
                self.stroke(&screen, color, line);
                self.fill(&rounded(x + 3.0, y + 4.0, 12.0, 36.0, 4.0), color);
                self.fill(&rounded(x + 18.0, y + 4.0, 31.0, 36.0, 5.0), with_alpha(color, 0.72));
            }
            Glyph::Split => {
                self.stroke(&screen, color, line);
                self.fill(&rounded(x + 21.0, y + 4.0, 28.0, 36.0, 6.0), color);
            }
            Glyph::Away => {
                self.stroke(&screen, color, line);
                self.fill(&rounded(x + 40.0, y + 14.0, 9.0, 16.0, 3.0), color);
            }
            Glyph::Settings => {
                for (ry, kx) in [(14.0f32, 18.0f32), (30.0f32, 34.0f32)] {
                    self.fill(&rounded(x + 6.0, y + ry - 1.8, 40.0, 3.6, 1.8), with_alpha(color, 0.72));
                    self.fill(&rounded(x + kx - 5.5, y + ry - 5.5, 11.0, 11.0, 5.5), color);
                }
            }
            Glyph::PhoneOff => {
                self.stroke(&rounded(x + 15.0, y + 3.0, 22.0, 38.0, 6.0), color, line);
                let mut slash = PathBuilder::new();
                slash.move_to(x + 5.0, y + 38.0);
                slash.line_to(x + 47.0, y + 6.0);
                self.stroke(&slash.finish().expect("a line"), color, line);
            }
            Glyph::Waves => {
                let mut p = PathBuilder::new();
                for (x1, y1, top, x2) in [(5.0, 17.0, -1.0, 47.0), (13.0, 26.0, 15.0, 39.0)] {
                    p.move_to(x + x1, y + y1);
                    p.quad_to(x + 26.0, y + top, x + x2, y + y1);
                }
                self.stroke(&p.finish().expect("waves"), color, line);
                self.fill(&rounded(x + 22.5, y + 31.5, 7.0, 7.0, 3.5), color);
            }
            Glyph::Mute | Glyph::Sound => {
                let mut p = PathBuilder::new();
                for (i, (dx, dy)) in [(4.0, 16.0), (13.0, 16.0), (25.0, 6.0), (25.0, 38.0), (13.0, 28.0), (4.0, 28.0)].into_iter().enumerate() {
                    if i == 0 { p.move_to(x + dx, y + dy) } else { p.line_to(x + dx, y + dy) }
                }
                p.close();
                if matches!(glyph, Glyph::Sound) {
                    for (x1, y1, bend, y2) in [(33.0, 14.0, 39.0, 30.0), (40.0, 8.0, 51.0, 36.0)] {
                        p.move_to(x + x1, y + y1);
                        p.quad_to(x + bend, y + 22.0, x + x1, y + y2);
                    }
                } else {
                    for (x1, y1, x2, y2) in [(34.0, 15.0, 48.0, 29.0), (48.0, 15.0, 34.0, 29.0)] {
                        p.move_to(x + x1, y + y1);
                        p.line_to(x + x2, y + y2);
                    }
                }
                self.stroke(&p.finish().expect("a speaker"), color, line);
            }
        }
    }

    fn qr(&mut self, payload: &str, x: f32, y: f32, size: f32) {
        let Ok(code) = QrCode::encode_text(payload, QrCodeEcc::Medium) else { return };
        self.fill(&rounded(x, y, size, size, 24.0), Color::WHITE);
        let quiet = 4;
        // Whole-pixel modules scan far better than fractional ones.
        let module = (size / (code.size() + quiet * 2) as f32).floor().max(1.0);
        let origin = ((size - module * code.size() as f32) / 2.0).floor();
        let mut pb = PathBuilder::new();
        for my in 0..code.size() {
            for mx in 0..code.size() {
                if code.get_module(mx, my)
                    && let Some(r) = Rect::from_xywh(
                        (x + origin).floor() + mx as f32 * module,
                        (y + origin).floor() + my as f32 * module,
                        module,
                        module,
                    )
                {
                    pb.push_rect(r);
                }
            }
        }
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(Color::BLACK);
            paint.anti_alias = false;
            self.map.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

#[derive(Clone, Copy)]
enum Button {
    Primary,
    Quiet,
}

fn with_alpha(c: Color, a: f32) -> Color {
    let mut c = c;
    c.set_alpha(a);
    c
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    let r = r.min(w / 2.0).min(h / 2.0);
    let k = r * 0.447_715; // distance from the corner to the cubic control point
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - k, y, x + w, y + k, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - k, x + w - k, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + k, y + h, x, y + h - k, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + k, x + k, y, x + r, y);
    p.close();
    p.finish().expect("rounded rectangle")
}

/// Where a character starts from the pen, and how far the pen moves on. The font gives Chinese quotation marks a square of
/// their own, more than half of it blank, which reads as a gap in the sentence. They get the room they fill.
fn place(c: char, m: &fontdue::Metrics, size: f32) -> (f32, f32) {
    let (left, ink, beside) = (m.xmin as f32, m.width as f32, size * 0.08);
    match c {
        '“' | '‘' => (beside, beside + m.advance_width - left),
        '”' | '’' => (left, left + ink + beside),
        _ => (left, m.advance_width),
    }
}

fn text_width(s: &str, size: f32) -> f32 {
    s.chars().map(|c| place(c, &font().metrics(c, size), size).1).sum()
}

fn ellipsize(s: &str, size: f32, width: f32) -> String {
    if text_width(s, size) <= width {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut used = text_width("…", size);
    for c in s.chars() {
        used += text_width(c.encode_utf8(&mut [0; 4]), size);
        if used > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// Breaks where a reader pauses anyway, and only for want of that between any two Chinese characters. Latin words stay
/// whole, no line starts with punctuation, and a character or two are not left alone on the last line.
fn wrap(s: &str, size: f32, width: f32) -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    for c in s.chars() {
        let glue = matches!(c, '，' | '。' | '、' | '；' | '：' | '？' | '！' | '」' | '）' | '”' | ',' | '.')
            || (c.is_ascii_graphic() && units.last().is_some_and(|u| u.ends_with(|p: char| p.is_ascii_graphic())))
            || units.last().is_some_and(|u| u.ends_with(['「', '（', '“']));
        match units.last_mut() {
            Some(last) if glue => last.push(c),
            _ => units.push(c.to_string()),
        }
    }
    let widths: Vec<f32> = units.iter().map(|u| text_width(u, size)).collect();
    let after = |unit: &str| match unit.chars().last() {
        Some('。' | '？' | '！' | '；') => 0.0,
        Some('，' | '、' | '：') => 0.4,
        _ => 1.7, // Most of the time in the middle of a word. Worth another line.
    };
    // From the end: what the lines from each unit on cost, and where the first of them ends.
    let mut best = vec![(0.0, 0); units.len() + 1];
    for from in (0..units.len()).rev() {
        let mut used = 0.0;
        best[from] = (f32::INFINITY, from + 1);
        for to in from + 1..=units.len() {
            if used > 0.0 || units[to - 1] != " " {
                used += widths[to - 1];
            }
            if used > width && to > from + 1 {
                break;
            }
            let mut cost = 0.5 + best[to].0;
            if to < units.len() {
                let pause = after(&units[to - 1]);
                let alone = best[to].1 == units.len() && units[to..].iter().map(|u| u.chars().count()).sum::<usize>() < 5;
                cost += pause + (1.0 - (used / width).min(1.0)).powi(2) + if alone && pause > 1.0 { 1.0 } else { 0.0 };
            }
            if cost < best[from].0 {
                best[from] = (cost, to);
            }
        }
    }
    let mut lines = Vec::new();
    let mut from = 0;
    while from < units.len() {
        let to = best[from].1;
        lines.push(units[from..to].concat().trim().to_owned());
        from = to;
    }
    lines
}

/// `WIFI:` payload understood by the camera and Wi-Fi scanner on Android and iOS.
pub fn wifi_qr_payload(ssid: &str, passphrase: &str) -> String {
    let esc = |s: &str| {
        s.chars().fold(String::new(), |mut out, c| {
            if matches!(c, '\\' | ';' | ',' | ':' | '"') {
                out.push('\\');
            }
            out.push(c);
            out
        })
    };
    format!("WIFI:T:WPA;S:{};P:{};;", esc(ssid), esc(passphrase))
}

pub fn render_full(view: &FullView, width: u16, height: u16, dark: bool) -> Rendered {
    match view {
        FullView::Tab(label) => return render_tab(label, theme(dark)),
        FullView::ThinTab(lamp) => return render_thin_tab(*lamp, theme(dark)),
        FullView::Notice { title, detail } => return render_notice(title, detail, theme(dark)),
        _ => {}
    }
    if width < 320 || height < 240 {
        return Rendered::empty();
    }
    let Some(flow) = flow(view) else { return Rendered::empty() };
    let mut c = Canvas::new(width.into(), height.into());
    c.map.fill(theme(dark).background);
    draw_flow(&mut c, theme(dark), width.into(), height.into(), &flow);
    c.finish()
}

/// What a view that fills the window says; `None` for the others.
fn flow(view: &FullView) -> Option<Flow<'_>> {
    Some(match view {
        FullView::Hidden | FullView::Gone | FullView::Tab(_) | FullView::ThinTab(_) | FullView::Notice { .. } => return None,
        FullView::Guide { hotspot, phones, joined } => guide(hotspot, phones, *joined),
        FullView::Connecting { name, effort } => {
            let (before, body, hero) = match effort {
                Effort::First => ("正在连接", "通常几秒就好。", Mock::App("正在连接")),
                Effort::Again => ("正在重新连接", "连接断了一下，通常几秒就好。", Mock::App("正在重新连接")),
                Effort::Struggling => (
                    "还没连上",
                    "车机还在自动重试。看看手机是否还在车上，Wi-Fi 是否连着车机热点。",
                    Mock::Sign(Sign::Link, "没有回应"),
                ),
            };
            Flow::page(with_name(before, name, ""), body.to_owned(), hero, vec![("取消", Button::Quiet, UiAction::Cancel)])
        }
        FullView::Approval { name } => Flow {
            title: "在手机上点“允许连接”".into(),
            body: with_name("", name, "上弹出了连接请求。勾选“记住此设备”，以后上车自动连接。"),
            done: Some(2),
            join: "手机和车机已连上",
            buttons: vec![("取消", Button::Quiet, UiAction::Cancel)],
            hero: Hero::Phone(Mock::Allow),
            ..Flow::default()
        },
        FullView::WaitingPicture { name, wait } => {
            let mut buttons = vec![("断开", Button::Quiet, UiAction::Disconnect)];
            match wait {
                Wait::Soon => {
                    let body = with_name("", name, "已连上，正在打开画面。");
                    Flow::page("马上就好".into(), body, Mock::App("正在打开画面"), buttons)
                }
                Wait::Overdue(device_id) => {
                    let mut body = "看看手机上有没有等你确认的提示。".to_owned();
                    if let Some(id) = device_id {
                        body += "没有的话，重新连接一次。";
                        buttons.insert(0, ("重新连接", Button::Primary, UiAction::Connect(id.clone())));
                    }
                    Flow::page("画面还没出来".into(), body, Mock::App("正在打开画面"), buttons)
                }
                Wait::Trouble(trouble) => {
                    let Advice { title, body, picture } = trouble.advice(name);
                    Flow::page(title, body, picture, buttons)
                }
            }
        }
        FullView::Failed { device_id, name, trouble } => {
            let Advice { title, body, picture } = trouble.advice(name);
            let buttons = if trouble.ended_casting() {
                vec![("知道了", Button::Quiet, UiAction::Dismiss)]
            } else {
                vec![
                    ("重新连接", Button::Primary, UiAction::Connect(device_id.clone())),
                    ("返回", Button::Quiet, UiAction::Dismiss),
                ]
            };
            Flow::page(title, body, picture, buttons)
        }
    })
}

/// The same words and buttons for the EvuiOS page of this app, so both always agree.
pub fn page(view: &FullView) -> Option<Page> {
    let flow = flow(view)?;
    let button = |(label, style, action): &(&'static str, Button, UiAction)| {
        Some(PageButton { label, primary: matches!(style, Button::Primary), confirm: None, request: Request::of(action)? })
    };
    let phone = |p: &&PhoneRow| PagePhone {
        name: p.name.clone(),
        status: p.status.clone(),
        button: if p.can_connect {
            Some(PageButton { label: "连接", primary: true, confirm: None, request: Request::Connect(p.device_id.clone()) })
        } else if p.can_forget {
            Some(PageButton { label: "忘记", primary: false, confirm: Some("确认忘记"), request: Request::Forget(p.device_id.clone()) })
        } else {
            None
        },
    };
    Some(Page {
        steps: flow.done.map_or(Vec::new(), |_| steps(&flow).to_vec()),
        done: flow.done.unwrap_or(0),
        code: matches!(flow.hero, Hero::Code { .. }),
        note: flow.note.unwrap_or_default().to_owned(),
        warning: false,
        buttons: flow.buttons.iter().filter_map(button).collect(),
        phones: flow.strip.iter().map(phone).collect(),
        title: flow.title,
        body: flow.body,
        since_ms: None,
    })
}

fn steps(flow: &Flow) -> [&'static str; 3] {
    [flow.join, "在 EVUI 里点“开始投屏”", "在手机上允许连接"]
}

const TAB_SIZE: (u16, u16) = (88, 128);
const THIN_TAB_WIDTH: u16 = 40;

/// How much room the view needs at the right edge; `None` for views that fill the window.
pub fn tab_size(view: &FullView) -> Option<(u16, u16)> {
    match view {
        FullView::Tab(_) => Some(TAB_SIZE),
        FullView::ThinTab(_) => Some((THIN_TAB_WIDTH, TAB_SIZE.1)),
        FullView::Notice { title, detail } => {
            let text = text_width(title, 30.0).max(text_width(detail, 26.0));
            Some(((NOTICE_TEXT_X + text + 32.0).clamp(320.0, 640.0) as u16, TAB_SIZE.1))
        }
        _ => None,
    }
}

const NOTICE_TEXT_X: f32 = 118.0;

/// A card over somebody else's picture. A subtle hairline keeps it legible over maps of similar luminance.
fn float(c: &mut Canvas, x: f32, w: f32, h: f32, radius: f32, t: &Theme) {
    c.fill(&rounded(x, 0.0, w, h, radius), t.card);
    c.stroke(&rounded(x + 0.75, 0.75, w - 1.5, h - 1.5, radius - 0.75), with_alpha(t.text, 0.13), 1.5);
}

/// Runs past the edge it hangs on, so only the corners facing the screen are round. The presenter cuts them out.
fn edge_canvas(w: f32, h: f32, radius: f32, at_left: bool, t: &Theme) -> Canvas {
    let mut c = Canvas::new(w as u32, h as u32);
    float(&mut c, if at_left { -w } else { 0.0 }, w * 2.0, h, radius, t);
    c
}

/// All of it brings the window back.
fn tab_canvas(w: u16, h: u16, radius: f32, t: &Theme) -> Canvas {
    let mut c = edge_canvas(w.into(), h.into(), radius, false, t);
    c.hits.push((Rect::from_xywh(0.0, 0.0, w.into(), h.into()).expect("tab"), UiAction::Restore));
    c
}

fn render_tab(label: &str, t: &Theme) -> Rendered {
    let mut c = tab_canvas(TAB_SIZE.0, TAB_SIZE.1, 28.0, t);
    let w = f32::from(TAB_SIZE.0);
    c.mark((w - 56.0) / 2.0, 16.0, 56.0);
    c.text(label, (w - text_width(label, 22.0)) / 2.0, 84.0, 22.0, t.text);
    c.finish()
}

fn render_thin_tab(lamp: Lamp, t: &Theme) -> Rendered {
    let mut c = tab_canvas(THIN_TAB_WIDTH, TAB_SIZE.1, 18.0, t);
    let (x, h) = (7.0, f32::from(TAB_SIZE.1));
    let color = match lamp {
        Lamp::Off => None,
        Lamp::Projecting => Some(t.good),
        Lamp::Trouble => Some(t.warning),
    };
    let top = (h - 28.0 - if color.is_some() { 22.0 } else { 0.0 }) / 2.0;
    c.mark(x, top, 28.0);
    if let Some(color) = color {
        c.fill(&rounded(x + 9.0, top + 40.0, 10.0, 10.0, 5.0), color);
    }
    c.finish()
}

fn render_notice(title: &str, detail: &str, t: &Theme) -> Rendered {
    let (w, h) = tab_size(&FullView::Notice { title: title.into(), detail: detail.into() }).expect("a notice is a tab");
    let mut c = tab_canvas(w, h, 28.0, t);
    let room = f32::from(w) - NOTICE_TEXT_X - 24.0;
    c.mark(24.0, 28.0, 72.0);
    c.text(&ellipsize(title, 30.0, room), NOTICE_TEXT_X, 20.0, 30.0, t.text);
    c.text(&ellipsize(detail, 26.0, room), NOTICE_TEXT_X, 66.0, 26.0, t.muted);
    c.finish()
}

/// The title is what to do now or what happened, and the picture shows where. The page moves on by itself.
#[derive(Default)]
struct Flow<'a> {
    title: String,
    body: String,
    note: Option<&'a str>,
    /// How many of the three steps are done; `None` leaves them out.
    done: Option<usize>,
    join: &'static str,
    buttons: Vec<(&'static str, Button, UiAction)>,
    hero: Hero<'a>,
    strip: Vec<&'a PhoneRow>,
}

impl Flow<'_> {
    fn page(title: String, body: String, picture: Mock, buttons: Vec<(&'static str, Button, UiAction)>) -> Self {
        Self { title, body, hero: Hero::Phone(picture), buttons, ..Self::default() }
    }
}

#[derive(Default)]
enum Hero<'a> {
    Code { ssid: &'a str, passphrase: &'a str },
    /// The code will appear here.
    #[default]
    CodeSoon,
    Phone(Mock),
}

/// What to look for on the phone.
pub enum Mock {
    /// A button to press in the EVUI app.
    Press(&'static str),
    /// Nothing to press; the line says what the phone is doing.
    App(&'static str),
    Allow,
    Hotspot,
    Sign(Sign, &'static str),
}

#[derive(Clone, Copy)]
pub enum Sign {
    Link,
    Heat,
    Battery,
    Account,
    Update,
}

/// A sentence with the name of a phone in it. People give phones long names, and a title should stay within two lines.
/// Chinese has no spaces, but Latin letters and digits stand a little apart from it.
pub fn with_name(before: &str, name: &str, after: &str) -> String {
    let cut;
    let name = if name.chars().count() <= 14 {
        name
    } else {
        cut = format!("{}…", name.chars().take(13).collect::<String>().trim_end());
        &cut
    };
    let gap = |edge: Option<char>, beside: &str| {
        if !beside.is_empty() && edge.is_some_and(|c| c.is_ascii_alphanumeric()) { " " } else { "" }
    };
    [before, gap(name.chars().next(), before), name, gap(name.chars().last(), after), after].concat()
}

fn guide<'a>(hotspot: &'a HotspotStatus, phones: &'a [PhoneRow], joined: bool) -> Flow<'a> {
    let own = matches!(hotspot, HotspotStatus::Ready { .. } | HotspotStatus::Starting);
    let mut flow = Flow {
        done: Some(0),
        join: if own { "手机连上车机热点" } else { "车机连上手机热点" },
        hero: Hero::Phone(Mock::Press("开始投屏")),
        ..Flow::default()
    };
    let ready: Vec<&PhoneRow> = phones.iter().filter(|p| p.can_connect).collect();
    if let [phone] = ready[..] {
        flow.title = with_name("", &phone.name, "可以投屏");
        flow.body = "点“连接”开始。".into();
        flow.done = None;
        flow.hero = Hero::Phone(Mock::App("已准备好"));
        flow.buttons = vec![("连接", Button::Primary, UiAction::Connect(phone.device_id.clone()))];
    } else if !ready.is_empty() {
        flow.title = "选择要投屏的手机".into();
        flow.body = "点下面的“连接”开始。".into();
        flow.done = None;
        flow.hero = Hero::Phone(Mock::App("已准备好"));
        flow.strip = ready;
    } else if let Some(phone) = phones.iter().find(|p| p.present) {
        flow.title = with_name("", &phone.name, "已连上");
        flow.body = "在手机的 EVUI 里点“开始投屏”。".into();
        flow.done = Some(1);
    } else if joined {
        flow.title = "手机已连上热点".into();
        flow.body = "打开手机上的 EVUI，点“开始投屏”。使用 CarLife、CarWith 时直接打开它们。".into();
        flow.done = Some(1);
    } else {
        flow.strip = phones.iter().collect();
        match hotspot {
            HotspotStatus::Ready { ssid, passphrase, .. } => {
                (flow.title, flow.body) = match phones.first() {
                    Some(p) => (with_name("正在等", &p.name, ""), "手机会自动连上车机热点。没有连上时，用手机扫码。".into()),
                    None => (
                        "用手机扫码连接".into(),
                        "用相机或 Wi-Fi 设置里的扫一扫，连上车机热点。热点只用来投屏，不影响手机上网。".into(),
                    ),
                };
                flow.hero = Hero::Code { ssid, passphrase };
            }
            HotspotStatus::Starting => {
                flow.title = "热点正在启动".into();
                flow.body = "稍等几秒，这里会出现二维码。".into();
                flow.hero = Hero::CodeSoon;
            }
            HotspotStatus::Off => {
                flow.title = "开启车机 5 GHz 热点".into();
                flow.body = "无需打开手机个人热点。开启车机热点后，iPhone 连原车蓝牙自动拉起 CarPlay，安卓扫码即可投屏。".into();
                flow.done = None;
                flow.hero = Hero::Phone(Mock::App("等待开启热点"));
                flow.buttons = vec![("开启车机热点", Button::Primary, UiAction::EnableHotspot)];
            }
            HotspotStatus::Waiting(why) => {
                flow.title = "等待车机 Wi-Fi 就绪".into();
                flow.body = "打开车机顶部 Wi-Fi 后，车机 5 GHz 热点会自动开启（也可暂连手机个人热点使用 EVUI）。".into();
                flow.hero = Hero::Phone(Mock::Hotspot);
                flow.note = Some(why);
            }
            HotspotStatus::Unsupported(why) => {
                flow.title = "打开手机的个人热点".into();
                flow.body = "让车机的 Wi-Fi 连上它，再打开手机上的 EVUI。".into();
                flow.hero = Hero::Phone(Mock::Hotspot);
                flow.note = Some(why);
            }
        }
    }
    flow
}

fn draw_flow(c: &mut Canvas, t: &Theme, w: f32, h: f32, flow: &Flow) {
    let wide = w >= 1500.0;
    let pick = |wide_value: f32, split_value: f32| if wide { wide_value } else { split_value };
    let (margin, gap) = (pick(160.0, 64.0), pick(80.0, 56.0));
    let (title_size, body_size) = (pick(64.0, 50.0), pick(34.0, 30.0));
    let area = if flow.strip.is_empty() { h } else { h - 212.0 };
    let hero_w = if flow.strip.is_empty() { pick(480.0, 360.0) } else { pick(400.0, 340.0) };
    let text_w = w - margin * 2.0 - hero_w - gap;

    let lines = |s: &str, size: f32| wrap(s, size, text_w).len() as f32 * size * 1.5;
    let steps_h = 52.0 + 44.0 * 3.0 + 20.0 * 2.0;
    let total = lines(&flow.title, title_size) + 12.0 + lines(&flow.body, body_size)
        + flow.note.map_or(0.0, |n| 16.0 + lines(n, 28.0))
        + flow.done.map_or(0.0, |_| steps_h)
        + 52.0 + 92.0;
    let mut y = ((area - total) / 2.0).max(56.0);
    y = c.paragraph(&flow.title, margin, y, text_w, title_size, t.text) + 12.0;
    y = c.paragraph(&flow.body, margin, y, text_w, body_size, t.muted);
    if let Some(note) = flow.note {
        y = c.paragraph(note, margin, y + 16.0, text_w, 28.0, t.muted);
    }
    if let Some(done) = flow.done {
        y += 52.0;
        for (i, step) in steps(flow).iter().enumerate() {
            let circle = rounded(margin, y, 44.0, 44.0, 22.0);
            if i < done {
                c.fill(&circle, rgb(0x16, 0xA3, 0x67));
                let mut tick = PathBuilder::new();
                tick.move_to(margin + 13.0, y + 23.0);
                tick.line_to(margin + 19.5, y + 29.5);
                tick.line_to(margin + 31.0, y + 16.0);
                c.stroke(&tick.finish().expect("a tick"), Color::WHITE, 3.5);
            } else {
                c.fill(&circle, if i == done { *BRAND } else { with_alpha(t.text, 0.10) });
                let n = (i + 1).to_string();
                let color = if i == done { Color::WHITE } else { t.muted };
                c.label(&n, 24.0, [margin, y, 44.0, 44.0], color);
            }
            c.text(step, margin + 64.0, y, 30.0, if i == done { t.text } else { t.muted });
            y += 64.0;
        }
        y -= 20.0;
    }
    // The way out is next to the others, on every page.
    let away = ("收起", Button::Quiet, UiAction::Minimize);
    let count = flow.buttons.len() as f32 + 1.0;
    let button_w = ((text_w - 24.0 * (count - 1.0)) / count).min(260.0);
    for (i, (label, style, action)) in flow.buttons.iter().chain([&away]).enumerate() {
        c.button(label, margin + i as f32 * (button_w + 24.0), y + 52.0, button_w, 92.0, *style, t, action.clone());
    }

    let x = w - margin - hero_w;
    match &flow.hero {
        Hero::Code { ssid, passphrase } => {
            let top = ((area - hero_w - 110.0) / 2.0).max(112.0);
            c.qr(&wifi_qr_payload(ssid, passphrase), x, top, hero_w);
            let mut y = top + hero_w + 18.0;
            for (label, value) in [("热点", ssid), ("密码", passphrase)] {
                let lw = text_width(label, 26.0) + 14.0;
                let vx = x + (hero_w - lw - text_width(value, 32.0)) / 2.0;
                c.text(label, vx, y + 5.0, 26.0, t.muted);
                c.text(value, vx + lw, y, 32.0, t.text);
                y += 46.0;
            }
        }
        Hero::CodeSoon => {
            let top = ((area - hero_w - 110.0) / 2.0).max(112.0);
            c.fill(&rounded(x, top, hero_w, hero_w, 24.0), with_alpha(t.text, 0.08));
        }
        Hero::Phone(mock) => {
            let ph = if flow.strip.is_empty() { pick(600.0, 540.0) } else { 520.0 };
            let pw = pick(320.0, 290.0);
            draw_phone(c, t, x + (hero_w - pw) / 2.0, (area - ph) / 2.0, pw, ph, mock);
        }
    }

    if flow.strip.is_empty() {
        return;
    }
    let (columns, gap, row_h) = (if wide { 3 } else { 2 }, 24.0, 128.0);
    let (cw, y) = ((w - margin * 2.0 - gap * (columns as f32 - 1.0)) / columns as f32, h - row_h - 64.0);
    for (i, p) in flow.strip.iter().take(columns).enumerate() {
        let x = margin + i as f32 * (cw + gap);
        c.fill(&rounded(x, y, cw, row_h, 24.0), t.card);
        let button_w = 132.0;
        let has_button = p.can_connect || p.can_forget;
        let label_w = cw - 56.0 - if has_button { button_w + 20.0 } else { 0.0 };
        c.text(&ellipsize(&p.name, 34.0, label_w), x + 28.0, y + 18.0, 34.0, t.text);
        c.text(&ellipsize(&p.status, 26.0, label_w), x + 28.0, y + 70.0, 26.0, t.muted);
        let (bx, by) = (x + cw - button_w - 20.0, y + 26.0);
        if p.can_connect {
            c.button("连接", bx, by, button_w, 76.0, Button::Primary, t, UiAction::Connect(p.device_id.clone()));
        } else if p.can_forget {
            c.button("忘记", bx, by, button_w, 76.0, Button::Quiet, t, UiAction::Forget(p.device_id.clone()));
        }
    }
}

fn draw_phone(c: &mut Canvas, t: &Theme, x: f32, y: f32, w: f32, h: f32, mock: &Mock) {
    let frame = with_alpha(t.text, 0.28);
    let body = rounded(x + 3.0, y + 3.0, w - 6.0, h - 6.0, 50.0);
    c.fill(&body, t.card);
    c.stroke(&body, frame, 6.0);
    c.fill(&rounded(x + (w - 84.0) / 2.0, y + 20.0, 84.0, 10.0, 5.0), frame);
    let centred = |c: &mut Canvas, s: &str, y: f32, size: f32, color: Color| {
        c.text(s, x + (w - text_width(s, size)) / 2.0, y, size, color);
    };
    // Only a picture: not a hit target, and marked by the halo as the thing to press on the phone.
    let press = |c: &mut Canvas, label: &str, inset: f32, by: f32| {
        c.fill(&rounded(x + inset - 8.0, by - 8.0, w - inset * 2.0 + 16.0, 92.0, 30.0), with_alpha(*BRAND, 0.25));
        c.fill(&rounded(x + inset, by, w - inset * 2.0, 76.0, 22.0), *BRAND);
        centred(c, label, by + 18.0, 28.0, Color::WHITE);
    };
    match mock {
        Mock::App(line) | Mock::Press(line) => {
            let button = matches!(mock, Mock::Press(_));
            let top = y + h * if button { 0.25 } else { 0.34 };
            c.mark(x + (w - 92.0) / 2.0, top, 92.0);
            centred(c, "EVUI", top + 106.0, 30.0, t.text);
            if button {
                press(c, line, 32.0, y + h - 130.0);
            } else {
                centred(c, line, top + 154.0, 26.0, t.muted);
            }
        }
        Mock::Sign(sign, line) => {
            let (size, top) = (150.0, y + h * 0.29);
            draw_sign(c, t, x + (w - size) / 2.0, top, size, *sign);
            centred(c, line, top + size + 28.0, 28.0, t.text);
        }
        Mock::Allow => {
            let top = y + h - 340.0;
            c.fill(&rounded(x + 20.0, top, w - 40.0, 312.0, 32.0), t.background);
            centred(c, "允许此设备连接？", top + 26.0, 25.0, t.text);
            centred(c, "Tesla 车机", top + 70.0, 23.0, t.muted);
            c.text("记住此设备", x + 44.0, top + 128.0, 24.0, t.text);
            let (cx, cy) = (x + w - 76.0, top + 130.0);
            c.fill(&rounded(cx, cy, 32.0, 32.0, 16.0), *BRAND);
            let mut tick = PathBuilder::new();
            tick.move_to(cx + 9.0, cy + 16.5);
            tick.line_to(cx + 14.0, cy + 21.5);
            tick.line_to(cx + 23.0, cy + 11.5);
            c.stroke(&tick.finish().expect("a tick"), Color::WHITE, 3.0);
            press(c, "允许连接", 40.0, top + 206.0);
        }
        Mock::Hotspot => {
            let row = y + h * 0.4;
            c.text("个人热点", x + 34.0, row, 28.0, t.text);
            c.fill(&rounded(x + w - 114.0, row - 3.0, 80.0, 46.0, 23.0), *BRAND);
            c.fill(&rounded(x + w - 73.0, row + 2.0, 36.0, 36.0, 18.0), Color::WHITE);
        }
    }
}

fn draw_sign(c: &mut Canvas, t: &Theme, x: f32, y: f32, size: f32, sign: Sign) {
    let k = size / 120.0;
    let color = match sign {
        Sign::Heat => t.warning,
        Sign::Battery => rgb(0xE5, 0x53, 0x4B),
        _ => t.muted,
    };
    let at = |px: f32, py: f32| (x + px * k, y + py * k);
    let frame = |px, py, w: f32, h: f32, r: f32| rounded(at(px, py).0, at(px, py).1, w * k, h * k, r * k);
    let dot = |cx: f32, cy: f32, r: f32| frame(cx - r, cy - r, r * 2.0, r * 2.0, r);
    let width = 8.0 * k;
    let line = |points: &[(f32, f32)]| {
        let mut p = PathBuilder::new();
        for (i, (px, py)) in points.iter().enumerate() {
            let (px, py) = at(*px, *py);
            if i == 0 { p.move_to(px, py) } else { p.line_to(px, py) }
        }
        p.finish().expect("a line")
    };
    let arc = |from: (f32, f32), over: (f32, f32), to: (f32, f32)| {
        let (a, b, d) = (at(from.0, from.1), at(over.0, over.1), at(to.0, to.1));
        let mut p = PathBuilder::new();
        p.move_to(a.0, a.1);
        p.quad_to(b.0, b.1, d.0, d.1);
        p.finish().expect("an arc")
    };
    match sign {
        Sign::Link => {
            c.stroke(&arc((18.0, 52.0), (60.0, 14.0), (102.0, 52.0)), color, width);
            c.stroke(&arc((37.0, 72.0), (60.0, 52.0), (83.0, 72.0)), color, width);
            c.fill(&dot(60.0, 92.0, 8.0), color);
            c.stroke(&line(&[(26.0, 104.0), (94.0, 16.0)]), color, width);
        }
        Sign::Heat => {
            c.stroke(&frame(46.0, 10.0, 28.0, 74.0, 14.0), color, width);
            c.fill(&dot(60.0, 92.0, 20.0), color);
            c.fill(&frame(55.0, 44.0, 10.0, 44.0, 5.0), color);
        }
        Sign::Battery => {
            c.stroke(&frame(36.0, 22.0, 48.0, 86.0, 11.0), color, width);
            c.fill(&frame(50.0, 8.0, 20.0, 9.0, 3.0), color);
            c.fill(&frame(45.0, 86.0, 30.0, 13.0, 3.0), color);
        }
        Sign::Account => {
            c.stroke(&dot(60.0, 38.0, 20.0), color, width);
            c.stroke(&arc((22.0, 104.0), (22.0, 72.0), (60.0, 72.0)), color, width);
            c.stroke(&arc((60.0, 72.0), (98.0, 72.0), (98.0, 104.0)), color, width);
        }
        Sign::Update => {
            c.stroke(&line(&[(60.0, 86.0), (60.0, 22.0)]), color, width);
            c.stroke(&line(&[(34.0, 48.0), (60.0, 22.0), (86.0, 48.0)]), color, width);
            c.stroke(&line(&[(30.0, 104.0), (90.0, 104.0)]), color, width);
        }
    }
}

/// What the picture leaves free while the phone lays itself out anew.
pub fn backdrop(dark: bool) -> [u8; 3] {
    if dark { [0x14, 0x17, 0x1C] } else { [0xE4, 0xE9, 0xEF] }
}

/// As high as the tab the window is put away to: it is the same thing at the other end of its way. The presenter tells the
/// grip from what it opens by its width, and lets a finger miss it by a little.
const GRIP_SIZE: (f32, f32) = (28.0, TAB_SIZE.1 as f32);
/// What the grip opens comes out from behind it, and leaves the grip where it is.
const BESIDE_GRIP: f32 = 40.0;

fn grip_canvas(w: f32, h: f32, radius: f32, t: &Theme) -> Canvas {
    let mut c = edge_canvas(w, h, radius, true, t);
    c.fill(&rounded(10.0, (h - 56.0) / 2.0, 8.0, 56.0, 4.0), with_alpha(t.text, 0.9));
    c
}

pub fn render_edge(view: EdgeView, dark: bool) -> Rendered {
    let t = theme(dark);
    let whole = |c: &mut Canvas, w: f32, h: f32| c.hits.push((Rect::from_xywh(0.0, 0.0, w, h).expect("grip"), UiAction::OpenBar));
    match view {
        EdgeView::Hidden => Rendered::empty(),
        EdgeView::Grip => {
            let (w, h) = GRIP_SIZE;
            let mut c = grip_canvas(w, h, 16.0, t);
            whole(&mut c, w, h);
            c.finish()
        }
        EdgeView::Hint => {
            let [title, detail] = HINT_GRIP;
            let (w, h) = ((BESIDE_GRIP + text_width(title, 30.0).max(text_width(detail, 26.0)) + 32.0).ceil(), GRIP_SIZE.1);
            let mut c = grip_canvas(w, h, 28.0, t);
            c.text(title, BESIDE_GRIP, 20.0, 30.0, t.text);
            c.text(detail, BESIDE_GRIP, 66.0, 26.0, t.muted);
            whole(&mut c, w, h);
            c.finish()
        }
        EdgeView::Bar(bar) => render_bar(bar, t),
        EdgeView::Cluster(cluster) => render_side_cluster(cluster, t),
    }
}

pub fn render_overlay(view: OverlayView, dark: bool) -> Rendered {
    let t = theme(dark);
    match view {
        OverlayView::Hidden => Rendered::empty(),
        OverlayView::Silence(silence) => render_silence(silence, t),
        OverlayView::Switch(switch) => render_switch(switch, t),
        OverlayView::NoAnswer => render_note(Glyph::Waves, t.warning, NO_ANSWER, &[], t),
        OverlayView::QuickSettings(qs) => render_quick_settings(qs, t),
        OverlayView::DebugHud(stats) => render_debug_hud(stats, t),
    }
}

fn render_quick_settings(qs: QuickSettingsView, t: &Theme) -> Rendered {
    let (w, h) = (472.0f32, 548.0f32);
    let mut c = Canvas::new(w as u32, h as u32);
    let bg = with_alpha(t.card, 0.96);
    let border = with_alpha(t.text, 0.16);
    let seg_bg = with_alpha(t.text, 0.07);
    let pad = 20.0f32;
    let inner_w = w - pad * 2.0;

    c.fill(&rounded(1.0, 1.0, w - 2.0, h - 2.0, 24.0), bg);
    c.stroke(&rounded(1.0, 1.0, w - 2.0, h - 2.0, 24.0), border, 1.5);

    // Header + Close X
    c.text("投屏快捷设置", pad, 18.0, 26.0, t.text);
    let close_rect = Rect::from_xywh(w - pad - 44.0, 14.0, 44.0, 38.0).expect("qs close");
    c.fill(&rounded(close_rect.left(), close_rect.top(), close_rect.width(), close_rect.height(), 12.0), seg_bg);
    c.label("×", 26.0, [close_rect.left(), close_rect.top(), close_rect.width(), close_rect.height()], t.muted);
    c.hits.push((close_rect, UiAction::CloseQuickSettings));

    let draw_seg_row = |c: &mut Canvas,
                        y: f32,
                        items: &[(&str, bool, Option<UiAction>)],
                        row_h: f32| {
        let gap = 8.0f32;
        let count = items.len() as f32;
        let bw = (inner_w - gap * (count - 1.0)) / count;
        for (i, (label, active, act)) in items.iter().enumerate() {
            let bx = pad + i as f32 * (bw + gap);
            let fill = if *active {
                *BRAND
            } else if act.is_none() {
                with_alpha(t.text, 0.04)
            } else {
                seg_bg
            };
            let fg = if *active {
                Color::WHITE
            } else if act.is_none() {
                with_alpha(t.text, 0.34)
            } else {
                t.text
            };
            c.fill(&rounded(bx, y, bw, row_h, 13.0), fill);
            c.label(label, 19.0, [bx, y, bw, row_h], fg);
            if let Some(a) = act {
                c.hits.push((Rect::from_xywh(bx, y, bw, row_h).expect("qs seg"), a.clone()));
            }
        }
    };

    // 1. Display Layout (live)
    c.text("显示方式（即时生效）", pad, 68.0, 17.0, t.muted);
    let can_wide = qs.width == Width::Free;
    draw_seg_row(
        &mut c,
        94.0,
        &[
            (
                "纯净全屏",
                qs.layout == HeadunitViewportLayout::FullWidth,
                can_wide.then_some(UiAction::SetLayout(HeadunitViewportLayout::FullWidth)),
            ),
            (
                "侧栏仪表",
                qs.layout == HeadunitViewportLayout::SideCluster,
                can_wide.then_some(UiAction::SetLayout(HeadunitViewportLayout::SideCluster)),
            ),
            (
                "原车分屏",
                qs.layout == HeadunitViewportLayout::RightSplit,
                Some(UiAction::SetLayout(HeadunitViewportLayout::RightSplit)),
            ),
        ],
        48.0,
    );

    // 2. Day / Night Mode (live)
    c.text("外观日夜（即时生效）", pad, 158.0, 17.0, t.muted);
    draw_seg_row(
        &mut c,
        184.0,
        &[
            ("跟随车机", qs.night_mode == CarPlayNightMode::Auto, Some(UiAction::SetNightMode(CarPlayNightMode::Auto))),
            ("始终浅色", qs.night_mode == CarPlayNightMode::Light, Some(UiAction::SetNightMode(CarPlayNightMode::Light))),
            ("始终深色", qs.night_mode == CarPlayNightMode::Dark, Some(UiAction::SetNightMode(CarPlayNightMode::Dark))),
        ],
        48.0,
    );

    // 3. CarPlay DPI Scaling (- / value / + + quick presets)
    let dpi_tag = if qs.dpi <= 124 {
        "紧凑"
    } else if qs.dpi <= 164 {
        "标准"
    } else if qs.dpi <= 198 {
        "大图标"
    } else {
        "超大"
    };
    c.text("显示缩放 / DPI（重连 CarPlay 生效）", pad, 248.0, 17.0, t.muted);
    let step_y = 274.0f32;
    let step_h = 46.0f32;
    let btn_w = 76.0f32;
    let minus_dpi = qs.dpi.saturating_sub(10).max(MIN_CARPLAY_DPI);
    let plus_dpi = (qs.dpi + 10).min(MAX_CARPLAY_DPI);
    c.fill(&rounded(pad, step_y, btn_w, step_h, 13.0), seg_bg);
    c.label("−", 26.0, [pad, step_y, btn_w, step_h], t.text);
    c.hits.push((Rect::from_xywh(pad, step_y, btn_w, step_h).expect("dpi minus"), UiAction::SetCarplayDpi(minus_dpi)));

    let mid_x = pad + btn_w + 10.0;
    let mid_w = inner_w - (btn_w + 10.0) * 2.0;
    c.fill(&rounded(mid_x, step_y, mid_w, step_h, 13.0), with_alpha(t.text, 0.05));
    let dpi_str = format!("{} DPI · {}", qs.dpi, dpi_tag);
    c.label(&dpi_str, 20.0, [mid_x, step_y, mid_w, step_h], t.text);

    let plus_x = w - pad - btn_w;
    c.fill(&rounded(plus_x, step_y, btn_w, step_h, 13.0), seg_bg);
    c.label("+", 26.0, [plus_x, step_y, btn_w, step_h], t.text);
    c.hits.push((Rect::from_xywh(plus_x, step_y, btn_w, step_h).expect("dpi plus"), UiAction::SetCarplayDpi(plus_dpi)));

    draw_seg_row(
        &mut c,
        328.0,
        &[
            ("紧凑 110", qs.dpi == 110, Some(UiAction::SetCarplayDpi(110))),
            ("标准 142", qs.dpi == 142, Some(UiAction::SetCarplayDpi(142))),
            ("大图标 185", qs.dpi == 185, Some(UiAction::SetCarplayDpi(185))),
            ("超大 210", qs.dpi == 210, Some(UiAction::SetCarplayDpi(210))),
        ],
        38.0,
    );

    // 4. CarPlay Dock Position
    c.text("CarPlay Dock 栏位置（重连 CarPlay 生效）", pad, 382.0, 17.0, t.muted);
    draw_seg_row(
        &mut c,
        408.0,
        &[
            ("跟随", qs.dock == CarPlayDockPosition::Auto, Some(UiAction::SetCarplayDock(CarPlayDockPosition::Auto))),
            ("靠左", qs.dock == CarPlayDockPosition::Left, Some(UiAction::SetCarplayDock(CarPlayDockPosition::Left))),
            ("靠右", qs.dock == CarPlayDockPosition::Right, Some(UiAction::SetCarplayDock(CarPlayDockPosition::Right))),
            ("底部", qs.dock == CarPlayDockPosition::Bottom, Some(UiAction::SetCarplayDock(CarPlayDockPosition::Bottom))),
        ],
        46.0,
    );

    // 5. Footer Actions: Reconnect CarPlay / Full Settings
    let foot_y = 474.0f32;
    let foot_h = 54.0f32;
    if qs.is_carplay {
        let left_w = 236.0f32;
        let right_w = inner_w - left_w - 10.0;
        let btn_style = if qs.reconnect_needed { Button::Primary } else { Button::Quiet };
        c.button_sized(
            if qs.reconnect_needed { "重连 CarPlay 生效" } else { "重连 CarPlay" },
            20.0,
            pad,
            foot_y,
            left_w,
            foot_h,
            btn_style,
            t,
            UiAction::ReconnectCarplay,
        );
        c.button_sized(
            "打开完整设置",
            20.0,
            pad + left_w + 10.0,
            foot_y,
            right_w,
            foot_h,
            Button::Quiet,
            t,
            UiAction::Minimize,
        );
    } else {
        c.button_sized(
            "收起并打开完整设置",
            21.0,
            pad,
            foot_y,
            inner_w,
            foot_h,
            Button::Quiet,
            t,
            UiAction::Minimize,
        );
    }

    c.finish()
}

fn render_debug_hud(s: DebugHudStats, t: &Theme) -> Rendered {
    let (w, h) = (324.0f32, 178.0f32);
    let mut c = Canvas::new(w as u32, h as u32);

    // Translucent frosted telemetry card (always high-contrast dark slate so it reads cleanly over bright maps)
    let bg = Color::from_rgba8(14, 18, 26, 224);
    let panel = Color::from_rgba8(255, 255, 255, 16);
    let border = Color::from_rgba8(255, 255, 255, 36);
    let fg = rgb(0xF3, 0xF5, 0xFA);
    let muted = rgb(0x98, 0xA2, 0xB3);
    c.fill(&rounded(1.0, 1.0, w - 2.0, h - 2.0, 20.0), bg);
    c.stroke(&rounded(1.0, 1.0, w - 2.0, h - 2.0, 20.0), border, 1.5);

    // Header row: protocol pill + VA-API + codec/res + Close pill
    let proto = match s.protocol {
        0 => "CarPlay",
        1 => "AA",
        3 => "CarLife",
        _ => "EVUI",
    };
    let codec = if s.codec_hevc { "H.265" } else { "H.264" };
    let res = if s.width > 0 && s.height > 0 {
        format!("{codec} {}×{}", s.width, s.height)
    } else {
        format!("{codec} VA-API")
    };
    c.fill(&rounded(12.0, 10.0, 74.0, 24.0, 8.0), with_alpha(*BRAND, 0.85));
    c.label(proto, 14.0, [12.0, 10.0, 74.0, 24.0], Color::WHITE);
    c.text(&format!("VA-API · {res}"), 94.0, 13.0, 14.0, muted);

    // Close tap button (generous hit area in top-right)
    c.fill(&rounded(w - 50.0, 8.0, 38.0, 28.0, 9.0), Color::from_rgba8(255, 255, 255, 24));
    c.label("×", 20.0, [w - 50.0, 8.0, 38.0, 28.0], fg);
    c.hits.push((Rect::from_xywh(w - 58.0, 0.0, 58.0, 44.0).expect("hud close"), UiAction::CloseDebugHud));

    // Helper for 20-sample sparkline chart
    let draw_spark = |c: &mut Canvas, x: f32, y: f32, sw: f32, sh: f32, samples: &[u8; 20], max_v: f32, color: Color| {
        c.fill(&rounded(x, y, sw, sh, 8.0), panel);
        let step = (sw - 12.0) / 19.0;
        let mut pb = PathBuilder::new();
        for (i, &val) in samples.iter().enumerate() {
            let px = x + 6.0 + i as f32 * step;
            let norm = (f32::from(val) / max_v).clamp(0.0, 1.0);
            let py = y + sh - 5.0 - norm * (sh - 10.0);
            if i == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
        if let Some(path) = pb.finish() {
            c.stroke(&path, color, 2.4);
        }
    };

    // Row 1: FPS readout + 10s sparkline
    let fps_color = if s.fps >= 50 {
        rgb(0x34, 0xD3, 0x99)
    } else if s.fps >= 28 {
        rgb(0xFB, 0xBF, 0x24)
    } else {
        t.danger
    };
    c.text(&format!("{}", s.fps), 14.0, 44.0, 30.0, fps_color);
    c.text("fps", 58.0, 56.0, 14.0, muted);
    c.text("帧率 10s", 14.0, 77.0, 12.5, muted);
    draw_spark(&mut c, 108.0, 44.0, w - 120.0, 44.0, &s.fps_hist, 65.0, fps_color);

    // Row 2: Latency readout + 10s sparkline
    let lat_color = if s.latency_ms <= 45 {
        rgb(0x60, 0xA5, 0xFA)
    } else if s.latency_ms <= 100 {
        rgb(0xFB, 0xBF, 0x24)
    } else {
        t.danger
    };
    c.text(&format!("{}", s.latency_ms), 14.0, 96.0, 28.0, lat_color);
    c.text("ms", 64.0, 107.0, 14.0, muted);
    c.text("延迟 10s", 14.0, 128.0, 12.5, muted);
    draw_spark(&mut c, 108.0, 96.0, w - 120.0, 42.0, &s.lat_hist, 150.0, lat_color);

    // Footer bar: bitrate, drop%, link status
    let link_txt = match s.link_health {
        0 => "链路优",
        1 => "信号弱",
        _ => "无响应",
    };
    let link_col = match s.link_health {
        0 => rgb(0x34, 0xD3, 0x99),
        1 => rgb(0xFB, 0xBF, 0x24),
        _ => t.danger,
    };
    let foot = format!(
        "码率 {}.{} Mbps · 丢帧 {}%",
        s.bitrate_tenths_mbps / 10,
        s.bitrate_tenths_mbps % 10,
        s.dropped_pct
    );
    c.text(&foot, 14.0, 150.0, 14.0, muted);
    let lw = text_width(link_txt, 14.0);
    c.text(link_txt, w - 14.0 - lw, 150.0, 14.0, link_col);
    c.finish()
}

/// How much of the screen the window takes, drawn as a small screen.
#[derive(Clone, Copy)]
enum Glyph {
    Full,
    Cluster,
    Split,
    Away,
    Settings,
    PhoneOff,
    Mute,
    Sound,
    Waves,
}

fn render_silence(silence: Silence, t: &Theme) -> Rendered {
    let [title, detail, _] = silence.words();
    let buttons: &[_] = if silence == Silence::OtherSource {
        &[("不用", Button::Quiet, UiAction::KnowSilence), ("切过来", Button::Primary, UiAction::HearPhone)]
    } else {
        &[("知道了", Button::Quiet, UiAction::KnowSilence)]
    };
    render_note(Glyph::Mute, t.warning, [title, detail], buttons, t)
}

fn render_switch(switch: Switch, t: &Theme) -> Rendered {
    let words = switch.words();
    match switch {
        Switch::Asked => render_note(Glyph::Sound, t.blue, words, &[], t),
        Switch::Done => render_note(Glyph::Sound, t.good, words, &[], t),
        Switch::Failed => render_note(Glyph::Mute, t.warning, words, &[("知道了", Button::Quiet, UiAction::KnowSilence)], t),
    }
}

fn render_note(glyph: Glyph, color: Color, [title, detail]: [&str; 2], buttons: &[(&str, Button, UiAction)], t: &Theme) -> Rendered {
    let (w, text_x, button_w, pad) = (780.0, 104.0, 140.0, 24.0);
    let taken = buttons.len() as f32 * (button_w + 12.0) + 8.0;
    let room = w - text_x - taken - pad;
    let h = pad * 2.0 + 48.0 + wrap(detail, 26.0, room).len() as f32 * 26.0 * 1.45;
    let mut c = Canvas::new(w as u32, h as u32);
    float(&mut c, 0.0, w, h, 36.0, t);
    c.glyph(glyph, 28.0, (h - 44.0) / 2.0, color);
    c.text(title, text_x, pad - 4.0, 32.0, t.text);
    c.paragraph(detail, text_x, pad + 48.0, room, 26.0, t.muted);
    let mut x = w - taken;
    for (label, style, action) in buttons {
        c.button(label, x, (h - 80.0) / 2.0, button_w, 80.0, *style, t, action.clone());
        x += button_w + 12.0;
    }
    c.finish()
}

fn render_bar(bar: Bar, t: &Theme) -> Rendered {
    let (cell_w, cell_h, pad, gap) = (132.0, 112.0, 12.0, 8.0);
    let idle = |on: bool| if on { Color::WHITE } else { t.text };
    let later = |when| (Glyph::Full, when, with_alpha(t.text, 0.5), None, None);
    let full = bar.layout == HeadunitViewportLayout::FullWidth;
    let cluster = bar.layout == HeadunitViewportLayout::SideCluster;
    let split = bar.layout == HeadunitViewportLayout::RightSplit;
    let mut cells = Vec::new();
    match bar.width {
        Width::Free => {
            cells.push((Glyph::Cluster, "侧边仪表", idle(cluster), cluster.then_some(*BRAND), Some(UiAction::SetLayout(HeadunitViewportLayout::SideCluster))));
            cells.push((Glyph::Full, "全屏", idle(full), full.then_some(*BRAND), Some(UiAction::SetLayout(HeadunitViewportLayout::FullWidth))));
        }
        Width::WhenParked => cells.push(later("需车速")),
        Width::WhenBrakeReleased => cells.push(later("松开刹车")),
        Width::WhenSideways => cells.push(later("横屏可用")),
    }
    cells.push((Glyph::Split, "半屏", idle(split), split.then_some(*BRAND), Some(UiAction::SetLayout(HeadunitViewportLayout::RightSplit))));
    cells.push((Glyph::Settings, "设置", t.text, None, Some(UiAction::ToggleQuickSettings)));
    cells.push((Glyph::Away, "收起", t.text, None, Some(UiAction::Minimize)));
    let divider_at = cells.len();
    match bar.disconnect {
        Disconnect::Unavailable => {}
        Disconnect::Offered => cells.push((Glyph::PhoneOff, "断开", t.danger, None, Some(UiAction::AskDisconnect))),
        Disconnect::Asked => cells.push((Glyph::PhoneOff, "确认断开", Color::WHITE, Some(rgb(0xD9, 0x3A, 0x30)), Some(UiAction::Disconnect))),
    }
    let rule = if cells.len() > divider_at { 10.0 } else { 0.0 };
    let w = BESIDE_GRIP + cell_w * cells.len() as f32 + gap * (cells.len() as f32 - 1.0) + rule + pad;
    let h = cell_h + pad * 2.0 + if bar.hint_switches { 88.0 } else if bar.hint.is_some() { 48.0 } else { 0.0 };
    let mut c = grip_canvas(w, h, 36.0, t);
    c.hits.push((Rect::from_xywh(0.0, 0.0, BESIDE_GRIP, h).expect("grip"), UiAction::CloseBar));
    let mut x = BESIDE_GRIP;
    for (i, (glyph, label, color, back, action)) in cells.into_iter().enumerate() {
        if i == divider_at && rule > 0.0 {
            c.fill(&rounded(x - gap / 2.0 + 4.0, pad + 18.0, 2.0, cell_h - 36.0, 1.0), with_alpha(t.text, 0.16));
            x += rule;
        }
        if let Some(back) = back {
            c.fill(&rounded(x, pad, cell_w, cell_h, 26.0), back);
        }
        c.glyph(glyph, x + (cell_w - 52.0) / 2.0, pad + 13.0, color);
        c.text(label, x + (cell_w - text_width(label, 25.0)) / 2.0, pad + 65.0, 25.0, color);
        if let Some(action) = action {
            c.hits.push((Rect::from_xywh(x, pad, cell_w, cell_h).expect("bar cell"), action));
        }
        x += cell_w + gap;
    }
    if let (true, Some(hint)) = (bar.hint_switches, bar.hint) {
        c.button_sized(hint, 26.0, BESIDE_GRIP, pad + cell_h + 12.0, w - BESIDE_GRIP - pad, 76.0, Button::Primary, t, UiAction::HearPhone);
    } else if let Some(hint) = bar.hint {
        c.text(hint, BESIDE_GRIP + (w - BESIDE_GRIP - pad - text_width(hint, 26.0)) / 2.0, pad + cell_h + 6.0, 26.0, t.muted);
    }
    c.finish()
}

/// Width in pixels of the flush minimalist digital side cluster strip (`190 × 1040`).
pub const SIDE_CLUSTER_WIDTH: u32 = 190;
pub const SIDE_CLUSTER_HEIGHT: u32 = 1040;

fn render_side_cluster(sc: SideCluster, t: &Theme) -> Rendered {
    let (w, h) = (SIDE_CLUSTER_WIDTH as f32, SIDE_CLUSTER_HEIGHT as f32);
    let mut c = Canvas::new(SIDE_CLUSTER_WIDTH, SIDE_CLUSTER_HEIGHT);
    c.map.fill(t.background);

    // 0. Inner edge hairline + vertical power / regen filament along the seam (zero horizontal clutter)
    let seam_x = if sc.right_hand_drive { 0.0 } else { w - 1.0 };
    c.fill(&rounded(seam_x, 0.0, 1.0, h, 0.0), with_alpha(t.text, 0.10));
    let fil_x = if sc.right_hand_drive { 1.5 } else { w - 4.0 };
    let (fil_top, fil_mid, fil_bot) = (96.0, 440.0, 784.0);
    c.fill(&rounded(fil_x, fil_top, 2.5, fil_bot - fil_top, 1.25), with_alpha(t.text, 0.06));
    if let Some(kw) = sc.power_kw {
        if kw > 0 {
            let frac = (f32::from(kw) / 120.0).clamp(0.03, 1.0);
            let len = (fil_mid - fil_top) * frac;
            c.fill(&rounded(fil_x, fil_mid - len, 2.5, len, 1.25), with_alpha(t.text, 0.78));
        } else if kw < 0 {
            let frac = (f32::from(kw.unsigned_abs()) / 70.0).clamp(0.04, 1.0);
            let len = (fil_bot - fil_mid) * frac;
            c.fill(&rounded(fil_x, fil_mid, 2.5, len, 1.25), t.good);
        }
    }

    // 1. Clean typographic P / R / N / D strip at top (`y = 26..62`)
    let gears = [
        (VehicleGear::Park, "P"),
        (VehicleGear::Reverse, "R"),
        (VehicleGear::Neutral, "N"),
        (VehicleGear::Drive, "D"),
    ];
    for (i, (g, label)) in gears.into_iter().enumerate() {
        let gx = 19.0 + i as f32 * 39.0;
        let gy = 26.0;
        if g == sc.gear {
            let pill_bg = if g == VehicleGear::Reverse {
                with_alpha(t.danger, 0.22)
            } else {
                with_alpha(t.text, 0.13)
            };
            let fg = if g == VehicleGear::Reverse { t.danger } else { t.text };
            c.fill(&rounded(gx, gy, 35.0, 34.0, 9.0), pill_bg);
            c.label(label, 22.0, [gx, gy, 35.0, 34.0], fg);
        } else {
            c.label(label, 20.0, [gx, gy, 35.0, 34.0], with_alpha(t.text, 0.26));
        }
    }

    // 2. Turn signal chevrons (`y = 78..102`, crisp minimal vector chevrons)
    let draw_chevron = |c: &mut Canvas, left: bool, active: bool| {
        let color = if active { t.good } else { with_alpha(t.text, 0.11) };
        let cx = if left { 34.0 } else { w - 34.0 };
        let dir = if left { -1.0 } else { 1.0 };
        let mut p = PathBuilder::new();
        p.move_to(cx - dir * 7.0, 80.0);
        p.line_to(cx + dir * 7.0, 90.0);
        p.line_to(cx - dir * 7.0, 100.0);
        if let Some(path) = p.finish() {
            c.stroke(&path, color, if active { 4.0 } else { 2.8 });
        }
    };
    draw_chevron(&mut c, true, sc.left_turn_signal);
    draw_chevron(&mut c, false, sc.right_turn_signal);

    // 3. Hero glanceable speedometer (`82px` tabular digits, zero visual noise)
    let speed_str = match sc.speed {
        Some(v) => v.to_string(),
        None if sc.gear == VehicleGear::Park => "0".to_owned(),
        None => "--".to_owned(),
    };
    c.label(&speed_str, 82.0, [0.0, 106.0, w, 96.0], t.text);
    let unit_str = if sc.speed_unit_mph { "mph" } else { "km/h" };
    let sub_line = match sc.power_kw {
        Some(kw) if kw > 0 => format!("{unit_str} · +{kw} kW"),
        Some(kw) if kw < 0 => format!("{unit_str} · {kw} kW"),
        _ => unit_str.to_owned(),
    };
    let sub_color = if sc.power_kw.is_some_and(|k| k < 0) { t.good } else { t.muted };
    c.label(&sub_line, 18.0, [0.0, 204.0, w, 26.0], sub_color);

    // 4. Side-by-side circular Autopilot / FSD & Speed-Limit badges (`y = 296..396`)
    let eff_ap = if sc.autopilot_mode.is_engaged() {
        sc.autopilot_mode
    } else if sc.autopilot_active {
        AutopilotMode::Autosteer
    } else {
        AutopilotMode::Off
    };
    let has_limit = sc.speed_limit.is_some();
    let ap_cx = if has_limit { 58.0 } else { w / 2.0 };
    let lim_cx = if eff_ap.is_engaged() || sc.cruise_set.is_some() { 132.0 } else { w / 2.0 };
    let badge_cy = 330.0;

    // Autopilot / FSD circle (cyan for FSD, sapphire for AP/ACC, subtle wheel ring when manual)
    let wr = 27.0;
    let fsd_col = rgb(0x06, 0xB6, 0xD4);
    if eff_ap.is_engaged() {
        let badge_col = if eff_ap == AutopilotMode::Fsd { fsd_col } else { *BRAND };
        c.fill(&rounded(ap_cx - wr, badge_cy - wr, wr * 2.0, wr * 2.0, wr), badge_col);
        if let Some(set) = sc.cruise_set {
            c.label(&set.to_string(), 22.0, [ap_cx - wr, badge_cy - wr, wr * 2.0, wr * 2.0], Color::WHITE);
        } else {
            let short = match eff_ap {
                AutopilotMode::Fsd => "FSD",
                AutopilotMode::Tacc => "ACC",
                _ => "AP",
            };
            c.label(short, 18.0, [ap_cx - wr, badge_cy - wr, wr * 2.0, wr * 2.0], Color::WHITE);
        }
        let pill_txt = match eff_ap {
            AutopilotMode::Fsd => "FSD 领航",
            AutopilotMode::Tacc => "ACC 定速",
            _ => "AP 巡航",
        };
        c.fill(&rounded(28.0, 372.0, w - 56.0, 28.0, 14.0), with_alpha(badge_col, 0.18));
        c.label(pill_txt, 15.0, [28.0, 372.0, w - 56.0, 28.0], badge_col);
    } else {
        let ring = with_alpha(t.text, 0.20);
        c.stroke(&rounded(ap_cx - 21.0, badge_cy - 21.0, 42.0, 42.0, 21.0), ring, 3.0);
        let mut spokes = PathBuilder::new();
        spokes.move_to(ap_cx - 17.0, badge_cy - 1.5);
        spokes.line_to(ap_cx + 17.0, badge_cy - 1.5);
        spokes.move_to(ap_cx, badge_cy - 1.5);
        spokes.line_to(ap_cx, badge_cy + 18.0);
        if let Some(path) = spokes.finish() {
            c.stroke(&path, ring, 2.8);
        }
    }

    if let Some(limit) = sc.speed_limit {
        let lr = 27.0;
        let over = sc.speed.is_some_and(|s| s > limit.saturating_add(3));
        c.fill(&rounded(lim_cx - lr, badge_cy - lr, lr * 2.0, lr * 2.0, lr), Color::WHITE);
        c.stroke(
            &rounded(lim_cx - lr, badge_cy - lr, lr * 2.0, lr * 2.0, lr),
            if over { t.danger } else { rgb(0xE0, 0x43, 0x43) },
            if over { 5.5 } else { 4.5 },
        );
        c.label(&limit.to_string(), 22.0, [lim_cx - lr, badge_cy - lr, lr * 2.0, lr * 2.0], rgb(0x12, 0x15, 0x1B));
    }

    // 5. Minimalist Battery SOC + Range + Slim Progress Bar (`y = 486..576`)
    if let Some(soc) = sc.soc_percent {
        let soc_color = if sc.charging {
            t.good
        } else if soc < 20 {
            t.warning
        } else {
            t.text
        };
        let range_part = sc.rated_range_km.map(|km| {
            let u = if sc.speed_unit_mph { "mi" } else { "km" };
            format!("{km} {u}")
        });
        c.text(&format!("{soc}%"), 24.0, 488.0, 28.0, soc_color);
        if let Some(r_txt) = &range_part {
            let rw = text_width(r_txt, 19.0);
            c.text(r_txt, (w - 24.0 - rw).max(96.0), 495.0, 19.0, t.muted);
        }
        let (bx, by, bw, bh) = (24.0, 532.0, w - 48.0, 6.0);
        c.fill(&rounded(bx, by, bw, bh, 3.0), with_alpha(t.text, 0.11));
        let fill_w = (bw * (f32::from(soc.min(100)) / 100.0)).max(6.0);
        let bar_col = if sc.charging || soc >= 20 { t.good } else { t.warning };
        c.fill(&rounded(bx, by, fill_w, bh, 3.0), bar_col);
    }

    if sc.link_weak {
        c.fill(&rounded(24.0, 730.0, w - 48.0, 32.0, 10.0), with_alpha(t.warning, 0.14));
        c.label("无线信号较弱", 16.0, [24.0, 730.0, w - 48.0, 32.0], t.warning);
    }

    // Direct in-projection Quick Settings button (`y = 776..828`)
    let tile_bg = with_alpha(t.text, 0.07);
    c.fill(&rounded(16.0, 776.0, 158.0, 52.0, 15.0), tile_bg);
    c.label("快捷设置", 18.0, [16.0, 776.0, 158.0, 52.0], t.text);
    c.hits.push((Rect::from_xywh(16.0, 776.0, 158.0, 52.0).expect("cluster settings"), UiAction::ToggleQuickSettings));

    // 6. Sleek 2x2 Tactile Icon Dock (`y = 842..1008`) — replaces the 4 stacked boxy debug buttons
    let draw_dock_tile = |c: &mut Canvas,
                          tx: f32,
                          ty: f32,
                          tw: f32,
                          th: f32,
                          glyph: Glyph,
                          caption: &str,
                          bg: Color,
                          fg: Color,
                          action: UiAction| {
        c.fill(&rounded(tx, ty, tw, th, 16.0), bg);
        c.glyph(glyph, tx + (tw - 52.0) / 2.0, ty + 6.0, fg);
        c.label(caption, 15.0, [tx, ty + 48.0, tw, 22.0], with_alpha(fg, 0.88));
        c.hits.push((Rect::from_xywh(tx, ty, tw, th).expect("dock tile"), action));
    };

    let tile_bg = with_alpha(t.text, 0.07);
    let _ = tile_bg;
    draw_dock_tile(
        &mut c,
        16.0,
        842.0,
        74.0,
        74.0,
        Glyph::Split,
        "分屏",
        tile_bg,
        t.text,
        UiAction::SetLayout(HeadunitViewportLayout::RightSplit),
    );
    draw_dock_tile(
        &mut c,
        100.0,
        842.0,
        74.0,
        74.0,
        Glyph::Full,
        "全屏",
        tile_bg,
        t.text,
        UiAction::SetLayout(HeadunitViewportLayout::FullWidth),
    );

    match sc.disconnect {
        Disconnect::Unavailable => {
            draw_dock_tile(
                &mut c,
                16.0,
                926.0,
                158.0,
                74.0,
                Glyph::Away,
                "收起",
                tile_bg,
                t.text,
                UiAction::Minimize,
            );
        }
        Disconnect::Offered => {
            draw_dock_tile(
                &mut c,
                16.0,
                926.0,
                74.0,
                74.0,
                Glyph::Away,
                "收起",
                tile_bg,
                t.text,
                UiAction::Minimize,
            );
            draw_dock_tile(
                &mut c,
                100.0,
                926.0,
                74.0,
                74.0,
                Glyph::PhoneOff,
                "断开",
                with_alpha(t.danger, 0.14),
                t.danger,
                UiAction::AskDisconnect,
            );
        }
        Disconnect::Asked => {
            draw_dock_tile(
                &mut c,
                16.0,
                926.0,
                74.0,
                74.0,
                Glyph::Away,
                "收起",
                tile_bg,
                t.text,
                UiAction::Minimize,
            );
            draw_dock_tile(
                &mut c,
                100.0,
                926.0,
                74.0,
                74.0,
                Glyph::PhoneOff,
                "确认",
                rgb(0xD9, 0x3A, 0x30),
                Color::WHITE,
                UiAction::Disconnect,
            );
        }
    }

    c.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<PhoneRow> {
        vec![
            PhoneRow {
                device_id: "a".into(),
                name: "小米 17 Pro Max 工作手机备用机器名字很长".into(),
                status: "请在手机上打开投屏".into(),
                present: true,
                can_connect: false,
                can_forget: false,
            },
            PhoneRow {
                device_id: "b".into(),
                name: "OPPO Find X9".into(),
                status: "已连上车机".into(),
                present: true,
                can_connect: true,
                can_forget: true,
            },
            PhoneRow {
                device_id: "c".into(),
                name: "华为 Mate".into(),
                status: "不在车上".into(),
                present: false,
                can_connect: false,
                can_forget: true,
            },
        ]
    }

    /// `EVUI_UI_DUMP=/some/dir cargo test ui::` writes every screen as PNG for review.
    #[test]
    fn every_screen_renders_with_tappable_controls_inside_the_window() {
        let hs = HotspotStatus::Ready { ssid: "EVUI-KXQM".into(), passphrase: "4820193756".into(), channel: 149 };
        let off = HotspotStatus::Waiting("车机 Wi-Fi 没有打开。打开后热点会自动恢复".into());
        let guide = |hotspot: &HotspotStatus, phones: &[PhoneRow], joined| FullView::Guide { hotspot: hotspot.clone(), phones: phones.to_vec(), joined };
        let mut views = vec![
            ("guide-scan", guide(&hs, &[], false)),
            ("guide-waiting-for", guide(&hs, &rows()[2..], false)),
            ("guide-joined", guide(&hs, &rows()[2..], true)),
            ("guide-open", guide(&hs, &rows()[..1], true)),
            ("guide-one", guide(&hs, &rows()[..2], true)),
            ("guide-choose", guide(&hs, &[rows()[1].clone(), PhoneRow { can_connect: true, ..rows()[0].clone() }], true)),
            ("guide-no-ap", guide(&off, &rows()[2..], false)),
            ("guide-off", guide(&HotspotStatus::Off, &rows()[2..], false)),
            ("guide-starting", guide(&HotspotStatus::Starting, &[], false)),
            ("tab", FullView::Tab("投屏中")),
            ("tab-thin", FullView::ThinTab(Lamp::Off)),
            ("tab-thin-projecting", FullView::ThinTab(Lamp::Projecting)),
            ("tab-thin-trouble", FullView::ThinTab(Lamp::Trouble)),
            ("notice", FullView::Notice { title: "请在手机上点“允许连接”".into(), detail: rows()[0].name.clone() }),
            ("approval", FullView::Approval { name: "小米 17".into() }),
        ];
        let name = || "小米 17".to_owned();
        let quota = "该账号今日试用已结束，明日 00:00 恢复，可兑换卡密继续使用。";
        views.extend([
            ("connecting", FullView::Connecting { name: name(), effort: Effort::First }),
            ("connecting-again", FullView::Connecting { name: name(), effort: Effort::Again }),
            ("connecting-struggling", FullView::Connecting { name: rows()[0].name.clone(), effort: Effort::Struggling }),
            ("waiting-soon", FullView::WaitingPicture { name: name(), wait: Wait::Soon }),
            ("waiting-overdue", FullView::WaitingPicture { name: name(), wait: Wait::Overdue(Some("a".into())) }),
            ("waiting-screen-off", FullView::WaitingPicture { name: name(), wait: Wait::Trouble(Trouble::ScreenOff) }),
            ("waiting-account", FullView::WaitingPicture { name: name(), wait: Wait::Trouble(Trouble::Account(quota.into())) }),
        ]);
        views.extend(
            [
                ("failed-declined", Trouble::Declined),
                ("failed-unanswered", Trouble::Unanswered),
                ("failed-forgotten", Trouble::Forgotten),
                ("failed-not-casting", Trouble::NotCasting),
                ("failed-outdated", Trouble::Outdated),
                ("failed-carlife", Trouble::CarLifeUnsupported),
                ("failed-silent", Trouble::Silent(Some("EVUI"))),
                ("failed-lost", Trouble::Lost),
                ("failed-hot", Trouble::TooHot),
                ("failed-battery", Trouble::LowBattery),
                ("failed-unplugged", Trouble::Unplugged),
                ("failed-said", Trouble::Said("配对尝试过于频繁，请稍后重试".into())),
            ]
            .map(|(id, trouble)| (id, FullView::Failed { device_id: "a".into(), name: name(), trouble })),
        );
        let dump = std::env::var_os("EVUI_UI_DUMP").map(std::path::PathBuf::from);
        let save = |name: String, r: &Rendered| {
            let Some(dir) = &dump else { return };
            let mut px = r.pixels.clone();
            px.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
            let size = tiny_skia::IntSize::from_wh(r.width.into(), r.height.into()).unwrap();
            Pixmap::from_vec(px, size).unwrap().save_png(dir.join(format!("{name}.png"))).unwrap();
        };
        for (name, view) in &views {
            for (w, h) in [(1920u16, 1040u16), (1180, 1040)] {
                for dark in [true, false] {
                    let r = render_full(view, w, h, dark);
                    let (w, h) = tab_size(view).unwrap_or((w, h));
                    assert_eq!(r.pixels.len(), usize::from(w) * usize::from(h) * 4);
                    for (rect, action) in &r.hits {
                        assert!(rect.right() <= f32::from(w) && rect.bottom() <= f32::from(h), "{name} {w}x{h} {action:?}");
                        // The thin tab gets away with less: a finger cannot overshoot the edge of the screen.
                        let least = if matches!(view, FullView::ThinTab(_)) { 40.0 } else { 76.0 };
                        assert!(rect.width() >= least && rect.height() >= 76.0, "{name} {action:?} too small to tap");
                    }
                    if tab_size(view).is_none() {
                        assert!(r.hits.iter().all(|(rect, _)| rect.left() >= 64.0), "{name} has a button where the grip can be");
                        let away = r.hits.iter().find(|(_, a)| *a == UiAction::Minimize).expect("a way out").0;
                        for (rect, action) in r.hits.iter().filter(|(rect, _)| rect.left() < f32::from(w) / 2.0) {
                            let phones = matches!(action, UiAction::Connect(_) | UiAction::Forget(_)) && rect.top() > away.top();
                            assert!(phones || rect.top() == away.top(), "{name} {w}: {action:?} is not in one row with the way out");
                        }
                        for (i, (a, _)) in r.hits.iter().enumerate() {
                            assert!(r.hits[i + 1..].iter().all(|(b, _)| a.intersect(b).is_none()), "{name} {w}: buttons lie on each other");
                        }
                    }
                    save(format!("{name}-{w}-{}", if dark { "dark" } else { "light" }), &r);
                }
            }
        }
        let lights = [("dark", true), ("light", false)];
        for (light, dark) in lights {
            for (name, view) in [("grip", EdgeView::Grip), ("grip-hint", EdgeView::Hint)] {
                let r = render_edge(view, dark);
                assert_eq!(hit(&r.hits, r.width / 2, r.height / 2), Some(UiAction::OpenBar));
                assert_eq!(r.width < 76, view == EdgeView::Grip, "the presenter tells the grip by its width");
                save(format!("{name}-{light}"), &r);
            }
        }
        let parked = Bar { layout: HeadunitViewportLayout::FullWidth, width: Width::Free, disconnect: Disconnect::Offered, hint: Some(HINT_DRAG), hint_switches: false };
        let driving = Bar { layout: HeadunitViewportLayout::RightSplit, width: Width::WhenParked, disconnect: Disconnect::Asked, hint: Some(Silence::OnThePhone.words()[2]), hint_switches: false };
        let switch = Bar { hint: Some(Silence::OtherSource.words()[2]), hint_switches: true, ..driving };
        let braking = Bar { width: Width::WhenBrakeReleased, disconnect: Disconnect::Offered, hint: Some(HINT_NO_ANSWER), ..driving };
        for (light, dark) in lights {
            for (name, bar) in [("bar-parked", parked), ("bar-driving", driving), ("bar-switch", switch), ("bar-braking", braking), ("bar-no-phone", Bar { disconnect: Disconnect::Unavailable, hint: None, ..driving })] {
                let r = render_edge(EdgeView::Bar(bar), dark);
                assert!(r.width > 76 && r.width < 1180, "the presenter would take {name} for the grip");
                assert!(r.hits.iter().all(|(r, a)| (*a == UiAction::CloseBar || r.width() >= 76.0) && r.height() >= 76.0));
                save(format!("{name}-{light}"), &r);
            }
            for (name, silence) in [("silence-phone", Silence::OnThePhone), ("silence-muted", Silence::Muted)] {
                let r = render_overlay(OverlayView::Silence(silence), dark);
                assert!((77..180).contains(&r.height) && r.width < 1180 - 48);
                assert_eq!(hit(&r.hits, r.width - 60, r.height / 2), Some(UiAction::KnowSilence));
                save(format!("{name}-{light}"), &r);
            }
            let r = render_overlay(OverlayView::Silence(Silence::OtherSource), dark);
            assert_eq!(hit(&r.hits, r.width - 60, r.height / 2), Some(UiAction::HearPhone));
            assert_eq!(hit(&r.hits, r.width - 220, r.height / 2), Some(UiAction::KnowSilence));
            save(format!("silence-source-{light}"), &r);
            for (name, switch) in [("switch-asked", Switch::Asked), ("switch-done", Switch::Done), ("switch-failed", Switch::Failed)] {
                save(format!("{name}-{light}"), &render_overlay(OverlayView::Switch(switch), dark));
            }
            save(format!("no-answer-{light}"), &render_overlay(OverlayView::NoAnswer, dark));
            let hud = DebugHudStats {
                fps: 60,
                latency_ms: 19,
                bitrate_tenths_mbps: 54,
                dropped_pct: 0,
                width: 1920,
                height: 1040,
                codec_hevc: true,
                protocol: 0,
                link_health: 0,
                fps_hist: [60; 20],
                lat_hist: [18; 20],
            };
            let hud_r = render_overlay(OverlayView::DebugHud(hud), dark);
            assert_eq!((hud_r.width, hud_r.height), (324, 178));
            assert_eq!(hit(&hud_r.hits, hud_r.width - 20, 20), Some(UiAction::CloseDebugHud));
            save(format!("debug-hud-{light}"), &hud_r);
        }
        let choices = |bar| render_edge(EdgeView::Bar(bar), true).hits;
        let cluster = UiAction::SetLayout(HeadunitViewportLayout::SideCluster);
        let full = UiAction::SetLayout(HeadunitViewportLayout::FullWidth);
        assert_eq!(hit(&choices(parked), 80, 60), Some(cluster.clone()));
        assert_eq!(hit(&choices(parked), 220, 60), Some(full.clone()));
        assert_eq!(hit(&choices(parked), 14, 90), Some(UiAction::CloseBar));
        assert!(choices(driving).iter().all(|(_, a)| *a != full && *a != cluster));
    }

    #[test]
    fn wifi_code_escapes_reserved_characters() {
        assert_eq!(wifi_qr_payload("A;B", "p:\\1"), "WIFI:T:WPA;S:A\\;B;P:p\\:\\\\1;;");
    }

    #[test]
    fn labels_sit_in_the_middle() {
        for s in ["全屏", "收起", "断开", "P", "8"] {
            let mut c = Canvas::new(200, 100);
            c.label(s, 30.0, [0.0, 0.0, 200.0, 100.0], Color::WHITE);
            let inked: Vec<usize> = (0..100).filter(|y| (0..200).any(|x| c.map.pixels()[y * 200 + x].alpha() > 128)).collect();
            let middle = (inked[0] + inked[inked.len() - 1]) as f32 / 2.0;
            assert!((middle - 49.5).abs() <= 1.5, "{s} has its middle at {middle}");
        }
    }

    #[test]
    fn names_stand_apart_only_where_latin_meets_chinese() {
        assert_eq!(with_name("和", "小米 17", "的连接断了"), "和小米 17 的连接断了");
        assert_eq!(with_name("正在等", "Pixel 9", ""), "正在等 Pixel 9");
        assert_eq!(with_name("", "小王的手机", "没有回应"), "小王的手机没有回应");
        assert_eq!(with_name("正在等", "工作用的那台备用手机小米 17 Pro", "可以投屏"), "正在等工作用的那台备用手机小米…可以投屏");
    }

    #[test]
    fn lines_break_where_a_reader_would_not_stumble() {
        let text = "小米 17 上弹出了连接请求。勾选“记住此设备”，以后上车自动连接。";
        let bare = |s: &str| s.replace(' ', "");
        for width in (240..1200).step_by(7).map(|w| w as f32) {
            let lines = wrap(text, 30.0, width);
            assert_eq!(bare(&lines.concat()), bare(text));
            for line in &lines {
                assert!(text_width(line, 30.0) <= width, "{line} is wider than {width}");
                assert!(!line.starts_with(['，', '。', '”', ' ']) && !line.ends_with('“'), "{line}");
            }
            if let [.., above, last] = lines.as_slice() {
                assert!(last.chars().count() >= 5 || above.ends_with(['，', '。']), "{last} is left alone at {width}");
            }
        }
        let nearly = text_width(text, 30.0) - 40.0;
        assert_eq!(wrap(text, 30.0, nearly), ["小米 17 上弹出了连接请求。", "勾选“记住此设备”，以后上车自动连接。"]);
        // Both windows: a line more rather than a word in two.
        for (size, width) in [(34.0, 1040.0), (30.0, 636.0)] {
            for line in wrap("用相机或 Wi-Fi 设置里的扫一扫，连上车机热点。热点只用来投屏，不影响手机上网。", size, width) {
                assert!(line.ends_with(['，', '。']), "{line}");
            }
        }
    }

    #[test]
    fn quotation_marks_take_the_room_they_fill() {
        let em = 30.0;
        assert!(text_width("“”", em) < em * 1.3 && text_width("“”", em) > em * 0.6);
        assert_eq!(text_width("，。", em), em * 2.0);
    }

    #[test]
    fn side_cluster_renders_tappable_controls_inside_190x1040() {
        let base = SideCluster {
            gear: VehicleGear::Drive,
            speed: Some(86),
            speed_unit_mph: false,
            left_turn_signal: true,
            right_turn_signal: false,
            autopilot_active: true,
            autopilot_mode: AutopilotMode::Fsd,
            cruise_set: Some(90),
            speed_limit: Some(80),
            soc_percent: Some(72),
            rated_range_km: Some(342),
            charging: false,
            power_kw: Some(24),
            right_hand_drive: false,
            disconnect: Disconnect::Offered,
            link_weak: true,
        };
        for dark in [true, false] {
            for rhd in [false, true] {
                let sc = SideCluster { right_hand_drive: rhd, ..base };
                let r = render_edge(EdgeView::Cluster(sc), dark);
                assert_eq!((r.width, r.height), (SIDE_CLUSTER_WIDTH as u16, SIDE_CLUSTER_HEIGHT as u16));
                assert_eq!(r.pixels.len(), (SIDE_CLUSTER_WIDTH * SIDE_CLUSTER_HEIGHT * 4) as usize);
                for (rect, _) in &r.hits {
                    assert!(rect.left() >= 0.0 && rect.right() <= SIDE_CLUSTER_WIDTH as f32);
                    assert!(rect.top() >= 0.0 && rect.bottom() <= SIDE_CLUSTER_HEIGHT as f32);
                }
                assert!(r.hits.iter().any(|(_, a)| *a == UiAction::SetLayout(HeadunitViewportLayout::RightSplit)));
                assert!(r.hits.iter().any(|(_, a)| *a == UiAction::SetLayout(HeadunitViewportLayout::FullWidth)));
                assert!(r.hits.iter().any(|(_, a)| *a == UiAction::Minimize));
                assert!(r.hits.iter().any(|(_, a)| *a == UiAction::AskDisconnect));
                assert!(r.hits.iter().any(|(_, a)| *a == UiAction::ToggleQuickSettings));
            }
        }
        let qs = QuickSettingsView {
            layout: HeadunitViewportLayout::FullWidth,
            width: Width::Free,
            night_mode: CarPlayNightMode::Auto,
            dpi: 142,
            dock: CarPlayDockPosition::Auto,
            is_carplay: true,
            reconnect_needed: true,
        };
        let r = render_overlay(OverlayView::QuickSettings(qs), true);
        assert_eq!((r.width, r.height), (472, 548));
        assert!(r.hits.iter().any(|(_, a)| *a == UiAction::CloseQuickSettings));
        assert!(r.hits.iter().any(|(_, a)| *a == UiAction::SetCarplayDpi(132)));
        assert!(r.hits.iter().any(|(_, a)| *a == UiAction::SetCarplayDpi(152)));
        assert!(r.hits.iter().any(|(_, a)| *a == UiAction::SetCarplayDock(CarPlayDockPosition::Bottom)));
        assert!(r.hits.iter().any(|(_, a)| *a == UiAction::ReconnectCarplay));
    }
}
