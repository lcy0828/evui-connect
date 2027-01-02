//! Automatic & on-demand sanitized error/crash reporting to the EVUI backend
//! (`POST /api/v1/app/crash-reports`, primary `https://evui.cn`, fallback `https://p.evui.cn`).
//!
//! Design invariants:
//! - **Privacy-first**: Every summary, stack trace, and status snapshot passes through
//!   [`crate::diagnostics::sanitize_text`] / [`crate::diagnostics::sanitize_status_json`] before
//!   hitting disk or the network. Uses the random anonymous `installation_id`, never VIN/MAC.
//! - **Bounded storage**: Pending queue `<data_dir>/pending_errors/` retains at most
//!   `MAX_PENDING_FILES` (10) JSON files (<= ~24 KB each, <= 240 KB total) and expires entries
//!   older than 14 days.
//! - **Rate-limited & deduplicated**: Per-signature 15-minute cooldown + max 5 auto-uploads per
//!   30-minute window; server-side `(installation_id, crash_key)` deduplication prevents duplicates.
//! - **Zero extra dependencies**: Routes HTTPS requests through EvuiOS's `EVUIOS_API` (`net.fetch`,
//!   which handles TLS, WebPKI roots, domain allowlist, and omits browser `Origin` headers so
//!   `account-service`'s `noBrowser` middleware accepts it). Falls back to direct plain HTTP for
//!   `http://` test/local endpoints when `EVUIOS_API` is absent.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, watch};

use crate::diagnostics::{LogRingBuffer, read_presenter_error_tail, sanitize_status_json, sanitize_text};
use crate::status::{AppStatus, ErrorReportStatus};

pub const DEFAULT_ENDPOINTS: &[&str] = &[
    "https://evui.cn/api/v1/app/crash-reports",
    "https://p.evui.cn/api/v1/app/crash-reports",
];

pub const PENDING_DIR_NAME: &str = "pending_errors";
pub const ALIVE_MARKER_FILE: &str = "daemon_alive.json";
pub const PRESENTER_CRASH_PREFIX: &str = "presenter_crash_";

const MAX_PENDING_FILES: usize = 10;
const MAX_PENDING_AGE_SECS: u64 = 14 * 24 * 3600;
const MAX_SUMMARY_BYTES: usize = 280;
const MAX_STACK_TRACE_BYTES: usize = 18 * 1024;
const CATEGORY_COOLDOWN: Duration = Duration::from_secs(15 * 60);
const RATE_WINDOW: Duration = Duration::from_secs(30 * 60);
const MAX_UPLOADS_PER_WINDOW: usize = 5;
const FLUSH_INTERVAL: Duration = Duration::from_secs(120);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HTTP_RESPONSE_BYTES: usize = 64 * 1024;

/// JSON payload matching `RevDash/account-service`'s `POST /api/v1/app/crash-reports` (`CreateCrashReport`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerCrashReport {
    pub crash_key: String,
    pub installation_id: String,
    pub kind: String,
    pub process_name: String,
    pub thread_name: String,
    pub app_version: String,
    pub version_code: u32,
    pub android_sdk: u32,
    pub android_release: String,
    pub device_model: String,
    pub display_mode: String,
    pub privilege_provider: String,
    pub summary: String,
    pub stack_trace: String,
    pub occurred_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AliveMarker {
    pid: u32,
    version: String,
    started_at: i64,
}

/// Event emitted from `tracing::Level::ERROR` inside `LogRingLayer`.
#[derive(Clone, Debug)]
pub struct TracingErrorEvent {
    pub target: String,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct ErrorReporterConfig {
    pub data_dir: PathBuf,
    pub runtime_dir: Option<PathBuf>,
    pub installation_id: String,
    pub app_version: String,
    pub endpoints: Vec<String>,
    /// Value of `EVUIOS_API` (`http://127.0.0.1:<port>/<key>`), if running under EvuiOS.
    pub evuios_api: Option<String>,
    pub initial_enabled: bool,
}

impl ErrorReporterConfig {
    pub fn endpoint_host_label(&self) -> String {
        let Some(first) = self.endpoints.first() else {
            return "未配置".to_owned();
        };
        let stripped = first
            .strip_prefix("https://")
            .or_else(|| first.strip_prefix("http://"))
            .unwrap_or(first);
        stripped
            .split('/')
            .next()
            .unwrap_or(stripped)
            .to_owned()
    }
}

/// Parse `--error-report-url` / `EVUI_ERROR_REPORT_URL` into an ordered list of candidate endpoints.
/// Returns `DEFAULT_ENDPOINTS` when `raw` is `None`; returns empty when set to `"off"` / `"none"`.
pub fn parse_endpoints(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return DEFAULT_ENDPOINTS.iter().map(|s| (*s).to_owned()).collect();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("disabled")
    {
        return Vec::new();
    }
    trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .map(str::to_owned)
        .collect()
}

/// Compute numeric version code (`major * 10000 + minor * 100 + patch`) from semver string.
pub fn parse_version_code(ver: &str) -> u32 {
    let core = ver.split('-').next().unwrap_or(ver);
    let mut parts = core.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    major
        .saturating_mul(10_000)
        .saturating_add(minor.saturating_mul(100))
        .saturating_add(patch)
}

/// Format car app version so admin dashboard (`v{app_version}`) clearly distinguishes headunit reports.
pub fn format_car_app_version(ver: &str) -> String {
    let clean = ver.trim();
    if clean.ends_with("-car") {
        clean.to_owned()
    } else if clean.is_empty() {
        "0.0.0-car".to_owned()
    } else {
        format!("{clean}-car")
    }
}

pub fn default_device_model() -> String {
    format!("Tesla MCU ({}/{})", std::env::consts::OS, std::env::consts::ARCH)
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    let trimmed = input.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

fn fnv1a_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn sanitize_tag(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "general".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub fn pending_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(PENDING_DIR_NAME)
}

fn write_json_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn prune_pending_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    let max_age = Duration::from_secs(MAX_PENDING_AGE_SECS);
    let mut pending_files: Vec<(Option<SystemTime>, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let modified = entry.metadata().ok().and_then(|m| m.modified().ok());
        if let Some(m) = modified
            && now.duration_since(m).is_ok_and(|age| age > max_age)
        {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if name.ends_with(".json") || (name.starts_with(PRESENTER_CRASH_PREFIX) && name.ends_with(".txt")) {
            pending_files.push((modified, name, path));
        }
    }
    pending_files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if pending_files.len() > MAX_PENDING_FILES {
        let drop_count = pending_files.len() - MAX_PENDING_FILES;
        for (_, _, path) in pending_files.into_iter().take(drop_count) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn enqueue_report_file(data_dir: &Path, report: &ServerCrashReport) -> Result<PathBuf, String> {
    let dir = pending_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建待上报目录：{e}"))?;
    let ts_ms = now_epoch_ms();
    let suffix = fnv1a_hex(&format!("{ts_ms}:{}:{}", report.crash_key, report.summary));
    let filename = format!("{ts_ms}_{}.json", &suffix[..8]);
    let path = dir.join(filename);
    let bytes = serde_json::to_vec(report).map_err(|e| format!("序列化上报数据失败：{e}"))?;
    write_json_atomic(&path, &bytes).map_err(|e| format!("保存待上报记录失败：{e}"))?;
    prune_pending_dir(&dir);
    Ok(path)
}

fn count_pending_files(data_dir: &Path) -> usize {
    let dir = pending_dir(data_dir);
    let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            e.path().is_file()
                && (name.ends_with(".json") || (name.starts_with(PRESENTER_CRASH_PREFIX) && name.ends_with(".txt")))
        })
        .count()
}

/// Build a fully sanitized `ServerCrashReport` guaranteed to stay under `account-service` caps.
#[allow(clippy::too_many_arguments)]
pub fn build_sanitized_report(
    installation_id: &str,
    app_version: &str,
    kind: &str,
    process_name: &str,
    thread_name: &str,
    category: &str,
    fingerprint_tag: &str,
    display_mode: &str,
    detail: &str,
    status: Option<&AppStatus>,
    daemon_logs: &[String],
    presenter_tail: Option<&str>,
    extra_body: Option<&str>,
) -> ServerCrashReport {
    let occurred_at = now_epoch_secs();
    let clean_category = sanitize_tag(category);
    let clean_fp_tag = sanitize_tag(fingerprint_tag);
    let clean_detail = sanitize_text(detail)
        .replace(['\r', '\n'], " ")
        .trim()
        .to_owned();
    let raw_summary = if clean_detail.is_empty() {
        clean_category.clone()
    } else {
        format!("{clean_category}: {clean_detail}")
    };
    let summary = truncate_utf8(&raw_summary, MAX_SUMMARY_BYTES);

    // 15-minute dedup bucket for runtime errors, exact timestamp for crashes/manual reports.
    let crash_key = match kind {
        "native_crash" | "process_recovered" => format!(
            "car_{clean_category}_{occurred_at}_{}",
            &fnv1a_hex(&format!("{clean_fp_tag}:{summary}"))[..8]
        ),
        _ if thread_name == "manual" => format!("car_manual_{}", now_epoch_ms()),
        _ => {
            let bucket = occurred_at / 900;
            format!(
                "car_{clean_category}_{clean_fp_tag}_{bucket}_{}",
                &fnv1a_hex(&summary)[..6]
            )
        }
    };

    let mut trace = String::with_capacity(4096);
    // `Caused by:` header enables `account-service`'s `crashFingerprint` to group car issues cleanly.
    let _ = writeln!(trace, "Caused by: evui.connect::{clean_category}::{clean_fp_tag}");
    let _ = writeln!(trace, "app_version={} arch={}/{}", format_car_app_version(app_version), std::env::consts::OS, std::env::consts::ARCH);
    let _ = writeln!(trace, "process={process_name} subsystem={thread_name} mode={display_mode}");
    if !clean_detail.is_empty() {
        let _ = writeln!(trace, "detail={clean_detail}");
    }
    if let Some(extra) = extra_body.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(trace);
        let _ = writeln!(trace, "=== 异常上下文 ===");
        let _ = writeln!(trace, "{}", sanitize_text(extra));
    }
    if let Some(st) = status {
        let sanitized_status = sanitize_status_json(st);
        let compact = serde_json::to_string_pretty(&sanitized_status).unwrap_or_else(|_| "{}".into());
        let _ = writeln!(trace);
        let _ = writeln!(trace, "=== 运行状态快照（已脱敏） ===");
        let _ = writeln!(trace, "{}", truncate_utf8(&compact, 5 * 1024));
    }
    if let Some(p_tail) = presenter_tail.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(trace);
        let _ = writeln!(trace, "=== Presenter 最近报错（已脱敏） ===");
        let _ = writeln!(trace, "{}", truncate_utf8(&sanitize_text(p_tail), 3 * 1024));
    }
    if !daemon_logs.is_empty() {
        let _ = writeln!(trace);
        // Keep the newest ~80 lines so the stack trace fits well within the 18 KB budget.
        let start = daemon_logs.len().saturating_sub(80);
        let slice = &daemon_logs[start..];
        let _ = writeln!(trace, "=== 最近守护进程日志（最新 {} 条，已脱敏） ===", slice.len());
        for line in slice {
            let _ = writeln!(trace, "{}", sanitize_text(line));
        }
    }

    ServerCrashReport {
        crash_key: truncate_utf8(&crash_key, 128),
        installation_id: truncate_utf8(installation_id, 128),
        kind: kind.to_owned(),
        process_name: truncate_utf8(process_name, 128),
        thread_name: truncate_utf8(thread_name, 128),
        app_version: truncate_utf8(&format_car_app_version(app_version), 64),
        version_code: parse_version_code(app_version),
        android_sdk: 0,
        android_release: "EvuiOS".to_owned(),
        device_model: default_device_model(),
        display_mode: truncate_utf8(display_mode, 32),
        privilege_provider: "evuios-native".to_owned(),
        summary,
        stack_trace: truncate_utf8(&trace, MAX_STACK_TRACE_BYTES),
        occurred_at,
    }
}

/// Install a global Rust panic hook that synchronously persists a sanitized crash report into
/// `<data_dir>/pending_errors/` so the next startup uploads it automatically.
pub fn install_panic_hook(
    data_dir: PathBuf,
    runtime_dir: Option<PathBuf>,
    installation_id: String,
    app_version: String,
    log_ring: LogRingBuffer,
) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_owned());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_owned()
        };
        let extra = format!("panic at {location} on thread '{thread}':\n{payload}");
        let logs = log_ring.try_snapshot();
        let presenter_tail = runtime_dir.as_deref().and_then(read_presenter_error_tail);
        let report = build_sanitized_report(
            &installation_id,
            &app_version,
            "native_crash",
            "evui-tesla-daemon",
            &thread,
            "daemon_panic",
            &location,
            "panic",
            &format!("{payload} ({location})"),
            None,
            &logs,
            presenter_tail.as_deref(),
            Some(&extra),
        );
        let _ = enqueue_report_file(&data_dir, &report);
        previous(info);
    }));
}

/// Check if the previous daemon exited uncleanly (`daemon_alive.json` left behind) and enqueue
/// a `process_recovered` report, then write a fresh alive marker for the current process.
pub fn check_unclean_exit_and_mark_alive(
    data_dir: &Path,
    runtime_dir: Option<&Path>,
    installation_id: &str,
    app_version: &str,
) {
    let marker_path = data_dir.join(ALIVE_MARKER_FILE);
    if let Ok(raw) = std::fs::read(&marker_path)
        && let Ok(prev) = serde_json::from_slice::<AliveMarker>(&raw)
    {
        // Skip duplicate recovery report if a panic report was already persisted within the last 2 min.
        let has_recent_panic = std::fs::read_dir(pending_dir(data_dir))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                let p = e.path();
                if !p.is_file() || !p.extension().is_some_and(|x| x == "json") {
                    return false;
                }
                let recent = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age < Duration::from_secs(120));
                recent
                    && std::fs::read_to_string(&p)
                        .ok()
                        .is_some_and(|s| s.contains("::daemon_panic::") || s.contains("car_daemon_panic_"))
            });
        if !has_recent_panic {
            let presenter_tail = runtime_dir.and_then(read_presenter_error_tail);
            let extra = format!(
                "previous_pid={} previous_version={} started_at={}",
                prev.pid, prev.version, prev.started_at
            );
            let report = build_sanitized_report(
                installation_id,
                app_version,
                "process_recovered",
                "evui-tesla-daemon",
                "supervisor",
                "daemon_unclean_exit",
                "unclean_restart",
                "idle",
                &format!("上次投屏服务 (pid {}) 非正常退出并已重启恢复", prev.pid),
                None,
                &[],
                presenter_tail.as_deref(),
                Some(&extra),
            );
            let _ = enqueue_report_file(data_dir, &report);
        }
    }
    let current = AliveMarker {
        pid: std::process::id(),
        version: app_version.to_owned(),
        started_at: now_epoch_secs(),
    };
    if let Ok(bytes) = serde_json::to_vec(&current) {
        let _ = write_json_atomic(&marker_path, &bytes);
    }
}

/// Remove `daemon_alive.json` on clean SIGTERM/SIGINT shutdown so the next boot knows exit was clean.
pub fn clear_alive_marker(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(ALIVE_MARKER_FILE));
}

/// Convert plain-text `presenter_crash_*.txt` files dropped by `service/run` into sanitized JSON reports.
fn ingest_presenter_crash_markers(
    data_dir: &Path,
    installation_id: &str,
    app_version: &str,
    log_ring: &LogRingBuffer,
) {
    let dir = pending_dir(data_dir);
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(PRESENTER_CRASH_PREFIX) || !name.ends_with(".txt") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        let mut exit_code: i32 = -1;
        let mut stderr_lines = Vec::new();
        for line in raw.lines() {
            if let Some(val) = line.strip_prefix("exit_code=") {
                if let Ok(parsed) = val.trim().parse::<i32>() {
                    exit_code = parsed;
                }
            } else if line.starts_with("timestamp=") {
                // metadata line
            } else {
                stderr_lines.push(line);
            }
        }
        let sig_desc = if exit_code > 128 && exit_code <= 192 {
            let sig = exit_code - 128;
            match sig {
                6 => "SIGABRT (134)".to_owned(),
                9 => "SIGKILL (137)".to_owned(),
                11 => "SIGSEGV (139)".to_owned(),
                _ => format!("SIG{sig} ({exit_code})"),
            }
        } else {
            format!("exit_code={exit_code}")
        };
        let presenter_tail = stderr_lines.join("\n");
        let logs = log_ring.snapshot();
        let report_kind = if exit_code > 128 && exit_code <= 192 {
            "native_crash"
        } else {
            "other"
        };
        let report = build_sanitized_report(
            installation_id,
            app_version,
            report_kind,
            "evui-tesla-presenter",
            "presenter",
            "presenter_crash",
            &format!("rc_{exit_code}"),
            "presenter",
            &format!("上屏渲染进程异常退出 ({sig_desc})"),
            None,
            &logs,
            (!presenter_tail.is_empty()).then_some(presenter_tail.as_str()),
            Some(&format!("evui-tesla-presenter exited unexpectedly: {sig_desc}")),
        );
        let _ = enqueue_report_file(data_dir, &report);
    }
}

struct DedupeState {
    last_by_key: HashMap<String, Instant>,
    recent_uploads: VecDeque<Instant>,
}

impl DedupeState {
    fn new() -> Self {
        Self {
            last_by_key: HashMap::new(),
            recent_uploads: VecDeque::new(),
        }
    }

    fn allow_enqueue(&mut self, dedupe_key: &str) -> bool {
        let now = Instant::now();
        self.last_by_key
            .retain(|_, ts| now.duration_since(*ts) < CATEGORY_COOLDOWN);
        if self.last_by_key.contains_key(dedupe_key) {
            return false;
        }
        self.last_by_key.insert(dedupe_key.to_owned(), now);
        true
    }

    fn allow_auto_upload(&mut self) -> bool {
        let now = Instant::now();
        while let Some(front) = self.recent_uploads.front() {
            if now.duration_since(*front) >= RATE_WINDOW {
                self.recent_uploads.pop_front();
            } else {
                break;
            }
        }
        self.recent_uploads.len() < MAX_UPLOADS_PER_WINDOW
    }

    fn record_auto_upload(&mut self) {
        self.recent_uploads.push_back(Instant::now());
    }
}

/// Shared handle used by `Hub` and background tasks to enqueue sanitized errors, trigger
/// immediate manual uploads, toggle automatic upload, and inspect live reporting state.
#[derive(Clone)]
pub struct ErrorReporter {
    cfg: Arc<ErrorReporterConfig>,
    log_ring: LogRingBuffer,
    dedupe: Arc<Mutex<DedupeState>>,
    enabled_tx: watch::Sender<bool>,
    status_tx: watch::Sender<ErrorReportStatus>,
    wake: Arc<Notify>,
    manual_tx: mpsc::UnboundedSender<ServerCrashReport>,
}

impl ErrorReporter {
    pub fn spawn(
        cfg: ErrorReporterConfig,
        log_ring: LogRingBuffer,
        mut tracing_err_rx: Option<mpsc::UnboundedReceiver<TracingErrorEvent>>,
    ) -> Self {
        let cfg = Arc::new(cfg);
        let dedupe = Arc::new(Mutex::new(DedupeState::new()));
        let (enabled_tx, mut enabled_rx) = watch::channel(cfg.initial_enabled);
        let initial_status = ErrorReportStatus {
            enabled: cfg.initial_enabled,
            endpoint_host: cfg.endpoint_host_label(),
            pending_count: count_pending_files(&cfg.data_dir),
            uploaded_count: 0,
            last_uploaded_ms: None,
            last_report_id: None,
            last_error: None,
            uploading: false,
        };
        let (status_tx, _) = watch::channel(initial_status);
        let wake = Arc::new(Notify::new());
        let (manual_tx, mut manual_rx) = mpsc::unbounded_channel::<ServerCrashReport>();

        let reporter = Self {
            cfg: cfg.clone(),
            log_ring: log_ring.clone(),
            dedupe: dedupe.clone(),
            enabled_tx,
            status_tx: status_tx.clone(),
            wake: wake.clone(),
            manual_tx,
        };

        if tokio::runtime::Handle::try_current().is_ok() {
            let worker_reporter = reporter.clone();
            tokio::spawn(async move {
                // Convert any presenter crash markers written before startup.
                ingest_presenter_crash_markers(
                    &worker_reporter.cfg.data_dir,
                    &worker_reporter.cfg.installation_id,
                    &worker_reporter.cfg.app_version,
                    &worker_reporter.log_ring,
                );
                worker_reporter.refresh_pending_count();

                // Initial flush shortly after startup so prior crash reports go out promptly.
                if *enabled_rx.borrow() {
                    worker_reporter.flush_pending_queue().await;
                }

                let mut tick = tokio::time::interval(FLUSH_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await; // consume immediate t=0 tick

                loop {
                    tokio::select! {
                        Some(manual_report) = manual_rx.recv() => {
                            worker_reporter.upload_manual_now(manual_report).await;
                        }
                        Some(ev) = async {
                            match tracing_err_rx.as_mut() {
                                Some(rx) => rx.recv().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            worker_reporter.handle_tracing_error(ev);
                        }
                        _ = worker_reporter.wake.notified() => {
                            ingest_presenter_crash_markers(
                                &worker_reporter.cfg.data_dir,
                                &worker_reporter.cfg.installation_id,
                                &worker_reporter.cfg.app_version,
                                &worker_reporter.log_ring,
                            );
                            worker_reporter.refresh_pending_count();
                            if *enabled_rx.borrow() {
                                worker_reporter.flush_pending_queue().await;
                            }
                        }
                        Ok(()) = enabled_rx.changed() => {
                            let en = *enabled_rx.borrow_and_update();
                            worker_reporter.status_tx.send_modify(|s| s.enabled = en);
                            if en {
                                worker_reporter.flush_pending_queue().await;
                            }
                        }
                        _ = tick.tick() => {
                            ingest_presenter_crash_markers(
                                &worker_reporter.cfg.data_dir,
                                &worker_reporter.cfg.installation_id,
                                &worker_reporter.cfg.app_version,
                                &worker_reporter.log_ring,
                            );
                            worker_reporter.refresh_pending_count();
                            if *enabled_rx.borrow() {
                                worker_reporter.flush_pending_queue().await;
                            }
                        }
                    }
                }
            });
        }

        reporter
    }

    /// Lightweight disabled reporter for unit tests that don't configure server upload.
    #[cfg(test)]
    pub fn disabled_for_test(data_dir: PathBuf, log_ring: LogRingBuffer) -> Self {
        Self::spawn(
            ErrorReporterConfig {
                data_dir,
                runtime_dir: None,
                installation_id: "evui-tesla-test".to_owned(),
                app_version: env!("CARGO_PKG_VERSION").to_owned(),
                endpoints: Vec::new(),
                evuios_api: None,
                initial_enabled: false,
            },
            log_ring,
            None,
        )
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled_tx.send_replace(enabled);
        self.status_tx.send_modify(|s| {
            s.enabled = enabled;
            if !enabled {
                s.last_error = None;
            }
        });
        if enabled {
            self.wake.notify_one();
        }
    }

    pub fn status(&self) -> ErrorReportStatus {
        self.status_tx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<ErrorReportStatus> {
        self.status_tx.subscribe()
    }

    /// Enqueue a deduplicated runtime error report (respects 15-min per-key cooldown).
    pub fn report_runtime_error(
        &self,
        category: &str,
        subsystem: &str,
        fingerprint_tag: &str,
        display_mode: &str,
        detail: &str,
        status: Option<&AppStatus>,
    ) {
        let dedupe_key = format!("{}:{}", sanitize_tag(category), sanitize_tag(fingerprint_tag));
        {
            let mut guard = self.dedupe.lock().unwrap();
            if !guard.allow_enqueue(&dedupe_key) {
                return;
            }
        }
        let logs = self.log_ring.snapshot();
        let presenter_tail = self
            .cfg
            .runtime_dir
            .as_deref()
            .and_then(read_presenter_error_tail);
        let report = build_sanitized_report(
            &self.cfg.installation_id,
            &self.cfg.app_version,
            "other",
            "evui-tesla-daemon",
            subsystem,
            category,
            fingerprint_tag,
            display_mode,
            detail,
            status,
            &logs,
            presenter_tail.as_deref(),
            None,
        );
        if enqueue_report_file(&self.cfg.data_dir, &report).is_ok() {
            self.refresh_pending_count();
            self.wake.notify_one();
        }
    }

    /// Trigger an immediate user-initiated diagnostic upload (bypasses auto-upload switch & cooldown).
    pub fn trigger_manual_upload(&self, status: &AppStatus) {
        let logs = self.log_ring.snapshot();
        let presenter_tail = self
            .cfg
            .runtime_dir
            .as_deref()
            .and_then(read_presenter_error_tail);
        let display_mode = if !status.phone.protocol.is_empty() {
            status.phone.protocol
        } else {
            status.projection_mode
        };
        let report = build_sanitized_report(
            &self.cfg.installation_id,
            &self.cfg.app_version,
            "other",
            "evui-tesla-daemon",
            "manual",
            "manual_diagnostic",
            "user_submit",
            display_mode,
            "车主手动提交脱敏运行诊断报告",
            Some(status),
            &logs,
            presenter_tail.as_deref(),
            None,
        );
        self.status_tx.send_modify(|s| {
            s.uploading = true;
            s.last_error = None;
        });
        let _ = self.manual_tx.send(report);
    }

    fn handle_tracing_error(&self, ev: TracingErrorEvent) {
        // Avoid recursive reporting of uploader's own errors.
        if ev.target.contains("error_report") {
            return;
        }
        let subsystem = ev
            .target
            .rsplit("::")
            .next()
            .unwrap_or("daemon");
        let fp_tag = fnv1a_hex(&format!("{}:{}", ev.target, ev.message.chars().take(48).collect::<String>()));
        self.report_runtime_error(
            "daemon_error",
            subsystem,
            &fp_tag[..10],
            "daemon",
            &ev.message,
            None,
        );
    }

    fn refresh_pending_count(&self) {
        let count = count_pending_files(&self.cfg.data_dir);
        self.status_tx.send_modify(|s| s.pending_count = count);
    }

    async fn upload_manual_now(&self, report: ServerCrashReport) {
        if self.cfg.endpoints.is_empty() {
            self.status_tx.send_modify(|s| {
                s.uploading = false;
                s.last_error = Some("未配置上报服务器地址".to_owned());
            });
            return;
        }
        match upload_with_failover(&self.cfg.endpoints, self.cfg.evuios_api.as_deref(), &report).await {
            UploadOutcome::Accepted { report_id } => {
                self.status_tx.send_modify(|s| {
                    s.uploading = false;
                    s.uploaded_count = s.uploaded_count.saturating_add(1);
                    s.last_uploaded_ms = Some(now_epoch_ms());
                    s.last_report_id = report_id;
                    s.last_error = None;
                });
            }
            UploadOutcome::PermanentReject(why) => {
                self.status_tx.send_modify(|s| {
                    s.uploading = false;
                    s.last_error = Some(format!("服务器拒绝上报：{why}"));
                });
            }
            UploadOutcome::Deferred(why) => {
                // Cache locally so it uploads automatically once car LTE recovers.
                let _ = enqueue_report_file(&self.cfg.data_dir, &report);
                let pending = count_pending_files(&self.cfg.data_dir);
                self.status_tx.send_modify(|s| {
                    s.uploading = false;
                    s.pending_count = pending;
                    s.last_error = Some(format!("暂未连上服务器（已缓存，联网后自动重试）：{why}"));
                });
            }
        }
    }

    async fn flush_pending_queue(&self) {
        if self.cfg.endpoints.is_empty() {
            return;
        }
        let dir = pending_dir(&self.cfg.data_dir);
        prune_pending_dir(&dir);
        let mut files: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                (p.is_file() && name.ends_with(".json")).then_some((name, p))
            })
            .collect();
        if files.is_empty() {
            self.status_tx.send_modify(|s| {
                s.pending_count = 0;
                s.uploading = false;
            });
            return;
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));

        self.status_tx.send_modify(|s| s.uploading = true);
        for (_, path) in files {
            {
                let mut guard = self.dedupe.lock().unwrap();
                if !guard.allow_auto_upload() {
                    break;
                }
            }
            let raw = match std::fs::read(&path) {
                Ok(b) => b,
                Err(_) => continue,
            };
            let report: ServerCrashReport = match serde_json::from_slice(&raw) {
                Ok(r) => r,
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
            };
            match upload_with_failover(&self.cfg.endpoints, self.cfg.evuios_api.as_deref(), &report).await {
                UploadOutcome::Accepted { report_id } => {
                    let _ = std::fs::remove_file(&path);
                    self.dedupe.lock().unwrap().record_auto_upload();
                    let pending = count_pending_files(&self.cfg.data_dir);
                    self.status_tx.send_modify(|s| {
                        s.pending_count = pending;
                        s.uploaded_count = s.uploaded_count.saturating_add(1);
                        s.last_uploaded_ms = Some(now_epoch_ms());
                        s.last_report_id = report_id;
                        s.last_error = None;
                    });
                }
                UploadOutcome::PermanentReject(why) => {
                    let _ = std::fs::remove_file(&path);
                    let pending = count_pending_files(&self.cfg.data_dir);
                    self.status_tx.send_modify(|s| {
                        s.pending_count = pending;
                        s.last_error = Some(why);
                    });
                }
                UploadOutcome::Deferred(why) => {
                    let pending = count_pending_files(&self.cfg.data_dir);
                    self.status_tx.send_modify(|s| {
                        s.pending_count = pending;
                        s.last_error = Some(why);
                    });
                    break;
                }
            }
        }
        self.status_tx.send_modify(|s| s.uploading = false);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum UploadOutcome {
    Accepted { report_id: Option<String> },
    PermanentReject(String),
    Deferred(String),
}

async fn upload_with_failover(
    endpoints: &[String],
    evuios_api: Option<&str>,
    report: &ServerCrashReport,
) -> UploadOutcome {
    let mut last_err = "无可用服务器地址".to_owned();
    for url in endpoints {
        let outcome = if let Some(api_base) = evuios_api.filter(|s| !s.trim().is_empty()) {
            upload_via_evuios_api(api_base, url, report).await
        } else if url.starts_with("http://") {
            upload_direct_http(url, report).await
        } else {
            UploadOutcome::Deferred("未检测到 EvuiOS 网络通道（EVUIOS_API）".to_owned())
        };
        match outcome {
            UploadOutcome::Accepted { .. } | UploadOutcome::PermanentReject(_) => return outcome,
            UploadOutcome::Deferred(why) => {
                last_err = why;
            }
        }
    }
    UploadOutcome::Deferred(last_err)
}

async fn upload_via_evuios_api(
    api_base: &str,
    target_url: &str,
    report: &ServerCrashReport,
) -> UploadOutcome {
    let Some((host_port, base_path)) = parse_http_url(api_base) else {
        return UploadOutcome::Deferred("EVUIOS_API 地址格式无效".to_owned());
    };
    let call_path = format!("{}/call", base_path.trim_end_matches('/'));
    let body = json!({
        "id": format!("err-{}", now_epoch_ms()),
        "method": "net.fetch",
        "params": {
            "url": target_url,
            "method": "POST",
            "headers": {
                "Content-Type": "application/json",
                "User-Agent": format!("evui-connect/{}", report.app_version),
            },
            "json": report,
        }
    });
    let body_bytes = match serde_json::to_vec(&body) {
        Ok(b) => b,
        Err(e) => return UploadOutcome::PermanentReject(e.to_string()),
    };
    let (http_status, resp_body) = match post_http_json(&host_port, &call_path, &body_bytes).await {
        Ok(r) => r,
        Err(e) => return UploadOutcome::Deferred(format!("调用 EvuiOS 网络接口失败：{e}")),
    };
    let val: Value = match serde_json::from_slice(&resp_body) {
        Ok(v) => v,
        Err(_) => {
            return UploadOutcome::Deferred(format!("EvuiOS 接口返回异常（HTTP {http_status}）"));
        }
    };
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = val
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let msg = val
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("网络请求失败");
        return UploadOutcome::Deferred(format!("{code}: {msg}"));
    }
    let upstream_status = val
        .pointer("/result/status")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u16;
    let body_b64 = val
        .pointer("/result/body_base64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let upstream_body = decode_base64_std(body_b64.as_bytes()).unwrap_or_default();
    interpret_server_response(upstream_status, &upstream_body)
}

async fn upload_direct_http(target_url: &str, report: &ServerCrashReport) -> UploadOutcome {
    let Some((host_port, path)) = parse_http_url(target_url) else {
        return UploadOutcome::PermanentReject("上报 URL 格式无效".to_owned());
    };
    let body_bytes = match serde_json::to_vec(report) {
        Ok(b) => b,
        Err(e) => return UploadOutcome::PermanentReject(e.to_string()),
    };
    match post_http_json(&host_port, &path, &body_bytes).await {
        Ok((status, body)) => interpret_server_response(status, &body),
        Err(e) => UploadOutcome::Deferred(format!("连接服务器失败：{e}")),
    }
}

fn interpret_server_response(status: u16, body: &[u8]) -> UploadOutcome {
    if (200..=299).contains(&status) {
        let report_id = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_owned));
        return UploadOutcome::Accepted { report_id };
    }
    let err_code = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("code")
                .or_else(|| v.pointer("/error/code"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    if status == 400 || matches!(err_code.as_str(), "invalid_crash_report" | "invalid_json") {
        return UploadOutcome::PermanentReject(format!("HTTP {status} {err_code}").trim().to_owned());
    }
    UploadOutcome::Deferred(format!("HTTP {status} {err_code}").trim().to_owned())
}

fn parse_http_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return None;
    }
    let host_port = if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    Some((host_port, path.to_owned()))
}

async fn post_http_json(host_port: &str, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let mut stream = tokio::time::timeout(HTTP_TIMEOUT, TcpStream::connect(host_port))
        .await
        .map_err(|_| "连接超时".to_owned())?
        .map_err(|e| e.to_string())?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    tokio::time::timeout(HTTP_TIMEOUT, async {
        stream.write_all(req.as_bytes()).await?;
        stream.write_all(body).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| "发送超时".to_owned())?
    .map_err(|e| e.to_string())?;

    let mut raw = Vec::with_capacity(2048);
    let mut buf = [0u8; 2048];
    tokio::time::timeout(HTTP_TIMEOUT, async {
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            let take = n.min(MAX_HTTP_RESPONSE_BYTES.saturating_sub(raw.len()));
            raw.extend_from_slice(&buf[..take]);
            if raw.len() >= MAX_HTTP_RESPONSE_BYTES {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| "读取响应超时".to_owned())?
    .map_err(|e| e.to_string())?;

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "响应头不完整".to_owned())?;
    let header_str = std::str::from_utf8(&raw[..header_end]).map_err(|_| "响应头非 UTF-8".to_owned())?;
    let status = header_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "无法解析 HTTP 状态码".to_owned())?;
    let body_raw = &raw[header_end + 4..];
    let is_chunked = header_str.lines().any(|l| {
        let low = l.to_ascii_lowercase();
        low.starts_with("transfer-encoding:") && low.contains("chunked")
    });
    let body_out = if is_chunked {
        decode_chunked(body_raw).unwrap_or_else(|| body_raw.to_vec())
    } else {
        body_raw.to_vec()
    };
    Ok((status, body_out))
}

fn decode_chunked(mut input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = input.windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&input[..crlf]).ok()?.trim();
        let hex = size_line.split(';').next().unwrap_or(size_line).trim();
        let size = usize::from_str_radix(hex, 16).ok()?;
        input = &input[crlf + 2..];
        if size == 0 {
            return Some(out);
        }
        if input.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
}

fn decode_base64_std(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in input {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val: u32 = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a') + 26,
            b'0'..=b'9' => u32::from(b - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "evui-err-report-{tag}-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitized_report_redacts_secrets_and_respects_server_caps() {
        let huge_logs: Vec<String> = (0..120)
            .map(|i| {
                format!(
                    "line {i} bt=02:00:00:AA:BB:CC ssid=EVUI-ABCD vin=LRW3E7FA9MC123456 url=http://192.168.49.1:7018/?t=TopSecret123456"
                )
            })
            .collect();
        let report = build_sanitized_report(
            "evui-tesla-0123456789abcdef0123456789abcdef",
            "0.11.1",
            "other",
            "evui-tesla-daemon",
            "carplay",
            "carplay_mfi_error",
            "auth_setup_failed",
            "carplay",
            "MFi failed for 02:00:00:AA:BB:CC VIN LRW3E7FA9MC123456",
            None,
            &huge_logs,
            Some("[evui-audio] open failed"),
            None,
        );
        assert_eq!(report.app_version, "0.11.1-car");
        assert_eq!(report.version_code, 1101);
        assert_eq!(report.android_sdk, 0);
        assert_eq!(report.android_release, "EvuiOS");
        assert!(report.summary.len() <= MAX_SUMMARY_BYTES);
        assert!(report.stack_trace.len() <= MAX_STACK_TRACE_BYTES);
        assert!(report.stack_trace.starts_with("Caused by: evui.connect::carplay_mfi_error::auth_setup_failed"));
        assert!(!report.summary.contains("02:00:00:AA:BB:CC"));
        assert!(!report.summary.contains("LRW3E7FA9MC123456"));
        assert!(!report.stack_trace.contains("EVUI-ABCD"));
        assert!(!report.stack_trace.contains("TopSecret123456"));
        assert!(report.stack_trace.contains("XX:XX:XX:XX:BB:CC"));
        assert!(report.stack_trace.contains("<VIN-REDACTED>"));
        assert!(report.stack_trace.contains("Presenter 最近报错"));
    }

    #[test]
    fn pending_queue_is_strictly_capped_at_ten_files() {
        let dir = temp_dir("cap");
        for i in 0..15 {
            let mut r = build_sanitized_report(
                "inst-1",
                "0.11.1",
                "other",
                "evui-tesla-daemon",
                "carplay",
                "test_err",
                &format!("tag_{i}"),
                "carplay",
                &format!("error number {i}"),
                None,
                &[],
                None,
                None,
            );
            r.crash_key = format!("key-{i}");
            enqueue_report_file(&dir, &r).unwrap();
        }
        assert_eq!(count_pending_files(&dir), MAX_PENDING_FILES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unclean_exit_marker_and_presenter_crash_marker_generate_pending_reports() {
        let dir = temp_dir("unclean");
        // Seed stale alive marker from a crashed previous run.
        check_unclean_exit_and_mark_alive(&dir, None, "inst-unclean", "0.11.1");
        assert_eq!(count_pending_files(&dir), 0);

        // Second start without `clear_alive_marker` must record a `process_recovered` report.
        check_unclean_exit_and_mark_alive(&dir, None, "inst-unclean", "0.11.1");
        assert_eq!(count_pending_files(&dir), 1);

        // Simulate `service/run` dropping a presenter SIGSEGV marker.
        let pdir = pending_dir(&dir);
        std::fs::write(
            pdir.join("presenter_crash_1700000000_139.txt"),
            "exit_code=139\ntimestamp=1700000000\n[evui-presenter] vaInitialize failed\n",
        )
        .unwrap();
        ingest_presenter_crash_markers(&dir, "inst-unclean", "0.11.1", &LogRingBuffer::default());
        assert_eq!(count_pending_files(&dir), 2);

        // Clean shutdown removes the alive marker so next startup does not add a false recovery report.
        clear_alive_marker(&dir);
        check_unclean_exit_and_mark_alive(&dir, None, "inst-unclean", "0.11.1");
        assert_eq!(count_pending_files(&dir), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn uploads_pending_report_via_evuios_api_and_fails_over_to_backup_endpoint() {
        let dir = temp_dir("evuios-api");
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let received_srv = received.clone();

        // Mock EvuiOS `program_door` server: rejects first URL (evui.cn) with network_failed, accepts fallback (p.evui.cn).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 32 * 1024];
                let mut total = 0usize;
                loop {
                    let n = sock.read(&mut buf[total..]).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = std::str::from_utf8(&buf[..pos]).unwrap();
                        let cl = head
                            .lines()
                            .find_map(|l| {
                                let low = l.to_ascii_lowercase();
                                low.strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if total >= pos + 4 + cl {
                            let body: Value = serde_json::from_slice(&buf[pos + 4..pos + 4 + cl]).unwrap();
                            let url = body.pointer("/params/url").and_then(Value::as_str).unwrap_or("");
                            received_srv.lock().unwrap().push(body.clone());
                            let reply_json = if url.contains("evui.cn") && !url.contains("p.evui.cn") {
                                json!({
                                    "id": body["id"],
                                    "ok": false,
                                    "error": {"code": "network_failed", "message": "primary unreachable"}
                                })
                            } else {
                                // base64 of `{"id":"cr-9988","fingerprint":"abc123","deduplicated":false}`
                                json!({
                                    "id": body["id"],
                                    "ok": true,
                                    "result": {
                                        "status": 200,
                                        "body_base64": "eyJpZCI6ImNyLTk5ODgiLCJmaW5nZXJwcmludCI6ImFiYzEyMyIsImRlZHVwbGljYXRlZCI6ZmFsc2V9"
                                    }
                                })
                            };
                            let resp_body = serde_json::to_vec(&reply_json).unwrap();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                resp_body.len()
                            );
                            sock.write_all(resp.as_bytes()).await.unwrap();
                            sock.write_all(&resp_body).await.unwrap();
                            break;
                        }
                    }
                }
            }
        });

        let ring = LogRingBuffer::default();
        ring.push("sample daemon log line".to_owned());
        let reporter = ErrorReporter::spawn(
            ErrorReporterConfig {
                data_dir: dir.clone(),
                runtime_dir: None,
                installation_id: "evui-tesla-deadbeefdeadbeefdeadbeefdeadbeef".to_owned(),
                app_version: "0.11.1".to_owned(),
                endpoints: vec![
                    "https://evui.cn/api/v1/app/crash-reports".to_owned(),
                    "https://p.evui.cn/api/v1/app/crash-reports".to_owned(),
                ],
                evuios_api: Some(format!("http://{addr}/secretkey")),
                initial_enabled: true,
            },
            ring,
            None,
        );

        reporter.report_runtime_error(
            "carplay_session_error",
            "carplay",
            "rtsp_timeout",
            "carplay",
            "RTSP setup timed out",
            None,
        );
        // Second identical report inside cooldown window must be deduplicated cleanly.
        reporter.report_runtime_error(
            "carplay_session_error",
            "carplay",
            "rtsp_timeout",
            "carplay",
            "RTSP setup timed out",
            None,
        );

        for _ in 0..40 {
            if reporter.status().uploaded_count >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let st = reporter.status();
        assert_eq!(st.uploaded_count, 1);
        assert_eq!(st.pending_count, 0);
        assert_eq!(st.last_report_id.as_deref(), Some("cr-9988"));
        assert!(st.last_error.is_none());

        let calls = received.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["method"], "net.fetch");
        assert_eq!(calls[0]["params"]["url"], "https://evui.cn/api/v1/app/crash-reports");
        assert_eq!(calls[1]["params"]["url"], "https://p.evui.cn/api/v1/app/crash-reports");
        assert_eq!(calls[1]["params"]["json"]["app_version"], "0.11.1-car");
        assert_eq!(calls[1]["params"]["json"]["version_code"], 1101);
        assert_eq!(calls[1]["params"]["json"]["privilege_provider"], "evuios-native");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
