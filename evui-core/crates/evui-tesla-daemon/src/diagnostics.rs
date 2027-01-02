//! In-memory ring-buffered tracing log collector and one-click sanitized diagnostic bundle exporter.
//!
//! Redacts Bluetooth MACs, AP BSSID, Wi-Fi SSID/passphrase, QR payloads, MFi upload tokens,
//! PEM private keys, and 17-character Tesla VINs before writing `diagnostics.txt` to `files/`.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

use crate::error_report::TracingErrorEvent;
use crate::status::AppStatus;

pub const DIAGNOSTICS_FILENAME: &str = "diagnostics.txt";
pub const PRESENTER_ERROR_LOG_FILENAME: &str = "presenter-errors.log";
const MAX_LOG_LINES: usize = 400;
const MAX_LINE_CHARS: usize = 320;
const MAX_PRESENTER_TAIL_BYTES: usize = 4 * 1024;

/// Thread-safe bounded ring buffer holding the most recent daemon log lines in RAM.
#[derive(Clone, Default)]
pub struct LogRingBuffer {
    lines: Arc<Mutex<VecDeque<String>>>,
}

impl LogRingBuffer {
    pub fn push(&self, line: String) {
        let mut guard = self
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(line);
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Lock-safe snapshot for panic hooks: never blocks or double-panics if the mutex is held or poisoned.
    pub fn try_snapshot(&self) -> Vec<String> {
        match self.lines.try_lock() {
            Ok(g) => g.iter().cloned().collect(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().iter().cloned().collect(),
            Err(std::sync::TryLockError::WouldBlock) => Vec::new(),
        }
    }
}

/// Lightweight `tracing_subscriber::Layer` capturing formatted events into `LogRingBuffer`
/// and optionally forwarding `ERROR`-level events to `ErrorReporter`.
pub struct LogRingLayer {
    ring: LogRingBuffer,
    error_tx: Option<tokio::sync::mpsc::UnboundedSender<TracingErrorEvent>>,
}

impl LogRingLayer {
    pub fn new(
        ring: LogRingBuffer,
        error_tx: Option<tokio::sync::mpsc::UnboundedSender<TracingErrorEvent>>,
    ) -> Self {
        Self { ring, error_tx }
    }
}

#[derive(Default)]
struct FieldRecorder {
    message: Option<String>,
    fields: Vec<String>,
}

impl Visit for FieldRecorder {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_owned());
        } else {
            self.fields.push(format!("{}={}", field.name(), value));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let formatted = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(formatted);
        } else {
            self.fields.push(format!("{}={}", field.name(), formatted));
        }
    }
}

impl<S: Subscriber> Layer<S> for LogRingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut rec = FieldRecorder::default();
        event.record(&mut rec);
        let meta = event.metadata();
        let now_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut line = format!("[{now_s}] {:5} {}", meta.level(), meta.target());
        let msg_for_err = if *meta.level() == tracing::Level::ERROR {
            let mut summary = rec.message.clone().unwrap_or_default();
            for f in &rec.fields {
                if !summary.is_empty() {
                    summary.push(' ');
                }
                summary.push_str(f);
            }
            Some(summary)
        } else {
            None
        };
        if let Some(msg) = rec.message {
            let _ = write!(line, ": {msg}");
        }
        for f in rec.fields {
            let _ = write!(line, " {f}");
        }
        let clipped: String = line.chars().take(MAX_LINE_CHARS).collect();
        self.ring.push(clipped);
        if let (Some(tx), Some(msg)) = (&self.error_tx, msg_for_err) {
            let _ = tx.send(TracingErrorEvent {
                target: meta.target().to_owned(),
                message: msg,
            });
        }
    }
}

/// Mask a Bluetooth / Wi-Fi MAC (`02:00:00:AA:BB:CC` -> `XX:XX:XX:XX:BB:CC`), preserving last 2 octets.
pub fn mask_mac(mac: &str) -> String {
    let trimmed = mac.trim();
    if is_mac_bytes(trimmed.as_bytes()) {
        format!("XX:XX:XX:XX:{}", &trimmed[12..17].to_ascii_uppercase())
    } else {
        "<MAC-REDACTED>".to_owned()
    }
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn is_mac_bytes(b: &[u8]) -> bool {
    b.len() == 17
        && b[2] == b':'
        && b[5] == b':'
        && b[8] == b':'
        && b[11] == b':'
        && b[14] == b':'
        && is_hex(b[0])
        && is_hex(b[1])
        && is_hex(b[3])
        && is_hex(b[4])
        && is_hex(b[6])
        && is_hex(b[7])
        && is_hex(b[9])
        && is_hex(b[10])
        && is_hex(b[12])
        && is_hex(b[13])
        && is_hex(b[15])
        && is_hex(b[16])
}

/// Scrub sensitive identifiers (MACs, hotspot SSIDs, upload tokens, PEM keys, VINs) from free-form text.
pub fn sanitize_text(input: &str) -> String {
    // 1. Strip any PEM private key block if accidentally logged.
    let mut s = input.to_owned();
    while let Some(start) = s.find("-----BEGIN ") {
        if let Some(end_rel) = s[start..].find("-----END ") {
            let end_line = s[start + end_rel..]
                .find('\n')
                .map_or(s.len(), |n| start + end_rel + n + 1);
            s.replace_range(start..end_line, "<PEM-REDACTED>\n");
        } else {
            s.replace_range(start.., "<PEM-REDACTED>");
            break;
        }
    }

    // 2. Redact upload query tokens (`?t=<token>`) with a forward-only cursor.
    let mut search_from = 0usize;
    while let Some(rel) = s[search_from..].find("?t=") {
        let val_start = search_from + rel + 3;
        let end = s[val_start..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .map_or(s.len(), |n| val_start + n);
        const REDACTED: &str = "<REDACTED>";
        s.replace_range(val_start..end, REDACTED);
        search_from = val_start + REDACTED.len();
    }

    // 3. Redact hotspot SSID (`EVUI-XXXX` -> `EVUI-****`) while keeping `EVUI-TESLA-001`.
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 17 <= bytes.len() && is_mac_bytes(&bytes[i..i + 17]) {
            let tail = std::str::from_utf8(&bytes[i + 12..i + 17]).unwrap_or("XX:XX");
            out.push_str("XX:XX:XX:XX:");
            out.push_str(&tail.to_ascii_uppercase());
            i += 17;
            continue;
        }
        if i + 9 <= bytes.len()
            && &bytes[i..i + 5] == b"EVUI-"
            && bytes[i + 5..i + 9].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && (i + 9 == bytes.len() || !(bytes[i + 9].is_ascii_alphanumeric() || bytes[i + 9] == b'-'))
        {
            out.push_str("EVUI-****");
            i += 9;
            continue;
        }
        if i + 17 <= bytes.len()
            && (bytes[i..i + 3] == *b"5YJ"
                || bytes[i..i + 3] == *b"LRW"
                || bytes[i..i + 3] == *b"XP7"
                || bytes[i..i + 3] == *b"7SA")
            && bytes[i..i + 17].iter().all(u8::is_ascii_alphanumeric)
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && (i + 17 == bytes.len() || !bytes[i + 17].is_ascii_alphanumeric())
        {
            out.push_str("<VIN-REDACTED>");
            i += 17;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_known_strings(raw: &str, names: &[String], ids: &[String]) -> String {
    let mut out = raw.to_owned();
    for name in names {
        if !name.is_empty() {
            out = out.replace(name.as_str(), "<DEVICE-REDACTED>");
        }
    }
    for id in ids {
        if !id.is_empty() {
            out = out.replace(id.as_str(), "<ID-REDACTED>");
        }
    }
    // Redact Tesla Bluetooth device name embedded in `page.note` ("声音走车机蓝牙，来自“...”").
    while let Some(start) = out.find("来自“") {
        let after = start + "来自“".len();
        if let Some(rel_end) = out[after..].find('”') {
            let end = after + rel_end;
            if &out[after..end] != "<DEVICE-REDACTED>" {
                out.replace_range(after..end, "<DEVICE-REDACTED>");
                continue;
            }
        }
        break;
    }
    sanitize_text(&out)
}

fn redact_request_obj(req: &mut serde_json::Map<String, Value>) {
    let sensitive_action = req
        .get("do")
        .and_then(Value::as_str)
        .is_some_and(|a| matches!(a, "connect" | "forget" | "select_carplay_phone" | "forget_carplay_phone"));
    if sensitive_action
        && req.get("phone").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
    {
        req.insert("phone".into(), Value::String("<ID-REDACTED>".into()));
    }
}

/// Produce a privacy-sanitized JSON snapshot of `AppStatus`.
pub fn sanitize_status_json(status: &AppStatus) -> Value {
    let mut val = serde_json::to_value(status).unwrap_or(Value::Null);

    // Collect known device names and IDs BEFORE redacting structured fields so free-form fields
    // (`message`, `page.title`, `page.body`, `page.note`, `carplay.detail`, etc.) cannot leak them.
    let mut names: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let mut push_name = |s: &str| {
        if !s.is_empty() && !names.iter().any(|x| x == s) {
            names.push(s.to_owned());
        }
    };
    let mut push_id = |s: &str| {
        if !s.is_empty() && !ids.iter().any(|x| x == s) {
            ids.push(s.to_owned());
        }
    };
    if let Some(s) = val.get("phone").and_then(|p| p.get("name")).and_then(Value::as_str) {
        push_name(s);
    }
    if let Some(cp) = val.get("carplay") {
        if let Some(s) = cp.get("connected_phone").and_then(Value::as_str) {
            push_name(s);
        }
        if let Some(arr) = cp.get("iphones").and_then(Value::as_array) {
            for p in arr {
                if let Some(s) = p.get("name").and_then(Value::as_str) {
                    push_name(s);
                }
            }
        }
    }
    if let Some(s) = val
        .get("android_auto")
        .and_then(|a| a.get("connected_phone"))
        .and_then(Value::as_str)
    {
        push_name(s);
    }
    if let Some(arr) = val.get("devices").and_then(Value::as_array) {
        for d in arr {
            if let Some(s) = d.get("name").and_then(Value::as_str) {
                push_name(s);
            }
            if let Some(s) = d.get("device_id").and_then(Value::as_str) {
                push_id(s);
            }
        }
    }
    if let Some(arr) = val.get("page").and_then(|p| p.get("phones")).and_then(Value::as_array) {
        for p in arr {
            if let Some(s) = p.get("name").and_then(Value::as_str) {
                push_name(s);
            }
        }
    }
    names.sort_by_key(|s| std::cmp::Reverse(s.len()));
    ids.sort_by_key(|s| std::cmp::Reverse(s.len()));

    if let Some(msg) = val.get("message").and_then(Value::as_str).map(str::to_owned)
        && !msg.is_empty()
    {
        val["message"] = Value::String(redact_known_strings(&msg, &names, &ids));
    }
    if let Some(hs) = val.get_mut("hotspot").and_then(Value::as_object_mut) {
        if let Some(ssid) = hs.get("ssid").and_then(Value::as_str)
            && !ssid.is_empty()
        {
            hs.insert("ssid".into(), Value::String("EVUI-****".into()));
        }
        if let Some(pass) = hs.get("passphrase").and_then(Value::as_str)
            && !pass.is_empty()
        {
            hs.insert("passphrase".into(), Value::String("<REDACTED>".into()));
        }
        if let Some(qr) = hs.get("qr").and_then(Value::as_str)
            && !qr.is_empty()
        {
            hs.insert("qr".into(), Value::String("<OMITTED>".into()));
        }
        if let Some(msg) = hs.get("message").and_then(Value::as_str)
            && !msg.is_empty()
        {
            hs.insert("message".into(), Value::String(redact_known_strings(msg, &names, &ids)));
        }
    }
    if let Some(phone) = val.get_mut("phone").and_then(Value::as_object_mut)
        && let Some(name) = phone.get("name").and_then(Value::as_str)
        && !name.is_empty()
    {
        phone.insert("name".into(), Value::String("<DEVICE-REDACTED>".into()));
    }
    if let Some(cp) = val.get_mut("carplay").and_then(Value::as_object_mut) {
        if let Some(mac) = cp.get("bt_mac").and_then(Value::as_str) {
            cp.insert("bt_mac".into(), Value::String(mask_mac(mac)));
        }
        if let Some(name) = cp.get("connected_phone").and_then(Value::as_str)
            && !name.is_empty()
        {
            cp.insert("connected_phone".into(), Value::String("<DEVICE-REDACTED>".into()));
        }
        if let Some(detail) = cp.get("detail").and_then(Value::as_str) {
            cp.insert("detail".into(), Value::String(redact_known_strings(detail, &names, &ids)));
        }
        if let Some(up) = cp.get_mut("mfi_upload").and_then(Value::as_object_mut) {
            up.insert("url".into(), Value::String("<REDACTED>".into()));
            up.insert("qr".into(), Value::String("<OMITTED>".into()));
        }
        if let Some(iphones) = cp.get_mut("iphones").and_then(Value::as_array_mut) {
            for phone in iphones {
                if let Some(obj) = phone.as_object_mut() {
                    if let Some(mac) = obj.get("mac").and_then(Value::as_str) {
                        obj.insert("mac".into(), Value::String(mask_mac(mac)));
                    }
                    if let Some(name) = obj.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        obj.insert("name".into(), Value::String("<DEVICE-REDACTED>".into()));
                    }
                }
            }
        }
    }
    if let Some(aa) = val.get_mut("android_auto").and_then(Value::as_object_mut) {
        if let Some(bssid) = aa.get("ap_bssid").and_then(Value::as_str) {
            aa.insert("ap_bssid".into(), Value::String(mask_mac(bssid)));
        }
        if let Some(name) = aa.get("connected_phone").and_then(Value::as_str)
            && !name.is_empty()
        {
            aa.insert("connected_phone".into(), Value::String("<DEVICE-REDACTED>".into()));
        }
        if let Some(detail) = aa.get("detail").and_then(Value::as_str) {
            aa.insert("detail".into(), Value::String(redact_known_strings(detail, &names, &ids)));
        }
    }
    if let Some(devices) = val.get_mut("devices").and_then(Value::as_array_mut) {
        for (idx, dev) in devices.iter_mut().enumerate() {
            if let Some(obj) = dev.as_object_mut() {
                if obj.get("name").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                    obj.insert("name".into(), Value::String(format!("<DEVICE-{}>", idx + 1)));
                }
                if obj.get("device_id").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                    obj.insert("device_id".into(), Value::String(format!("<ID-{}>", idx + 1)));
                }
            }
        }
    }
    if let Some(g) = val.get_mut("guidance").and_then(Value::as_object_mut) {
        for field in [
            "current_road",
            "destination",
            "after_road",
            "instruction",
            "exit_info",
            "lane_description",
        ] {
            if g.get(field).and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                g.insert(field.into(), Value::String("<LOCATION-REDACTED>".into()));
            }
        }
    }
    if let Some(np) = val.get_mut("now_playing").and_then(Value::as_object_mut) {
        for field in ["title", "artist", "album"] {
            if np.get(field).and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                np.insert(field.into(), Value::String("<MEDIA-REDACTED>".into()));
            }
        }
    }
    if let Some(page) = val.get_mut("page").and_then(Value::as_object_mut) {
        for field in ["title", "body", "note"] {
            if let Some(txt) = page.get(field).and_then(Value::as_str)
                && !txt.is_empty()
            {
                page.insert(field.into(), Value::String(redact_known_strings(txt, &names, &ids)));
            }
        }
        if let Some(buttons) = page.get_mut("buttons").and_then(Value::as_array_mut) {
            for b in buttons {
                if let Some(req) = b.get_mut("request").and_then(Value::as_object_mut) {
                    redact_request_obj(req);
                }
            }
        }
        if let Some(phones) = page.get_mut("phones").and_then(Value::as_array_mut) {
            for p in phones {
                if let Some(obj) = p.as_object_mut() {
                    if obj.get("name").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                        obj.insert("name".into(), Value::String("<DEVICE-REDACTED>".into()));
                    }
                    if let Some(req) = obj
                        .get_mut("button")
                        .and_then(Value::as_object_mut)
                        .and_then(|b| b.get_mut("request"))
                        .and_then(Value::as_object_mut)
                    {
                        redact_request_obj(req);
                    }
                }
            }
        }
    }
    val
}

/// Read the bounded tail of `$EVUIOS_RUNTIME_DIR/presenter-errors.log` if present and non-empty.
pub fn read_presenter_error_tail(runtime_dir: &Path) -> Option<String> {
    let path = runtime_dir.join(PRESENTER_ERROR_LOG_FILENAME);
    let raw = std::fs::read(&path).ok()?;
    if raw.is_empty() {
        return None;
    }
    let slice = if raw.len() > MAX_PRESENTER_TAIL_BYTES {
        &raw[raw.len() - MAX_PRESENTER_TAIL_BYTES..]
    } else {
        &raw[..]
    };
    let text = String::from_utf8_lossy(slice).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

pub fn build_sanitized_report(
    status: &AppStatus,
    logs: &[String],
    presenter_tail: Option<&str>,
    version: &str,
) -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let sanitized_status = sanitize_status_json(status);
    let status_pretty = serde_json::to_string_pretty(&sanitized_status).unwrap_or_else(|_| "{}".into());

    let mut out = String::with_capacity(status_pretty.len() + logs.len() * 96 + 512);
    let _ = writeln!(out, "=== EVUI Connect 脱敏诊断报告 ===");
    let _ = writeln!(out, "version: {version}");
    let _ = writeln!(out, "arch: {} / {}", std::env::consts::OS, std::env::consts::ARCH);
    let _ = writeln!(out, "generated_utc_ms: {now_ms}");
    let _ = writeln!(out, "privacy: 已自动脱敏热点密码、SSID、二维码、蓝牙/AP MAC、上传口令、VIN 与私钥内容");
    let _ = writeln!(out);
    let _ = writeln!(out, "=== 1. 运行状态快照（已脱敏） ===");
    let _ = writeln!(out, "{status_pretty}");
    let _ = writeln!(out);
    let _ = writeln!(out, "=== 2. 最近守护进程日志（共 {} 条，已脱敏） ===", logs.len());
    for line in logs {
        let _ = writeln!(out, "{}", sanitize_text(line));
    }
    if let Some(tail) = presenter_tail.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(out);
        let _ = writeln!(out, "=== 3. 上屏渲染进程最近报错（已脱敏） ===");
        let _ = writeln!(out, "{}", sanitize_text(tail));
    }
    out
}

/// Atomically write the sanitized diagnostic report into `<upload_dir>/diagnostics.txt`
/// so the Web UI can fetch and download it via EvuiOS `files.read`.
pub fn export_sanitized_bundle(
    upload_dir: &Path,
    runtime_dir: Option<&Path>,
    status: &AppStatus,
    logs: &[String],
    version: &str,
) -> Result<(PathBuf, usize), String> {
    std::fs::create_dir_all(upload_dir).map_err(|e| format!("无法创建诊断输出目录：{e}"))?;
    let presenter_tail = runtime_dir.and_then(read_presenter_error_tail);
    let report = build_sanitized_report(status, logs, presenter_tail.as_deref(), version);
    let path = upload_dir.join(DIAGNOSTICS_FILENAME);
    static DIAG_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = DIAG_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = upload_dir.join(format!("{DIAGNOSTICS_FILENAME}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> Result<(), String> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("写入诊断文件失败：{e}"))?;
        f.write_all(report.as_bytes())
            .map_err(|e| format!("写入诊断内容失败：{e}"))?;
        f.sync_all().map_err(|e| format!("同步诊断文件失败：{e}"))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("保存诊断文件失败：{e}"));
    }
    Ok((path, report.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_text_redacts_macs_ssids_tokens_vins_and_pem_keys() {
        let raw = "bt=02:00:00:AA:BB:CC ssid=EVUI-ABCD url=http://192.168.49.1:7018/?t=SecretTok1234567 vin=LRW3E7FA9MC123456\n-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMG\n-----END PRIVATE KEY-----\ndone";
        let clean = sanitize_text(raw);
        assert!(!clean.contains("02:00:00:AA:BB:CC"));
        assert!(clean.contains("XX:XX:XX:XX:BB:CC"));
        assert!(!clean.contains("EVUI-ABCD"));
        assert!(clean.contains("EVUI-****"));
        assert!(!clean.contains("SecretTok1234567"));
        assert!(clean.contains("?t=<REDACTED>"));
        assert!(!clean.contains("LRW3E7FA9MC123456"));
        assert!(clean.contains("<VIN-REDACTED>"));
        assert!(!clean.contains("MIGHAgEAMBMG"));
        assert!(clean.contains("<PEM-REDACTED>"));
    }

    #[test]
    fn ring_buffer_caps_lines_fifo() {
        let ring = LogRingBuffer::default();
        for i in 0..(MAX_LOG_LINES + 25) {
            ring.push(format!("line-{i}"));
        }
        let snap = ring.snapshot();
        assert_eq!(snap.len(), MAX_LOG_LINES);
        assert_eq!(snap.first().unwrap(), "line-25");
        assert_eq!(snap.last().unwrap(), &format!("line-{}", MAX_LOG_LINES + 24));
        assert_eq!(ring.try_snapshot().len(), MAX_LOG_LINES);
    }

    #[test]
    fn sanitize_status_json_redacts_guidance_media_and_device_names() {
        use crate::status::{
            AndroidAutoInfo, AppState, CarPlayInfo, CarPlayIphoneInfo, DeviceInfo, ErrorReportStatus,
            HotspotInfo, Page, PageButton, PagePhone, PhoneInfo, Request,
        };
        use evui_media_bus::{NowPlayingSnapshot, RouteGuidanceSnapshot};

        let status = AppStatus {
            state: AppState::Projecting,
            message: "和 Alice's iPhone 的连接断了，dev-secret-123 等待重连".into(),
            projection_mode: "all",
            auto_hotspot: true,
            audio_mode: "cabin_pipewire",
            default_layout: "full_width",
            active_layout: "full_width",
            layout_note: None,
            fixed_size: false,
            auto_restore: true,
            restore_delay_secs: 5,
            debug_hud: false,
            carplay_scale: "normal",
            ui_style: "airy",
            hotspot: HotspotInfo::default(),
            phone: PhoneInfo {
                name: "Alice's iPhone".into(),
                connected: true,
                protocol: "carplay",
                phase: "playing",
                minimized: false,
            },
            devices: vec![DeviceInfo {
                device_id: "dev-secret-123".into(),
                name: "Bob's Xiaomi".into(),
                protocol: "carlife",
                present: true,
                casting_enabled: true,
                remembered: true,
            }],
            page: Page {
                title: "Alice's iPhone".into(),
                note: "声音走车机蓝牙，来自“乘客的华为手机”。".into(),
                buttons: vec![PageButton {
                    label: "重新连接",
                    primary: true,
                    confirm: None,
                    request: Request::Connect("dev-secret-123".into()),
                }],
                phones: vec![PagePhone {
                    name: "Carol's Phone".into(),
                    status: "在线".into(),
                    button: Some(PageButton {
                        label: "忘记",
                        primary: false,
                        confirm: Some("确认忘记"),
                        request: Request::Forget("dev-secret-456".into()),
                    }),
                }],
                ..Page::default()
            },
            carplay: Some(CarPlayInfo {
                bt_type: "bluez".into(),
                bluez_ready: true,
                can_switch_bluez: false,
                bt_overridden: false,
                bt_mac: Some("AA:BB:CC:DD:EE:FF".into()),
                mfi_source: "chip".into(),
                mfi_ready: true,
                mfi_policy: "auto",
                mfi_chip_available: true,
                mfi_custom_installed: false,
                mfi_cert_bytes: 0,
                mfi_cert_sha256: None,
                mfi_notice: None,
                mfi_notice_error: false,
                mfi_upload: None,
                fps: 60,
                hevc: true,
                dpi: 160,
                dock_position: "left",
                night_mode: "auto",
                gps_mode: "auto",
                iphones: vec![CarPlayIphoneInfo {
                    mac: "AA:BB:CC:DD:EE:FF".into(),
                    name: "Alice's iPhone".into(),
                    connected: true,
                    active: true,
                    auto_connect: true,
                    held_back: false,
                }],
                hotspot_ready: true,
                ready: true,
                connected_phone: Some("Alice's iPhone".into()),
                held_back: false,
                paired_count: 1,
                stage: "active".into(),
                detail: String::new(),
            }),
            android_auto: Some(AndroidAutoInfo {
                bluez_ready: true,
                can_switch_bluez: false,
                hotspot_ready: true,
                ready: true,
                connected_phone: Some("Pixel 9 Pro".into()),
                stage: "active".into(),
                detail: String::new(),
                tcp_port: 5277,
                ap_bssid: Some("11:22:33:44:55:66".into()),
            }),
            guidance: Some(RouteGuidanceSnapshot {
                active: true,
                current_road: Some("世纪大道".into()),
                destination: Some("浦东国际机场 T2".into()),
                instruction: Some("前方 200 米右转".into()),
                after_road: Some("迎宾高速".into()),
                exit_info: Some("3B 出口".into()),
                lane_description: Some("靠右进 3B 匝道".into()),
                ..RouteGuidanceSnapshot::default()
            }),
            now_playing: Some(NowPlayingSnapshot {
                active: true,
                title: Some("Private Song".into()),
                artist: Some("Private Artist".into()),
                album: Some("Private Album".into()),
                ..NowPlayingSnapshot::default()
            }),
            diagnostics_exported_ms: None,
            diagnostics_error: None,
            protocol_notice: None,
            protocol_notice_ms: None,
            error_report: ErrorReportStatus::default(),
        };

        let sanitized = sanitize_status_json(&status);
        let serialized = sanitized.to_string();
        for leaked in [
            "Alice's iPhone",
            "Pixel 9 Pro",
            "Bob's Xiaomi",
            "Carol's Phone",
            "乘客的华为手机",
            "dev-secret-123",
            "dev-secret-456",
            "世纪大道",
            "浦东国际机场",
            "迎宾高速",
            "3B 出口",
            "3B 匝道",
            "Private Song",
            "Private Artist",
            "Private Album",
            "AA:BB:CC:DD:EE:FF",
            "11:22:33:44:55:66",
        ] {
            assert!(!serialized.contains(leaked), "leaked PII `{leaked}` in {serialized}");
        }
        assert!(serialized.contains("<LOCATION-REDACTED>"));
        assert!(serialized.contains("<MEDIA-REDACTED>"));
        assert!(serialized.contains("<DEVICE-REDACTED>"));
    }
}
