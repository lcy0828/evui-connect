//! On-demand, token-protected local HTTP upload server for importing CarPlay MFi certificates
//! (`identity.pk8` + `certificate.p7b`) directly from a phone connected to the car's 5 GHz hotspot.
//!
//! Security & lifecycle:
//! - Binds strictly to `192.168.49.1:7018` on Tesla (inside `EVUI_AP`'s `7000:7019` allowlist, unreachable
//!   from the internet / cellular network) and only runs while explicitly opened by the driver.
//! - Protected by a 16-character cryptographically random per-session token (`?t=<token>`).
//! - Automatically closes immediately after a valid certificate is verified & persisted, or after 5 minutes.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qrcodegen::{QrCode, QrCodeEcc};
use serde::Deserialize;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::mfi_manager::SharedMfi;
use crate::softap::{DEFAULT_TESLA_MFI_UPLOAD_PORT, SOFTAP_IPV4};

pub const UPLOAD_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_HTTP_REQ_BYTES: usize = 128 * 1024;
const CONN_IO_TIMEOUT: Duration = Duration::from_secs(10);

pub struct MfiUploadHandle {
    pub url: String,
    pub qr: String,
    pub expires_at: Instant,
    pub expires_at_ms: u64,
    task: AbortHandle,
}

impl MfiUploadHandle {
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    pub fn is_expired_or_finished(&self) -> bool {
        self.task.is_finished() || Instant::now() >= self.expires_at
    }
}

impl Drop for MfiUploadHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start an on-demand local upload session bound to `192.168.49.1:7018` (or loopback on non-Linux hosts).
pub fn start_upload_session(
    mfi: SharedMfi,
    using_car_hotspot: bool,
    ssid: Option<String>,
) -> Result<MfiUploadHandle, String> {
    let bind_ip = if using_car_hotspot {
        IpAddr::V4(SOFTAP_IPV4)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    let port = if cfg!(test) { 0 } else { DEFAULT_TESLA_MFI_UPLOAD_PORT };
    let listener = bind_upload_listener(SocketAddr::new(bind_ip, port), using_car_hotspot)?;
    let display_host = if using_car_hotspot {
        SOFTAP_IPV4.to_string()
    } else {
        listener.local_addr().map_or_else(|_| "127.0.0.1".to_owned(), |a| a.ip().to_string())
    };
    let port = listener
        .local_addr()
        .map_or(DEFAULT_TESLA_MFI_UPLOAD_PORT, |a| a.port());
    Ok(spawn_upload_listener(listener, display_host, port, mfi, ssid, UPLOAD_TTL))
}

fn bind_upload_listener(addr: SocketAddr, freebind: bool) -> Result<TcpListener, String> {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| format!("create socket: {e}"))?;
    sock.set_reuse_address(true).map_err(|e| format!("SO_REUSEADDR: {e}"))?;
    #[cfg(target_os = "linux")]
    if freebind {
        let on: libc::c_int = 1;
        let rc = unsafe {
            use std::os::fd::AsRawFd;
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_FREEBIND,
                (&raw const on).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(format!("IP_FREEBIND: {}", std::io::Error::last_os_error()));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = freebind;
    sock.bind(&addr.into()).map_err(|e| format!("bind {addr}: {e}"))?;
    sock.listen(16).map_err(|e| format!("listen {addr}: {e}"))?;
    sock.set_nonblocking(true).map_err(|e| format!("nonblocking: {e}"))?;
    TcpListener::from_std(sock.into()).map_err(|e| format!("tokio listener: {e}"))
}

fn spawn_upload_listener(
    listener: TcpListener,
    display_host: String,
    port: u16,
    mfi: SharedMfi,
    ssid: Option<String>,
    ttl: Duration,
) -> MfiUploadHandle {
    let token = random_token(16);
    let url = format!("http://{display_host}:{port}/?t={token}");
    let qr = encode_qr_rows(&url);
    let expires_at = Instant::now() + ttl;
    let expires_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
        .saturating_add(ttl.as_millis() as u64);

    let html_page = std::sync::Arc::new(build_mobile_upload_html(&token, ssid.as_deref()));
    let token_arc = std::sync::Arc::new(token);
    let handle = tokio::spawn(async move {
        let deadline = tokio::time::sleep_until(expires_at);
        tokio::pin!(deadline);
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
        let upload_lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done_tx, mut done_rx) = tokio::sync::mpsc::channel::<()>(1);
        let mut conns = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                () = &mut deadline => {
                    tracing::info!("CarPlay MFi QR upload session timed out and closed");
                    break;
                }
                _ = done_rx.recv() => {
                    // Brief grace pause so the phone browser receives the JSON 200 OK cleanly.
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    tracing::info!("CarPlay MFi QR upload succeeded; closing temporary upload server");
                    break;
                }
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
                accept = listener.accept() => {
                    let Ok((stream, _peer)) = accept else {
                        break;
                    };
                    let Ok(permit) = sem.clone().try_acquire_owned() else {
                        continue;
                    };
                    let tok = token_arc.clone();
                    let page = html_page.clone();
                    let mfi_c = mfi.clone();
                    let done = done_tx.clone();
                    let ulock = upload_lock.clone();
                    let done_flag = completed.clone();
                    conns.spawn(async move {
                        let _permit = permit;
                        if handle_connection(stream, &tok, &page, &mfi_c, &ulock, &done_flag).await {
                            let _ = done.try_send(());
                        }
                    });
                }
            }
        }
        conns.abort_all();
    });

    MfiUploadHandle {
        url,
        qr,
        expires_at,
        expires_at_ms,
        task: handle.abort_handle(),
    }
}

#[derive(Deserialize)]
struct UploadBody {
    key_b64: String,
    cert_b64: String,
}

async fn handle_connection(
    mut stream: TcpStream,
    token: &str,
    html_page: &str,
    mfi: &SharedMfi,
    upload_lock: &tokio::sync::Mutex<()>,
    completed: &std::sync::atomic::AtomicBool,
) -> bool {
    let req = match tokio::time::timeout(CONN_IO_TIMEOUT, read_http_request(&mut stream)).await {
        Ok(Ok(r)) => r,
        _ => return false,
    };
    let (method, path_and_query, body) = req;
    let (path, query) = path_and_query.split_once('?').unwrap_or((&path_and_query, ""));
    let supplied_token = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("t="))
        .unwrap_or("");
    if !constant_time_eq(supplied_token.as_bytes(), token.as_bytes()) {
        let _ = write_response(
            &mut stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            b"Invalid or expired upload link. Please re-scan the QR code on the car screen.",
        )
        .await;
        return false;
    }

    match (method.as_str(), path) {
        ("GET", "/" | "") => {
            let _ = write_response(&mut stream, "200 OK", "text/html; charset=utf-8", html_page.as_bytes()).await;
            false
        }
        ("POST", "/upload") => {
            let parsed: UploadBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => {
                    let msg = serde_json::json!({
                        "ok": false,
                        "message": "请求格式无效，请重新选择文件后上传"
                    })
                    .to_string();
                    let _ = write_response(&mut stream, "400 Bad Request", "application/json; charset=utf-8", msg.as_bytes()).await;
                    return false;
                }
            };
            let Some(key_bytes) = decode_base64(parsed.key_b64.as_bytes()) else {
                let msg = serde_json::json!({ "ok": false, "message": "私钥数据编码无效" }).to_string();
                let _ = write_response(&mut stream, "400 Bad Request", "application/json; charset=utf-8", msg.as_bytes()).await;
                return false;
            };
            let Some(cert_bytes) = decode_base64(parsed.cert_b64.as_bytes()) else {
                let msg = serde_json::json!({ "ok": false, "message": "证书数据编码无效" }).to_string();
                let _ = write_response(&mut stream, "400 Bad Request", "application/json; charset=utf-8", msg.as_bytes()).await;
                return false;
            };
            let _upload_guard = upload_lock.lock().await;
            if completed.load(std::sync::atomic::Ordering::Acquire) {
                let msg = serde_json::json!({ "ok": true, "message": "证书已导入成功" }).to_string();
                let _ = write_response(&mut stream, "200 OK", "application/json; charset=utf-8", msg.as_bytes()).await;
                return false;
            }
            let summary = mfi.import_bytes(&key_bytes, &cert_bytes, "手机扫码");
            let ok = !summary.notice_error;
            if ok {
                completed.store(true, std::sync::atomic::Ordering::Release);
            }
            let resp = serde_json::json!({
                "ok": ok,
                "message": summary.notice.unwrap_or_else(|| if ok { "导入成功".to_owned() } else { "校验失败".to_owned() }),
                "sha256": summary.cert_sha256,
            })
            .to_string();
            let status = if ok { "200 OK" } else { "400 Bad Request" };
            let _ = write_response(&mut stream, status, "application/json; charset=utf-8", resp.as_bytes()).await;
            ok
        }
        _ => {
            let _ = write_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", b"Not Found").await;
            false
        }
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Result<(String, String, Vec<u8>), ()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 16 * 1024 {
            return Err(());
        }
    };
    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| ())?;
    let mut lines = head.split("\r\n");
    let first = lines.next().ok_or(())?;
    let mut parts = first.split_whitespace();
    let method = parts.next().ok_or(())?.to_owned();
    let target = parts.next().ok_or(())?.to_owned();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().map_err(|_| ())?;
        }
    }
    if content_len > MAX_HTTP_REQ_BYTES {
        return Err(());
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await.map_err(|_| ())?;
        if n == 0 {
            break;
        }
        let take = (content_len - body.len()).min(n);
        body.extend_from_slice(&tmp[..take]);
    }
    body.truncate(content_len);
    Ok((method, target, body))
}

async fn write_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

fn encode_qr_rows(text: &str) -> String {
    let Ok(code) = QrCode::encode_text(text, QrCodeEcc::Low) else {
        return String::new();
    };
    let row = |y| (0..code.size()).map(|x| if code.get_module(x, y) { '1' } else { '0' }).collect::<String>();
    (0..code.size()).map(row).collect::<Vec<_>>().join("\n")
}

fn random_token(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let limit = 256 - 256 % ALPHABET.len();
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 32];
    while out.len() < len {
        getrandom::getrandom(&mut buf).expect("os csprng");
        for b in buf {
            if usize::from(b) < limit && out.len() < len {
                out.push(ALPHABET[usize::from(b) % ALPHABET.len()] as char);
            }
        }
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &ch in input {
        if ch.is_ascii_whitespace() {
            continue;
        }
        if ch == b'=' {
            break;
        }
        let val = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn build_mobile_upload_html(token: &str, ssid: Option<&str>) -> String {
    let hotspot_note = match ssid {
        Some(s) if !s.is_empty() => format!("已接入车机热点 {}", escape_html(s)),
        _ => "本地车机加密传输通道".to_owned(),
    };
    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1">
<title>上传 CarPlay MFi 证书</title>
<style>
  :root {{ color-scheme: light dark; --bg:#f3f5f8; --card:#fff; --text:#0f172a; --muted:#64748b; --line:rgba(15,23,42,.12); --accent:#0066ff; --ok:#15803d; --err:#dc2626; }}
  @media (prefers-color-scheme: dark) {{
    :root {{ --bg:#0c111b; --card:#182233; --text:#f1f5fb; --muted:#93a4be; --line:rgba(255,255,255,.12); --accent:#3b8bff; --ok:#22c55e; --err:#f87171; }}
  }}
  * {{ box-sizing:border-box; }}
  body {{ margin:0; padding:20px 16px 32px; background:var(--bg); color:var(--text); font:15px/1.5 -apple-system,BlinkMacSystemFont,"PingFang SC",sans-serif; }}
  .wrap {{ max-width:460px; margin:0 auto; display:grid; gap:14px; }}
  .card {{ background:var(--card); border:1px solid var(--line); border-radius:18px; padding:20px; display:grid; gap:14px; }}
  h1 {{ margin:0; font-size:20px; }}
  p {{ margin:0; font-size:13.5px; color:var(--muted); }}
  .pill {{ display:inline-flex; align-items:center; gap:6px; font-size:12px; color:var(--muted); }}
  .dot {{ width:7px; height:7px; border-radius:50%; background:var(--ok); }}
  label.pick {{ display:grid; gap:4px; padding:14px; border-radius:13px; border:1.5px dashed var(--line); cursor:pointer; }}
  label.pick.on {{ border-style:solid; border-color:var(--accent); }}
  label.pick b {{ font-size:14.5px; }}
  label.pick span {{ font-size:12.5px; color:var(--muted); word-break:break-all; }}
  input[type=file] {{ display:none; }}
  button {{ appearance:none; border:0; border-radius:13px; min-height:48px; background:var(--accent); color:#fff; font:600 15px/1 inherit; cursor:pointer; }}
  button:disabled {{ opacity:.45; }}
  .msg {{ padding:11px 13px; border-radius:12px; font-size:13.5px; display:none; }}
  .msg.ok {{ display:block; background:rgba(34,197,94,.14); color:var(--ok); }}
  .msg.err {{ display:block; background:rgba(239,68,68,.14); color:var(--err); }}
</style>
</head>
<body>
<div class="wrap">
  <div class="card">
    <div class="pill"><span class="dot"></span>{hotspot_note}</div>
    <h1>上传 CarPlay MFi 证书</h1>
    <p>选择私钥与证书文件后，车机将即时执行 P-256 签名校验并自动生效，完成后本通道自动关闭。</p>
    <label class="pick" id="lk">
      <b>1. 私钥文件 (identity.pk8 / .pem)</b>
      <span id="nk">点击选择文件</span>
      <input type="file" id="fk" accept=".pk8,.pem,.key,.der">
    </label>
    <label class="pick" id="lc">
      <b>2. 证书文件 (certificate.p7b / .cer / .pem)</b>
      <span id="nc">点击选择文件</span>
      <input type="file" id="fc" accept=".p7b,.cer,.crt,.der,.pem">
    </label>
    <button type="button" id="go" disabled>验证并上传到车机</button>
    <div class="msg" id="msg"></div>
  </div>
</div>
<script>
const TOKEN = "{token}";
let fKey = null, fCert = null;
const el = (id) => document.getElementById(id);
const sync = () => {{ el('go').disabled = !(fKey && fCert); }};
el('fk').onchange = (e) => {{
  fKey = e.target.files && e.target.files[0] || null;
  el('lk').classList.toggle('on', !!fKey);
  el('nk').textContent = fKey ? `${{fKey.name}} (${{fKey.size}} B)` : '点击选择文件';
  sync();
}};
el('fc').onchange = (e) => {{
  fCert = e.target.files && e.target.files[0] || null;
  el('lc').classList.toggle('on', !!fCert);
  el('nc').textContent = fCert ? `${{fCert.name}} (${{fCert.size}} B)` : '点击选择文件';
  sync();
}};
const toB64 = async (f) => {{
  const u8 = new Uint8Array(await f.arrayBuffer());
  let s = '';
  for (let i = 0; i < u8.length; i += 0x8000) s += String.fromCharCode.apply(null, u8.subarray(i, i + 0x8000));
  return btoa(s);
}};
el('go').onclick = async () => {{
  const m = el('msg');
  m.className = 'msg';
  el('go').disabled = true;
  el('go').textContent = '正在校验并上传…';
  try {{
    const [key_b64, cert_b64] = await Promise.all([toB64(fKey), toB64(fCert)]);
    const r = await fetch(`/upload?t=${{encodeURIComponent(TOKEN)}}`, {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json' }},
      body: JSON.stringify({{ key_b64, cert_b64 }}),
    }});
    const d = await r.json();
    m.className = 'msg ' + (d.ok ? 'ok' : 'err');
    m.textContent = d.ok ? '✓ ' + d.message + '（可关闭此页面）' : d.message;
    if (d.ok) {{
      el('go').textContent = '已导入完成';
      return;
    }}
  }} catch (err) {{
    m.className = 'msg err';
    m.textContent = '上传中断，请确认手机仍连在车机热点上后重试';
  }}
  el('go').textContent = '验证并上传到车机';
  sync();
}};
</script>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MfiPolicy;
    use p256::ecdsa::SigningKey;
    use p256::pkcs8::EncodePrivateKey;

    fn synthetic_cert_for(sk: &SigningKey) -> Vec<u8> {
        let vk_point = sk.verifying_key().to_encoded_point(false);
        let mut der = Vec::new();
        der.extend_from_slice(&[0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]);
        der.extend_from_slice(&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]);
        der.extend_from_slice(&[0x03, 0x42, 0x00]);
        der.extend_from_slice(vk_point.as_bytes());
        der
    }

    fn encode_b64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in bytes.chunks(3) {
            let b0 = c[0];
            let b1 = *c.get(1).unwrap_or(&0);
            let b2 = *c.get(2).unwrap_or(&0);
            out.push(A[(b0 >> 2) as usize] as char);
            out.push(A[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
            out.push(if c.len() > 1 { A[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
            out.push(if c.len() > 2 { A[(b2 & 0x3f) as usize] as char } else { '=' });
        }
        out
    }

    async fn http_call(addr: SocketAddr, req: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn phone_qr_upload_enforces_token_verifies_cert_and_auto_closes() {
        let dir = crate::store::scratch_dir("mfi-qr");
        let mfi = SharedMfi::from_parts(None, dir.join("mfi"), vec![dir.join("mfi")], dir.join("files"), MfiPolicy::Auto);
        let listener = bind_upload_listener(SocketAddr::from(([127, 0, 0, 1], 0)), false).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = spawn_upload_listener(
            listener,
            "127.0.0.1".into(),
            addr.port(),
            mfi.clone(),
            Some("EVUI-TEST".into()),
            Duration::from_secs(30),
        );
        let token = handle.url.split("?t=").nth(1).unwrap().to_owned();
        assert!(!handle.qr.is_empty());

        // 1. Bad token -> 403 Forbidden.
        let r_bad = http_call(addr, "GET /?t=wrong HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(r_bad.starts_with("HTTP/1.1 403"), "{r_bad}");

        // 2. Valid token -> serves mobile HTML upload page.
        let r_get = http_call(addr, &format!("GET /?t={token} HTTP/1.1\r\nHost: x\r\n\r\n")).await;
        assert!(r_get.starts_with("HTTP/1.1 200") && r_get.contains("上传 CarPlay MFi 证书"));

        // 3. Valid POST -> verifies P-256, persists, updates SharedMfi, and closes server.
        let sk = SigningKey::from_bytes(&[0x44u8; 32].into()).unwrap();
        let cert = synthetic_cert_for(&sk);
        let body = serde_json::json!({
            "key_b64": encode_b64(sk.to_pkcs8_der().unwrap().as_bytes()),
            "cert_b64": encode_b64(&cert),
        })
        .to_string();
        let post = format!(
            "POST /upload?t={token} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let r_post = http_call(addr, &post).await;
        assert!(r_post.starts_with("HTTP/1.1 200") && r_post.contains("\"ok\":true"), "{r_post}");
        assert!(mfi.status().ready);
        assert_eq!(mfi.status().source, "files");

        // Server auto-closes cleanly shortly after 200 OK.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(handle.is_finished());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usb_scan_finds_nested_mfi_folder_and_imports_cert() {
        let dir = crate::store::scratch_dir("mfi-usb");
        let usb_root = dir.join("usb");
        let usb_mfi = usb_root.join("DRIVE1").join("mfi");
        std::fs::create_dir_all(&usb_mfi).unwrap();

        let sk = SigningKey::from_bytes(&[0x55u8; 32].into()).unwrap();
        let cert = synthetic_cert_for(&sk);
        std::fs::write(usb_mfi.join("identity.pk8"), sk.to_pkcs8_der().unwrap().as_bytes()).unwrap();
        std::fs::write(usb_mfi.join("certificate.p7b"), &cert).unwrap();

        let mfi = SharedMfi::from_parts(None, dir.join("mfi"), vec![dir.join("mfi")], dir.join("files"), MfiPolicy::Auto);
        let st = mfi.import_from_usb_roots(&[usb_root.as_path()]);
        assert!(!st.notice_error, "{:?}", st.notice);
        assert!(st.ready);
        assert_eq!(st.source, "files");
        assert!(st.notice.unwrap().contains("U 盘"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
