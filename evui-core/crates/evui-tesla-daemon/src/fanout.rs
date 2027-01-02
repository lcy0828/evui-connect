//! Delivers video, real-time audio, stateful audio control, and dirty-band UI surfaces to `evui-tesla-presenter`
//! over the Unix Domain Socket.
//!
//! Architectural invariants:
//! 1. Reads and writes run in separate tasks so `select!` never cancels a half-read frame.
//! 2. Video frames (`IN_FLIGHT = 3`), real-time audio frames, and stateful `AudioControlState` (`watch`) are
//!    decoupled onto three independent channels: a slow VA-API/X11 video frame NEVER stalls cabin audio or drops
//!    `unduck` / `stop` / `mic` lifecycle commands.
//! 3. UI surfaces (`SURFACE_FULL`, `SURFACE_OVERLAY`, `SURFACE_EDGE`, `SURFACE_KEYBOARD`) transmit full bitmaps only on
//!    connect or resize, and compact horizontal dirty-band patches (`IPC_MSG_UI_SURFACE_PATCH`) thereafter.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use bytes::Bytes;
use evui_media_bus::{MicCaptureRequest, Playback};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::time::Instant;

use crate::ipc::{
    PresenterInboundEvent, SURFACE_EDGE, SURFACE_FULL, SURFACE_KEYBOARD, SURFACE_OVERLAY,
    diff_ui_surface_ipc, encode_audio_duck_ipc, encode_audio_flush_ipc, encode_audio_stop_ipc,
    encode_mic_control_ipc, encode_ui_surface_ipc, read_presenter_event, write_ipc_raw,
};

const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
/// CarPlay and CarLife offer no keyframe request here, so after a gap give the periodic IDR this long.
const MAX_KEYFRAME_WAIT: Duration = Duration::from_secs(3);

/// Video frames the presenter has not finished yet. More would only wait in the socket, where nothing can be skipped.
const IN_FLIGHT: usize = 3;
/// A finger notices more than this. The browser's player uses the same measure.
const TOO_OLD: Duration = Duration::from_millis(150);
/// For phones that cannot be asked for a fresh picture: skipping ahead may cost seconds.
const TOO_OLD_WITHOUT_REQUEST: Duration = Duration::from_millis(1500);
/// A request, or the picture it brought, can get lost too.
const ASK_AGAIN_AFTER: Duration = Duration::from_millis(600);
/// A presenter that finishes nothing for this long is stuck or does not report.
const NO_REPORT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketKind {
    Config,
    KeyFrame,
    DeltaFrame,
}

#[derive(Clone, Debug)]
pub struct MediaPacket {
    pub kind: PacketKind,
    pub bytes: Bytes,
    at: Instant,
}

/// Idempotent audio & cabin microphone lifecycle state synchronized via `watch` so ring-buffer overflow
/// can never drop an `unduck(100%)`, `stop_all`, `flush`, or `mic.stop()` transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioControlState {
    pub active_audio_session: Option<u64>,
    pub stop_gen: u64,
    pub flush_gen: u64,
    pub duck: (u8, u16),
    pub mic: Option<MicCaptureRequest>,
}

impl Default for AudioControlState {
    fn default() -> Self {
        Self {
            active_audio_session: None,
            stop_gen: 0,
            flush_gen: 0,
            duck: (100, 250),
            mic: None,
        }
    }
}

#[derive(Default)]
struct Counts {
    arrived: u64,
    bytes: u64,
    decoded: u64,
    shown: u64,
    dropped: u64,
    latency_ms: f64,
    recoveries: u64,
    since: Option<Instant>,
}

/// Monotonic totals sampled by the real-time Debug HUD without resetting `Fanout::playback()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct HudRawCounters {
    pub arrived: u64,
    pub bytes: u64,
    pub decoded: u64,
    pub shown: u64,
    pub dropped: u64,
    pub latency_ms: f64,
}

/// The frames one presenter is busy with, by when they arrived.
#[derive(Default)]
struct InFlight {
    arrived: Mutex<VecDeque<Instant>>,
    done: Notify,
}

#[derive(Clone, Debug)]
pub enum ClientEvent {
    Connected,
    Input(PresenterInboundEvent),
    /// The presenter fell behind or just attached and needs a fresh keyframe.
    NeedKeyFrame,
    /// `EvuiOS` opened another foreground app/home from the top bar and asked projection to fold to its tab.
    OsMinimize,
    /// `EvuiOS` tapped `evui.connect` from the top bar quick-control panel.
    OsRestore,
    Gone,
}

#[derive(Clone, Debug)]
struct AudioPacket {
    stop_gen: u64,
    flush_gen: u64,
    is_media: bool,
    bytes: Bytes,
}

pub struct Fanout {
    video: broadcast::Sender<MediaPacket>,
    audio: broadcast::Sender<AudioPacket>,
    audio_ctrl: watch::Sender<AudioControlState>,
    pub config: RwLock<Option<Bytes>>,
    last_key: RwLock<Option<Bytes>>,
    pub full: watch::Sender<Bytes>,
    pub overlay: watch::Sender<Bytes>,
    pub edge: watch::Sender<Bytes>,
    pub keyboard: watch::Sender<Bytes>,
    pub presenter_layout: watch::Sender<Option<Bytes>>,
    clients: AtomicU64,
    counts: Mutex<Counts>,
    hud_totals: Mutex<HudRawCounters>,
    waiting: AtomicU64,
    can_ask: AtomicBool,
}

impl Default for Fanout {
    fn default() -> Self {
        Self {
            video: broadcast::channel(256).0,
            audio: broadcast::channel(512).0,
            audio_ctrl: watch::channel(AudioControlState::default()).0,
            config: RwLock::new(None),
            last_key: RwLock::new(None),
            full: watch::channel(encode_ui_surface_ipc(SURFACE_FULL, 0, 0, &[])).0,
            overlay: watch::channel(encode_ui_surface_ipc(SURFACE_OVERLAY, 0, 0, &[])).0,
            edge: watch::channel(encode_ui_surface_ipc(SURFACE_EDGE, 0, 0, &[])).0,
            keyboard: watch::channel(encode_ui_surface_ipc(SURFACE_KEYBOARD, 0, 0, &[])).0,
            presenter_layout: watch::channel(None).0,
            clients: AtomicU64::new(0),
            counts: Mutex::default(),
            hud_totals: Mutex::default(),
            waiting: AtomicU64::new(0),
            can_ask: AtomicBool::new(false),
        }
    }
}

impl Fanout {
    pub fn publish(&self, kind: PacketKind, bytes: Bytes) {
        match kind {
            PacketKind::Config => {
                *self.config.write().unwrap() = Some(bytes.clone());
                *self.last_key.write().unwrap() = None;
            }
            PacketKind::KeyFrame => *self.last_key.write().unwrap() = Some(bytes.clone()),
            PacketKind::DeltaFrame => {}
        }
        if matches!(kind, PacketKind::KeyFrame | PacketKind::DeltaFrame) {
            let mut counts = self.counts.lock().unwrap();
            counts.arrived += 1;
            counts.bytes += bytes.len() as u64;
            drop(counts);
            let mut hud = self.hud_totals.lock().unwrap();
            hud.arrived += 1;
            hud.bytes += bytes.len() as u64;
        }
        let _ = self.video.send(MediaPacket { kind, bytes, at: Instant::now() });
    }

    /// Authorizes `session_id` to publish real-time cabin audio frames.
    pub fn begin_audio_session(&self, session_id: u64) {
        self.audio_ctrl.send_modify(|cur| {
            cur.active_audio_session = Some(session_id);
        });
    }

    /// Publishes an encoded real-time audio frame (`IPC_MSG_AUDIO_FRAME`) on its dedicated non-video-gated channel,
    /// stamped with the active `stop_gen`/`flush_gen` and gated on `active_audio_session == Some(session_id)`
    /// so stale frames from a stopped session can never re-grab cabin focus after `stop_audio()`.
    pub fn publish_audio(&self, session_id: u64, is_media: bool, bytes: Bytes) {
        let ctrl = *self.audio_ctrl.borrow();
        if ctrl.active_audio_session != Some(session_id) {
            return;
        }
        let _ = self.audio.send(AudioPacket {
            stop_gen: ctrl.stop_gen,
            flush_gen: ctrl.flush_gen,
            is_media,
            bytes,
        });
    }

    /// Sets or restores media ducking (`gain_pct` in `5..=100`) idempotently via stateful control watch.
    pub fn set_audio_duck(&self, gain_pct: u8, ramp_ms: u16) {
        let duck = (gain_pct.clamp(5, 100), ramp_ms);
        self.audio_ctrl.send_if_modified(|cur| {
            let changed = cur.duck != duck;
            cur.duck = duck;
            changed
        });
    }

    /// Triggers an immediate media buffer flush (e.g. RTSP `FLUSH` on track skip) without cutting off prompts.
    pub fn flush_audio(&self) {
        self.audio_ctrl.send_modify(|cur| {
            cur.flush_gen = cur.flush_gen.wrapping_add(1);
        });
    }

    /// Starts or stops cabin microphone capture (`plug:speechrec`) idempotently.
    pub fn set_mic_capture(&self, req: Option<MicCaptureRequest>) {
        self.audio_ctrl.send_if_modified(|cur| {
            let changed = cur.mic != req;
            cur.mic = req;
            changed
        });
    }

    /// Stops all cabin audio playback and microphone capture, resetting duck gain back to `100%`.
    pub fn stop_audio(&self) {
        self.audio_ctrl.send_modify(|cur| {
            cur.active_audio_session = None;
            cur.stop_gen = cur.stop_gen.wrapping_add(1);
            cur.duck = (100, 250);
            cur.mic = None;
        });
    }

    /// Whether this phone sends a fresh picture when asked.
    pub fn can_ask_for_pictures(&self, can: bool) {
        self.can_ask.store(can, Ordering::Relaxed);
    }

    /// Since the last call.
    pub fn playback(&self) -> Playback {
        let mut counts = self.counts.lock().unwrap();
        let now = Instant::now();
        let recoveries = counts.recoveries;
        let was = std::mem::replace(&mut *counts, Counts { recoveries, since: Some(now), ..Counts::default() });
        let seconds = was.since.map_or(1.0, |t| (now - t).as_secs_f64().max(0.001));
        Playback {
            decoded_fps: was.decoded as f64 / seconds,
            shown_fps: was.shown as f64 / seconds,
            kbit_per_s: was.bytes as f64 * 8.0 / 1000.0 / seconds,
            latency_ms: (was.decoded > 0).then(|| was.latency_ms / was.decoded as f64),
            waiting: self.waiting.load(Ordering::Relaxed).saturating_sub(1) as usize,
            dropped_percent: if was.arrived > 0 { was.dropped as f64 * 100.0 / was.arrived as f64 } else { 0.0 },
            recoveries,
        }
    }

    /// Non-destructive monotonic video stats snapshot for the real-time Debug HUD.
    pub fn hud_snapshot(&self) -> HudRawCounters {
        *self.hud_totals.lock().unwrap()
    }

    fn done(&self, in_flight: &InFlight, shown: bool) {
        if let Some(arrived) = in_flight.arrived.lock().unwrap().pop_front() {
            let elapsed_ms = arrived.elapsed().as_secs_f64() * 1000.0;
            let mut counts = self.counts.lock().unwrap();
            counts.decoded += 1;
            counts.shown += u64::from(shown);
            counts.latency_ms += elapsed_ms;
            drop(counts);
            let mut hud = self.hud_totals.lock().unwrap();
            hud.decoded += 1;
            hud.shown += u64::from(shown);
            hud.latency_ms += elapsed_ms;
        }
        in_flight.done.notify_one();
    }

    /// Forget the finished session, so a restarted presenter does not show its last picture.
    pub fn clear_video(&self) {
        *self.config.write().unwrap() = None;
        *self.last_key.write().unwrap() = None;
    }

    #[cfg(test)]
    pub fn subscribe(&self) -> broadcast::Receiver<MediaPacket> {
        self.video.subscribe()
    }
}

pub async fn serve_client(stream: UnixStream, fanout: Arc<Fanout>, events: mpsc::UnboundedSender<ClientEvent>) {
    let (mut rd, wr) = stream.into_split();
    match tokio::time::timeout(HELLO_TIMEOUT, read_presenter_event(&mut rd)).await {
        Ok(Ok(PresenterInboundEvent::Hello)) => {}
        _ => {
            tracing::warn!("IPC client did not identify itself as presenter; closing");
            return;
        }
    }
    let id = fanout.clients.fetch_add(1, Ordering::Relaxed);
    tracing::info!(id, "IPC presenter connected");
    let _ = events.send(ClientEvent::Connected);
    let in_flight = Arc::new(InFlight::default());
    let mut writer = tokio::spawn(write_presenter(wr, fanout.clone(), events.clone(), in_flight.clone()));
    loop {
        // `writer` finishing is the only thing that may cancel the read, and then the connection is over anyway.
        tokio::select! {
            ev = read_presenter_event(&mut rd) => match ev {
                Ok(PresenterInboundEvent::VideoDone { shown }) => fanout.done(&in_flight, shown),
                Ok(ev) => { let _ = events.send(ClientEvent::Input(ev)); }
                Err(_) => break,
            },
            _ = &mut writer => break,
        }
    }
    writer.abort();
    fanout.waiting.store(0, Ordering::Relaxed);
    tracing::info!(id, "IPC presenter gone");
    let _ = events.send(ClientEvent::Gone);
}

fn prepare_surface_packet(slot: &mut Option<Bytes>, next: Bytes) -> Option<Bytes> {
    if let Some(prev) = slot.as_ref() {
        match diff_ui_surface_ipc(prev, &next) {
            Some(patch) if patch.is_empty() => return None,
            Some(patch) => {
                *slot = Some(next);
                return Some(patch);
            }
            None => {}
        }
    }
    *slot = Some(next.clone());
    Some(next)
}

async fn flush_audio_ctrl_diff(
    wr: &mut OwnedWriteHalf,
    seen: &mut AudioControlState,
    next: AudioControlState,
) -> Result<(), ()> {
    if next.stop_gen != seen.stop_gen {
        seen.stop_gen = next.stop_gen;
        seen.flush_gen = next.flush_gen;
        seen.duck = (100, 250);
        seen.mic = None;
        write_ipc_raw(wr, &encode_audio_stop_ipc()).await.map_err(|_| ())?;
    }
    if next.flush_gen != seen.flush_gen {
        seen.flush_gen = next.flush_gen;
        write_ipc_raw(wr, &encode_audio_flush_ipc()).await.map_err(|_| ())?;
    }
    if next.duck != seen.duck {
        seen.duck = next.duck;
        write_ipc_raw(wr, &encode_audio_duck_ipc(next.duck.0, next.duck.1)).await.map_err(|_| ())?;
    }
    if next.mic != seen.mic {
        seen.mic = next.mic;
        write_ipc_raw(wr, &encode_mic_control_ipc(next.mic)).await.map_err(|_| ())?;
    }
    Ok(())
}

async fn write_presenter(
    mut wr: OwnedWriteHalf,
    fanout: Arc<Fanout>,
    events: mpsc::UnboundedSender<ClientEvent>,
    in_flight: Arc<InFlight>,
) {
    // Subscribe before reading the cached picture, so nothing falls between the two.
    let mut video = fanout.video.subscribe();
    let mut audio = fanout.audio.subscribe();
    let mut audio_ctrl = fanout.audio_ctrl.subscribe();
    let mut full = fanout.full.subscribe();
    let mut overlay = fanout.overlay.subscribe();
    let mut edge = fanout.edge.subscribe();
    let mut keyboard = fanout.keyboard.subscribe();
    let mut layout = fanout.presenter_layout.subscribe();
    full.mark_changed();
    overlay.mark_changed();
    edge.mark_changed();
    keyboard.mark_changed();
    layout.mark_changed();

    let init_ctrl = *audio_ctrl.borrow_and_update();
    let mut seen_ctrl = AudioControlState {
        active_audio_session: init_ctrl.active_audio_session,
        stop_gen: init_ctrl.stop_gen,
        flush_gen: init_ctrl.flush_gen,
        duck: (100, 250),
        mic: None,
    };
    if flush_audio_ctrl_diff(&mut wr, &mut seen_ctrl, init_ctrl).await.is_err() {
        return;
    }

    let mut sent_surfaces: [Option<Bytes>; 4] = Default::default();
    let cached = [fanout.config.read().unwrap().clone(), fanout.last_key.read().unwrap().clone()];
    let had_video = cached[0].is_some();
    if cached[1].is_some() {
        in_flight.arrived.lock().unwrap().push_back(Instant::now());
    }
    for pkt in cached.into_iter().flatten() {
        if write_ipc_raw(&mut wr, &pkt).await.is_err() {
            return;
        }
    }
    // Delta frames after a gap only decode into garbage; hold them until the next keyframe.
    let mut waiting_since = had_video.then(Instant::now);
    let mut asked = Instant::now();
    // Set while the presenter has enough video frames in flight. Never blocks `audio` or `audio_ctrl`!
    let mut stuck_at: Option<Instant> = None;
    if had_video {
        let _ = events.send(ClientEvent::NeedKeyFrame);
    }
    let pkt_valid = |pkt: &AudioPacket, ctrl: AudioControlState| -> bool {
        pkt.stop_gen >= ctrl.stop_gen && (!pkt.is_media || pkt.flush_gen >= ctrl.flush_gen)
    };
    loop {
        let busy = in_flight.arrived.lock().unwrap().len();
        stuck_at = if busy < IN_FLIGHT { None } else { stuck_at.or_else(|| Some(Instant::now() + NO_REPORT)) };
        fanout.waiting.store((busy + video.len()) as u64, Ordering::Relaxed);
        // Every branch is cancellation-safe; the writes happen after the select resolved.
        let pkt = tokio::select! {
            biased;
            r = audio_ctrl.changed() => {
                if r.is_err() { return; }
                let next = *audio_ctrl.borrow_and_update();
                let should_drain = next.stop_gen != seen_ctrl.stop_gen || next.flush_gen != seen_ctrl.flush_gen;
                if flush_audio_ctrl_diff(&mut wr, &mut seen_ctrl, next).await.is_err() {
                    return;
                }
                if should_drain {
                    // Drain stale audio frames queued before this stop/flush without starving `select!`
                    // (e.g. a subsequent `stop_audio()` or Reverse-gear `layout.changed()`).
                    loop {
                        match audio.try_recv() {
                            Ok(pkt) if pkt_valid(&pkt, seen_ctrl) => {
                                let latest = *audio_ctrl.borrow();
                                if pkt_valid(&pkt, latest)
                                    && write_ipc_raw(&mut wr, &pkt.bytes).await.is_err()
                                {
                                    return;
                                }
                                // FIFO channel: all pre-stop/pre-flush packets are now drained; yield back to `select!`.
                                break;
                            }
                            Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                            Err(broadcast::error::TryRecvError::Empty) => break,
                            Err(broadcast::error::TryRecvError::Closed) => return,
                        }
                    }
                }
                continue;
            }
            r = layout.changed() => {
                if r.is_err() { return; }
                let Some(pkt) = layout.borrow_and_update().clone() else { continue };
                pkt
            }
            a = audio.recv() => match a {
                Ok(pkt) => {
                    let latest = *audio_ctrl.borrow();
                    if !pkt_valid(&pkt, seen_ctrl) || !pkt_valid(&pkt, latest) {
                        continue;
                    }
                    pkt.bytes
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, "presenter audio stream skipped stale buffered packets");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            r = full.changed() => {
                if r.is_err() { return; }
                let next = full.borrow_and_update().clone();
                let Some(pkt) = prepare_surface_packet(&mut sent_surfaces[usize::from(SURFACE_FULL)], next) else { continue };
                pkt
            }
            r = overlay.changed() => {
                if r.is_err() { return; }
                let next = overlay.borrow_and_update().clone();
                let Some(pkt) = prepare_surface_packet(&mut sent_surfaces[usize::from(SURFACE_OVERLAY)], next) else { continue };
                pkt
            }
            r = edge.changed() => {
                if r.is_err() { return; }
                let next = edge.borrow_and_update().clone();
                let Some(pkt) = prepare_surface_packet(&mut sent_surfaces[usize::from(SURFACE_EDGE)], next) else { continue };
                pkt
            }
            r = keyboard.changed() => {
                if r.is_err() { return; }
                let next = keyboard.borrow_and_update().clone();
                let Some(pkt) = prepare_surface_packet(&mut sent_surfaces[usize::from(SURFACE_KEYBOARD)], next) else { continue };
                pkt
            }
            () = in_flight.done.notified(), if stuck_at.is_some() => {
                stuck_at = None; // It moves.
                continue;
            }
            () = tokio::time::sleep_until(stuck_at.unwrap_or(asked)), if stuck_at.is_some() => {
                in_flight.arrived.lock().unwrap().clear();
                continue;
            }
            m = video.recv(), if stuck_at.is_none() => match m {
                Ok(MediaPacket { kind, bytes, at }) => {
                    let can_ask = fanout.can_ask.load(Ordering::Relaxed);
                    let limit = if can_ask { TOO_OLD } else { TOO_OLD_WITHOUT_REQUEST };
                    if kind == PacketKind::DeltaFrame && waiting_since.is_none() && at.elapsed() > limit {
                        waiting_since = Some(Instant::now());
                        asked = Instant::now();
                        fanout.counts.lock().unwrap().recoveries += 1;
                        let _ = events.send(ClientEvent::NeedKeyFrame);
                    }
                    match kind {
                        PacketKind::Config => waiting_since = Some(Instant::now()),
                        PacketKind::KeyFrame => waiting_since = None,
                        PacketKind::DeltaFrame => {
                            if waiting_since.is_some_and(|t| t.elapsed() < MAX_KEYFRAME_WAIT) {
                                fanout.counts.lock().unwrap().dropped += 1;
                                fanout.hud_totals.lock().unwrap().dropped += 1;
                                if can_ask && asked.elapsed() > ASK_AGAIN_AFTER {
                                    asked = Instant::now();
                                    let _ = events.send(ClientEvent::NeedKeyFrame);
                                }
                                continue;
                            }
                            waiting_since = None;
                        }
                    }
                    if matches!(kind, PacketKind::KeyFrame | PacketKind::DeltaFrame) {
                        in_flight.arrived.lock().unwrap().push_back(at);
                    }
                    bytes
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "presenter video lagged; waiting for a fresh keyframe");
                    waiting_since = Some(Instant::now());
                    asked = Instant::now();
                    {
                        let mut counts = fanout.counts.lock().unwrap();
                        counts.dropped += skipped;
                        counts.recoveries += 1;
                        drop(counts);
                        fanout.hud_totals.lock().unwrap().dropped += skipped;
                    }
                    let _ = events.send(ClientEvent::NeedKeyFrame);
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
        };
        if write_ipc_raw(&mut wr, &pkt).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{
        IPC_HEADER_BYTES, IPC_MAGIC, IPC_MSG_AUDIO_CONTROL, IPC_MSG_AUDIO_FRAME, IPC_MSG_HELLO,
        IPC_MSG_TOUCH_EVENT, IPC_MSG_UI_SURFACE, IPC_MSG_UI_SURFACE_PATCH,
    };
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = IPC_MAGIC.to_be_bytes().to_vec();
        out.extend([kind, 0, 0, 0]);
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
        out
    }

    async fn attach(fanout: &Arc<Fanout>) -> (UnixStream, mpsc::UnboundedReceiver<ClientEvent>) {
        let (mut client, server) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(serve_client(server, fanout.clone(), tx));
        client.write_all(&message(IPC_MSG_HELLO, &[1])).await.unwrap();
        assert!(matches!(rx.recv().await, Some(ClientEvent::Connected)));
        (client, rx)
    }

    async fn next_packet(client: &mut UnixStream) -> Vec<u8> {
        let mut head = [0u8; IPC_HEADER_BYTES];
        client.read_exact(&mut head).await.unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(head[8..12].try_into().unwrap()) as usize];
        client.read_exact(&mut body).await.unwrap();
        [&head[..], &body].concat()
    }

    /// Touches arrive in fragments while video is flowing: the old single-task loop lost the first fragment.
    #[tokio::test]
    async fn fragmented_touches_survive_concurrent_video() {
        let fanout = Arc::new(Fanout::default());
        let (client, mut events) = attach(&fanout).await;
        let (mut rd, mut wr) = client.into_split();
        tokio::spawn(async move {
            let mut sink = vec![0u8; 65536];
            while rd.read(&mut sink).await.is_ok_and(|n| n > 0) {}
        });
        let video = {
            let fanout = fanout.clone();
            tokio::spawn(async move {
                loop {
                    fanout.publish(PacketKind::KeyFrame, Bytes::from(message(0x02, &[7; 4096])));
                    tokio::time::sleep(Duration::from_micros(200)).await;
                }
            })
        };
        let touch = message(IPC_MSG_TOUCH_EVENT, &[0; 18]);
        for _ in 0..40 {
            wr.write_all(&touch[..7]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
            wr.write_all(&touch[7..]).await.unwrap();
        }
        for i in 0..40 {
            let ev = tokio::time::timeout(Duration::from_secs(2), events.recv()).await;
            assert!(matches!(ev, Ok(Some(ClientEvent::Input(PresenterInboundEvent::Touch(_))))), "touch {i}: {ev:?}");
        }
        video.abort();
    }

    /// When video `IN_FLIGHT (3)` stalls waiting for `VideoDone`, real-time audio AND stateful `AudioControl`
    /// (`duck`, `unduck`, `mic`, `stop`) MUST continue flowing immediately without starvation or drop!
    #[tokio::test]
    async fn stalled_video_never_blocks_audio_or_drops_audio_control_state() {
        let fanout = Arc::new(Fanout::default());
        let (mut client, _events) = attach(&fanout).await;
        for _ in [SURFACE_FULL, SURFACE_OVERLAY, SURFACE_EDGE, SURFACE_KEYBOARD] {
            assert_eq!(next_packet(&mut client).await[4], IPC_MSG_UI_SURFACE);
        }

        // 1. Fill IN_FLIGHT = 3 video frames without sending VideoDone so `write_presenter` enters `stuck_at.is_some()`.
        fanout.publish(PacketKind::KeyFrame, Bytes::from(message(0x02, &[1])));
        fanout.publish(PacketKind::DeltaFrame, Bytes::from(message(0x02, &[2])));
        fanout.publish(PacketKind::DeltaFrame, Bytes::from(message(0x02, &[3])));
        for _ in 0..IN_FLIGHT {
            assert_eq!(next_packet(&mut client).await[4], 0x02);
        }

        // 2. While video is stalled at IN_FLIGHT, overflow the 256-slot video ring buffer (> 400 frames).
        for i in 0..400u16 {
            fanout.publish(PacketKind::DeltaFrame, Bytes::from(message(0x02, &i.to_be_bytes())));
        }

        // 3. Even while video is completely stalled (`stuck_at.is_some()`) and overflowing, audio frames and AudioControl arrive immediately!
        fanout.begin_audio_session(1);
        fanout.set_audio_duck(25, 200);
        fanout.publish_audio(1, true, Bytes::from(message(IPC_MSG_AUDIO_FRAME, &[0xAA, 0x55])));
        fanout.set_audio_duck(100, 300);

        let mut saw_audio = false;
        let mut last_duck = None;
        for _ in 0..4 {
            let Ok(pkt) = tokio::time::timeout(Duration::from_millis(120), next_packet(&mut client)).await else {
                break;
            };
            if pkt[4] == IPC_MSG_AUDIO_FRAME {
                saw_audio = true;
            } else if pkt[4] == IPC_MSG_AUDIO_CONTROL && pkt[12] == 3 {
                last_duck = Some(pkt[13]);
            }
        }
        assert!(saw_audio, "audio frame must bypass video IN_FLIGHT backpressure");
        assert_eq!(last_duck, Some(100), "unduck(100%) must never be dropped even under video overflow");
    }

    #[tokio::test]
    async fn stop_and_flush_drop_previously_queued_audio_frames() {
        let fanout = Arc::new(Fanout::default());
        let (mut client, _events) = attach(&fanout).await;
        for _ in [SURFACE_FULL, SURFACE_OVERLAY, SURFACE_EDGE, SURFACE_KEYBOARD] {
            assert_eq!(next_packet(&mut client).await[4], IPC_MSG_UI_SURFACE);
        }

        // Queue several media frames + one prompt frame, call flush_audio() -> media dropped, prompt preserved!
        fanout.begin_audio_session(1);
        fanout.publish_audio(1, true, Bytes::from(message(IPC_MSG_AUDIO_FRAME, &[0x01])));
        fanout.publish_audio(1, false, Bytes::from(message(IPC_MSG_AUDIO_FRAME, &[0xF0])));
        fanout.flush_audio();
        let mut saw_flush = false;
        let mut saw_prompt = false;
        let mut saw_stale_media = false;
        while let Ok(pkt) = tokio::time::timeout(Duration::from_millis(60), next_packet(&mut client)).await {
            if pkt[4] == IPC_MSG_AUDIO_CONTROL && pkt[12] == 4 {
                saw_flush = true;
            } else if saw_flush && pkt[4] == IPC_MSG_AUDIO_FRAME {
                if pkt.last() == Some(&0xF0) {
                    saw_prompt = true;
                } else {
                    saw_stale_media = true;
                }
            }
        }
        assert!(saw_flush && saw_prompt && !saw_stale_media, "flush_audio must drop stale media while preserving prompts");

        // Queue several audio frames, then immediately call stop_audio() + attempt a post-stop stale publish.
        for i in 0..8u8 {
            fanout.publish_audio(1, true, Bytes::from(message(IPC_MSG_AUDIO_FRAME, &[i])));
        }
        fanout.stop_audio();
        fanout.publish_audio(1, true, Bytes::from(message(IPC_MSG_AUDIO_FRAME, &[0xEE])));

        // First control packet received should be stop (action=0), and NO stale audio frame may follow it.
        let mut saw_stop = false;
        let mut audio_after_stop = false;
        while let Ok(pkt) = tokio::time::timeout(Duration::from_millis(80), next_packet(&mut client)).await {
            if pkt[4] == IPC_MSG_AUDIO_CONTROL && pkt[12] == 0 {
                saw_stop = true;
            } else if saw_stop && pkt[4] == IPC_MSG_AUDIO_FRAME {
                audio_after_stop = true;
            }
        }
        assert!(saw_stop, "expected IPC_MSG_AUDIO_CONTROL(stop)");
        assert!(!audio_after_stop, "stale queued audio frames must never arrive after stop_audio()");
    }

    #[tokio::test]
    async fn ui_surface_updates_transmit_dirty_band_patches_after_initial_frame() {
        let fanout = Arc::new(Fanout::default());
        let (mut client, _events) = attach(&fanout).await;
        for _ in [SURFACE_FULL, SURFACE_OVERLAY, SURFACE_EDGE, SURFACE_KEYBOARD] {
            assert_eq!(next_packet(&mut client).await[4], IPC_MSG_UI_SURFACE);
        }

        let w = 190u16;
        let h = 1040u16;
        let stride = usize::from(w) * 4;
        let mut px = vec![0x20u8; stride * usize::from(h)];
        fanout.edge.send_replace(encode_ui_surface_ipc(SURFACE_EDGE, w, h, &px));
        assert_eq!(next_packet(&mut client).await[4], IPC_MSG_UI_SURFACE);

        // Identical redraw -> 0 bytes emitted over IPC!
        fanout.edge.send_replace(encode_ui_surface_ipc(SURFACE_EDGE, w, h, &px));
        assert!(tokio::time::timeout(Duration::from_millis(40), next_packet(&mut client)).await.is_err());

        // Speed/blinker change in top 40 rows -> compact IPC_MSG_UI_SURFACE_PATCH!
        px[10 * stride..50 * stride].fill(0xFE);
        fanout.edge.send_replace(encode_ui_surface_ipc(SURFACE_EDGE, w, h, &px));
        let patch = tokio::time::timeout(Duration::from_millis(200), next_packet(&mut client)).await.unwrap();
        assert_eq!(patch[4], IPC_MSG_UI_SURFACE_PATCH);
        assert_eq!(patch[5], SURFACE_EDGE);
        assert!(patch.len() < 45 * stride);
    }

    #[tokio::test]
    async fn a_restarted_presenter_gets_the_last_picture_and_skips_undecodable_frames() {
        let fanout = Arc::new(Fanout::default());
        let pkt = |tag: u8| Bytes::from(message(0x02, &[tag]));
        fanout.publish(PacketKind::Config, pkt(1));
        fanout.publish(PacketKind::KeyFrame, pkt(2));
        let (mut client, mut events) = attach(&fanout).await;
        assert_eq!(next_packet(&mut client).await.last(), Some(&1));
        assert_eq!(next_packet(&mut client).await.last(), Some(&2));
        assert!(matches!(events.recv().await, Some(ClientEvent::NeedKeyFrame)));
        for _ in [SURFACE_FULL, SURFACE_OVERLAY, SURFACE_EDGE, SURFACE_KEYBOARD] {
            assert_eq!(next_packet(&mut client).await[4], IPC_MSG_UI_SURFACE);
        }
        fanout.publish(PacketKind::DeltaFrame, pkt(3));
        fanout.publish(PacketKind::KeyFrame, pkt(4));
        fanout.publish(PacketKind::DeltaFrame, pkt(5));
        assert_eq!(next_packet(&mut client).await.last(), Some(&4));
        assert_eq!(next_packet(&mut client).await.last(), Some(&5));
    }

    /// Drains what is there, and gives up after a short silence.
    async fn tags(client: &mut UnixStream) -> Vec<u8> {
        let mut tags = Vec::new();
        while let Ok(pkt) = tokio::time::timeout(Duration::from_millis(60), next_packet(client)).await {
            if pkt[4] == 0x02 {
                tags.push(*pkt.last().unwrap());
            }
        }
        tags
    }

    /// Before, four seconds of pictures could pile up, and the driver's finger was that far ahead of what it touched.
    #[tokio::test]
    async fn a_slow_presenter_skips_ahead_instead_of_falling_behind() {
        let fanout = Arc::new(Fanout::default());
        fanout.can_ask_for_pictures(true);
        let (mut client, mut events) = attach(&fanout).await;
        let pkt = |tag: u8| Bytes::from(message(0x02, &[tag]));
        fanout.playback();
        fanout.publish(PacketKind::KeyFrame, pkt(1));
        for tag in 2..=9 {
            fanout.publish(PacketKind::DeltaFrame, pkt(tag));
        }
        assert_eq!(tags(&mut client).await, [1, 2, 3], "the rest waits where it can still be left out");
        assert_eq!(fanout.playback().waiting, 8);
        let done = message(crate::ipc::IPC_MSG_VIDEO_DONE, &[1]);
        client.write_all(&done).await.unwrap();
        assert_eq!(tags(&mut client).await, [4], "one done, one more");
        tokio::time::sleep(Duration::from_millis(120)).await;
        for _ in 0..3 {
            client.write_all(&done).await.unwrap();
        }
        assert_eq!(tags(&mut client).await, [] as [u8; 0], "too old by now");
        assert!(matches!(events.recv().await, Some(ClientEvent::NeedKeyFrame)));
        fanout.publish(PacketKind::KeyFrame, pkt(10));
        fanout.publish(PacketKind::DeltaFrame, pkt(11));
        assert_eq!(tags(&mut client).await, [10, 11]);
        let p = fanout.playback();
        assert_eq!((p.recoveries, p.waiting), (1, 1));
        assert!(p.dropped_percent > 0.0 && p.latency_ms.is_some_and(|ms| ms > 100.0), "{p:?}");
    }

    #[tokio::test]
    async fn a_presenter_that_reports_nothing_still_gets_pictures() {
        let fanout = Arc::new(Fanout::default());
        let (mut client, _events) = attach(&fanout).await;
        for tag in 1..=5 {
            fanout.publish(PacketKind::KeyFrame, Bytes::from(message(0x02, &[tag])));
        }
        assert_eq!(tags(&mut client).await, [1, 2, 3]);
        tokio::time::sleep(NO_REPORT).await;
        assert_eq!(tags(&mut client).await, [4, 5]);
    }
}
