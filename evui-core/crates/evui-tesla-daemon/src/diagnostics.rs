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
        let mut guard = self.lines.lock().unwrap();
        if guard.len() >= MAX_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(line);
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.lines.lock().unwrap().iter().cloned().collect()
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

/// Produce a privacy-sanitized JSON snapshot of `AppStatus`.
pub fn sanitize_status_json(status: &AppStatus) -> Value {
    let mut val = serde_json::to_value(status).unwrap_or(Value::Null);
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
    }
    if let Some(cp) = val.get_mut("carplay").and_then(Value::as_object_mut) {
        if let Some(mac) = cp.get("bt_mac").and_then(Value::as_str) {
            cp.insert("bt_mac".into(), Value::String(mask_mac(mac)));
        }
        if let Some(detail) = cp.get("detail").and_then(Value::as_str) {
            cp.insert("detail".into(), Value::String(sanitize_text(detail)));
        }
        if let Some(up) = cp.get_mut("mfi_upload").and_then(Value::as_object_mut) {
            up.insert("url".into(), Value::String("<REDACTED>".into()));
            up.insert("qr".into(), Value::String("<OMITTED>".into()));
        }
        if let Some(iphones) = cp.get_mut("iphones").and_then(Value::as_array_mut) {
            for phone in iphones {
                if let Some(obj) = phone.as_object_mut()
                    && let Some(mac) = obj.get("mac").and_then(Value::as_str)
                {
                    obj.insert("mac".into(), Value::String(mask_mac(mac)));
                }
            }
        }
    }
    if let Some(aa) = val.get_mut("android_auto").and_then(Value::as_object_mut) {
        if let Some(bssid) = aa.get("ap_bssid").and_then(Value::as_str) {
            aa.insert("ap_bssid".into(), Value::String(mask_mac(bssid)));
        }
        if let Some(detail) = aa.get("detail").and_then(Value::as_str) {
            aa.insert("detail".into(), Value::String(sanitize_text(detail)));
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
    let tmp = upload_dir.join("diagnostics.txt.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("写入诊断文件失败：{e}"))?;
    f.write_all(report.as_bytes())
        .map_err(|e| format!("写入诊断内容失败：{e}"))?;
    f.sync_all().map_err(|e| format!("同步诊断文件失败：{e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("保存诊断文件失败：{e}"))?;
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
    }
}
