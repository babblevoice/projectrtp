// The address a channel takes its media from, and sends media back to.
//
// Symmetric RTP: we send to wherever the far end sends from, which behind a
// NAT is rarely the address its SDP gave. The receive loop used to move that
// address to the source of every datagram reaching the channel's port, so
// anyone who could reach the port got the call's outbound audio (whoever
// sent last) and played their own audio into it (RTP-38).
//
// Now a channel has one source at a time, and the receive loop drops
// everything from any other address: not counted, not played, not
// forwarded, and never sent to (STUN is still answered; see recv_loop.rs).
//
// * The first datagram that can name a source names it: RTP or RTCP, STUN
//   or DTLS (`Claim::Media`). Anything else - a port scanner's junk - can't.
// * A datagram from the address the control side gave in `remote()` takes
//   the source at once: that address came from signalling, and a carrier or
//   SBC sends from it. Exact address and port only, so two streams from one
//   carrier address can't take it in turns.
// * So does a signed ICE nomination, the first time its transaction ID is
//   seen (`Claim::Nomination`): a browser need not nominate the pair it
//   checked first, and only it holds our ICE password.
// * Otherwise the source moves only once it has been quiet for
//   `SOURCE_QUIET`: a NAT rebind.
// * `remote()` starts over (`signal`). The signalled address is sent to
//   until the next datagram names the source again.
//
// RTCP on the separate P+1 port (no rtcp-mux) is taken only from the
// source's IP (`admits_rtcp`); it never moves the source.
//
// Secure relay legs authenticate every datagram instead (recv_loop.rs) and
// only record their source here (`set`), for the close stats and the P+1
// check.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// How long the source must have sent nothing at all before another address
/// may take it: the far end's NAT mapping changed mid-call (a rebind).
///
/// * Longer than any gap a live source leaves. The jitter buffer is 32
///   packets deep (640 ms at 20 ms a packet) and plays 10 behind (200 ms);
///   a second or two of loss on a poor mobile link, and the gaps silence
///   suppression leaves (Opus DTX still sends every 400 ms), stay well
///   inside 5 s. Much shorter and a stranger could take a live call during
///   an ordinary hiccup. It also means the old stream has drained out of the
///   jitter buffer before a new one is let in, so the two never interleave
///   there.
/// * Well inside the 20 s idle close (`tick::IDLE_TICK_LIMIT`). Datagrams we
///   drop are not activity, so a real rebind must be followed, and the
///   buffer refilled, long before the channel would close as idle.
/// * Hold. A far end on hold may send nothing for minutes (the idle close is
///   frozen while recv is off), so a stranger could take the source then. It
///   keeps it only while it keeps sending, and the `remote()` that comes with
///   the re-INVITE taking the call off hold starts over, with the signalled
///   address first.
/// * What it costs: a rebind with no re-INVITE loses up to this long of
///   audio each way. A rebind after a longer silence (a mapping that expired
///   on hold) loses nothing: the new source is followed on its first packet.
pub const SOURCE_QUIET: Duration = Duration::from_secs(5);

/// Nomination transaction IDs remembered, oldest dropped first. A browser
/// nominates only while it picks a pair (its consent checks don't), so this
/// spans a call's nominations.
const MAX_NOMINATIONS: usize = 64;

/// What a datagram may do to the source, besides being taken from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// Nothing: it is not RTP, RTCP, STUN or DTLS.
    None,
    /// Names the source when there is none, or once it has been quiet.
    Media,
    /// A STUN request carrying USE-CANDIDATE under valid MESSAGE-INTEGRITY,
    /// by transaction ID: takes the source at once, the first time it is seen.
    Nomination([u8; 12]),
}

/// Why the source moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// There was none (the channel is new, or `remote()` started over).
    First,
    /// The sender is the address `remote()` gave.
    Signalled,
    /// A fresh, signed ICE nomination.
    Nominated,
    /// The source had been quiet for `SOURCE_QUIET`.
    Quiet,
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Why::First => "first media after remote()",
            Why::Signalled => "the signalled address",
            Why::Nominated => "ICE nomination",
            Why::Quiet => "the old source was quiet",
        })
    }
}

/// The verdict on one inbound datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// From the source: take it.
    Source,
    /// Its sender is the source from now on: take it and send there. `from`
    /// is the source it replaced, when that was another address (after
    /// `remote()`, the source before it).
    Moved { from: Option<SocketAddr>, why: Why },
    /// From any other address: drop it.
    Foreign,
}

/// The close stats' view of the source: `in.source` (absent if nothing
/// arrived), `in.sourcechanges`, `in.foreign` and `in.rtcpforeign`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceStats {
    pub addr: Option<SocketAddr>,
    /// Times the source moved to another address after it was first learned.
    pub changes: u64,
    /// Datagrams from any other address, dropped.
    pub foreign: u64,
    /// RTCP datagrams on the P+1 port from any other IP, dropped.
    pub rtcp_foreign: u64,
}

#[derive(Debug, Default)]
pub struct SourceLatch {
    /// The address `remote()` last gave.
    signalled: Option<SocketAddr>,
    source: Option<SocketAddr>,
    /// When `source` last sent anything.
    heard: Option<Instant>,
    /// The source before the last `remote()`, so a different one learned
    /// after it is reported as a change.
    previous: Option<SocketAddr>,
    nominations: VecDeque<[u8; 12]>,
    /// Datagrams dropped as foreign.
    pub foreign: u64,
    /// Times the source moved to another address after it was first learned.
    pub changes: u64,
    /// RTCP datagrams on the P+1 port refused by `admits_rtcp`.
    pub rtcp_foreign: u64,
}

impl SourceLatch {
    /// The source, if one has been learned since the last `remote()`.
    #[cfg(test)]
    pub fn source(&self) -> Option<SocketAddr> {
        self.source
    }

    /// For the close stats. The source is the one media was last taken
    /// from, even if `remote()` has since started over.
    pub fn stats(&self) -> SourceStats {
        SourceStats {
            addr: self.source.or(self.previous),
            changes: self.changes,
            foreign: self.foreign,
            rtcp_foreign: self.rtcp_foreign,
        }
    }

    /// The control side gave the channel a remote address: send there, and
    /// learn the source afresh from the next datagram.
    pub fn signal(&mut self, addr: SocketAddr) {
        self.signalled = Some(addr);
        if let Some(s) = self.source.take() {
            self.previous = Some(s);
        }
        self.heard = None;
    }

    /// Judge one datagram from `peer`.
    pub fn admit(&mut self, peer: SocketAddr, claim: Claim, now: Instant) -> Admit {
        // Recorded wherever it came from, so a nomination captured from the
        // source can't be replayed from elsewhere.
        let nominated = match claim {
            Claim::Nomination(txid) => self.first_sight(txid),
            _ => false,
        };
        if self.source == Some(peer) {
            self.heard = Some(now);
            return Admit::Source;
        }
        let why = if claim == Claim::None {
            None
        } else if self.source.is_none() {
            Some(Why::First)
        } else if self.signalled == Some(peer) {
            Some(Why::Signalled)
        } else if nominated {
            Some(Why::Nominated)
        } else if self
            .heard
            .is_some_and(|h| now.saturating_duration_since(h) >= SOURCE_QUIET)
        {
            Some(Why::Quiet)
        } else {
            None
        };
        match why {
            Some(why) => Admit::Moved {
                from: self.set(peer, now),
                why,
            },
            None => {
                self.foreign += 1;
                Admit::Foreign
            }
        }
    }

    /// May RTCP from `peer` on the separate P+1 port (no rtcp-mux) be taken?
    /// Only from the source's IP. Any port: behind a NAT the far end's RTCP
    /// socket gets a mapping of its own, unrelated to its RTP port's, and
    /// RTCP only ever feeds the stats, so the IP is enough.
    ///
    /// Before a source is learned (or while `remote()` is starting over),
    /// from the IP `remote()` gave, or the previous source's: signalling
    /// vouches for the one, and the other was the source a moment ago. A
    /// far end's first report comes seconds after its first RTP (RFC 3550
    /// §6.2 holds it back half an interval), so in practice the source is
    /// known by then, and nobody else can plant reports before media starts.
    pub fn admits_rtcp(&mut self, peer: SocketAddr) -> bool {
        let ok = match self.source {
            Some(s) => s.ip() == peer.ip(),
            None => [self.previous, self.signalled]
                .into_iter()
                .flatten()
                .any(|a| a.ip() == peer.ip()),
        };
        if !ok {
            self.rtcp_foreign += 1;
        }
        ok
    }

    /// Make `peer` the source. Returns the source it replaced (after
    /// `remote()`, the one before it), when that was another address.
    pub fn set(&mut self, peer: SocketAddr, now: Instant) -> Option<SocketAddr> {
        let from = self
            .source
            .replace(peer)
            .or(self.previous.take())
            .filter(|&f| f != peer);
        self.previous = None;
        self.heard = Some(now);
        if from.is_some() {
            self.changes += 1;
        }
        from
    }

    /// Make the source look `by` quieter than it is (tests can't wait).
    #[cfg(test)]
    pub fn backdate(&mut self, by: Duration) {
        self.heard = self.heard.map(|h| h.checked_sub(by).expect("uptime"));
    }

    /// True the first time `txid` is seen.
    fn first_sight(&mut self, txid: [u8; 12]) -> bool {
        if self.nominations.contains(&txid) {
            return false;
        }
        if self.nominations.len() >= MAX_NOMINATIONS {
            self.nominations.pop_front();
        }
        self.nominations.push_back(txid);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    const SDP: u16 = 4000;
    const NAT: u16 = 5000;
    const SPOOF: u16 = 6666;

    fn moved(from: Option<SocketAddr>, why: Why) -> Admit {
        Admit::Moved { from, why }
    }

    #[test]
    fn learns_the_first_source_and_refuses_others_while_it_is_live() {
        let t0 = Instant::now();
        let mut l = SourceLatch::default();
        l.signal(addr(SDP));
        assert_eq!(
            l.admit(addr(NAT), Claim::Media, t0),
            moved(None, Why::First)
        );
        assert_eq!(l.source(), Some(addr(NAT)));
        for ms in (20..4_000).step_by(20) {
            let now = t0 + Duration::from_millis(ms);
            assert_eq!(l.admit(addr(SPOOF), Claim::Media, now), Admit::Foreign);
            assert_eq!(l.admit(addr(NAT), Claim::Media, now), Admit::Source);
        }
        assert_eq!(l.foreign, 199);
        assert_eq!(l.changes, 0);
        assert_eq!(l.source(), Some(addr(NAT)));
    }

    #[test]
    fn moves_only_after_the_source_has_been_quiet() {
        let t0 = Instant::now();
        let mut l = SourceLatch::default();
        l.admit(addr(NAT), Claim::Media, t0);
        let rebind = addr(NAT + 2);
        let just_before = t0 + SOURCE_QUIET - Duration::from_millis(1);
        assert_eq!(l.admit(rebind, Claim::Media, just_before), Admit::Foreign);
        // Refused datagrams don't keep the old source alive.
        assert_eq!(
            l.admit(rebind, Claim::Media, t0 + SOURCE_QUIET),
            moved(Some(addr(NAT)), Why::Quiet)
        );
        assert_eq!(l.source(), Some(rebind));
        assert_eq!(l.changes, 1);
        // ...and now the old address is the stranger.
        let later = t0 + SOURCE_QUIET + Duration::from_millis(20);
        assert_eq!(l.admit(addr(NAT), Claim::Media, later), Admit::Foreign);
    }

    #[test]
    fn the_signalled_address_takes_the_source_at_once() {
        let t0 = Instant::now();
        let mut l = SourceLatch::default();
        l.signal(addr(SDP));
        // A stranger got in first...
        assert_eq!(
            l.admit(addr(SPOOF), Claim::Media, t0),
            moved(None, Why::First)
        );
        // ...the far end sends from the address its SDP gave.
        assert_eq!(
            l.admit(addr(SDP), Claim::Media, t0),
            moved(Some(addr(SPOOF)), Why::Signalled)
        );
        assert_eq!(l.admit(addr(SPOOF), Claim::Media, t0), Admit::Foreign);
        // The same IP on another port is not the signalled address.
        let mut l = SourceLatch::default();
        l.signal(addr(SDP));
        l.admit(addr(NAT), Claim::Media, t0);
        assert_eq!(l.admit(addr(SDP + 2), Claim::Media, t0), Admit::Foreign);
    }

    #[test]
    fn a_fresh_nomination_takes_the_source_and_a_replay_does_not() {
        let t0 = Instant::now();
        let mut l = SourceLatch::default();
        l.admit(addr(NAT), Claim::Nomination([1; 12]), t0);
        let relay = addr(3478);
        assert_eq!(
            l.admit(relay, Claim::Nomination([2; 12]), t0),
            moved(Some(addr(NAT)), Why::Nominated)
        );
        // Replays of either nomination, from anywhere else.
        for txid in [[1; 12], [2; 12]] {
            assert_eq!(
                l.admit(addr(SPOOF), Claim::Nomination(txid), t0),
                Admit::Foreign
            );
        }
        assert_eq!(l.source(), Some(relay));
    }

    #[test]
    fn junk_names_no_source() {
        let t0 = Instant::now();
        let mut l = SourceLatch::default();
        assert_eq!(l.admit(addr(SPOOF), Claim::None, t0), Admit::Foreign);
        assert_eq!(l.source(), None);
        assert_eq!(
            l.admit(addr(NAT), Claim::Media, t0),
            moved(None, Why::First)
        );
        // From the source itself it is taken (and keeps the source live).
        let late = t0 + SOURCE_QUIET * 2;
        assert_eq!(l.admit(addr(NAT), Claim::None, late), Admit::Source);
        assert_eq!(l.admit(addr(SPOOF), Claim::Media, late), Admit::Foreign);
        // Even a quiet source isn't taken by junk.
        let later = late + SOURCE_QUIET;
        assert_eq!(l.admit(addr(SPOOF), Claim::None, later), Admit::Foreign);
        assert_eq!(l.source(), Some(addr(NAT)));
    }

    #[test]
    fn remote_starts_over_and_reports_a_different_source() {
        let t0 = Instant::now();
        let mut l = SourceLatch::default();
        l.signal(addr(SDP));
        l.admit(addr(NAT), Claim::Media, t0);
        // A re-INVITE with the same SDP: the same source is learned again,
        // which is no change.
        l.signal(addr(SDP));
        assert_eq!(l.source(), None);
        assert_eq!(
            l.admit(addr(NAT), Claim::Media, t0),
            moved(None, Why::First)
        );
        assert_eq!(l.changes, 0);
        // The call moved elsewhere: whoever sends next is the source, and
        // it is reported against the one before.
        let other = addr(7000);
        l.signal(addr(7100));
        assert_eq!(
            l.admit(other, Claim::Media, t0),
            moved(Some(addr(NAT)), Why::First)
        );
        assert_eq!(l.changes, 1);
        assert_eq!(l.admit(addr(NAT), Claim::Media, t0), Admit::Foreign);
    }

    #[test]
    fn rtcp_is_taken_only_from_the_source_ip_on_any_port() {
        let t0 = Instant::now();
        let sdp = |port| SocketAddr::from(([192, 0, 2, 1], port));
        let nat = |port| SocketAddr::from(([203, 0, 113, 9], port));
        let stranger = SocketAddr::from(([198, 51, 100, 7], 4001));
        let mut l = SourceLatch::default();
        // Nothing heard and nothing signalled: nobody's reports are taken.
        assert!(!l.admits_rtcp(sdp(4001)));
        // remote() vouches for its IP until media names the source.
        l.signal(sdp(4000));
        assert!(l.admits_rtcp(sdp(4001)));
        assert!(!l.admits_rtcp(stranger));
        // The far end is behind a NAT: its media comes from another IP,
        // and its RTCP from a port that is not its RTP port + 1.
        l.admit(nat(31000), Claim::Media, t0);
        assert!(l.admits_rtcp(nat(52817)));
        assert!(!l.admits_rtcp(sdp(4001)));
        assert!(!l.admits_rtcp(stranger));
        // A later remote() starts over: the source a moment ago and the
        // new signalled address are both vouched for, nobody else.
        l.signal(sdp(4100));
        assert!(l.admits_rtcp(nat(52817)));
        assert!(l.admits_rtcp(sdp(4101)));
        assert!(!l.admits_rtcp(stranger));
        // RTCP never moves the source.
        assert_eq!(l.source(), None);
        assert_eq!(l.stats().rtcp_foreign, 5);
        assert_eq!(l.foreign, 0);
    }
}
