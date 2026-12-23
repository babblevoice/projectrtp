// A channel's RTP and RTCP sockets: dual-stack where the host has IPv6.
//
// Each socket is bound to `[::]` with IPV6_V6ONLY off, so one socket sends
// to and receives from IPv4 and IPv6 remotes alike. Before RTP-44 they were
// bound to `0.0.0.0`: an IPv6 remote was taken, but nothing could be sent to
// it, and nothing said so. Where the kernel has no IPv6 at all (booted with
// `ipv6.disable=1`), or off Linux, they are bound to `0.0.0.0` as before, and
// a line on stderr says so once.
//
// A dual-stack socket is not the same as a route: a host or container with
// IPv6 switched off by sysctl (`disable_ipv6`, which is how a container on
// an IPv4-only Docker network looks) still makes one, but can't send to an
// IPv6 address. `reach_ipv6` asks the kernel for a route without sending, so
// an IPv6 remote that can't be reached gets a line on stderr too.
//
// On a dual-stack socket an IPv4 peer arrives as an IPv4-mapped IPv6 address
// (`::ffff:a.b.c.d`). `recv_from` gives it back as plain IPv4, so latching,
// the stats, STUN and the RTCP source check see the address they always did.
// Sending needs no change: Linux sends to an IPv4 address on a dual-stack
// socket as it is (the tests below hold that). BSD and macOS don't, which is
// why dual-stack is Linux only.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::OnceLock;

use socket2::{Domain, Protocol, Socket, Type};

static DUAL_STACK: OnceLock<bool> = OnceLock::new();

/// Whether channel sockets are dual-stack on this host. Settled the first
/// time a dual-stack socket can be made, or the kernel says it has no IPv6.
/// Any other failure (out of file descriptors, say) settles nothing: this
/// one socket is IPv4 and the next asks again.
pub fn dual_stack() -> bool {
    if let Some(&dual) = DUAL_STACK.get() {
        return dual;
    }
    match probe() {
        Some(dual) => *DUAL_STACK.get_or_init(|| {
            if !dual {
                eprintln!(
                    "projectrtp: channel sockets are IPv4 only here, so nothing can be sent to an IPv6 remote"
                );
            }
            dual
        }),
        None => false,
    }
}

/// `Some(true)`: a dual-stack socket can be made. `Some(false)`: it never
/// can here. `None`: it failed for a reason that may pass.
#[cfg(target_os = "linux")]
fn probe() -> Option<bool> {
    match bind_dual_stack(0) {
        Ok(_) => Some(true),
        Err(e) if no_ipv6(&e) => {
            eprintln!("projectrtp: no IPv6 on this host ({e})");
            Some(false)
        }
        Err(_) => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn probe() -> Option<bool> {
    Some(false)
}

/// The kernel has no IPv6 at all: EAFNOSUPPORT or EPROTONOSUPPORT, which
/// std files under `Uncategorized`, so they are matched by number (Linux).
#[cfg(target_os = "linux")]
fn no_ipv6(e: &io::Error) -> bool {
    const EPROTONOSUPPORT: i32 = 93;
    const EAFNOSUPPORT: i32 = 97;
    matches!(e.raw_os_error(), Some(EAFNOSUPPORT | EPROTONOSUPPORT))
}

/// Bind a channel socket on `port` (0 for any): `[::]` dual-stack when the
/// host allows it, otherwise `0.0.0.0`. A port already in use is an error
/// either way, so the port pool can try the next one.
pub fn bind(port: u16) -> io::Result<UdpSocket> {
    bind_with(dual_stack(), port)
}

fn bind_with(dual: bool, port: u16) -> io::Result<UdpSocket> {
    if dual {
        bind_dual_stack(port)
    } else {
        UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
    }
}

fn bind_dual_stack(port: u16) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    // Off by default on Linux (net.ipv6.bindv6only=0), but that is a sysctl:
    // set it so the socket takes IPv4 whatever the host says.
    sock.set_only_v6(false)?;
    sock.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    Ok(sock.into())
}

/// Whether this host can send to `ip` at all: a throwaway IPv6 socket is
/// connected to it, which looks up a route and sends nothing. The error
/// says why not, for example no IPv6 address here (EADDRNOTAVAIL, as in a
/// container with IPv6 switched off) or no route (ENETUNREACH).
pub fn reach_ipv6(ip: Ipv6Addr) -> io::Result<()> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    sock.connect(&SocketAddr::from((ip, 9)).into())
}

/// `recv_from` on a channel socket, with the peer as `canonical` gives it.
/// Every receive loop reads through this, so nothing after it sees a mapped
/// address. Cancel-safe in `select!`, as tokio's `recv_from` is.
pub async fn recv_from(
    sock: &tokio::net::UdpSocket,
    buf: &mut [u8],
) -> io::Result<(usize, SocketAddr)> {
    let (n, peer) = sock.recv_from(buf).await?;
    Ok((n, canonical(peer)))
}

/// A peer as the rest of projectrtp sees it: an IPv4-mapped IPv6 address
/// (what an IPv4 peer looks like on a dual-stack socket) as plain IPv4, and
/// anything else exactly as it is, an IPv6 peer's scope included.
pub fn canonical(peer: SocketAddr) -> SocketAddr {
    match peer {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(v4.into(), v6.port()),
            None => peer,
        },
        SocketAddr::V4(_) => peer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddrV6;
    use std::time::Duration;

    fn recv_one(sock: &UdpSocket) -> (Vec<u8>, SocketAddr) {
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 64];
        let (n, from) = sock.recv_from(&mut buf).expect("nothing arrived");
        (buf[..n].to_vec(), from)
    }

    /// ::1 is there on a host with IPv6, and missing in a container whose
    /// network has none. The IPv6 halves of these tests need it.
    fn loopback6() -> Option<UdpSocket> {
        UdpSocket::bind("[::1]:0").ok()
    }

    /// A dual-stack socket, or `None` on a host that can't make one: the
    /// dual-stack tests then have nothing to test, and say so.
    fn dual_or_skip() -> Option<UdpSocket> {
        match bind_dual_stack(0) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("skipped: no dual-stack socket here ({e})");
                None
            }
        }
    }

    #[test]
    fn a_dual_stack_socket_sends_to_and_hears_from_ipv4() {
        let Some(ours) = dual_or_skip() else { return };
        let port = ours.local_addr().unwrap().port();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_addr = peer.local_addr().unwrap();

        // Sent to a plain IPv4 address, not a mapped one.
        ours.send_to(b"to v4", peer_addr).unwrap();
        let (got, from) = recv_one(&peer);
        assert_eq!(got, b"to v4");
        assert_eq!(from.port(), port);

        peer.send_to(b"from v4", ("127.0.0.1", port)).unwrap();
        let (got, from) = recv_one(&ours);
        assert_eq!(got, b"from v4");
        assert!(from.is_ipv6(), "an IPv4 peer arrives mapped: {from}");
        assert_eq!(canonical(from), peer_addr);
    }

    #[test]
    fn a_dual_stack_socket_sends_to_and_hears_from_ipv6() {
        let Some(peer) = loopback6() else {
            eprintln!("skipped: no ::1 here");
            return;
        };
        let Some(ours) = dual_or_skip() else { return };
        let port = ours.local_addr().unwrap().port();
        let peer_addr = peer.local_addr().unwrap();

        ours.send_to(b"to v6", peer_addr).unwrap();
        let (got, _) = recv_one(&peer);
        assert_eq!(got, b"to v6");

        peer.send_to(b"from v6", ("::1", port)).unwrap();
        let (got, from) = recv_one(&ours);
        assert_eq!(got, b"from v6");
        assert_eq!(canonical(from), peer_addr);
    }

    #[test]
    fn a_port_in_use_is_refused_on_both_families() {
        let Some(held) = dual_or_skip() else { return };
        let port = held.local_addr().unwrap().port();
        let again = bind_dual_stack(port).expect_err("bound a port in use");
        assert_eq!(again.kind(), io::ErrorKind::AddrInUse);
        // The dual-stack socket holds the IPv4 port too.
        let v4 = bind_with(false, port).expect_err("bound a port in use");
        assert_eq!(v4.kind(), io::ErrorKind::AddrInUse);
    }

    /// The fallback, as on a host with no IPv6: plain IPv4, which sends to
    /// and hears from an IPv4 peer with no mapping either way.
    #[test]
    fn without_dual_stack_a_socket_is_ipv4_only() {
        let ours = bind_with(false, 0).unwrap();
        let local = ours.local_addr().unwrap();
        assert_eq!(local.ip(), Ipv4Addr::UNSPECIFIED);
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_addr = peer.local_addr().unwrap();

        ours.send_to(b"to v4", peer_addr).unwrap();
        assert_eq!(recv_one(&peer).0, b"to v4");
        peer.send_to(b"from v4", ("127.0.0.1", local.port()))
            .unwrap();
        let (got, from) = recv_one(&ours);
        assert_eq!(got, b"from v4");
        assert_eq!(from, peer_addr);
    }

    #[test]
    fn bind_follows_what_the_host_allows() {
        let s = bind(0).unwrap();
        assert_eq!(s.local_addr().unwrap().is_ipv6(), dual_stack());
    }

    /// Only the kernel saying it has no IPv6 settles it; running out of
    /// file descriptors or buffers does not.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_kernel_without_ipv6_counts_as_no_ipv6() {
        for (errno, want) in [
            (97, true),
            (93, true),
            (24, false),
            (23, false),
            (105, false),
        ] {
            let e = io::Error::from_raw_os_error(errno);
            assert_eq!(no_ipv6(&e), want, "errno {errno}");
        }
    }

    /// ::1 is reachable exactly when it can be bound. A link-local address
    /// with no interface named never is.
    #[test]
    fn reach_ipv6_asks_the_kernel_for_a_route() {
        assert_eq!(
            reach_ipv6(Ipv6Addr::LOCALHOST).is_ok(),
            loopback6().is_some()
        );
        assert!(reach_ipv6("fe80::1".parse().unwrap()).is_err());
    }

    #[tokio::test]
    async fn recv_from_gives_an_ipv4_peer_as_ipv4() {
        let Some(ours) = dual_or_skip() else { return };
        ours.set_nonblocking(true).unwrap();
        let ours = tokio::net::UdpSocket::from_std(ours).unwrap();
        let port = ours.local_addr().unwrap().port();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.send_to(b"hi", ("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = tokio::time::timeout(Duration::from_secs(2), recv_from(&ours, &mut buf))
            .await
            .expect("nothing arrived")
            .unwrap();
        assert_eq!(&buf[..n], b"hi");
        assert_eq!(from, peer.local_addr().unwrap());
    }

    #[test]
    fn canonical_unmaps_ipv4_and_leaves_the_rest() {
        let mapped: SocketAddr = "[::ffff:192.0.2.1]:5000".parse().unwrap();
        assert_eq!(canonical(mapped), "192.0.2.1:5000".parse().unwrap());
        for same in ["192.0.2.1:5000", "[2001:db8::5]:5000", "[::1]:5000"] {
            let a: SocketAddr = same.parse().unwrap();
            assert_eq!(canonical(a), a, "{same}");
        }
        // A link-local peer keeps its interface.
        let scoped = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 5000, 0, 2));
        assert_eq!(canonical(scoped), scoped);
        // IPv4-compatible (::a.b.c.d, deprecated) is not IPv4-mapped: ::1 is
        // the IPv6 loopback, not 0.0.0.1.
        let compat: SocketAddr = "[::192.0.2.1]:5000".parse().unwrap();
        assert!(canonical(compat).is_ipv6());
    }
}
