// Copyright 2025- SiLeader (Cerussite).
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::fs::File;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use tugboat_cni_operator::Error as CniError;

pub(crate) const MAX_FRAME_BYTES: usize = 2048;
const ETH_HDR_LEN: usize = 14;
const ETH_P_IP: u16 = 0x0800;
const ETH_P_IPV6: u16 = 0x86DD;
const ETH_P_ALL: u16 = 0x0003;
const IPPROTO_UDP: u8 = 17;
const IPPROTO_ICMPV6: u8 = 58;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_CLIENT_PORT: u16 = 68;
const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const DHCP_MSG_DISCOVER: u8 = 1;
const DHCP_MSG_OFFER: u8 = 2;
const DHCP_MSG_REQUEST: u8 = 3;
const DHCP_MSG_ACK: u8 = 5;
const ICMPV6_RS: u8 = 133;
const ICMPV6_RA: u8 = 134;
const RATE_LIMIT_BURST: f64 = 16.0;
const RATE_LIMIT_PER_SEC: f64 = 8.0;

#[derive(Debug, Clone)]
pub(crate) struct StaticRouteV4 {
    pub dst: Ipv4Addr,
    pub prefix_len: u8,
    pub gateway: Ipv4Addr,
}

#[derive(Debug, Clone)]
pub(crate) struct DhcpServerConfig {
    pub netns_path: String,
    pub tap_name: String,
    pub server_mac: [u8; 6],
    pub server_ip: Ipv4Addr,
    pub client_mac: [u8; 6],
    pub client_ip: Option<Ipv4Addr>,
    pub prefix_len: u8,
    pub gateway: Option<Ipv4Addr>,
    pub routes: Vec<StaticRouteV4>,
    pub dns_servers: Vec<Ipv4Addr>,
    pub domain: Option<String>,
    pub search_domains: Vec<String>,
    pub mtu: Option<u16>,
    pub lease_secs: u32,
    pub ipv6_prefix: Option<(Ipv6Addr, u8)>,
    pub ipv6_dns_servers: Vec<Ipv6Addr>,
}

pub(crate) struct TokenBucket {
    tokens: f64,
    last: Instant,
    burst: f64,
    rate: f64,
}

impl TokenBucket {
    pub(crate) fn new(burst: f64, rate: f64) -> Self {
        Self {
            tokens: burst,
            last: Instant::now(),
            burst,
            rate,
        }
    }

    pub(crate) fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

pub(crate) fn parse_mac(value: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = value.trim().split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(mac)
}

pub(crate) fn prefix_len_to_ipv4_mask(prefix_len: u8) -> Ipv4Addr {
    if prefix_len == 0 {
        Ipv4Addr::new(0, 0, 0, 0)
    } else if prefix_len >= 32 {
        Ipv4Addr::new(255, 255, 255, 255)
    } else {
        Ipv4Addr::from(u32::MAX << (32 - prefix_len))
    }
}

/// Encode RFC 3442 Option 121 (Classless Static Route).
pub(crate) fn encode_option_121(routes: &[StaticRouteV4]) -> Vec<u8> {
    let mut out = Vec::new();
    for route in routes {
        let prefix = route.prefix_len.min(32);
        let octets_needed = (prefix as usize).div_ceil(8);
        out.push(prefix);
        out.extend_from_slice(&route.dst.octets()[..octets_needed]);
        out.extend_from_slice(&route.gateway.octets());
    }
    out
}

/// Encode RFC 3397 Option 119 (DNS domain search list).
pub(crate) fn encode_domain_search(domains: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for domain in domains {
        let trimmed = domain.trim().trim_end_matches('.');
        if trimmed.is_empty() {
            continue;
        }
        for label in trimmed.split('.') {
            if label.is_empty() || label.len() > 63 {
                continue;
            }
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
    }
    out
}

pub(crate) fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let (chunks, remainder) = data.as_chunks::<2>();
    for chunk in chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&last) = remainder.first() {
        sum += (last as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

pub(crate) fn icmpv6_checksum(src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) -> u16 {
    let mut pseudo = Vec::with_capacity(40 + payload.len());
    pseudo.extend_from_slice(&src.octets());
    pseudo.extend_from_slice(&dst.octets());
    pseudo.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    pseudo.extend_from_slice(&[0, 0, 0, IPPROTO_ICMPV6]);
    pseudo.extend_from_slice(payload);
    internet_checksum(&pseudo)
}

fn udp_ipv4_checksum(src: Ipv4Addr, dst: Ipv4Addr, udp: &[u8]) -> u16 {
    let mut pseudo = Vec::with_capacity(12 + udp.len());
    pseudo.extend_from_slice(&src.octets());
    pseudo.extend_from_slice(&dst.octets());
    pseudo.push(0);
    pseudo.push(IPPROTO_UDP);
    pseudo.extend_from_slice(&(udp.len() as u16).to_be_bytes());
    pseudo.extend_from_slice(udp);
    let csum = internet_checksum(&pseudo);
    if csum == 0 { 0xFFFF } else { csum }
}

fn eui64_link_local(mac: [u8; 6]) -> Ipv6Addr {
    Ipv6Addr::new(
        0xfe80,
        0,
        0,
        0,
        u16::from_be_bytes([mac[0] ^ 0x02, mac[1]]),
        u16::from_be_bytes([mac[2], 0xff]),
        u16::from_be_bytes([0xfe, mac[3]]),
        u16::from_be_bytes([mac[4], mac[5]]),
    )
}

/// Inspect a raw Ethernet frame and return a DHCPv4 reply or ICMPv6 RA frame if applicable.
pub(crate) fn handle_frame(frame: &[u8], cfg: &DhcpServerConfig) -> Option<Vec<u8>> {
    if frame.len() < ETH_HDR_LEN || frame.len() > MAX_FRAME_BYTES {
        return None;
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    match ethertype {
        ETH_P_IP => handle_ipv4_dhcp(frame, cfg),
        ETH_P_IPV6 => handle_ipv6_rs(frame, cfg),
        _ => None,
    }
}

fn handle_ipv4_dhcp(frame: &[u8], cfg: &DhcpServerConfig) -> Option<Vec<u8>> {
    let client_ip = cfg.client_ip?;
    let ip = frame.get(ETH_HDR_LEN..)?;
    if ip.len() < 20 || (ip[0] >> 4) != 4 {
        return None;
    }
    let ihl = ((ip[0] & 0x0f) as usize) * 4;
    if ihl < 20 || ip.len() < ihl + 8 || ip[9] != IPPROTO_UDP {
        return None;
    }
    let udp = &ip[ihl..];
    let src_port = u16::from_be_bytes([udp[0], udp[1]]);
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    if src_port != DHCP_CLIENT_PORT || dst_port != DHCP_SERVER_PORT {
        return None;
    }
    let bootp = &udp[8..];
    build_dhcpv4_reply(bootp, cfg, client_ip)
}

/// Build an Ethernet frame carrying a DHCPv4 OFFER/ACK for a BOOTP/DHCP request payload.
pub(crate) fn build_dhcpv4_reply(
    bootp: &[u8],
    cfg: &DhcpServerConfig,
    client_ip: Ipv4Addr,
) -> Option<Vec<u8>> {
    if bootp.len() < 240 || bootp[0] != 1 {
        return None;
    }
    if bootp[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }
    let msg_type = parse_dhcp_msg_type(&bootp[240..])?;
    let reply_type = match msg_type {
        DHCP_MSG_DISCOVER => DHCP_MSG_OFFER,
        DHCP_MSG_REQUEST => DHCP_MSG_ACK,
        _ => return None,
    };

    if bootp[28..34] != cfg.client_mac && cfg.client_mac != [0; 6] {
        return None;
    }
    let chaddr: [u8; 6] = bootp[28..34].try_into().ok()?;
    let xid = &bootp[4..8];
    let flags = u16::from_be_bytes([bootp[10], bootp[11]]);
    let broadcast = (flags & 0x8000) != 0;

    let mut dhcp = vec![0u8; 240];
    dhcp[0] = 2; // BOOTREPLY
    dhcp[1] = 1; // Ethernet
    dhcp[2] = 6; // HLEN
    dhcp[4..8].copy_from_slice(xid);
    dhcp[10..12].copy_from_slice(&flags.to_be_bytes());
    if reply_type == DHCP_MSG_ACK {
        dhcp[12..16].copy_from_slice(&bootp[12..16]); // echo ciaddr on renewal/rebind
    }
    dhcp[16..20].copy_from_slice(&client_ip.octets()); // yiaddr
    dhcp[20..24].copy_from_slice(&cfg.server_ip.octets()); // siaddr
    dhcp[28..34].copy_from_slice(&chaddr);
    dhcp[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    // Option 53: Message Type
    push_opt(&mut dhcp, 53, &[reply_type]);
    // Option 54: Server Identifier
    push_opt(&mut dhcp, 54, &cfg.server_ip.octets());
    // Option 51: Lease Time
    push_opt(&mut dhcp, 51, &cfg.lease_secs.to_be_bytes());
    // Option 1: Subnet Mask
    push_opt(
        &mut dhcp,
        1,
        &prefix_len_to_ipv4_mask(cfg.prefix_len).octets(),
    );
    // Option 3: Router
    if let Some(gw) = cfg.gateway {
        push_opt(&mut dhcp, 3, &gw.octets());
    }
    // Option 6: DNS Servers
    if !cfg.dns_servers.is_empty() {
        let mut dns_bytes = Vec::with_capacity(cfg.dns_servers.len() * 4);
        for dns in &cfg.dns_servers {
            dns_bytes.extend_from_slice(&dns.octets());
        }
        push_opt(&mut dhcp, 6, &dns_bytes);
    }
    // Option 15: Domain Name
    if let Some(domain) = cfg.domain.as_deref().filter(|d| !d.is_empty()) {
        push_opt(&mut dhcp, 15, domain.as_bytes());
    }
    // Option 26: Interface MTU
    if let Some(mtu) = cfg.mtu {
        push_opt(&mut dhcp, 26, &mtu.to_be_bytes());
    }
    // Option 119: Domain Search
    if !cfg.search_domains.is_empty() {
        let encoded = encode_domain_search(&cfg.search_domains);
        if !encoded.is_empty() {
            push_opt(&mut dhcp, 119, &encoded);
        }
    }
    // Option 121: Classless Static Routes (RFC 3442)
    if !cfg.routes.is_empty() {
        let encoded = encode_option_121(&cfg.routes);
        push_opt(&mut dhcp, 121, &encoded);
    }
    dhcp.push(255); // End

    let dst_ip = if broadcast {
        Ipv4Addr::BROADCAST
    } else {
        client_ip
    };
    let dst_mac = if broadcast { [0xff; 6] } else { chaddr };

    let udp_len = (8 + dhcp.len()) as u16;
    let mut udp = Vec::with_capacity(udp_len as usize);
    udp.extend_from_slice(&DHCP_SERVER_PORT.to_be_bytes());
    udp.extend_from_slice(&DHCP_CLIENT_PORT.to_be_bytes());
    udp.extend_from_slice(&udp_len.to_be_bytes());
    udp.extend_from_slice(&[0, 0]);
    udp.extend_from_slice(&dhcp);
    let udp_csum = udp_ipv4_checksum(cfg.server_ip, dst_ip, &udp);
    udp[6..8].copy_from_slice(&udp_csum.to_be_bytes());

    let total_len = (20 + udp.len()) as u16;
    let mut ip = vec![0u8; 20];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&total_len.to_be_bytes());
    ip[8] = 64; // TTL
    ip[9] = IPPROTO_UDP;
    ip[12..16].copy_from_slice(&cfg.server_ip.octets());
    ip[16..20].copy_from_slice(&dst_ip.octets());
    let ip_csum = internet_checksum(&ip);
    ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    let mut eth = Vec::with_capacity(ETH_HDR_LEN + ip.len() + udp.len());
    eth.extend_from_slice(&dst_mac);
    eth.extend_from_slice(&cfg.server_mac);
    eth.extend_from_slice(&ETH_P_IP.to_be_bytes());
    eth.extend_from_slice(&ip);
    eth.extend_from_slice(&udp);
    Some(eth)
}

fn push_opt(buf: &mut Vec<u8>, code: u8, data: &[u8]) {
    if data.len() > 255 {
        return;
    }
    buf.push(code);
    buf.push(data.len() as u8);
    buf.extend_from_slice(data);
}

fn parse_dhcp_msg_type(options: &[u8]) -> Option<u8> {
    let mut i = 0;
    while i < options.len() {
        let code = options[i];
        if code == 255 {
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        let len = *options.get(i + 1)? as usize;
        let data = options.get(i + 2..i + 2 + len)?;
        if code == 53 && len == 1 {
            return Some(data[0]);
        }
        i += 2 + len;
    }
    None
}

fn handle_ipv6_rs(frame: &[u8], cfg: &DhcpServerConfig) -> Option<Vec<u8>> {
    let ip6 = frame.get(ETH_HDR_LEN..)?;
    if ip6.len() < 40 || (ip6[0] >> 4) != 6 || ip6[6] != IPPROTO_ICMPV6 {
        return None;
    }
    let icmp = &ip6[40..];
    if icmp.len() < 8 || icmp[0] != ICMPV6_RS {
        return None;
    }
    let src_mac: [u8; 6] = frame[6..12].try_into().ok()?;
    if src_mac != cfg.client_mac && cfg.client_mac != [0; 6] {
        return None;
    }
    // Use multicast Ethernet destination when sending to ff02::1 (all-nodes multicast).
    let dst_mac = [0x33, 0x33, 0x00, 0x00, 0x00, 0x01];
    build_icmpv6_ra(cfg, dst_mac, Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1))
}

fn mask_ipv6_prefix(addr: Ipv6Addr, prefix_len: u8) -> Ipv6Addr {
    let bits = u128::from(addr);
    let mask = if prefix_len == 0 {
        0
    } else if prefix_len >= 128 {
        u128::MAX
    } else {
        u128::MAX << (128 - prefix_len)
    };
    Ipv6Addr::from(bits & mask)
}

/// Build an Ethernet frame carrying an ICMPv6 Router Advertisement (hop limit = 255).
pub(crate) fn build_icmpv6_ra(
    cfg: &DhcpServerConfig,
    dst_mac: [u8; 6],
    dst_ip: Ipv6Addr,
) -> Option<Vec<u8>> {
    let (prefix, prefix_len) = cfg.ipv6_prefix?;
    let src_ip = eui64_link_local(cfg.server_mac);

    let mut icmp = Vec::with_capacity(128);
    icmp.push(ICMPV6_RA);
    icmp.push(0); // code
    icmp.extend_from_slice(&[0, 0]); // checksum placeholder
    icmp.push(64); // cur hop limit
    icmp.push(0); // flags (SLAAC)
    icmp.extend_from_slice(&1800u16.to_be_bytes()); // router lifetime
    icmp.extend_from_slice(&0u32.to_be_bytes()); // reachable time
    icmp.extend_from_slice(&0u32.to_be_bytes()); // retrans timer

    // Option 1: Source Link-Layer Address
    icmp.push(1);
    icmp.push(1); // length in units of 8 bytes
    icmp.extend_from_slice(&cfg.server_mac);

    // Option 3: Prefix Information
    icmp.push(3);
    icmp.push(4); // 32 bytes
    icmp.push(prefix_len);
    icmp.push(0xc0); // L=1, A=1
    icmp.extend_from_slice(&86400u32.to_be_bytes()); // valid lifetime
    icmp.extend_from_slice(&14400u32.to_be_bytes()); // preferred lifetime
    icmp.extend_from_slice(&0u32.to_be_bytes()); // reserved
    icmp.extend_from_slice(&mask_ipv6_prefix(prefix, prefix_len).octets());

    // Option 5: MTU
    if let Some(mtu) = cfg.mtu {
        icmp.push(5);
        icmp.push(1);
        icmp.extend_from_slice(&[0, 0]);
        icmp.extend_from_slice(&(mtu as u32).to_be_bytes());
    }

    // Option 25: RDNSS (cap entries so length field fits in u8)
    if !cfg.ipv6_dns_servers.is_empty() {
        let max_entries = (u8::MAX as usize - 1) / 2;
        let entries = &cfg.ipv6_dns_servers[..cfg.ipv6_dns_servers.len().min(max_entries)];
        let len_units = (1 + entries.len() * 2) as u8;
        icmp.push(25);
        icmp.push(len_units);
        icmp.extend_from_slice(&[0, 0]);
        icmp.extend_from_slice(&1800u32.to_be_bytes());
        for dns in entries {
            icmp.extend_from_slice(&dns.octets());
        }
    }

    let csum = icmpv6_checksum(src_ip, dst_ip, &icmp);
    icmp[2..4].copy_from_slice(&csum.to_be_bytes());

    let mut ip6 = Vec::with_capacity(40 + icmp.len());
    ip6.extend_from_slice(&[0x60, 0, 0, 0]);
    ip6.extend_from_slice(&(icmp.len() as u16).to_be_bytes());
    ip6.push(IPPROTO_ICMPV6);
    ip6.push(255); // RFC 4861 requires Hop Limit = 255
    ip6.extend_from_slice(&src_ip.octets());
    ip6.extend_from_slice(&dst_ip.octets());
    ip6.extend_from_slice(&icmp);

    let mut eth = Vec::with_capacity(ETH_HDR_LEN + ip6.len());
    eth.extend_from_slice(&dst_mac);
    eth.extend_from_slice(&cfg.server_mac);
    eth.extend_from_slice(&ETH_P_IPV6.to_be_bytes());
    eth.extend_from_slice(&ip6);
    Some(eth)
}

fn open_packet_socket_in_netns(netns_path: &Path, tap_name: &str) -> Result<OwnedFd, CniError> {
    let ns_path = netns_path.to_path_buf();
    let tap = tap_name.to_string();

    std::thread::spawn(move || -> Result<OwnedFd, CniError> {
        let ns_file = File::open(&ns_path)?;
        nix::sched::setns(&ns_file, nix::sched::CloneFlags::CLONE_NEWNET)
            .map_err(|e| CniError::Io(std::io::Error::from_raw_os_error(e as i32)))?;

        let ifindex = nix::net::if_::if_nametoindex(tap.as_str())
            .map_err(|e| CniError::Io(std::io::Error::from_raw_os_error(e as i32)))?;

        let proto = (ETH_P_ALL.to_be()) as nix::libc::c_int;
        // SAFETY: Creating a non-blocking AF_PACKET SOCK_RAW socket.
        let raw_fd = unsafe {
            nix::libc::socket(
                nix::libc::AF_PACKET,
                nix::libc::SOCK_RAW | nix::libc::SOCK_NONBLOCK | nix::libc::SOCK_CLOEXEC,
                proto,
            )
        };
        if raw_fd < 0 {
            return Err(CniError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd` was just returned by `socket(2)`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let sll = nix::libc::sockaddr_ll {
            sll_family: nix::libc::AF_PACKET as u16,
            sll_protocol: ETH_P_ALL.to_be(),
            sll_ifindex: ifindex as i32,
            sll_hatype: 0,
            sll_pkttype: 0,
            sll_halen: 0,
            sll_addr: [0; 8],
        };
        // SAFETY: `sll` is fully initialized and matches `sockaddr_ll` size.
        let rc = unsafe {
            nix::libc::bind(
                fd.as_raw_fd(),
                (&sll as *const nix::libc::sockaddr_ll).cast(),
                std::mem::size_of::<nix::libc::sockaddr_ll>() as nix::libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(CniError::Io(std::io::Error::last_os_error()));
        }

        attach_dhcp_ra_bpf(&fd, &tap);

        Ok(fd)
    })
    .join()
    .map_err(|_| CniError::InvalidConfiguration("AF_PACKET setup thread panicked".to_string()))?
}

/// Best-effort cBPF filter accepting only IPv4 UDP dst port 67 and IPv6 ICMPv6
/// type 133 (Router Solicitation).
fn attach_dhcp_ra_bpf(fd: &OwnedFd, tap: &str) {
    #[repr(C)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    const BPF_LD: u16 = 0x00;
    const BPF_LDH: u16 = 0x08;
    const BPF_LDB: u16 = 0x10;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;
    const BPF_LDX: u16 = 0x01;
    const BPF_B: u16 = 0x10;
    const BPF_MSH: u16 = 0xa0;
    const BPF_IND: u16 = 0x40;

    let filter: [SockFilter; 14] = [
        // 0: load ethertype
        SockFilter {
            code: BPF_LD | BPF_LDH | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 12,
        },
        // 1: if IPv4 -> 2, else -> 7 (IPv6 check)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 5,
            k: 0x0800,
        },
        // 2: load IPv4 proto
        SockFilter {
            code: BPF_LD | BPF_LDB | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 23,
        },
        // 3: if UDP (17) -> 4, else -> 13 (drop)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 9,
            k: 17,
        },
        // 4: X = IPv4 header len
        SockFilter {
            code: BPF_LDX | BPF_B | BPF_MSH,
            jt: 0,
            jf: 0,
            k: 14,
        },
        // 5: load UDP dst port (14 + X + 2 = 16 + X)
        SockFilter {
            code: BPF_LD | BPF_LDH | BPF_IND,
            jt: 0,
            jf: 0,
            k: 16,
        },
        // 6: if port 67 -> 12 (accept), else -> 13 (drop)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 5,
            jf: 6,
            k: 67,
        },
        // 7: if IPv6 -> 8, else -> 13 (drop)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 5,
            k: 0x86dd,
        },
        // 8: load IPv6 next header (14 + 6 = 20)
        SockFilter {
            code: BPF_LD | BPF_LDB | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 20,
        },
        // 9: if ICMPv6 (58) -> 10, else -> 13 (drop)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 3,
            k: 58,
        },
        // 10: load ICMPv6 type (14 + 40 = 54)
        SockFilter {
            code: BPF_LD | BPF_LDB | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 54,
        },
        // 11: if RS (133) -> 12 (accept), else -> 13 (drop)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 1,
            k: 133,
        },
        // 12: accept
        SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: MAX_FRAME_BYTES as u32,
        },
        // 13: drop
        SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: 0,
        },
    ];
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    // SAFETY: `prog` references valid BPF bytecode alive for the duration of `setsockopt`.
    let rc = unsafe {
        nix::libc::setsockopt(
            fd.as_raw_fd(),
            nix::libc::SOL_SOCKET,
            nix::libc::SO_ATTACH_FILTER,
            (&prog as *const SockFprog).cast(),
            std::mem::size_of::<SockFprog>() as nix::libc::socklen_t,
        )
    };
    if rc < 0 {
        warn!(
            "Failed to attach DHCP/RA cBPF filter on {tap}: {}",
            std::io::Error::last_os_error()
        );
    }
}

pub(crate) fn spawn_dhcp_server(
    cfg: DhcpServerConfig,
    cancel: CancellationToken,
) -> Result<(), CniError> {
    let fd = open_packet_socket_in_netns(Path::new(&cfg.netns_path), &cfg.tap_name)?;
    // SAFETY: `AsyncFd` owns `fd` directly, so the descriptor remains valid until
    // `AsyncFd` deregisters it on drop.
    let async_fd = unsafe { AsyncFd::register(fd) }
        .map_err(|e| CniError::InvalidConfiguration(format!("AsyncFd register failed: {e}")))?;

    tokio::spawn(async move {
        let mut buf = vec![0u8; MAX_FRAME_BYTES];
        let mut bucket = TokenBucket::new(RATE_LIMIT_BURST, RATE_LIMIT_PER_SEC);
        let mut ra_interval = tokio::time::interval(Duration::from_secs(60));
        ra_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    debug!("Stopping DHCP/RA server on {}", cfg.tap_name);
                    break;
                }
                _ = ra_interval.tick() => {
                    if let Some(ra) = build_icmpv6_ra(
                        &cfg,
                        [0x33, 0x33, 0x00, 0x00, 0x00, 0x01],
                        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
                    ) {
                        let _ = send_raw_frame(&async_fd, &ra);
                    }
                }
                ready = async_fd.readable() => {
                    let mut guard = match ready {
                        Ok(g) => g,
                        Err(err) => {
                            warn!("DHCP/RA AsyncFd error on {}: {err}", cfg.tap_name);
                            break;
                        }
                    };
                    loop {
                        let mut sll = std::mem::MaybeUninit::<nix::libc::sockaddr_ll>::zeroed();
                        let mut sll_len =
                            std::mem::size_of::<nix::libc::sockaddr_ll>() as nix::libc::socklen_t;
                        let n = unsafe {
                            nix::libc::recvfrom(
                                async_fd.as_raw_fd(),
                                buf.as_mut_ptr().cast(),
                                buf.len(),
                                0,
                                sll.as_mut_ptr().cast(),
                                &mut sll_len,
                            )
                        };
                        if n < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::WouldBlock {
                                guard.clear_ready();
                                break;
                            }
                            if err.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            warn!("DHCP/RA transient recv error on {}: {err}", cfg.tap_name);
                            guard.clear_ready();
                            break;
                        }
                        // Ignore our own transmitted frames echoed back by AF_PACKET.
                        let sll = unsafe { sll.assume_init() };
                        if sll.sll_pkttype == nix::libc::PACKET_OUTGOING {
                            continue;
                        }
                        let n = n as usize;
                        if !(ETH_HDR_LEN..=MAX_FRAME_BYTES).contains(&n) {
                            continue;
                        }
                        // Only consume rate-limit tokens for matching DHCP/RS frames.
                        let src_mac: [u8; 6] = match buf[6..12].try_into() {
                            Ok(m) => m,
                            Err(_) => continue,
                        };
                        if cfg.client_mac != [0; 6] && src_mac != cfg.client_mac {
                            continue;
                        }
                        if let Some(reply) = handle_frame(&buf[..n], &cfg) {
                            if !bucket.allow() {
                                continue;
                            }
                            let _ = send_raw_frame(&async_fd, &reply);
                        }
                    }
                }
            }
        }
    });

    Ok(())
}

fn send_raw_frame(async_fd: &AsyncFd<OwnedFd>, frame: &[u8]) -> std::io::Result<usize> {
    // SAFETY: `async_fd` owns a valid AF_PACKET socket and `frame` is valid memory.
    let n = unsafe {
        nix::libc::send(
            async_fd.as_raw_fd(),
            frame.as_ptr().cast(),
            frame.len(),
            nix::libc::MSG_DONTWAIT,
        )
    };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cfg() -> DhcpServerConfig {
        DhcpServerConfig {
            netns_path: "/var/run/netns/test".to_string(),
            tap_name: "tap-0".to_string(),
            server_mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
            server_ip: Ipv4Addr::new(169, 254, 1, 1),
            client_mac: [0x52, 0x54, 0x00, 0x11, 0x22, 0x33],
            client_ip: Some(Ipv4Addr::new(10, 42, 0, 10)),
            prefix_len: 32,
            gateway: Some(Ipv4Addr::new(169, 254, 1, 1)),
            routes: vec![
                StaticRouteV4 {
                    dst: Ipv4Addr::new(169, 254, 1, 1),
                    prefix_len: 32,
                    gateway: Ipv4Addr::new(0, 0, 0, 0),
                },
                StaticRouteV4 {
                    dst: Ipv4Addr::new(0, 0, 0, 0),
                    prefix_len: 0,
                    gateway: Ipv4Addr::new(169, 254, 1, 1),
                },
            ],
            dns_servers: vec![Ipv4Addr::new(10, 96, 0, 10)],
            domain: Some("cluster.local".to_string()),
            search_domains: vec!["default.svc.cluster.local".to_string()],
            mtu: Some(1450),
            lease_secs: 86400,
            ipv6_prefix: Some((Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0), 64)),
            ipv6_dns_servers: vec![Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 10)],
        }
    }

    #[test]
    fn encodes_rfc3442_option_121_including_slash32_onlink_gateway() {
        let encoded = encode_option_121(&[
            StaticRouteV4 {
                dst: Ipv4Addr::new(169, 254, 1, 1),
                prefix_len: 32,
                gateway: Ipv4Addr::new(0, 0, 0, 0),
            },
            StaticRouteV4 {
                dst: Ipv4Addr::new(0, 0, 0, 0),
                prefix_len: 0,
                gateway: Ipv4Addr::new(169, 254, 1, 1),
            },
        ]);
        assert_eq!(
            encoded,
            vec![
                32, 169, 254, 1, 1, 0, 0, 0, 0, // /32 on-link gw
                0, 169, 254, 1, 1, // default route via gw
            ]
        );
    }

    #[test]
    fn builds_dhcpv4_offer_with_broadcast_flag_and_required_options() {
        let cfg = sample_cfg();
        let mut req = vec![0u8; 244];
        req[0] = 1; // BOOTREQUEST
        req[4..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        req[10..12].copy_from_slice(&0x8000u16.to_be_bytes()); // broadcast
        req[28..34].copy_from_slice(&cfg.client_mac);
        req[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        req[240] = 53;
        req[241] = 1;
        req[242] = DHCP_MSG_DISCOVER;
        req[243] = 255;

        let eth = build_dhcpv4_reply(&req, &cfg, cfg.client_ip.unwrap()).unwrap();
        assert_eq!(&eth[0..6], &[0xff; 6]);
        assert_eq!(&eth[12..14], &ETH_P_IP.to_be_bytes());
        let bootp = &eth[ETH_HDR_LEN + 20 + 8..];
        assert_eq!(bootp[0], 2); // BOOTREPLY
        assert_eq!(&bootp[16..20], &[10, 42, 0, 10]); // yiaddr
        assert_eq!(parse_dhcp_msg_type(&bootp[240..]), Some(DHCP_MSG_OFFER));
    }

    #[test]
    fn builds_icmpv6_ra_with_hop_limit_255_and_valid_checksum() {
        let cfg = sample_cfg();
        let dst_ip = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        let eth = build_icmpv6_ra(&cfg, [0x33, 0x33, 0x00, 0x00, 0x00, 0x01], dst_ip).unwrap();
        let ip6 = &eth[ETH_HDR_LEN..];
        assert_eq!(ip6[7], 255); // Hop Limit
        let src_bytes: [u8; 16] = ip6[8..24].try_into().unwrap();
        let src_ip = Ipv6Addr::from(src_bytes);
        let icmp = &ip6[40..];
        assert_eq!(icmp[0], ICMPV6_RA);
        assert_eq!(icmpv6_checksum(src_ip, dst_ip, icmp), 0);
    }

    #[test]
    fn rate_limiter_drops_excess_frames() {
        let mut bucket = TokenBucket::new(2.0, 1.0);
        assert!(bucket.allow());
        assert!(bucket.allow());
        assert!(!bucket.allow());
    }
}
