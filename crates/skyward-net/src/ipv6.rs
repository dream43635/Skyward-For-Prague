//! IPv6 on the joined Wi-Fi link. The kernel forms the link-local and
//! global addresses from the router's advertisements once the interface
//! accepts them (SLAAC); the same advertisements' RDNSS option gives the
//! DNS servers for looking names up over IPv6, and a Router Solicitation
//! asked for here makes the router advertise at once.

use std::fs;
use std::net::Ipv6Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// How long the router is given to advertise after it is asked. An
/// Android hotspot may take a few seconds to answer the first solicitation
/// (about 3.5 s after the association on the K20 Pro's hotspot).
const WAIT_RA: Duration = Duration::from_millis(2500);
/// How long a global address the router advertised is given to settle
/// (duplicate address detection takes about a second), and for a late
/// advertisement to bring one.
const WAIT_ADDR: Duration = Duration::from_millis(5000);

/// IPv6 DNS servers used when the router advertises a prefix but no RDNSS:
/// the same anycast resolvers the phone's own system reaches, v6 side.
const PUBLIC_DNS: [Ipv6Addr; 5] = [
    Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0, 1),
    Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0xba, 0xba),
    Ipv6Addr::new(0x2402, 0x4e00, 0, 0, 0, 0, 0, 0),
    Ipv6Addr::new(0x240c, 0, 0, 0, 0, 0, 0, 0x6666),
    Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111),
];

/// What IPv6 the link gave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ipv6 {
    /// Global addresses (not the link-local one), in the order the kernel
    /// lists them.
    pub addresses: Vec<Ipv6Addr>,
    /// The router that advertised, while it is still a default router.
    pub router: Option<Ipv6Addr>,
    /// DNS servers from the RDNSS option of the advertisement, or the
    /// public anycast ones when a global address exists but no RDNSS came.
    pub dns: Vec<Ipv6Addr>,
}

/// The IPv6 addresses of `interface`, with their prefix length, scope and
/// flags as `/proc/net/if_inet6` gives them.
fn listed(interface: &str) -> Vec<(Ipv6Addr, u8, u8, u8)> {
    let Ok(text) = fs::read_to_string("/proc/net/if_inet6") else { return Vec::new() };
    let mut out = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 || fields[5] != interface || fields[0].len() != 32 {
            continue;
        }
        let mut octets = [0u8; 16];
        for (i, octet) in octets.iter_mut().enumerate() {
            *octet = u8::from_str_radix(&fields[0][i * 2..i * 2 + 2], 16).unwrap_or(0);
        }
        let read = |s: &str| u8::from_str_radix(s, 16).unwrap_or(0);
        out.push((Ipv6Addr::from(octets), read(fields[2]), read(fields[3]), read(fields[4])));
    }
    out
}

/// Whether `interface` has a global address that is no longer tentative.
pub fn has_global(interface: &str) -> bool {
    listed(interface).iter().any(|&(_, _, scope, flags)| scope == 0 && flags & 0x40 == 0)
}

/// The global addresses of `interface` that are no longer tentative.
pub fn global_addresses(interface: &str) -> Vec<Ipv6Addr> {
    listed(interface).into_iter().filter(|&(_, _, scope, flags)| scope == 0 && flags & 0x40 == 0).map(|(a, ..)| a).collect()
}

/// Enable router advertisements (and so SLAAC) on `interface`, ask the
/// router to advertise, and gather what IPv6 the link then has. Being
/// called on a network without IPv6 costs only the wait.
pub fn setup(interface: &str) -> Ipv6 {
    let _ = fs::write(format!("/proc/sys/net/ipv6/conf/{interface}/accept_ra"), "2");
    let _ = fs::write(format!("/proc/sys/net/ipv6/conf/{interface}/autoconf"), "1");
    let _ = fs::write(format!("/proc/sys/net/ipv6/conf/{interface}/disable_ipv6"), "0");
    let _ = fs::write(format!("/proc/sys/net/ipv6/conf/{interface}/accept_ra_defrtr"), "1");
    let _ = fs::write(format!("/proc/sys/net/ipv6/conf/{interface}/accept_ra_pinfo"), "1");

    let mut out = Ipv6::default();
    let cname = match std::ffi::CString::new(interface) {
        Ok(c) => c,
        Err(_) => return out,
    };
    let ifindex = unsafe { libc::if_nametoindex(cname.as_ptr()) };
    if ifindex == 0 {
        return out;
    }
    let link_local = listed(interface).into_iter().find(|&(_, _, scope, _)| scope == 0x20).map(|(a, ..)| a);

    if let Some(link_local) = link_local {
        listen(interface, ifindex, link_local, &mut out);
    }

    let until = Instant::now() + WAIT_ADDR;
    loop {
        out.addresses = global_addresses(interface);
        if !out.addresses.is_empty() || Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    if !out.addresses.is_empty() && out.dns.is_empty() {
        out.dns = PUBLIC_DNS.to_vec();
    }
    if out.addresses.is_empty() {
        out.dns.clear();
    }
    out
}

/// Open a raw ICMPv6 socket, send a Router Solicitation with the
/// interface's link-layer address, and take the RDNSS servers and router
/// out of the Router Advertisements heard until the wait runs out.
fn listen(interface: &str, ifindex: u32, link_local: Ipv6Addr, out: &mut Ipv6) {
    let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::IPPROTO_ICMPV6) };
    if fd < 0 {
        return;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mac = fs::read_to_string(format!("/sys/class/net/{interface}/address")).ok().and_then(|s| parse_mac(s.trim())).unwrap_or([0; 6]);

    let mut rs = [0u8; 16];
    rs[0] = 133; // Router Solicitation
    // Source Link-Layer Address option: type 1, length 1 (8 bytes), the MAC.
    rs[8] = 1;
    rs[9] = 1;
    rs[10..16].copy_from_slice(&mac);
    let dst = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
    let csum = checksum(link_local, dst, &rs);
    rs[2..4].copy_from_slice(&csum.to_be_bytes());

    let mut to: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    to.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    to.sin6_port = 0;
    to.sin6_flowinfo = 0;
    to.sin6_addr = libc::in6_addr { s6_addr: dst.octets() };
    to.sin6_scope_id = ifindex;

    let until = Instant::now() + WAIT_RA;
    let mut asked = Instant::now();
    let mut buf = [0u8; 2048];
    loop {
        let now = Instant::now();
        if now >= until {
            break;
        }
        let wait = until - now;
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = wait.as_millis().min(60_000) as i32;
        let ready = unsafe { libc::poll(&mut pfd, 1, ms.max(1)) };
        if ready > 0 {
            loop {
                let mut from: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
                let mut from_len = std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t;
                let n = unsafe { libc::recvfrom(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT, (&mut from as *mut libc::sockaddr_in6).cast(), &mut from_len) };
                if n <= 0 {
                    break;
                }
                let from = Ipv6Addr::from(from.sin6_addr.s6_addr);
                take_advertisement(&buf[..n as usize], from, out);
            }
        }
        if !out.dns.is_empty() && out.router.is_some() {
            break;
        }
        // Ask again where the first solicitation went unanswered.
        if out.router.is_none() && out.dns.is_empty() && asked.elapsed() >= Duration::from_millis(400) {
            unsafe { libc::sendto(fd.as_raw_fd(), rs.as_ptr().cast(), rs.len(), 0, (&to as *const libc::sockaddr_in6).cast(), std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t) };
            asked = Instant::now();
        }
    }
}

/// `aa:bb:cc:dd:ee:ff` as the interface's hardware address.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = text.split(':');
    for octet in out.iter_mut() {
        *octet = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

/// Read one ICMPv6 message: a Router Advertisement (134) carries the
/// default router and the RDNSS option with the DNS servers.
fn take_advertisement(packet: &[u8], from: Ipv6Addr, out: &mut Ipv6) {
    if packet.len() < 16 || packet[0] != 134 {
        return;
    }
    let lifetime = u16::from_be_bytes([packet[6], packet[7]]);
    if lifetime > 0 && out.router.is_none() {
        out.router = Some(from);
    }
    let mut i = 16;
    while i + 2 <= packet.len() {
        let kind = packet[i];
        let len = packet[i + 1] as usize;
        if len == 0 || i + len * 8 > packet.len() {
            break;
        }
        if kind == 25 && len >= 3 {
            let life = u32::from_be_bytes([packet[i + 4], packet[i + 5], packet[i + 6], packet[i + 7]]);
            if life > 0 {
                let mut j = i + 8;
                while j + 16 <= i + len * 8 {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&packet[j..j + 16]);
                    let server = Ipv6Addr::from(octets);
                    if !server.is_unspecified() && !out.dns.contains(&server) {
                        out.dns.push(server);
                    }
                    j += 16;
                }
            }
        }
        i += len * 8;
    }
}

/// The ICMPv6 checksum of `payload` sent from `src` to `dst`, with the
/// IPv6 pseudo-header over them and the next header being ICMPv6 (58).
fn checksum(src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for a in [src, dst] {
        for w in a.segments() {
            sum += u32::from(w);
        }
    }
    sum += (payload.len() as u32 >> 16) & 0xffff;
    sum += (payload.len() as u32) & 0xffff;
    sum += u32::from(libc::IPPROTO_ICMPV6 as u16);
    let mut chunks = payload.chunks_exact(2);
    for c in &mut chunks {
        sum += u32::from(u16::from_be_bytes([c[0], c[1]]));
    }
    if let [b] = chunks.remainder() {
        sum += u32::from(u16::from_be_bytes([*b, 0]));
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_advertisement_gives_its_router_and_rdnss() {
        let mut ra = vec![0u8; 16];
        ra[0] = 134;
        ra[7] = 30; // router lifetime 30 s
        // RDNSS: type 25, length 3 (one address), lifetime 600 s
        ra.extend_from_slice(&[25, 3, 0, 0, 0, 0, 0x02, 0x58]);
        ra.extend_from_slice(&Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0, 1).octets());
        let from = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let mut out = Ipv6::default();
        take_advertisement(&ra, from, &mut out);
        assert_eq!(out.router, Some(from));
        assert_eq!(out.dns, [Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0, 1)]);
        take_advertisement(&[134; 8], from, &mut out);
        assert_eq!(out.dns.len(), 1, "an advertisement too short changes nothing");
    }
}
