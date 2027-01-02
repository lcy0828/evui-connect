//! Pure-Rust RFC 6762 / 6763 DNS-SD mDNS Advertiser for Wireless CarPlay
//! (`_airplay._tcp.local.` and `_carplay-ctrl._tcp.local.`).
//!
//! On Chinese Tesla vehicles (`is-china-car`), `/opt/tesla-wmpf/bin/node` occupies UDP `:5353`
//! without `SO_REUSEPORT`, causing normal `bind(:5353)` calls to fail with `EADDRINUSE`.
//! When standard UDP multicast bind fails on Linux, this module transparently switches to a
//! kernel-bypass transport (`AF_PACKET` + cBPF filter for UDP dst 5353 + `SOCK_RAW IPPROTO_UDP`
//! with genuine source port 5353 + ephemeral IGMP multicast membership socket).

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use tokio::sync::watch;

use crate::airplay_info::{PROTO_VERSION, SOURCE_VERSION, format_features_txt};

const MDNS_PORT: u16 = 5353;
const MDNS_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_PTR: u16 = 12;
const DNS_TYPE_TXT: u16 = 16;
const DNS_TYPE_SRV: u16 = 33;
const DNS_TYPE_ANY: u16 = 255;
const DNS_CLASS_IN: u16 = 1;
const DNS_CLASS_IN_FLUSH: u16 = 0x8001;
const DEFAULT_TTL: u32 = 120;

#[derive(Clone, Debug)]
pub struct CarPlayMdnsConfig {
    pub iface: String,
    pub ipv4: Ipv4Addr,
    pub instance_name: String,
    pub port: u16,
    pub device_id: String,
    pub pi: String,
    pub pk_hex: String,
    pub features: u64,
}

impl CarPlayMdnsConfig {
    pub fn txt_records(&self) -> Vec<(String, String)> {
        vec![
            ("deviceid".into(), self.device_id.clone()),
            ("features".into(), format_features_txt(self.features)),
            ("flags".into(), "0x4".into()),
            ("model".into(), "EVUITesla1,1".into()),
            ("srcvers".into(), SOURCE_VERSION.into()),
            ("protovers".into(), PROTO_VERSION.into()),
            ("pi".into(), self.pi.clone()),
            ("pk".into(), self.pk_hex.clone()),
        ]
    }

    pub fn host_name(&self) -> String {
        let label: String = self
            .instance_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(36)
            .collect();
        let clean = label.trim_matches('-');
        let lower = clean.to_ascii_lowercase();
        if lower.is_empty() {
            "evui-tesla.local.".to_owned()
        } else if lower.starts_with("evui-") {
            format!("{lower}.local.")
        } else {
            format!("evui-{lower}.local.")
        }
    }
}

fn encode_dns_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() {
            continue;
        }
        let n = bytes.len().min(63);
        out.push(n as u8);
        out.extend_from_slice(&bytes[..n]);
    }
    out.push(0);
}

fn push_rr(out: &mut Vec<u8>, name: &str, rtype: u16, class: u16, ttl: u32, rdata: &[u8]) {
    encode_dns_name(out, name);
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

/// Build an RFC 6762 unsolicited/answer DNS-SD packet for `service_type` (e.g. `"_airplay._tcp.local."`).
pub fn build_service_packet(cfg: &CarPlayMdnsConfig, service_type: &str, ttl: u32) -> Vec<u8> {
    let fullname = format!("{}.{service_type}", cfg.instance_name);
    let host = cfg.host_name();
    let txt = cfg.txt_records();

    let mut body = Vec::with_capacity(512);
    let mut ancount = 0u16;

    if ttl > 0 {
        let mut rdata = Vec::new();
        encode_dns_name(&mut rdata, service_type);
        push_rr(&mut body, "_services._dns-sd._udp.local.", DNS_TYPE_PTR, DNS_CLASS_IN, ttl, &rdata);
        ancount += 1;
    }

    {
        let mut rdata = Vec::new();
        encode_dns_name(&mut rdata, &fullname);
        push_rr(&mut body, service_type, DNS_TYPE_PTR, DNS_CLASS_IN, ttl, &rdata);
        ancount += 1;
    }

    {
        let mut rdata = Vec::new();
        rdata.extend_from_slice(&0u16.to_be_bytes());
        rdata.extend_from_slice(&0u16.to_be_bytes());
        rdata.extend_from_slice(&cfg.port.to_be_bytes());
        encode_dns_name(&mut rdata, &host);
        push_rr(&mut body, &fullname, DNS_TYPE_SRV, DNS_CLASS_IN_FLUSH, ttl, &rdata);
        ancount += 1;
    }

    {
        let mut rdata = Vec::new();
        for (k, v) in &txt {
            let entry = format!("{k}={v}");
            let b = entry.as_bytes();
            let n = b.len().min(255);
            rdata.push(n as u8);
            rdata.extend_from_slice(&b[..n]);
        }
        push_rr(&mut body, &fullname, DNS_TYPE_TXT, DNS_CLASS_IN_FLUSH, ttl, &rdata);
        ancount += 1;
    }

    push_rr(&mut body, &host, DNS_TYPE_A, DNS_CLASS_IN_FLUSH, ttl, &cfg.ipv4.octets());
    ancount += 1;

    let mut pkt = Vec::with_capacity(12 + body.len());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0x8400u16.to_be_bytes()); // QR=1, AA=1
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&ancount.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&body);
    pkt
}

fn decode_dns_name(pkt: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut pos = start;
    let mut end_pos = None;
    let mut jumps = 0usize;
    loop {
        if pos >= pkt.len() || jumps > 32 {
            return None;
        }
        let len = pkt[pos];
        if len == 0 {
            if end_pos.is_none() {
                end_pos = Some(pos + 1);
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 1 >= pkt.len() {
                return None;
            }
            let ptr = (usize::from(len & 0x3F) << 8) | usize::from(pkt[pos + 1]);
            if end_pos.is_none() {
                end_pos = Some(pos + 2);
            }
            pos = ptr;
            jumps += 1;
            continue;
        }
        let n = usize::from(len);
        if pos + 1 + n > pkt.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&pkt[pos + 1..pos + 1 + n]).into_owned());
        pos += 1 + n;
    }
    let mut out = labels.join(".");
    if !out.is_empty() {
        out.push('.');
    }
    Some((out, end_pos.unwrap_or(pos)))
}

/// Returns which advertised CarPlay service types (`_airplay._tcp.local.` / `_carplay-ctrl._tcp.local.`)
/// are queried by an incoming DNS query packet.
pub fn matched_query_services(pkt: &[u8], cfg: &CarPlayMdnsConfig) -> Vec<&'static str> {
    if pkt.len() < 12 {
        return Vec::new();
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if (flags & 0x8000) != 0 {
        return Vec::new(); // response, not query
    }
    let qdcount = (u16::from_be_bytes([pkt[4], pkt[5]]) as usize).min(32);
    let mut pos = 12usize;
    let mut want_airplay = false;
    let mut want_ctrl = false;
    let host = cfg.host_name();
    let full_airplay = format!("{}._airplay._tcp.local.", cfg.instance_name);
    let full_ctrl = format!("{}._carplay-ctrl._tcp.local.", cfg.instance_name);

    for _ in 0..qdcount {
        let Some((name, next)) = decode_dns_name(pkt, pos) else {
            break;
        };
        if next + 4 > pkt.len() {
            break;
        }
        let qtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        pos = next + 4;
        if name.eq_ignore_ascii_case("_services._dns-sd._udp.local.") {
            want_airplay = true;
            want_ctrl = true;
        } else if name.eq_ignore_ascii_case("_airplay._tcp.local.")
            || name.eq_ignore_ascii_case(&full_airplay)
        {
            want_airplay = true;
        } else if name.eq_ignore_ascii_case("_carplay-ctrl._tcp.local.")
            || name.eq_ignore_ascii_case(&full_ctrl)
        {
            want_ctrl = true;
        } else if name.eq_ignore_ascii_case(&host) && matches!(qtype, DNS_TYPE_A | DNS_TYPE_ANY) {
            want_airplay = true;
        }
    }

    let mut out = Vec::new();
    if want_airplay {
        out.push("_airplay._tcp.local.");
    }
    if want_ctrl {
        out.push("_carplay-ctrl._tcp.local.");
    }
    out
}

pub fn build_udp_v4_datagram(src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let udp_len = (8 + payload.len()) as u16;
    let mut pkt = Vec::with_capacity(8 + payload.len());
    pkt.extend_from_slice(&sport.to_be_bytes());
    pkt.extend_from_slice(&dport.to_be_bytes());
    pkt.extend_from_slice(&udp_len.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(payload);

    let mut sum: u32 = 0;
    let so = src.octets();
    let do_ = dst.octets();
    sum += u32::from(u16::from_be_bytes([so[0], so[1]]));
    sum += u32::from(u16::from_be_bytes([so[2], so[3]]));
    sum += u32::from(u16::from_be_bytes([do_[0], do_[1]]));
    sum += u32::from(u16::from_be_bytes([do_[2], do_[3]]));
    sum += 17u32;
    sum += u32::from(udp_len);

    let mut i = 0;
    while i + 1 < pkt.len() {
        sum += u32::from(u16::from_be_bytes([pkt[i], pkt[i + 1]]));
        i += 2;
    }
    if i < pkt.len() {
        sum += u32::from(u16::from_be_bytes([pkt[i], 0]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let mut csum = !(sum as u16);
    if csum == 0 {
        csum = 0xFFFF;
    }
    pkt[6] = (csum >> 8) as u8;
    pkt[7] = (csum & 0xFF) as u8;
    pkt
}

enum MdnsTransport {
    Standard(std::net::UdpSocket),
    #[cfg(target_os = "linux")]
    Raw(RawLinuxMdns),
}

impl MdnsTransport {
    fn open(iface: &str, ipv4: Ipv4Addr) -> io::Result<Self> {
        match open_standard_udp_5353(iface, ipv4) {
            Ok(sock) => {
                tracing::info!(iface, %ipv4, "CarPlay mDNS advertising on UDP :5353");
                Ok(Self::Standard(sock))
            }
            Err(e) => {
                #[cfg(target_os = "linux")]
                {
                    tracing::info!(iface, %ipv4, err = %e, "UDP :5353 busy; activating raw-packet mDNS bypass");
                    return RawLinuxMdns::open(iface, ipv4).map(Self::Raw);
                }
                #[cfg(not(target_os = "linux"))]
                Err(e)
            }
        }
    }

    fn is_fatal_iface_error(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(libc::ENETDOWN | libc::ENETUNREACH | libc::ENODEV | libc::ENXIO | libc::EBADF)
        )
    }

    fn send(&self, payload: &[u8]) -> io::Result<()> {
        match self {
            Self::Standard(sock) => match sock.send_to(payload, SocketAddrV4::new(MDNS_V4, MDNS_PORT)) {
                Ok(_) => Ok(()),
                Err(e) if Self::is_fatal_iface_error(&e) => Err(e),
                Err(_) => Ok(()),
            },
            #[cfg(target_os = "linux")]
            Self::Raw(raw) => raw.send(payload),
        }
    }

    fn recv(&self, buf: &mut [u8]) -> io::Result<Option<Vec<u8>>> {
        match self {
            Self::Standard(sock) => match sock.recv(buf) {
                Ok(n) => Ok(Some(buf[..n].to_vec())),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                    ) =>
                {
                    Ok(None)
                }
                Err(e) if Self::is_fatal_iface_error(&e) => Err(e),
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(50));
                    Ok(None)
                }
            },
            #[cfg(target_os = "linux")]
            Self::Raw(raw) => raw.recv(buf),
        }
    }
}

fn open_standard_udp_5353(iface: &str, ipv4: Ipv4Addr) -> io::Result<std::net::UdpSocket> {
    use std::os::fd::FromRawFd;

    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let sock = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
    let one: libc::c_int = 1;
    unsafe {
        let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, (&raw const one).cast(), 4);
        let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, (&raw const one).cast(), 4);
        #[cfg(target_os = "linux")]
        if !iface.is_empty() && iface != "lo"
            && let Ok(cname) = std::ffi::CString::new(iface)
        {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                cname.as_ptr().cast(),
                cname.as_bytes_with_nul().len() as libc::socklen_t,
            );
        }
    }
    let _ = iface;
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_port = MDNS_PORT.to_be();
    sin.sin_addr.s_addr = 0;
    if unsafe {
        libc::bind(
            fd,
            (&raw const sin).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    sock.set_multicast_ttl_v4(255)?;
    sock.set_multicast_loop_v4(true)?;
    let mif = libc::in_addr { s_addr: u32::from_ne_bytes(ipv4.octets()) };
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&raw const mif).cast(),
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        );
    }
    sock.join_multicast_v4(&MDNS_V4, &ipv4)?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;
    Ok(sock)
}

#[cfg(target_os = "linux")]
struct OwnedRawFd(std::os::fd::RawFd);

#[cfg(target_os = "linux")]
impl Drop for OwnedRawFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
            self.0 = -1;
        }
    }
}

#[cfg(target_os = "linux")]
struct RawLinuxMdns {
    ipv4: Ipv4Addr,
    rx_fd: OwnedRawFd,
    tx_fd: OwnedRawFd,
    _mcast_fd: Option<OwnedRawFd>,
}

#[cfg(target_os = "linux")]
impl RawLinuxMdns {
    fn open(iface: &str, ipv4: Ipv4Addr) -> io::Result<Self> {
        use std::ffi::CString;
        use std::mem;

        let cname = CString::new(iface).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad iface"))?;
        let ifindex = unsafe { libc::if_nametoindex(cname.as_ptr()) };
        if ifindex == 0 {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("interface {iface} not found")));
        }

        // 1. Ephemeral UDP socket to hold IGMP multicast membership on target NIC
        let mcast_fd = {
            let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
            if fd >= 0 {
                let owned = OwnedRawFd(fd);
                let _ = unsafe {
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_BINDTODEVICE,
                        cname.as_ptr().cast(),
                        cname.as_bytes_with_nul().len() as libc::socklen_t,
                    )
                };
                let mreqn = libc::ip_mreqn {
                    imr_multiaddr: libc::in_addr { s_addr: u32::from_ne_bytes(MDNS_V4.octets()) },
                    imr_address: libc::in_addr { s_addr: u32::from_ne_bytes(ipv4.octets()) },
                    imr_ifindex: ifindex as libc::c_int,
                };
                let _ = unsafe {
                    libc::setsockopt(
                        fd,
                        libc::IPPROTO_IP,
                        libc::IP_ADD_MEMBERSHIP,
                        (&raw const mreqn).cast(),
                        mem::size_of::<libc::ip_mreqn>() as libc::socklen_t,
                    )
                };
                Some(owned)
            } else {
                None
            }
        };

        // 2. AF_PACKET SOCK_DGRAM with classic BPF filter matching IPv4 UDP dst port 5353
        let eth_p_ip = (libc::ETH_P_IP as u16).to_be() as libc::c_int;
        let rx_raw = unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, eth_p_ip) };
        if rx_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let rx_fd = OwnedRawFd(rx_raw);
        let filter: [libc::sock_filter; 10] = [
            libc::sock_filter { code: 0x30, jt: 0, jf: 0, k: 0 },      // ldb [0]
            libc::sock_filter { code: 0x54, jt: 0, jf: 0, k: 0xF0 },   // and #0xf0
            libc::sock_filter { code: 0x15, jt: 0, jf: 6, k: 0x40 },   // jeq IPv4, else drop
            libc::sock_filter { code: 0x30, jt: 0, jf: 0, k: 9 },      // ldb [9] (proto)
            libc::sock_filter { code: 0x15, jt: 0, jf: 4, k: 17 },     // jeq UDP, else drop
            libc::sock_filter { code: 0xB1, jt: 0, jf: 0, k: 0 },      // ldxb 4*IHL
            libc::sock_filter { code: 0x48, jt: 0, jf: 0, k: 2 },      // ldh [x+2] (dport)
            libc::sock_filter { code: 0x15, jt: 0, jf: 1, k: 5353 },   // jeq 5353, else drop
            libc::sock_filter { code: 0x06, jt: 0, jf: 0, k: 65535 },  // accept
            libc::sock_filter { code: 0x06, jt: 0, jf: 0, k: 0 },      // drop
        ];
        let fprog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr().cast_mut(),
        };
        let tv = libc::timeval { tv_sec: 0, tv_usec: 200_000 };
        let mut sll: libc::sockaddr_ll = unsafe { mem::zeroed() };
        sll.sll_family = libc::AF_PACKET as u16;
        sll.sll_protocol = (libc::ETH_P_IP as u16).to_be();
        sll.sll_ifindex = ifindex as libc::c_int;
        unsafe {
            let _ = libc::setsockopt(rx_fd.0, libc::SOL_SOCKET, libc::SO_ATTACH_FILTER, (&raw const fprog).cast(), mem::size_of::<libc::sock_fprog>() as libc::socklen_t);
            let _ = libc::setsockopt(rx_fd.0, libc::SOL_SOCKET, libc::SO_RCVTIMEO, (&raw const tv).cast(), mem::size_of::<libc::timeval>() as libc::socklen_t);
            if libc::bind(rx_fd.0, (&raw const sll).cast(), mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t) != 0 {
                return Err(io::Error::last_os_error());
            }
        }

        // 3. Raw IPPROTO_UDP TX socket for genuine UDP sport 5353
        let tx_raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::IPPROTO_UDP) };
        if tx_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let tx_fd = OwnedRawFd(tx_raw);
        let iface_mreqn = libc::ip_mreqn {
            imr_multiaddr: libc::in_addr { s_addr: 0 },
            imr_address: libc::in_addr { s_addr: u32::from_ne_bytes(ipv4.octets()) },
            imr_ifindex: ifindex as libc::c_int,
        };
        let ttl: libc::c_int = 255;
        let loop_en: libc::c_int = 1;
        unsafe {
            let _ = libc::setsockopt(tx_fd.0, libc::SOL_SOCKET, libc::SO_BINDTODEVICE, cname.as_ptr().cast(), cname.as_bytes_with_nul().len() as libc::socklen_t);
            let _ = libc::setsockopt(tx_fd.0, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, (&raw const iface_mreqn).cast(), mem::size_of::<libc::ip_mreqn>() as libc::socklen_t);
            let _ = libc::setsockopt(tx_fd.0, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, (&raw const ttl).cast(), 4);
            let _ = libc::setsockopt(tx_fd.0, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, (&raw const loop_en).cast(), 4);
        }

        Ok(Self { ipv4, rx_fd, tx_fd, _mcast_fd: mcast_fd })
    }

    fn send(&self, payload: &[u8]) -> io::Result<()> {
        let pkt = build_udp_v4_datagram(self.ipv4, MDNS_V4, MDNS_PORT, MDNS_PORT, payload);
        let mut dst: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        dst.sin_family = libc::AF_INET as libc::sa_family_t;
        dst.sin_port = 0;
        dst.sin_addr.s_addr = u32::from_ne_bytes(MDNS_V4.octets());
        let rc = unsafe {
            libc::sendto(
                self.tx_fd.0,
                pkt.as_ptr().cast(),
                pkt.len(),
                0,
                (&raw const dst).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if MdnsTransport::is_fatal_iface_error(&err) {
                return Err(err);
            }
            tracing::debug!(%err, "raw mDNS sendto failed");
        }
        Ok(())
    }

    fn recv(&self, buf: &mut [u8]) -> io::Result<Option<Vec<u8>>> {
        let n = unsafe { libc::recv(self.rx_fd.0, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            if MdnsTransport::is_fatal_iface_error(&err) {
                return Err(err);
            }
            std::thread::sleep(Duration::from_millis(50));
            return Ok(None);
        }
        if n == 0 {
            return Ok(None);
        }
        let pkt = &buf[..n as usize];
        if pkt.len() < 28 || (pkt[0] >> 4) != 4 || pkt[9] != 17 {
            return Ok(None);
        }
        let ihl = usize::from(pkt[0] & 0x0F) * 4;
        if ihl < 20 || pkt.len() < ihl + 8 {
            return Ok(None);
        }
        let dport = u16::from_be_bytes([pkt[ihl + 2], pkt[ihl + 3]]);
        let ulen = u16::from_be_bytes([pkt[ihl + 4], pkt[ihl + 5]]) as usize;
        if dport != MDNS_PORT || ulen < 8 || ihl + ulen > pkt.len() {
            return Ok(None);
        }
        Ok(Some(pkt[ihl + 8..ihl + ulen].to_vec()))
    }
}

/// Run the CarPlay mDNS advertiser on a blocking thread until `stop` becomes `true`.
pub async fn run_mdns_advertiser(cfg: CarPlayMdnsConfig, stop: watch::Receiver<bool>) -> io::Result<()> {
    let (_tx, nudge) = watch::channel(0u64);
    run_mdns_advertiser_with_nudge(cfg, stop, nudge).await
}

/// Run the CarPlay mDNS advertiser and re-burst announcements whenever `nudge` increments
/// (e.g. immediately when iAP2 sends `0x5703` or `0x4301` so iPhone discovers `_airplay._tcp` immediately).
pub async fn run_mdns_advertiser_with_nudge(
    cfg: CarPlayMdnsConfig,
    stop: watch::Receiver<bool>,
    nudge: watch::Receiver<u64>,
) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        let transport = MdnsTransport::open(&cfg.iface, cfg.ipv4)?;
        let airplay_pkt = build_service_packet(&cfg, "_airplay._tcp.local.", DEFAULT_TTL);
        let ctrl_pkt = build_service_packet(&cfg, "_carplay-ctrl._tcp.local.", DEFAULT_TTL);
        let bye_airplay = build_service_packet(&cfg, "_airplay._tcp.local.", 0);
        let bye_ctrl = build_service_packet(&cfg, "_carplay-ctrl._tcp.local.", 0);

        let announce = |t: &MdnsTransport| -> io::Result<()> {
            t.send(&airplay_pkt)?;
            t.send(&ctrl_pkt)?;
            Ok(())
        };

        announce(&transport)?;
        let mut burst_origin = std::time::Instant::now();
        let mut next_burst_idx = 0usize;
        const BURST_MS: [u128; 4] = [500, 1500, 3500, 8000];
        let mut last_periodic = burst_origin;
        let mut last_nudge = *nudge.borrow();
        let mut buf = [0u8; 2048];

        while !*stop.borrow() {
            let cur_nudge = *nudge.borrow();
            if cur_nudge != last_nudge {
                last_nudge = cur_nudge;
                announce(&transport)?;
                burst_origin = std::time::Instant::now();
                next_burst_idx = 0;
                last_periodic = burst_origin;
            }
            if let Some(query) = transport.recv(&mut buf)? {
                for svc in matched_query_services(&query, &cfg) {
                    if svc == "_airplay._tcp.local." {
                        transport.send(&airplay_pkt)?;
                    } else {
                        transport.send(&ctrl_pkt)?;
                    }
                }
            }
            let now = std::time::Instant::now();
            if next_burst_idx < BURST_MS.len() && now.duration_since(burst_origin).as_millis() >= BURST_MS[next_burst_idx] {
                announce(&transport)?;
                next_burst_idx += 1;
                last_periodic = now;
            } else if now.duration_since(last_periodic) >= Duration::from_secs(15) {
                announce(&transport)?;
                last_periodic = now;
            }
        }
        let _ = transport.send(&bye_airplay);
        let _ = transport.send(&bye_ctrl);
        Ok(())
    })
    .await
    .map_err(|e| io::Error::other(e.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay_info::CARPLAY_FEATURES;

    fn sample_cfg() -> CarPlayMdnsConfig {
        CarPlayMdnsConfig {
            iface: "ve-evui0".into(),
            ipv4: Ipv4Addr::new(192, 168, 49, 1),
            instance_name: "EVUI Tesla".into(),
            port: 7000,
            device_id: "58:55:CA:1A:EE:01".into(),
            pi: "b7e6c5a0-2222-4000-8000-000000000001".into(),
            pk_hex: "aa".repeat(32),
            features: CARPLAY_FEATURES,
        }
    }

    #[test]
    fn encodes_service_response_and_matches_queries() {
        let cfg = sample_cfg();
        assert_eq!(cfg.host_name(), "evui-tesla.local.");
        let pkt = build_service_packet(&cfg, "_airplay._tcp.local.", DEFAULT_TTL);
        assert_eq!(&pkt[2..4], &0x8400u16.to_be_bytes());
        assert_eq!(u16::from_be_bytes([pkt[6], pkt[7]]), 5);
        assert!(pkt.windows(b"features=0x5653aee2,0x61".len()).any(|w| w == b"features=0x5653aee2,0x61"));

        // Build DNS query for _carplay-ctrl._tcp.local. PTR
        let mut q = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        encode_dns_name(&mut q, "_carplay-ctrl._tcp.local.");
        q.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        q.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        assert_eq!(matched_query_services(&q, &cfg), vec!["_carplay-ctrl._tcp.local."]);

        // DNS-SD meta query matches both
        let mut q2 = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        encode_dns_name(&mut q2, "_services._dns-sd._udp.local.");
        q2.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        q2.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        assert_eq!(
            matched_query_services(&q2, &cfg),
            vec!["_airplay._tcp.local.", "_carplay-ctrl._tcp.local."]
        );
    }

    #[test]
    fn raw_udp_v4_datagram_sets_ports_and_nonzero_checksum() {
        let dgram = build_udp_v4_datagram(
            Ipv4Addr::new(192, 168, 49, 1),
            MDNS_V4,
            MDNS_PORT,
            MDNS_PORT,
            b"hello-mdns",
        );
        assert_eq!(u16::from_be_bytes([dgram[0], dgram[1]]), 5353);
        assert_eq!(u16::from_be_bytes([dgram[2], dgram[3]]), 5353);
        assert_eq!(u16::from_be_bytes([dgram[4], dgram[5]]), 18);
        assert_ne!(u16::from_be_bytes([dgram[6], dgram[7]]), 0);
    }
}
