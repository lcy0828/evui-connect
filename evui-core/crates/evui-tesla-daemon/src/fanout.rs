//! Delivers media and UI to the presenter, and control messages to the QtCar plugin, over the Unix socket.
//!
//! Reads and writes run in separate tasks: a `select!` that cancels a half-finished frame read would lose bytes and
//! desynchronize the stream. The plugin never receives media, because it does not drain its socket and a full
//! buffer would block the connection that carries gear and camera state.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use bytes::Bytes;
use evui_media_bus::Playback;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::time::Instant;

use crate::ipc::{IpcRole, PresenterInboundEvent, SURFACE_EDGE, SURFACE_FULL, SURFACE_KEYBOARD, SURFACE_OVERLAY, encode_ui_surface_ipc, read_presenter_event, write_ipc_raw};

const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
/// CarPlay and CarLife offer no keyframe request here, so after a gap give the periodic IDR this long.
const MAX_KEYFRAME_WAIT: Duration = Duration::from_secs(3);

/// Frames the presenter has not finished yet. More would only wait in the socket, where nothing can be left out any more.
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
    Audio,
}

#[derive(Clone, Debug)]
pub struct MediaPacket {
    pub kind: PacketKind,
    pub bytes: Bytes,
    at: Instant,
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

/// The frames one presenter is busy with, by when they arrived.
#[derive(Default)]
struct InFlight {
    arrived: Mutex<VecDeque<Instant>>,
    done: Notify,
}

#[derive(Clone, Debug)]
pub enum ClientEvent {
    Connected(IpcRole),
    Input(IpcRole, PresenterInboundEvent),
    /// The presenter fell behind or just attached and needs a fresh keyframe.
    NeedKeyFrame,
    Gone(IpcRole),
}

pub struct Fanout {
    media: broadcast::Sender<MediaPacket>,
    pub config: RwLock<Option<Bytes>>,
    last_key: RwLock<Option<Bytes>>,
    pub full: watch::Sender<Bytes>,
    pub overlay: watch::Sender<Bytes>,
    pub edge: watch::Sender<Bytes>,
    pub keyboard: watch::Sender<Bytes>,
    pub presenter_layout: watch::Sender<Option<Bytes>>,
    pub plugin_layout: watch::Sender<Option<Bytes>>,
    clients: AtomicU64,
    counts: Mutex<Counts>,
    waiting: AtomicU64,
    can_ask: AtomicBool,
}

impl Default for Fanout {
    fn default() -> Self {
        Self {
            media: broadcast::channel(256).0,
            config: RwLock::new(None),
            last_key: RwLock::new(None),
            full: watch::channel(encode_ui_surface_ipc(SURFACE_FULL, 0, 0, &[])).0,
            overlay: watch::channel(encode_ui_surface_ipc(SURFACE_OVERLAY, 0, 0, &[])).0,
            edge: watch::channel(encode_ui_surface_ipc(SURFACE_EDGE, 0, 0, &[])).0,
            keyboard: watch::channel(encode_ui_surface_ipc(SURFACE_KEYBOARD, 0, 0, &[])).0,
            presenter_layout: watch::channel(None).0,
            plugin_layout: watch::channel(None).0,
            clients: AtomicU64::new(0),
            counts: Mutex::default(),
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
            PacketKind::DeltaFrame | PacketKind::Audio => {}
        }
        if matches!(kind, PacketKind::KeyFrame | PacketKind::DeltaFrame) {
            let mut counts = self.counts.lock().unwrap();
            counts.arrived += 1;
            counts.bytes += bytes.len() as u64;
        }
        let _ = self.media.send(MediaPacket { kind, bytes, at: Instant::now() });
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

    fn done(&self, in_flight: &InFlight, shown: bool) {
        if let Some(arrived) = in_flight.arrived.lock().unwrap().pop_front() {
            let mut counts = self.counts.lock().unwrap();
            counts.decoded += 1;
            counts.shown += u64::from(shown);
            counts.latency_ms += arrived.elapsed().as_secs_f64() * 1000.0;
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
        self.media.subscribe()
    }
}

pub async fn serve_client(stream: UnixStream, fanout: std::sync::Arc<Fanout>, events: mpsc::UnboundedSender<ClientEvent>) {
    let (mut rd, wr) = stream.into_split();
    let role = match tokio::time::timeout(HELLO_TIMEOUT, read_presenter_event(&mut rd)).await {
        Ok(Ok(PresenterInboundEvent::Hello(role))) => role,
        _ => {
            tracing::warn!("IPC client did not identify itself; closing");
            return;
        }
    };
    let id = fanout.clients.fetch_add(1, Ordering::Relaxed);
    tracing::info!(id, ?role, "IPC client connected");
    let _ = events.send(ClientEvent::Connected(role));
    let in_flight = Arc::new(InFlight::default());
    let mut writer = match role {
        IpcRole::Presenter => tokio::spawn(write_presenter(wr, fanout.clone(), events.clone(), in_flight.clone())),
        IpcRole::VehiclePlugin => tokio::spawn(write_plugin(wr, fanout.clone())),
    };
    loop {
        // `writer` finishing is the only thing that may cancel the read, and then the connection is over anyway.
        tokio::select! {
            ev = read_presenter_event(&mut rd) => match ev {
                Ok(PresenterInboundEvent::VideoDone { shown }) => fanout.done(&in_flight, shown),
                Ok(ev) => { let _ = events.send(ClientEvent::Input(role, ev)); }
                Err(_) => break,
            },
            _ = &mut writer => break,
        }
    }
    writer.abort();
    if role == IpcRole::Presenter {
        fanout.waiting.store(0, Ordering::Relaxed);
    }
    tracing::info!(id, ?role, "IPC client gone");
    let _ = events.send(ClientEvent::Gone(role));
}

async fn write_plugin(mut wr: OwnedWriteHalf, fanout: std::sync::Arc<Fanout>) {
    let mut layout = fanout.plugin_layout.subscribe();
    loop {
        let pkt = layout.borrow_and_update().clone();
        if let Some(pkt) = pkt
            && write_ipc_raw(&mut wr, &pkt).await.is_err()
        {
            return;
        }
        if layout.changed().await.is_err() {
            return;
        }
    }
}

async fn write_presenter(
    mut wr: OwnedWriteHalf,
    fanout: std::sync::Arc<Fanout>,
    events: mpsc::UnboundedSender<ClientEvent>,
    in_flight: Arc<InFlight>,
) {
    // Subscribe before reading the cached picture, so nothing falls between the two.
    let mut media = fanout.media.subscribe();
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
    // Set while the presenter has enough to do.
    let mut stuck_at: Option<Instant> = None;
    if had_video {
        let _ = events.send(ClientEvent::NeedKeyFrame);
    }
    loop {
        let busy = in_flight.arrived.lock().unwrap().len();
        stuck_at = if busy < IN_FLIGHT { None } else { stuck_at.or_else(|| Some(Instant::now() + NO_REPORT)) };
        fanout.waiting.store((busy + media.len()) as u64, Ordering::Relaxed);
        // Every branch is cancellation-safe; the writes happen after the select resolved.
        let pkt = tokio::select! {
            biased;
            r = layout.changed() => {
                if r.is_err() { return; }
                let Some(pkt) = layout.borrow_and_update().clone() else { continue };
                pkt
            }
            r = full.changed() => {
                if r.is_err() { return; }
                full.borrow_and_update().clone()
            }
            r = overlay.changed() => {
                if r.is_err() { return; }
                overlay.borrow_and_update().clone()
            }
            r = edge.changed() => {
                if r.is_err() { return; }
                edge.borrow_and_update().clone()
            }
            r = keyboard.changed() => {
                if r.is_err() { return; }
                keyboard.borrow_and_update().clone()
            }
            () = in_flight.done.notified(), if stuck_at.is_some() => {
                stuck_at = None; // It moves.
                continue;
            }
            () = tokio::time::sleep_until(stuck_at.unwrap_or(asked)), if stuck_at.is_some() => {
                in_flight.arrived.lock().unwrap().clear();
                continue;
            }
            m = media.recv(), if stuck_at.is_none() => match m {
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
                                if can_ask && asked.elapsed() > ASK_AGAIN_AFTER {
                                    asked = Instant::now();
                                    let _ = events.send(ClientEvent::NeedKeyFrame);
                                }
                                continue;
                            }
                            waiting_since = None;
                        }
                        PacketKind::Audio => {}
                    }
                    if matches!(kind, PacketKind::KeyFrame | PacketKind::DeltaFrame) {
                        in_flight.arrived.lock().unwrap().push_back(at);
                    }
                    bytes
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "presenter lagged; waiting for a fresh keyframe");
                    waiting_since = Some(Instant::now());
                    asked = Instant::now();
                    {
                        let mut counts = fanout.counts.lock().unwrap();
                        counts.dropped += skipped;
                        counts.recoveries += 1;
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
    use crate::ipc::{IPC_HEADER_BYTES, IPC_MAGIC, IPC_MSG_HELLO, IPC_MSG_TOUCH_EVENT, IPC_MSG_VEHICLE_STATE};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = IPC_MAGIC.to_be_bytes().to_vec();
        out.extend([kind, 0, 0, 0]);
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
        out
    }

    async fn attach(role: u8, fanout: &Arc<Fanout>) -> (UnixStream, mpsc::UnboundedReceiver<ClientEvent>) {
        let (mut client, server) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(serve_client(server, fanout.clone(), tx));
        client.write_all(&message(IPC_MSG_HELLO, &[role])).await.unwrap();
        assert!(matches!(rx.recv().await, Some(ClientEvent::Connected(_))));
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
        let (client, mut events) = attach(1, &fanout).await;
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
            assert!(matches!(ev, Ok(Some(ClientEvent::Input(_, PresenterInboundEvent::Touch(_))))), "touch {i}: {ev:?}");
        }
        video.abort();
    }

    /// The QtCar plugin never reads media; gear changes must still get through after minutes of video.
    #[tokio::test]
    async fn vehicle_state_is_not_blocked_by_video_the_plugin_never_reads() {
        let fanout = Arc::new(Fanout::default());
        let (mut plugin, mut events) = attach(2, &fanout).await;
        for _ in 0..200 {
            fanout.publish(PacketKind::KeyFrame, Bytes::from(message(0x02, &[7; 65536])));
            tokio::task::yield_now().await;
        }
        plugin.write_all(&message(IPC_MSG_VEHICLE_STATE, &[2, 0, 0])).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv()).await.expect("reverse gear reported");
        assert!(matches!(ev, Some(ClientEvent::Input(IpcRole::VehiclePlugin, PresenterInboundEvent::VehicleState(_)))));
    }

    #[tokio::test]
    async fn a_restarted_presenter_gets_the_last_picture_and_skips_undecodable_frames() {
        let fanout = Arc::new(Fanout::default());
        let pkt = |tag: u8| Bytes::from(message(0x02, &[tag]));
        fanout.publish(PacketKind::Config, pkt(1));
        fanout.publish(PacketKind::KeyFrame, pkt(2));
        let (mut client, mut events) = attach(1, &fanout).await;
        assert_eq!(next_packet(&mut client).await.last(), Some(&1));
        assert_eq!(next_packet(&mut client).await.last(), Some(&2));
        assert!(matches!(events.recv().await, Some(ClientEvent::NeedKeyFrame)));
        for _ in [SURFACE_FULL, SURFACE_OVERLAY, SURFACE_EDGE, SURFACE_KEYBOARD] {
            assert_eq!(next_packet(&mut client).await[4], crate::ipc::IPC_MSG_UI_SURFACE);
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
        let (mut client, mut events) = attach(1, &fanout).await;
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
        let (mut client, _events) = attach(1, &fanout).await;
        for tag in 1..=5 {
            fanout.publish(PacketKind::KeyFrame, Bytes::from(message(0x02, &[tag])));
        }
        assert_eq!(tags(&mut client).await, [1, 2, 3]);
        tokio::time::sleep(NO_REPORT).await;
        assert_eq!(tags(&mut client).await, [4, 5]);
    }
}
