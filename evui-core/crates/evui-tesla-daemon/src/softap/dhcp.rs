//! DHCP for the hotspot. It names no router and no DNS server, so the phone keeps using its own mobile data.

use std::collections::{BTreeSet, HashMap};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex};

use bytes::{BufMut, Bytes, BytesMut};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::watch;

use super::SOFTAP_IPV4;

const SOFTAP_NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const DHCP_LEASE_SECONDS: u32 = 43_200;
const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const DHCP_DISCOVER: u8 = 1;
const DHCP_OFFER: u8 = 2;
const DHCP_REQUEST: u8 = 3;
const DHCP_ACK: u8 = 5;
const DHCP_NAK: u8 = 6;

/// Tied to the interface as it exists now: after the interface was recreated a new socket is needed.
pub fn open_socket() -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Before `bind`, so that another server on port 67 of a different interface is no obstacle.
    #[cfg(target_os = "linux")]
    sock.bind_device(Some(super::SOFTAP_IFACE.as_bytes()))?;
    sock.set_broadcast(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 67).into())?;
    UdpSocket::from_std(sock.into())
}

/// Answers phones and publishes the leased addresses, which is where the search for casting phones starts.
pub async fn serve(
    sock: UdpSocket,
    pool: Arc<Mutex<RouterlessDhcpPool>>,
    leases: watch::Sender<BTreeSet<Ipv4Addr>>,
) -> std::io::Result<()> {
    let everyone = SocketAddrV4::new(Ipv4Addr::BROADCAST, 68);
    let mut buf = [0u8; 1500];
    loop {
        let (n, _) = sock.recv_from(&mut buf).await?;
        let reply = pool.lock().unwrap().handle_dhcp_packet(&buf[..n]);
        if let Some((leased_ip, bytes)) = reply {
            let _ = sock.send_to(&bytes, everyone).await;
            if bytes.len() > 243 && bytes[242] == DHCP_ACK {
                tracing::info!(%leased_ip, "a phone joined the car hotspot");
                // Also for an address it had before: that is a phone coming back, and the search starts at once.
                leases.send_modify(|set| {
                    set.insert(leased_ip);
                });
            }
        }
    }
}

const POOL_FIRST_OCTET: u8 = 10;
const POOL_LAST_OCTET: u8 = 99;

#[derive(Debug, Default)]
pub struct RouterlessDhcpPool {
    /// Address and when it was last asked for, on a counter rather than a clock.
    leases_by_mac: HashMap<[u8; 6], (Ipv4Addr, u64)>,
    requests: u64,
}

impl RouterlessDhcpPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Phones use random MAC addresses, so the pool does fill up over months: the longest-idle lease makes room.
    pub fn allocate_for_mac(&mut self, mac: [u8; 6], wanted: Option<Ipv4Addr>) -> Ipv4Addr {
        self.requests += 1;
        if let Some((ip, used)) = self.leases_by_mac.get_mut(&mac) {
            *used = self.requests;
            return *ip;
        }
        let taken: BTreeSet<Ipv4Addr> = self.leases_by_mac.values().map(|(ip, _)| *ip).collect();
        // A phone reconnecting after the daemon restarted asks for the address it had; keep it when possible.
        let mut candidates = wanted
            .into_iter()
            .chain((POOL_FIRST_OCTET..=POOL_LAST_OCTET).map(|o| Ipv4Addr::new(192, 168, 49, o)))
            .filter(|ip| {
                let [a, b, c, d] = ip.octets();
                [a, b, c] == [192, 168, 49] && (POOL_FIRST_OCTET..=POOL_LAST_OCTET).contains(&d) && !taken.contains(ip)
            });
        let ip = candidates.next().unwrap_or_else(|| {
            let (&oldest, &(ip, _)) = self.leases_by_mac.iter().min_by_key(|(_, (_, used))| *used).expect("pool is full");
            self.leases_by_mac.remove(&oldest);
            ip
        });
        self.leases_by_mac.insert(mac, (ip, self.requests));
        ip
    }

    /// Handle a raw BOOTP/DHCPv4 UDP request packet (`:67`) and produce a routerless OFFER or ACK (`:68`).
    pub fn handle_dhcp_packet(&mut self, pkt: &[u8]) -> Option<(Ipv4Addr, Bytes)> {
        if pkt.len() < 240 || pkt[0] != 1 || pkt[1] != 1 || pkt[2] != 6 {
            return None;
        }
        if pkt[236..240] != DHCP_MAGIC_COOKIE {
            return None;
        }
        let xid = &pkt[4..8];
        let flags = &pkt[10..12];
        let mut chaddr = [0u8; 6];
        chaddr.copy_from_slice(&pkt[28..34]);

        let mut msg_type: Option<u8> = None;
        let mut requested: Option<Ipv4Addr> = None;
        let mut server_id: Option<Ipv4Addr> = None;
        let mut opts = &pkt[240..];
        while !opts.is_empty() {
            let code = opts[0];
            if code == 255 {
                break;
            }
            if code == 0 {
                opts = &opts[1..];
                continue;
            }
            if opts.len() < 2 {
                return None;
            }
            let len = usize::from(opts[1]);
            if opts.len() < 2 + len {
                return None;
            }
            if code == 53 && len == 1 {
                msg_type = Some(opts[2]);
            }
            if len == 4 && (code == 50 || code == 54) {
                let ip = Ipv4Addr::new(opts[2], opts[3], opts[4], opts[5]);
                *(if code == 50 { &mut requested } else { &mut server_id }) = Some(ip);
            }
            opts = &opts[2 + len..];
        }

        let msg_type = msg_type?;
        if server_id.is_some_and(|s| s != SOFTAP_IPV4) {
            return None; // The phone accepted another server's offer.
        }
        // Renewals carry the current address in `ciaddr` instead of option 50.
        let ciaddr = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
        let wanted = requested.or((!ciaddr.is_unspecified()).then_some(ciaddr));
        let leased_ip = match msg_type {
            DHCP_DISCOVER | DHCP_REQUEST => self.allocate_for_mac(chaddr, wanted),
            _ => return None,
        };
        let reply_type = match msg_type {
            DHCP_DISCOVER => DHCP_OFFER,
            _ if wanted.is_some_and(|w| w != leased_ip) => DHCP_NAK, // Makes the phone start over at once.
            _ => DHCP_ACK,
        };
        let mut resp = BytesMut::with_capacity(300);
        resp.put_u8(2); // BOOTREPLY
        resp.put_u8(1); // Ethernet
        resp.put_u8(6); // HLEN
        resp.put_u8(0); // HOPS
        resp.put_slice(xid);
        resp.put_u16(0); // SECS
        resp.put_slice(flags);
        resp.put_u32(0); // CIADDR
        let yiaddr = if reply_type == DHCP_NAK { Ipv4Addr::UNSPECIFIED } else { leased_ip };
        resp.put_slice(&yiaddr.octets()); // YIADDR
        resp.put_slice(&SOFTAP_IPV4.octets()); // SIADDR
        resp.put_u32(0); // GIADDR
        resp.put_slice(&chaddr);
        resp.put_bytes(0, 10); // chaddr padding
        resp.put_bytes(0, 64 + 128); // sname + file
        resp.put_slice(&DHCP_MAGIC_COOKIE);

        // Option 53: DHCP Message Type
        resp.put_slice(&[53, 1, reply_type]);
        // Option 54: DHCP Server Identifier
        resp.put_slice(&[54, 4]);
        resp.put_slice(&SOFTAP_IPV4.octets());
        if reply_type != DHCP_NAK {
            // Option 51: IP Address Lease Time
            resp.put_slice(&[51, 4]);
            resp.put_u32(DHCP_LEASE_SECONDS);
            // Option 1: Subnet Mask (NO Option 3 Router & NO Option 6 DNS -> preserves phone 5G internet!)
            resp.put_slice(&[1, 4]);
            resp.put_slice(&SOFTAP_NETMASK.octets());
        }
        // End option
        resp.put_u8(255);

        Some((leased_ip, resp.freeze()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routerless_dhcp_assigns_stable_ip_without_router_or_dns_options() {
        let mut pool = RouterlessDhcpPool::new();
        let mut req = vec![0u8; 244];
        req[0] = 1;
        req[1] = 1;
        req[2] = 6;
        req[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        req[28..34].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33]);
        req[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        req[240..244].copy_from_slice(&[53, 1, DHCP_DISCOVER, 255]);

        let (ip, offer) = pool.handle_dhcp_packet(&req).unwrap();
        assert_eq!(ip, Ipv4Addr::new(192, 168, 49, 10));
        assert_eq!(&offer[16..20], &[192, 168, 49, 10]);

        let mut opts = &offer[240..];
        let mut seen_codes = Vec::new();
        while !opts.is_empty() && opts[0] != 255 {
            let code = opts[0];
            let len = usize::from(opts[1]);
            seen_codes.push(code);
            opts = &opts[2 + len..];
        }
        assert!(seen_codes.contains(&1));
        assert!(seen_codes.contains(&53));
        assert!(!seen_codes.contains(&3));
        assert!(!seen_codes.contains(&6));
    }

    fn request(mac: u8, options: &[u8]) -> Vec<u8> {
        let mut req = vec![0u8; 240];
        req[..3].copy_from_slice(&[1, 1, 6]);
        req[28..34].copy_from_slice(&[2, 0, 0, 0, 0, mac]);
        req[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        req.extend(options);
        req.push(255);
        req
    }

    #[test]
    fn returning_phone_keeps_its_address_and_a_conflict_is_refused() {
        let mut pool = RouterlessDhcpPool::new();
        let ask_42 = [53, 1, DHCP_REQUEST, 50, 4, 192, 168, 49, 42];
        let (ip, ack) = pool.handle_dhcp_packet(&request(1, &ask_42)).unwrap();
        assert_eq!((ip.octets()[3], ack[242]), (42, DHCP_ACK));
        // Another phone still remembers the same address from an earlier trip.
        let (_, nak) = pool.handle_dhcp_packet(&request(2, &ask_42)).unwrap();
        assert_eq!((nak[242], &nak[16..20]), (DHCP_NAK, &[0u8, 0, 0, 0][..]));
        // Accepting an offer from a different server is none of our business.
        let other = [53, 1, DHCP_REQUEST, 54, 4, 192, 168, 1, 1];
        assert!(pool.handle_dhcp_packet(&request(3, &other)).is_none());
    }

    #[test]
    fn full_pool_reuses_the_longest_idle_address_without_duplicates() {
        let mut pool = RouterlessDhcpPool::new();
        let mac = |i: u16| [2, 0, 0, 0, (i >> 8) as u8, i as u8];
        let first = pool.allocate_for_mac(mac(0), None);
        let second = pool.allocate_for_mac(mac(1), None);
        for i in 2..90 {
            pool.allocate_for_mac(mac(i), None);
        }
        assert_eq!(pool.allocate_for_mac(mac(0), None), first);
        assert_eq!(pool.allocate_for_mac(mac(500), None), second);
        let unique: BTreeSet<_> = pool.leases_by_mac.values().map(|(ip, _)| *ip).collect();
        assert_eq!((unique.len(), pool.leases_by_mac.len()), (90, 90));
    }
}
