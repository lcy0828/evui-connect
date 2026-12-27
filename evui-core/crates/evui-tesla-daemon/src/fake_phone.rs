//! Stand-in for the Android app, enforcing the same checks as `BridgeServer.kt` / `LocalPairingRegistry.kt` so that a
//! message the real phone would refuse is refused here too. Used by tests and by `examples/fake_phone.rs`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Reject,
}

#[derive(Clone, Debug)]
pub enum PhoneCommand {
    /// Drops the TCP connection without a WebSocket close, like leaving Wi-Fi range.
    CutLink,
    Close(u16),
    /// Shows another clip, as when the phone lays itself out anew or changes what it shows.
    Show(usize),
    /// The same picture format, but the phone is held differently.
    #[allow(dead_code)] // Only the presenter sees the difference, and only the bench has one.
    Turn(usize),
    StreamState(&'static str, Option<&'static str>),
    /// Where the phone plays its sound: phone, browser or both.
    SoundAt(&'static str),
    /// A text field gets the focus: kind, enter key, hint and app. `None`: it loses it.
    Editor(Option<[&'static str; 4]>),
    /// Reports about what it hears: phase, and the words or the explanation.
    Voice(&'static str, Option<String>),
}

pub struct PhoneState {
    pub decision: Decision,
    /// How long someone takes to find the question on the phone and answer it.
    pub answers_after: Duration,
    /// Car clock minus phone clock is `-clock_ms`: a positive value means the phone is ahead.
    pub clock_ms: i64,
    pub casting: bool,
    pub tokens: HashMap<String, String>,
    pub sending_video: bool,
    /// An app that can listen for the car.
    pub hears: bool,
    /// Out of reach, but the connection still stands.
    pub frozen: bool,
    /// Lays itself out anew for each window of the car. Not with a resolution of its own set on it.
    pub follows: bool,
    /// What the car reported last about its side of the picture, and about the link.
    pub stats: Option<Value>,
    pub network: Option<Value>,
    issued: u32,
}

pub struct FakePhone {
    pub state: Mutex<PhoneState>,
    pub commands: broadcast::Sender<PhoneCommand>,
    log: mpsc::UnboundedSender<Value>,
    clips: Vec<Clip>,
}

pub struct Clip {
    pub access_units: Vec<(bool, Vec<u8>)>,
    pub size: (u32, u32),
    /// `phone-mirror` instead of a desktop made for the car.
    pub mirrored: bool,
}

impl FakePhone {
    pub fn new(clips: Vec<Clip>) -> (Arc<Self>, mpsc::UnboundedReceiver<Value>) {
        let (log, rx) = mpsc::unbounded_channel();
        let state = PhoneState {
            decision: Decision::Approve,
            answers_after: Duration::from_millis(300),
            clock_ms: 0,
            casting: true,
            tokens: HashMap::new(),
            sending_video: true,
            hears: true,
            frozen: false,
            follows: true,
            stats: None,
            network: None,
            issued: 0,
        };
        let phone = Self { state: Mutex::new(state), commands: broadcast::channel(16).0, log, clips };
        (Arc::new(phone), rx)
    }

    fn now_ms(&self) -> i64 {
        let real = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        real + self.state.lock().unwrap().clock_ms
    }

    /// `RemoteInputPolicy.isFresh`
    fn is_fresh(&self, message: &Value) -> bool {
        let sent = message["sentAtMs"].as_i64().unwrap_or(-1);
        let now = self.now_ms();
        sent >= 0 && sent <= now + 60_000 && now - sent <= 10_000
    }

    pub async fn serve_signaling(self: Arc<Self>, listener: TcpListener) {
        while let Ok((sock, peer)) = listener.accept().await {
            let phone = self.clone();
            tokio::spawn(async move {
                let end = phone.session(sock).await;
                let _ = phone.log.send(json!({ "event": "closed", "peer": peer.to_string(), "reason": end }));
            });
        }
    }

    #[allow(dead_code)] // Only the bench example serves discovery and real video.
    pub async fn serve_discovery(self: Arc<Self>, listener: TcpListener, name: String) {
        while let Ok((mut sock, _)) = listener.accept().await {
            let local: SocketAddr = sock.local_addr().unwrap();
            let casting = self.state.lock().unwrap().casting;
            let body = json!({
                "product": "EVUI", "schemaVersion": 1, "deviceId": "fake-phone-1", "deviceName": name, "protocolVersion": 1,
                "pairingMode": "phone-confirmation", "castingEnabled": casting,
                "endpoint": format!("ws://{}:8787/ws/signal", local.ip()), "webUrl": format!("http://{}:8786", local.ip()),
            })
            .to_string();
            let _ = sock.read(&mut [0u8; 2048]).await;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = sock.write_all((head + &body).as_bytes()).await;
        }
    }

    fn pair_result(hears: bool, accepted: bool, token: Option<&str>, reason: Option<&str>, revoked: bool) -> Message {
        let v = json!({
            "type": "pair-result", "protocolVersion": 1, "accepted": accepted, "sessionToken": token, "reason": reason,
            "component": {"component": "android-app", "capabilities": if hears { json!(["floating-ime-v1", "voice-input-v1", "receiver-stats-v1"]) } else { json!(["floating-ime-v1"]) }}, "remembered": accepted, "trustRevoked": revoked, "deviceId": "fake-phone-1",
        });
        Message::text(v.to_string())
    }

    fn ime_state(editor: Option<[&str; 4]>) -> Message {
        let [kind, action, hint, app] = editor.unwrap_or(["text", "none", "", ""]);
        let v = json!({
            "type": "ime-state", "protocolVersion": 1, "visible": editor.is_some(), "inputKind": kind, "action": action, "hint": hint,
            "packageName": app, "theme": "dark",
        });
        Message::text(v.to_string())
    }

    fn stream_config(&self, clip: usize) -> Message {
        let Clip { size: (width, height), mirrored, .. } = self.clips[clip];
        let (capture, form) = if mirrored { ("mirror", "phone-mirror") } else { ("independent", "virtual-workspace") };
        let v = json!({
            "type": "stream-config", "protocolVersion": 1, "codec": "avc1.42C02A", "width": width, "height": height,
            "fps": 30, "captureMode": capture, "displayForm": form, "targetComponent": null,
        });
        Message::text(v.to_string())
    }

    fn close(code: u16, reason: &str) -> Message {
        Message::Close(Some(CloseFrame { code: code.into(), reason: reason.to_owned().into() }))
    }

    async fn session(&self, sock: TcpStream) -> String {
        let Ok(ws) = tokio_tungstenite::accept_async(sock).await else { return "handshake".into() };
        let (mut tx, mut rx) = ws.split();
        let mut commands = self.commands.subscribe();
        let mut authenticated = false;
        let mut types_in_the_car = false;
        let mut listening = String::new();
        let hears = self.state.lock().unwrap().hears;
        let mut field = (String::new(), String::new()); // Finished text, and what is still being composed.
        let mut frame_clock = tokio::time::interval(Duration::from_millis(33));
        let mut next = 0usize;
        let mut clip = 0usize;
        let mut sequence = 0u32;
        loop {
            if self.state.lock().unwrap().frozen {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            tokio::select! {
                _ = frame_clock.tick(), if authenticated && !self.clips[clip].access_units.is_empty() => {
                    if !self.state.lock().unwrap().sending_video { next = 0; continue; }
                    let (key, au) = &self.clips[clip].access_units[next % self.clips[clip].access_units.len()];
                    let mut pkt = 0x5244_5631u32.to_be_bytes().to_vec();
                    pkt.extend([1, 1, u8::from(*key), 0]);
                    pkt.extend(sequence.to_be_bytes());
                    pkt.extend((u64::from(sequence) * 33_333).to_be_bytes());
                    pkt.extend((au.len() as u32).to_be_bytes());
                    pkt.extend(au);
                    sequence += 1;
                    next += 1;
                    if tx.send(Message::binary(pkt)).await.is_err() { return "send".into(); }
                }
                Ok(cmd) = commands.recv() => match cmd {
                    PhoneCommand::CutLink => return "cut".into(),
                    PhoneCommand::Turn(other) => (clip, next) = (other, 0),
                    PhoneCommand::Show(other) => {
                        (clip, next) = (other, 0);
                        let _ = tx.send(self.stream_config(clip)).await;
                    }
                    PhoneCommand::Close(code) => {
                        let _ = tx.send(Self::close(code, "")).await;
                        // Like the app's server: hanging up with unread data would reset the connection and lose the code.
                        let _ = tokio::time::timeout(Duration::from_secs(1), async { while let Some(Ok(_)) = rx.next().await {} }).await;
                        return "closed by phone".into();
                    }
                    PhoneCommand::StreamState(state, reason) => {
                        let v = json!({"type": "stream-state", "protocolVersion": 1, "state": state, "reason": reason});
                        let _ = tx.send(Message::text(v.to_string())).await;
                    }
                    PhoneCommand::SoundAt(output) => {
                        let v = json!({"type": "audio-output-state", "protocolVersion": 1, "output": output, "enabled": output != "phone"});
                        let _ = tx.send(Message::text(v.to_string())).await;
                    }
                    // `ImeCoordinator` keeps the phone's own keyboard unless the car offers one.
                    PhoneCommand::Editor(editor) => if types_in_the_car {
                        field.1.clear(); // Apps keep what was searched for in the field.
                        let _ = tx.send(Self::ime_state(editor)).await;
                    }
                    PhoneCommand::Voice(phase, words) => {
                        let mut v = json!({"type": "voice-state", "protocolVersion": 1, "sessionId": listening, "target": "ime", "phase": phase});
                        if let Some(words) = words {
                            // The phone writes into the field by itself (`ImeVoiceConsumer`).
                            match phase {
                                "listening" => field.1 = words.clone(),
                                "final" => { field.1.clear(); field.0.push_str(&words); }
                                _ => field.1.clear(),
                            }
                            v[if phase == "error" { "detail" } else { "text" }] = words.into();
                        } else {
                            v["level"] = 0.6.into();
                        }
                        let _ = tx.send(Message::text(v.to_string())).await;
                    }
                },
                msg = rx.next() => {
                    let text = match msg {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Close(_))) | None => return "closed by car".into(),
                        Some(Ok(_)) => continue,
                        Some(Err(e)) => return e.to_string(),
                    };
                    let Ok(m) = serde_json::from_str::<Value>(&text) else {
                        let _ = tx.send(Self::close(1003, "控制消息格式无效")).await;
                        return "bad json".into();
                    };
                    let kind = m["type"].as_str().unwrap_or_default().to_owned();
                    if !matches!(kind.as_str(), "ping" | "receiver-stats" | "network-quality") { let _ = self.log.send(m.clone()); }
                    if !authenticated {
                        if !matches!(kind.as_str(), "pair-approval-request" | "pair-resume") { continue; }
                        let id = m["clientId"].as_str().unwrap_or_default().to_owned();
                        let valid_id = (32..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                        if m["protocolVersion"] != 1 || !valid_id || m["clientName"].as_str().is_none_or(str::is_empty) || !self.is_fresh(&m) {
                            let _ = tx.send(Self::pair_result(hears, false, None, Some("请更新两端应用，使用手机确认连接"), false)).await;
                            continue;
                        }
                        let resumed = {
                            let state = self.state.lock().unwrap();
                            kind == "pair-resume" && state.tokens.get(&id).is_some_and(|t| m["sessionToken"] == t.as_str())
                        };
                        if !resumed {
                            let pending = json!({"type": "pair-pending", "protocolVersion": 1, "requestId": "r1", "expiresInMs": 60_000});
                            let _ = tx.send(Message::text(pending.to_string())).await;
                            let _ = self.log.send(json!({"event": "asked"}));
                            let answers_after = self.state.lock().unwrap().answers_after;
                            tokio::time::sleep(answers_after).await;
                            if self.state.lock().unwrap().decision == Decision::Reject {
                                let _ = tx.send(Self::pair_result(hears, false, None, Some("手机已拒绝连接"), false)).await;
                                let _ = tx.send(Self::close(1008, "未获得手机确认")).await;
                                return "rejected".into();
                            }
                        }
                        let token = {
                            let mut state = self.state.lock().unwrap();
                            state.issued += 1;
                            let token = format!("token-{:034}", state.issued);
                            state.tokens.insert(id, token.clone());
                            token
                        };
                        authenticated = true;
                        types_in_the_car = m["component"]["capabilities"].as_array().is_some_and(|c| c.iter().any(|c| c == "floating-ime-v1"));
                        let _ = self.log.send(json!({"event": "paired", "resumed": resumed}));
                        let _ = tx.send(Self::pair_result(hears, true, Some(&token), None, false)).await;
                        let _ = tx.send(self.stream_config(clip)).await;
                        continue;
                    }
                    match kind.as_str() {
                        "ping" => {
                            let pong = json!({"type": "pong", "protocolVersion": 1, "id": m["id"], "sentAtMs": m["sentAtMs"]});
                            let _ = tx.send(Message::text(pong.to_string())).await;
                        }
                        "request-key-frame" => next = 0,
                        // `BridgeServer.adaptBrowserViewport`: only the desktop follows the car's window, and not at once.
                        "display-preference" if !self.state.lock().unwrap().follows => {}
                        "display-preference" => {
                            let wanted = m["pixelWidth"].as_f64().unwrap_or(1.0) / m["pixelHeight"].as_f64().unwrap_or(1.0);
                            let off = |c: &Clip| (f64::from(c.size.0) / f64::from(c.size.1) / wanted - 1.0).abs();
                            let best = (0..self.clips.len()).filter(|&i| !self.clips[i].mirrored).min_by(|&a, &b| off(&self.clips[a]).total_cmp(&off(&self.clips[b])));
                            if let Some(best) = best && !self.clips[clip].mirrored && off(&self.clips[clip]) > 0.08 && best != clip {
                                let commands = self.commands.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(1200)).await;
                                    let _ = commands.send(PhoneCommand::Show(best));
                                });
                            }
                        }
                        "receiver-stats" if hears => self.state.lock().unwrap().stats = Some(m),
                        "network-quality" if hears => self.state.lock().unwrap().network = Some(m),
                        // `EvuiProxyImeService` and the field behind it.
                        "ime-composing" | "ime-commit" | "ime-action" => {
                            let (done, composing) = &mut field;
                            let mut enter = false;
                            match kind.as_str() {
                                "ime-composing" => *composing = m["text"].as_str().unwrap_or_default().to_owned(),
                                "ime-commit" => {
                                    done.push_str(&std::mem::take(composing));
                                    done.push_str(m["text"].as_str().unwrap_or_default());
                                    enter = m["performAction"] == true;
                                }
                                _ if m["action"] == "backspace" => drop(done.pop()),
                                _ if m["action"] == "clear" => done.clear(),
                                _ => enter = true,
                            }
                            let _ = self.log.send(json!({"event": "field", "text": done, "composing": composing, "enter": enter && m["action"] != "dismiss"}));
                            if enter {
                                let _ = tx.send(Self::ime_state(None)).await;
                            }
                        }
                        "voice-start" if hears => listening = m["sessionId"].as_str().unwrap_or_default().to_owned(),
                        "voice-stop" if hears && m["sessionId"] == listening.as_str() => {
                            let phase = if m["cancel"] == true { "cancelled" } else { "processing" };
                            let v = json!({"type": "voice-state", "protocolVersion": 1, "sessionId": listening, "target": "ime", "phase": phase});
                            let _ = tx.send(Message::text(v.to_string())).await;
                        }
                        "touch" | "key" => {
                            if !self.is_fresh(&m) { let _ = self.log.send(json!({"event": "stale-input"})); }
                        }
                        _ => {
                            let _ = tx.send(Self::close(1003, "控制消息类型无效")).await;
                            return format!("unknown type {kind}");
                        }
                    }
                }
            }
        }
    }
}

/// Splits an Annex-B file encoded with access unit delimiters (`-x264-params aud=1`).
#[allow(dead_code)]
pub fn split_access_units(stream: &[u8]) -> Vec<(bool, Vec<u8>)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 4 < stream.len() {
        if stream[i..i + 4] == [0, 0, 0, 1] && stream[i + 4] & 0x1F == 9 {
            starts.push(i);
        }
        i += 1;
    }
    starts.push(stream.len());
    starts
        .windows(2)
        .map(|w| {
            let au = stream[w[0]..w[1]].to_vec();
            (au.windows(4).any(|n| n[..3] == [0, 0, 1] && n[3] & 0x1F == 5), au)
        })
        .collect()
}
