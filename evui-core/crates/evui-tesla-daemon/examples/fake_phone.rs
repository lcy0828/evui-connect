//! Bench phone: `fake_phone <video.h264> <width> <height> [mirror] ...` serves discovery on :8786 and signaling on :8787, and prints
//! everything the car sends as JSON lines. Lines on stdin drive it: `cut`, `close`, `stop`, `play`,
//! `hot` (ends casting like the app does), `cast` (starts it again), `browser`, `phone` (where it plays its sound), `search`, `chat`,
//! `number`, `leave` (which text field has the focus), `hear <words>`, `heard <words>`, `deaf <why>` (speech), `freeze`, `thaw`
//! (out of reach), `fixed`, `follow` (whether it lays itself out for the car's window), `show <n>` (the n-th video),
//! `turn <n>` (the same without saying so), `stats` (prints what the car reported last), `reject`, `approve`.
//!
//! Encode a clip with: ffmpeg -i in.mp4 -c:v libx264 -profile:v baseline -x264-params aud=1:keyint=60 -an out.h264

#[path = "../src/fake_phone.rs"]
mod fake_phone;

use fake_phone::{Clip, Decision, FakePhone, PhoneCommand, split_access_units};
use tokio::io::AsyncBufReadExt;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut clips: Vec<Clip> = Vec::new();
    let mut rest = args.as_slice();
    while let [file, width, height, more @ ..] = rest {
        let mirrored = more.first().is_some_and(|w| w == "mirror");
        let size = (width.parse().expect("width"), height.parse().expect("height"));
        clips.push(Clip { access_units: split_access_units(&std::fs::read(file)?), size, mirrored });
        rest = &more[usize::from(mirrored)..];
    }
    if clips.is_empty() {
        eprintln!("usage: fake_phone <video.h264> <width> <height> [mirror] ...");
        std::process::exit(64);
    }
    let (phone, mut log) = FakePhone::new(clips);
    tokio::spawn(phone.clone().serve_discovery(TcpListener::bind("0.0.0.0:8786").await?, "测试手机".to_owned()));
    tokio::spawn(phone.clone().serve_signaling(TcpListener::bind("0.0.0.0:8787").await?));
    tokio::spawn(async move {
        while let Some(line) = log.recv().await {
            println!("{line}");
        }
    });
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let mut state = phone.state.lock().unwrap();
        match line.trim() {
            "cut" => drop(phone.commands.send(PhoneCommand::CutLink)),
            "close" => drop(phone.commands.send(PhoneCommand::Close(4005))),
            "stop" => {
                state.sending_video = false;
                let _ = phone.commands.send(PhoneCommand::StreamState("stopped", Some("虚拟屏已关闭，请在手机端重新开启")));
            }
            "play" => state.sending_video = true,
            "hot" => {
                state.casting = false;
                let why = "手机温度过高，已停止投屏以保护设备。请等待手机降温后重新开启。";
                let _ = phone.commands.send(PhoneCommand::StreamState("stopped", Some(why)));
                let _ = phone.commands.send(PhoneCommand::Close(1001));
            }
            "cast" => state.casting = true,
            "browser" => drop(phone.commands.send(PhoneCommand::SoundAt("browser"))),
            "phone" => drop(phone.commands.send(PhoneCommand::SoundAt("phone"))),
            "search" => drop(phone.commands.send(PhoneCommand::Editor(Some(["text", "search", "搜索地点", "com.autonavi.minimap"])))),
            "chat" => drop(phone.commands.send(PhoneCommand::Editor(Some(["text", "send", "", "com.tencent.mm"])))),
            "number" => drop(phone.commands.send(PhoneCommand::Editor(Some(["phone", "done", "输入手机号", "com.example"])))),
            "leave" => drop(phone.commands.send(PhoneCommand::Editor(None))),
            "freeze" => state.frozen = true,
            "thaw" => state.frozen = false,
            "fixed" => state.follows = false,
            "follow" => state.follows = true,
            "stats" => {
                println!("{}", serde_json::json!({"event": "stats", "stats": state.stats, "network": state.network}));
            }
            "reject" => state.decision = Decision::Reject,
            "approve" => state.decision = Decision::Approve,
            other if other.starts_with("show ") || other.starts_with("turn ") => {
                let (what, clip) = other.split_once(' ').expect("matched above");
                let clip = clip.parse().expect("number of a video");
                let _ = phone.commands.send(if what == "show" { PhoneCommand::Show(clip) } else { PhoneCommand::Turn(clip) });
            }
            other if other.starts_with("hear") || other.starts_with("deaf") => {
                let (what, words) = other.split_once(' ').unwrap_or((other, ""));
                let phase = match what { "hear" => "listening", "heard" => "final", _ => "error" };
                let _ = phone.commands.send(PhoneCommand::Voice(phase, (!words.is_empty()).then(|| words.to_owned())));
            }
            other => eprintln!("unknown command {other}"),
        }
    }
    std::future::pending().await
}
