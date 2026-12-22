// Mix group actor — owns every member's ChannelState + Subsystems for the
// duration of the mix, and runs their tick pipeline in lockstep under a
// single 20 ms ticker.
//
// All mix sizes (N=2 and N≥3) share the same inbound pipeline:
//
//   Phase 1: per-member — drain ALL inbound from the UDP socket into the
//            jitter buffer. Draining everything prevents kernel-buffer
//            accumulation (the Freeswitch bug where a delayed server leaves
//            stale audio in the OS buffer, introducing seconds of delay).
//            DTMF (RFC 2833) is detected and consumed here.
//   Phase 2: per-member — pop one packet from jitter, decode to PCM, cache
//            as `frame`. Feed recorders, advance player, barge-in detect.
//            The decode is done once and shared by all consumers.
//   Phase 3: per-member outbound.
//            • N=2: encode own decoded frame to peer's codec, send via
//              peer's socket to peer's remote. Matches C++ mix2 which
//              decoded via `srcchan->incodec` and encoded via
//              `dstchan->outcodec` — never raw byte-forwarded.
//            • N≥3: build summed = Σ all recv-enabled frames. For each
//              member: out = summed - own, encode to own codec, send to
//              own remote.
//            DTMF send/relay queues fire to own remote (all sizes).
//   Phase 4: fan out DTMF digits detected in Phase 1 into peers'
//            `dtmf_relay` queues.
//   Phase 5: drain `state.pending_events` through each member's EventSink.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval, MissedTickBehavior};

use super::actor::{
    activate_pending_recorder, Event, EventSink, PlayState, RecordState, Subsystems,
    PREBUFFER_CAPACITY_SAMPLES, TICK_MS,
};
use super::commands::{ChannelId, Command};
use super::player::Player;
use super::recorder::{FinishReason, RecordDirection, Recorder, RecorderState};
use super::rtp::RtpPacket;
use super::state::ChannelState;

pub const MIX_FRAME_SAMPLES: usize = 160;

/// One channel currently living inside a mix group.
pub struct Member {
    pub state: Box<ChannelState>,
    pub subs: Subsystems,
    pub events: Arc<dyn EventSink>,
    pub frame: Vec<i16>,
    pub frame_present: bool,
    /// True when `frame` was populated from an inbound jitter pop this tick
    /// (vs player or silence). N=2 relay only fires on inbound-driven frames
    /// — player frames don't relay in mix2 (matching C++).
    pub inbound_this_tick: bool,
    /// The command queue of the channel's own actor. An idle member is
    /// closed by asking its actor to close, so it goes through the one
    /// close path every channel uses (see `close_idle_members`).
    pub owner: mpsc::Sender<Command>,
    /// Set once the actor has been asked to close for idle, so the request
    /// goes once while the member waits a tick or two to be removed.
    pub close_requested: bool,
}

impl Member {
    pub fn new(
        state: Box<ChannelState>,
        subs: Subsystems,
        events: Arc<dyn EventSink>,
        owner: mpsc::Sender<Command>,
    ) -> Self {
        Self {
            state,
            subs,
            events,
            frame: vec![0; MIX_FRAME_SAMPLES],
            frame_present: false,
            inbound_this_tick: false,
            owner,
            close_requested: false,
        }
    }
}

pub enum MixerCommand {
    Add {
        member: Box<Member>,
        ack: oneshot::Sender<()>,
    },
    Remove {
        id: ChannelId,
        ack: oneshot::Sender<Option<Box<Member>>>,
    },
    Forward {
        id: ChannelId,
        cmd: Command,
    },
    #[allow(dead_code)]
    Stop,
}

static NEXT_MIX_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct MixHandle {
    pub id: u64,
    pub cmd: mpsc::Sender<MixerCommand>,
}

impl MixHandle {
    pub async fn add(&self, member: Box<Member>) -> Result<(), ()> {
        let (tx, rx) = oneshot::channel();
        self.cmd
            .send(MixerCommand::Add { member, ack: tx })
            .await
            .map_err(|_| ())?;
        rx.await.map_err(|_| ())
    }

    pub async fn remove(&self, id: ChannelId) -> Option<Box<Member>> {
        let (tx, rx) = oneshot::channel();
        self.cmd
            .send(MixerCommand::Remove { id, ack: tx })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    pub async fn forward(&self, id: ChannelId, cmd: Command) {
        let _ = self.cmd.send(MixerCommand::Forward { id, cmd }).await;
    }

    #[allow(dead_code)]
    pub async fn stop(&self) {
        let _ = self.cmd.send(MixerCommand::Stop).await;
    }
}

pub fn spawn() -> MixHandle {
    let id = NEXT_MIX_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel::<MixerCommand>(64);
    tokio::spawn(run(rx));
    MixHandle { id, cmd: tx }
}

async fn run(mut cmds: mpsc::Receiver<MixerCommand>) {
    let mut members: HashMap<ChannelId, Box<Member>> = HashMap::new();
    let mut ticker = interval(Duration::from_millis(TICK_MS));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut stopped = false;

    while !stopped {
        tokio::select! {
            biased;

            cmd = cmds.recv() => match cmd {
                None => stopped = true,
                Some(MixerCommand::Stop) => stopped = true,
                Some(MixerCommand::Add { member, ack }) => {
                    members.insert(member.state.id, member);
                    let _ = ack.send(());
                }
                Some(MixerCommand::Remove { id, ack }) => {
                    let m = members.remove(&id);
                    let _ = ack.send(m);
                    if members.is_empty() {
                        stopped = true;
                    }
                }
                Some(MixerCommand::Forward { id, cmd }) => {
                    if let Some(m) = members.get_mut(&id) {
                        apply_forwarded(m, cmd).await;
                    }
                }
            },

            _ = ticker.tick() => {
                mix_tick(&mut members).await;
            }
        }
    }
}

// ---- Outbound helpers (Phase 3 of the mix tick) ----

/// N=2 outbound: each member's output is the peer's frame (source→dest
/// pass-through, matches C++ `mix2`). We extract both members' mutable
/// refs via `iter_mut` and call `send_leg` for each direction in turn
/// — no intermediate Vec, one pass, analogous to the C++ which grabs
/// chan1 and chan2 directly.
///
/// The RTP packet sent to the destination MUST use the DESTINATION's
/// SRTP encrypt context, SSRC and outbound counters — those were
/// negotiated on the destination's leg and are what the destination
/// peer expects to decrypt/reassemble. Using the source's state
/// produces audible noise or silence whenever at least one leg is SRTP
/// (e.g. Chromium ↔ SIP), since the destination can't decrypt with
/// the wrong key.
async fn mix2_outbound(members: &mut HashMap<ChannelId, Box<Member>>) {
    let mut iter = members.iter_mut();
    let Some((_, first)) = iter.next() else {
        return;
    };
    let Some((_, second)) = iter.next() else {
        return;
    };
    // Peel the `Box<Member>` so we work with two `&mut Member`s.
    let (a, b): (&mut Member, &mut Member) = (first, second);

    send_leg(a, b).await;
    send_leg(b, a).await;
}

/// One direction of the N=2 pass-through. Dst pulls the best-available
/// representation from src's bundle via `encode_from`:
///   - same codec both ends → src's wire bytes are copied through
///     verbatim (no decode, no encode — the G.722↔G.722 / PCMA↔PCMA
///     fast path);
///   - dst G.722 with different src codec → uses src's wideband (may
///     already be cached) so the LP filter chain runs once instead of
///     downsample-then-upsample;
///   - else → src's 8 kHz linear feeds dst's stateful encoder.
///
/// The encoder state (G.722 predictor, iLBC LP, up-sample filter)
/// persists on `dst.state.codecx` for a coherent outbound stream.
async fn send_leg(src: &mut Member, dst: &mut Member) {
    if !src.state.direction.send {
        return;
    }
    if !src.frame_present {
        return;
    }
    let Some(dest_addr) = dst.state.get_remote_addr() else {
        return;
    };
    // Withhold media on a DTLS channel until SRTP keys exist — never downgrade
    // to plaintext on a failed/in-progress handshake.
    if dst.state.secure_not_ready() {
        return;
    }
    let peer_pt = dst.state.remote_pt;

    let Some(wire) = dst.state.codecx.encode_from(peer_pt, &mut src.state.codecx) else {
        return;
    };
    // Owned copy so the `&mut dst.state.codecx` borrow ends before the
    // `&mut dst.state` borrows later for the RTP send.
    let payload: Vec<u8> = wire.to_vec();

    let mut pkt = RtpPacket::new();
    pkt.init(dst.state.ssrc);
    pkt.set_payload_type(peer_pt);
    pkt.set_sequence_number(dst.state.out_sn);
    pkt.set_timestamp(dst.state.out_ts);
    pkt.set_payload(&payload);
    dst.state.out_sn = dst.state.out_sn.wrapping_add(1);
    // out_ts is advanced once per tick in process_inbound (mirrors
    // C++ incrtsout). Don't double-advance here.

    let send_ok = if let Some(ref mut ctx) = dst.state.srtp_encrypt {
        match ctx.encrypt_rtp(pkt.as_slice()) {
            Ok(encrypted) => dst
                .state
                .rtp_sock
                .send_to(&encrypted, dest_addr)
                .await
                .is_ok(),
            Err(_) => false,
        }
    } else {
        dst.state
            .rtp_sock
            .send_to(pkt.as_slice(), dest_addr)
            .await
            .is_ok()
    };
    if send_ok {
        dst.state.out_count += 1;
    }
}

/// N≥3 outbound: each member's output is `summed - own`, encoded with
/// its own codec, sent to its own remote. The summing is deferred until
/// here — it's only useful at N≥3 (for N=2 it equals the peer's frame
/// directly, which `mix2_outbound` uses via pass-through).
async fn mix_all_outbound(members: &mut HashMap<ChannelId, Box<Member>>) {
    // Sum all members' frames into a single int32 buffer.
    let mut summed = vec![0i32; MIX_FRAME_SAMPLES];
    for m in members.values() {
        if !m.state.direction.recv {
            continue;
        }
        if !m.frame_present {
            continue;
        }
        for (slot, &sample) in summed.iter_mut().zip(m.frame.iter()) {
            *slot = slot.saturating_add(sample as i32);
        }
    }

    for m in members.values_mut() {
        if !m.state.direction.send {
            continue;
        }
        let Some(remote) = m.state.get_remote_addr() else {
            continue;
        };

        let mut out_samples = vec![0i16; MIX_FRAME_SAMPLES];
        if m.frame_present {
            for i in 0..MIX_FRAME_SAMPLES {
                let v = summed[i] - m.frame[i] as i32;
                out_samples[i] = v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
        } else {
            for i in 0..MIX_FRAME_SAMPLES {
                out_samples[i] = summed[i].clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
        }

        // Feed dst's (this member's) bundle the computed mix samples,
        // then pull the wire bytes in its own remote_pt. Encoder state
        // persists on `m.state.codecx`.
        m.state.codecx.feed_linear_8k(&out_samples);
        let pt = m.state.remote_pt;
        if let Some(wire) = m.state.codecx.require_wire_as(pt) {
            // Owned copy to release the `&mut m.state.codecx` borrow
            // before the send call below needs the rest of m.state.
            let payload: Vec<u8> = wire.to_vec();
            send_encoded(&mut m.state, remote, &payload).await;
        }
    }
}

// ---- Per-channel operations (methods on Member) ----
//
// Each tick calls a sequence of these on every member — mirroring the C++
// style where each channel has `senddtmf`, `writerecordings`, `checkidlerecv`,
// `endticktimer` etc. as methods. Keeps the tick orchestrator readable and
// each operation reasonable in isolation.

impl Member {
    /// Clear per-tick state at the start of each tick. The mix frame is
    /// zeroed so silent inbound doesn't leak last tick's audio into the
    /// mix output.
    fn reset_for_tick(&mut self) {
        for s in self.frame.iter_mut() {
            *s = 0;
        }
        self.frame_present = false;
        self.inbound_this_tick = false;
    }

    /// Pop one packet from the jitter buffer and SRTP-decrypt in place if
    /// an SRTP context is active. Returns None if no packet is available
    /// or if decryption fails.
    fn pop_inbound(&mut self) -> Option<RtpPacket> {
        let mut popped = self.state.jitter.lock().pop();
        if let (Some(ref mut pk), Some(ref mut ctx)) = (&mut popped, &mut self.state.srtp_decrypt) {
            match ctx.decrypt_rtp(pk.as_slice()) {
                Ok(decrypted) => {
                    let n = decrypted.len().min(pk.buf.len());
                    pk.buf[..n].copy_from_slice(&decrypted[..n]);
                    pk.len = n;
                }
                Err(_) => return None,
            }
        }
        popped
    }

    /// Process an RFC-2833 DTMF packet: feed the receiver, interrupt an
    /// interrupt-enabled player, emit `telephone-event`. Returns the
    /// digit so the caller can queue it for peer broadcast.
    async fn handle_dtmf_in(&mut self, pk: &RtpPacket) -> Option<char> {
        let sn = pk.sequence_number();
        let ts = pk.timestamp();
        let payload = &pk.as_slice()[super::rtp::RTP_FIXED_HEADER_LEN..pk.len()];
        let digit = self.subs.dtmf_recv.feed(sn, ts, payload)?;

        let mut activate_recorder = false;
        if let Some(p) = self.subs.player.as_ref() {
            if p.interrupts() {
                self.subs.player = None;
                self.subs.bargein = None;
                self.state.pending_events.push(Event::Play {
                    state: PlayState::End,
                    reason: Some("telephone-event".into()),
                });
                activate_recorder = true;
            }
        }
        self.state.pending_events.push(Event::Telephone { digit });
        if activate_recorder {
            let _ = activate_pending_recorder(&mut self.subs, &mut self.state.pending_events).await;
        }
        Some(digit)
    }

    /// Pull one frame from the active player, if any. Clears player +
    /// bargein and activates a queued `playrecord` recorder when the
    /// player has just finished.
    async fn tick_player(&mut self) -> Option<Vec<i16>> {
        let mut player_frame: Option<Vec<i16>> = None;
        let mut player_just_ended = false;
        if let Some(player) = self.subs.player.as_mut() {
            // A paused player holds its position and produces nothing until
            // resumed — mirrors the Local-mode tick.
            if player.is_paused() {
                return None;
            }
            let frame = player.read(160).await;
            if !frame.samples.is_empty() {
                player_frame = Some(frame.samples);
            }
            if player.is_finished() {
                self.subs.player = None;
                self.subs.bargein = None;
                self.state.pending_events.push(Event::Play {
                    state: PlayState::End,
                    reason: Some("completed".into()),
                });
                player_just_ended = true;
            }
        }
        if player_just_ended {
            let _ = activate_pending_recorder(&mut self.subs, &mut self.state.pending_events).await;
        }
        player_frame
    }

    /// Populate the member's mix contribution. Inbound wins over player
    /// (matches C++ relay semantics — the far end's audio is what should
    /// be mixed, not our own playback).
    fn populate_mix_frame(&mut self, inbound: Option<&[i16]>, player: Option<&[i16]>) {
        if !self.state.direction.recv {
            return;
        }
        if let Some(samples) = inbound {
            copy_into_frame(&mut self.frame, samples);
            self.frame_present = true;
            self.inbound_this_tick = true;
        } else if let Some(samples) = player {
            copy_into_frame(&mut self.frame, samples);
            self.frame_present = true;
        }
    }

    /// Barge-in on inbound power. Fires a player-end event and activates
    /// a queued recorder when the smoothed RMS crosses the threshold.
    async fn run_bargein(&mut self, inbound: Option<&[i16]>) {
        let Some(samples) = inbound else {
            return;
        };
        let Some(bi) = self.subs.bargein.as_mut() else {
            return;
        };
        if self.subs.player.is_none() {
            return;
        }
        if self.state.in_count.load(Ordering::Relaxed) < 100 {
            return;
        }

        let mut sum_sq: u64 = 0;
        for s in samples {
            let v = *s as i64;
            sum_sq += (v * v) as u64;
        }
        let rms = if samples.is_empty() {
            0
        } else {
            ((sum_sq / samples.len() as u64) as f64).sqrt() as i32
        };
        let smoothed = bi.power_ma.execute(rms.min(i16::MAX as i32) as i16) as i32;
        if smoothed <= bi.power_threshold {
            return;
        }

        self.subs.player = None;
        self.subs.bargein = None;
        self.state.pending_events.push(Event::Play {
            state: PlayState::End,
            reason: Some("interrupted".into()),
        });
        let _ = activate_pending_recorder(&mut self.subs, &mut self.state.pending_events).await;
    }

    /// While `playrecord` is in its play phase (player active AND
    /// recorder queued), accumulate inbound samples into `prebuffer`.
    /// Drops oldest samples when the cap is hit.
    fn accumulate_playrecord_prebuffer(&mut self, inbound: Option<&[i16]>) {
        if self.subs.player.is_none() || self.subs.pending_recorder.is_none() {
            return;
        }
        let Some(samples) = inbound else {
            return;
        };

        if self.subs.prebuffer.len() + samples.len() > PREBUFFER_CAPACITY_SAMPLES {
            let drop_n = self.subs.prebuffer.len() + samples.len() - PREBUFFER_CAPACITY_SAMPLES;
            for _ in 0..drop_n.min(self.subs.prebuffer.len()) {
                self.subs.prebuffer.pop_front();
            }
        }
        for s in samples {
            self.subs.prebuffer.push_back(*s);
        }
    }

    /// Feed active recorders the inbound 8 kHz linear samples for this
    /// tick. The codec bundle's `narrowband_8k` cache was populated
    /// earlier in the tick (frame populate). Called AFTER the mix phase
    /// to match C++ `writerecordings` ordering — the mix output has
    /// already been sent by the time recordings land on disk.
    ///
    /// Run one tick's worth of inbound-side work for this member —
    /// reset-for-tick, pull the next packet, short-circuit on DTMF,
    /// otherwise decode + populate the mix frame + run barge-in + feed
    /// the prebuffer. Returns `Some(digit)` when a DTMF digit was
    /// detected so the caller can fan it out to the other legs.
    ///
    /// Mirrors the Local `tick::run` phase order so the two paths track
    /// each other by eye: housekeeping → pop → DTMF → player → decode →
    /// bargein → prebuffer. The only steps that live on the Local side
    /// but not here are recorder/reader feed and outbound send — those
    /// happen after the mix phase in `mix_tick`.
    async fn process_inbound(&mut self) -> Option<char> {
        self.state.tick_count += 1;
        self.reset_for_tick();

        // Match C++ projectrtpchannel::handletick: advance the outbound
        // RTP media clock by one frame every tick, regardless of whether
        // a packet ends up being sent for this leg. send_leg/send_encoded
        // no longer advance it themselves. See tick::run for the same
        // reasoning.
        self.state.out_ts = self.state.out_ts.wrapping_add(MIX_FRAME_SAMPLES as u32);

        // Build SRTP contexts as soon as the DTLS handshake completes.
        // In Local mode this runs via `tick::run`; in the mixer the
        // Local tick stops firing once the channel joins the mix, so
        // without this call the keying-material oneshot sits unread
        // forever and SRTP packets can't be decrypted.
        super::tick::poll_dtls_handshake(&mut self.state);

        // Drain consecutive RFC-2833 packets first, then take at most one
        // audio packet — same shape as `tick::run` for the local path.
        // Some senders interleave DTMF with audio in the same SSRC, so
        // the wire effectively doubles to ~100 pps during a burst; popping
        // only one packet per 50 Hz tick lets the jitter buffer overflow
        // and silently drop subsequent presses.
        let mut popped: Option<RtpPacket> = None;
        let mut popped_any = false;
        let mut last_dtmf_digit: Option<char> = None;
        loop {
            let Some(pk) = self.pop_inbound() else {
                break;
            };
            popped_any = true;
            if pk.payload_type() == self.state.rfc2833_pt {
                if let Some(d) = self.handle_dtmf_in(&pk).await {
                    last_dtmf_digit = Some(d);
                }
                continue;
            }
            popped = Some(pk);
            break;
        }
        if popped_any {
            self.state.ticks_without_rtp = 0;
        } else if self.state.direction.recv {
            // Match C++ checkidlerecv: freeze the no-RTP counter while
            // recv=false (on hold). Otherwise the counter races past
            // the 20s soft timeout during a hold and the channel is
            // killed with reason="idle-timeout" the moment it's remixed.
            self.state.ticks_without_rtp += 1;
        }

        // If only DTMF was popped (no audio), skip the rest of the audio
        // pipeline for this tick — same early return shape as before, so
        // the player doesn't advance during a DTMF-only tick.
        if popped.is_none() && last_dtmf_digit.is_some() {
            return last_dtmf_digit;
        }

        let player_frame = self.tick_player().await;
        let writer_frame = self.tick_writer();
        let out_frame = writer_frame.as_deref().or(player_frame.as_deref());

        // Feed the wire bytes into the codec bundle. Decoding is lazy —
        // the first consumer (mix encode_from, write_recordings) that
        // calls `require_narrowband_8k` triggers it; subsequent callers
        // share the cached result.
        if let Some(in_pk) = popped.as_ref() {
            self.state
                .codecx
                .feed_wire(in_pk.payload_type(), in_pk.payload());
        }
        let inbound: Option<Vec<i16>> = if popped.is_some() {
            self.state
                .codecx
                .require_narrowband_8k()
                .map(|s| s.to_vec())
        } else {
            None
        };

        // If this channel has a player (or writer) emitting audio but no
        // inbound from its peer this tick, feed that audio into codecx
        // as narrowband — otherwise `send_leg`'s `encode_from` would
        // find an empty bundle and skip the outbound, blackholing the
        // player on a mixed channel (the "blind xfer" transcode test is
        // the canonical case). Inbound wins when both are present, same
        // as `populate_mix_frame` — the peer's audio is what should be
        // mixed, not our own playback.
        if inbound.is_none() {
            if let Some(samples) = out_frame {
                self.state.codecx.feed_linear_8k(samples);
            }
        }

        self.populate_mix_frame(inbound.as_deref(), out_frame);
        self.run_bargein(inbound.as_deref()).await;
        self.accumulate_playrecord_prebuffer(inbound.as_deref());

        // Surface any digit detected during the early DTMF drain so the
        // orchestrator can fan it out to the other legs. Without this the
        // event still fires locally (handle_dtmf_in pushed it onto
        // pending_events) but the peer relay queues never see it — so on a
        // bridged call where a sender interleaves DTMF with audio (e.g.
        // 3CX, sinora.pcap), the far leg gets no RFC-2833 packets.
        last_dtmf_digit
    }

    /// Sibling of `tick_player` on the mixer side — same role (outbound
    /// source) but fed from a JS `Writable` rather than a WAV file.
    /// Tears the writer down and emits `play/end` once the JS side has
    /// ended and we've drained the last partial frame.
    fn tick_writer(&mut self) -> Option<Vec<i16>> {
        let frame = {
            let w = self.subs.writer.as_mut()?;
            w.next_frame_8k()
        };
        let drained = self
            .subs
            .writer
            .as_ref()
            .is_some_and(|w| w.is_drained_and_ended());
        if drained {
            self.subs.writer = None;
            self.state.pending_events.push(Event::Play {
                state: PlayState::End,
                reason: Some("completed".into()),
            });
        }
        frame
    }

    /// `peer_samples` (when `Some`) is the mix peer's inbound 8 kHz
    /// linear. Stereo recorders on this channel use it as the right
    /// channel, giving a true stereo call recording (L=this leg,
    /// R=far leg) — matches C++ mix recording semantics. When `None`
    /// (Local mode, N≥3, or peer had no inbound this tick) stereo
    /// falls back to duplicate-mono.
    ///
    /// `peer_had_inbound` is true when the mix peer received RTP this tick.
    /// A leg whose SIP peer is silent must still record the far party's audio
    /// (mono = saturated sum, stereo = R channel) — matching C++
    /// `writerecordings`, which wrote both legs of a mix regardless of which
    /// side sent RTP this tick. Bailing on `!inbound_this_tick` alone dropped
    /// the entire recording for a leg whose peer is the only one talking — e.g.
    /// a picked-up parked call, where the picker sends no RTP but the far end
    /// does (SIP-207).
    async fn write_recordings(
        &mut self,
        peer_samples: Option<&[i16]>,
        peer_wideband: Option<&[i16]>,
        peer_had_inbound: bool,
    ) {
        if !self.inbound_this_tick && !peer_had_inbound {
            return;
        }
        // Self leg: real inbound this tick, else a silence frame so the mix
        // peer's audio still lands on disk with a coherent duration (never
        // reuse the stale narrowband cache from an earlier tick).
        let samples: Vec<i16> = if self.inbound_this_tick {
            self.state
                .codecx
                .require_narrowband_8k()
                .map(|s| s.to_vec())
                .unwrap_or_else(|| vec![0i16; MIX_FRAME_SAMPLES])
        } else {
            vec![0i16; MIX_FRAME_SAMPLES]
        };
        let self_wb = if self.state.codecx.is_wideband() {
            if self.inbound_this_tick {
                self.state
                    .codecx
                    .require_wideband_16k()
                    .map(|s| s.to_vec())
                    .or_else(|| Some(vec![0i16; MIX_FRAME_SAMPLES * 2]))
            } else {
                Some(vec![0i16; MIX_FRAME_SAMPLES * 2])
            }
        } else {
            None
        };
        let ch_count = self.state.in_count.load(Ordering::Relaxed);

        // Recorders capture at the channel's native rate: wideband self + peer
        // when the codec is wideband (recorder WAV rate is stamped to match),
        // else 8 kHz narrowband. Power runs on whichever self leg is used
        // (RMS is amplitude-normalised, so thresholds hold at either rate).
        let (rec_self, rec_peer): (&[i16], Option<&[i16]>) = match self_wb.as_deref() {
            Some(wb) => (wb, peer_wideband),
            None => (&samples, peer_samples),
        };
        feed_recorders(
            &mut self.subs.recorders,
            rec_self,
            rec_peer,
            ch_count,
            &mut self.state.pending_events,
        )
        .await;

        // AudioReaders share the recorder's L/R convention (L=self inbound,
        // R=peer inbound — in mix mode that's the outbound side). Readers
        // manage their own rate: the in side is fed 8 kHz (16k readers pull
        // wideband from codecx), and a 16k reader's out side gets the peer's
        // wideband via feed_with.
        for reader in self.subs.readers.iter_mut() {
            reader.feed_with(
                &mut self.state.codecx,
                Some(&samples),
                peer_samples,
                peer_wideband,
            );
        }
        self.subs.readers.retain(|r| !r.is_closed());
    }

    /// Emit any queued RFC-2833 DTMF (own + relayed-from-peer) to this
    /// channel's own remote. Fires on every mix size.
    ///
    /// Timestamp note: the mixer's audio send-leg has already advanced
    /// `state.out_ts` for this tick by the time we get here. We pass the
    /// current `out_ts` to the sender so it can *latch* that value at the
    /// start of each burst; within a burst the latched value is reused
    /// for all 14 packets, even though audio continues to advance
    /// `out_ts` on every intervening tick. RFC 2833 requires constant
    /// TS per burst — strict receivers otherwise see 14 ghost events.
    async fn send_dtmf_outbound(&mut self) {
        if !self.state.direction.send {
            return;
        }
        let Some(remote) = self.state.get_remote_addr() else {
            return;
        };
        let pt = self.state.rfc2833_pt;
        if let Some(pkt) = self.subs.dtmf_send.next_event(self.state.out_ts) {
            send_dtmf_to_remote(&mut self.state, remote, pt, &pkt).await;
        }
        if let Some(pkt) = self.subs.dtmf_relay.next_event(self.state.out_ts) {
            send_dtmf_to_remote(&mut self.state, remote, pt, &pkt).await;
        }
    }

    /// Drain `state.pending_events` through the channel's `EventSink`.
    /// Events are batched within the tick so downstream sees them in
    /// tick-produced order.
    fn drain_pending_events(&mut self) {
        for ev in self.state.pending_events.drain(..) {
            self.events.post(ev);
        }
    }

    /// Multi-tier idle check matching C++ `checkidlerecv`.
    fn is_idle(&self) -> bool {
        use super::tick::{HARD_TIMEOUT_NO_RECV, HARD_TIMEOUT_NO_REMOTE, IDLE_TICK_LIMIT};
        if self.state.direction.recv {
            if self.state.remote_confirmed {
                self.state.ticks_without_rtp >= IDLE_TICK_LIMIT
            } else {
                self.state.tick_count >= HARD_TIMEOUT_NO_REMOTE
            }
        } else {
            self.state.tick_count >= HARD_TIMEOUT_NO_RECV
        }
    }
}

// ---- Mix-group orchestrator ----
//
// The tick runs in this order — deliberately mirroring C++:
//
//   1. per-member inbound processing (decode, frame populate, bargein)
//   2. DTMF fan-out to peer relay queues
//   3. outbound mix (mix2 or mix_all)
//   4. write recordings               ← AFTER mix, matches C++
//   5. send queued DTMF outbound
//   6. drain events to sinks
//   7. idle check + close
//
// Putting recordings after the mix means the bytes on the wire this tick
// are already sent by the time we touch disk, and the frame cache is
// still valid (the mix encode path doesn't clear the inbound
// narrowband_8k cache).

/// One mixer tick — 20 ms worth of per-member processing followed by
/// the cross-member mix and post-mix housekeeping. Intentionally a thin
/// orchestrator so the phase order reads like a summary of the C++
/// `mux::tick` flow: configure → inbound → DTMF fanout → mix →
/// recordings/DTMF-out/events → idle sweep.
async fn mix_tick(members: &mut HashMap<ChannelId, Box<Member>>) {
    let n_alive = members.len();
    configure_peer_ilbc_pts(members, n_alive);

    let dtmf_broadcast = run_inbound_phase(members).await;
    broadcast_dtmf_to_peer_relays(members, &dtmf_broadcast);

    // mix2 is direct pass-through; mix_all does summed-minus-own. Both
    // use the destination's codec bundle for encoding.
    if n_alive == 2 {
        mix2_outbound(members).await;
    } else if n_alive >= 3 {
        mix_all_outbound(members).await;
    }

    run_post_mix_phase(members, n_alive).await;
    close_idle_members(members);
}

/// Per-member inbound work — delegates to `Member::process_inbound` for
/// each channel and collects any DTMF digits so the caller can fan them
/// out to the other legs' outbound DTMF queues.
async fn run_inbound_phase(
    members: &mut HashMap<ChannelId, Box<Member>>,
) -> Vec<(ChannelId, char)> {
    let mut dtmf_broadcast = Vec::new();
    for m in members.values_mut() {
        if let Some(digit) = m.process_inbound().await {
            dtmf_broadcast.push((m.state.id, digit));
        }
    }
    dtmf_broadcast
}

/// Post-mix per-member housekeeping. Order matches C++:
/// `writerecordings` → `senddtmf` → `endticktimer` (events drain here).
/// For N=2, stereo recorders need each member's peer samples — computed
/// once up-front so every member can read its sibling's narrowband
/// without reborrowing.
async fn run_post_mix_phase(members: &mut HashMap<ChannelId, Box<Member>>, n_alive: usize) {
    let peer_samples_by_id = compute_peer_samples_by_id(members, n_alive);
    let peer_wideband_by_id = compute_peer_wideband_by_id(members, n_alive);

    // Ids that received RTP this tick — so a leg whose mix peer is the only
    // one talking still records the far party's audio (see write_recordings).
    let inbound_ids: Vec<ChannelId> = members
        .iter()
        .filter(|(_, m)| m.inbound_this_tick)
        .map(|(&id, _)| id)
        .collect();

    // Clone the id list so we can look up each member's peer samples
    // from the sibling map while holding a `&mut` to the member.
    let ids: Vec<ChannelId> = members.keys().copied().collect();
    for id in ids {
        let peer_samples: Option<Vec<i16>> = if n_alive == 2 {
            // Always Some in N=2 — silence fallback when the peer had
            // no inbound this tick; never None (which would trigger
            // duplicate-mono in the stereo recorder).
            peer_samples_by_id
                .iter()
                .find_map(|(&pid, s)| if pid != id { Some(s.clone()) } else { None })
                .or_else(|| Some(vec![0i16; MIX_FRAME_SAMPLES]))
        } else {
            None
        };
        // 16k wideband counterpart for the reader tap's out side (320 samples).
        let peer_wideband: Option<Vec<i16>> = if n_alive == 2 {
            peer_wideband_by_id
                .iter()
                .find_map(|(&pid, s)| if pid != id { Some(s.clone()) } else { None })
                .or_else(|| Some(vec![0i16; MIX_FRAME_SAMPLES * 2]))
        } else {
            None
        };
        // In N=2 the peer is any other member that had inbound this tick.
        // Scoped to N=2: N≥3 recording semantics (self-only, no peer mix in
        // the recorder) are unchanged, so a silent N≥3 leg still skips.
        let peer_had_inbound = n_alive == 2 && inbound_ids.iter().any(|&pid| pid != id);
        let Some(m) = members.get_mut(&id) else {
            continue;
        };
        m.write_recordings(
            peer_samples.as_deref(),
            peer_wideband.as_deref(),
            peer_had_inbound,
        )
        .await;
        m.send_dtmf_outbound().await;
        m.drain_pending_events();
        // Periodic RTCP — mirror of the Local `tick::run` call. Runs once per
        // member per tick, after this leg's outbound audio has been sent.
        super::rtcp_tx::maybe_send_rtcp(&mut m.state).await;
    }
}

/// Build the per-member "peer samples" map consumed by the N=2 stereo
/// recorder. Empty map for N≠2. Members with no inbound this tick get
/// silence so the other leg's stereo recorder never falls back to
/// duplicate-mono mid-call (which would mirror their own audio onto
/// the peer channel of the recording).
fn compute_peer_samples_by_id(
    members: &mut HashMap<ChannelId, Box<Member>>,
    n_alive: usize,
) -> HashMap<ChannelId, Vec<i16>> {
    if n_alive != 2 {
        return HashMap::new();
    }
    members
        .iter_mut()
        .map(|(&id, m)| {
            let samples = if m.inbound_this_tick {
                m.state
                    .codecx
                    .require_narrowband_8k()
                    .map(|s| s.to_vec())
                    .unwrap_or_else(|| vec![0i16; MIX_FRAME_SAMPLES])
            } else {
                vec![0i16; MIX_FRAME_SAMPLES]
            };
            (id, samples)
        })
        .collect()
}

/// Build the per-member "peer wideband" (16 kHz) map for the N=2 reader tap —
/// the far party's true wideband (decoded from G.722, or upsampled from
/// narrowband) so an `out`/`both` reader at 16 kHz isn't fed a downsampled
/// copy. Mirrors `compute_peer_samples_by_id` but at 16 kHz (320 samples /
/// 20 ms). Empty for N≠2; only the reader uses this (the recorder stays 8 kHz).
fn compute_peer_wideband_by_id(
    members: &mut HashMap<ChannelId, Box<Member>>,
    n_alive: usize,
) -> HashMap<ChannelId, Vec<i16>> {
    if n_alive != 2 {
        return HashMap::new();
    }
    members
        .iter_mut()
        .map(|(&id, m)| {
            let samples = if m.inbound_this_tick {
                m.state
                    .codecx
                    .require_wideband_16k()
                    .map(|s| s.to_vec())
                    .unwrap_or_else(|| vec![0i16; MIX_FRAME_SAMPLES * 2])
            } else {
                vec![0i16; MIX_FRAME_SAMPLES * 2]
            };
            (id, samples)
        })
        .collect()
}

/// For N=2, tell each member's codec bundle the peer's iLBC wire PT
/// (when dynamic, i.e. ≥96) so the bridge can decode/encode at the
/// right PT on both sides of an asymmetric-dynamic pair.
fn configure_peer_ilbc_pts(members: &mut HashMap<ChannelId, Box<Member>>, n_alive: usize) {
    if n_alive != 2 {
        return;
    }
    let pts: Vec<(ChannelId, u8)> = members
        .iter()
        .map(|(&id, m)| (id, m.state.remote_pt))
        .collect();
    for (&id, m) in members.iter_mut() {
        if let Some(&(_, peer_pt)) = pts.iter().find(|(pid, _)| *pid != id) {
            if peer_pt >= 96 {
                m.state.codecx.set_peer_ilbc_pt(peer_pt);
            }
        }
    }
}

/// Push each detected DTMF digit into every PEER's relay queue (not the
/// origin's).
fn broadcast_dtmf_to_peer_relays(
    members: &mut HashMap<ChannelId, Box<Member>>,
    digits: &[(ChannelId, char)],
) {
    for (origin, digit) in digits {
        let digit_str = digit.to_string();
        for (&id, m) in members.iter_mut() {
            if id == *origin {
                continue;
            }
            m.subs.dtmf_relay.enqueue(&digit_str);
        }
    }
}

/// Ask each idle member's actor to close it, with reason `idle`.
///
/// The actor takes the member back out of the mix and closes it the way it
/// closes any channel: recorders finished with `finished.channelclosed` (so
/// the control server learns the recording exists), player ended, receive
/// loop cancelled, relay left, RTCP BYE sent, channel unregistered, then the
/// `close` event with its stats. The mixer used to drop an idle member itself
/// with only the `close` event, which lost all of that (RTP-37).
fn close_idle_members(members: &mut HashMap<ChannelId, Box<Member>>) {
    let mut gone = Vec::new();
    for (&id, m) in members.iter_mut() {
        if m.close_requested || !m.is_idle() {
            continue;
        }
        match m.owner.try_send(Command::Close {
            reason: "idle".into(),
        }) {
            Ok(()) => m.close_requested = true,
            // The actor's queue is full: ask again on the next tick.
            Err(mpsc::error::TrySendError::Full(_)) => {}
            // The actor has already closed, and posted its own close event.
            // Nothing will come to remove this member, so stop mixing it.
            Err(mpsc::error::TrySendError::Closed(_)) => gone.push(id),
        }
    }
    for id in gone {
        members.remove(&id);
    }
}

// ---- helpers ----

fn copy_into_frame(dst: &mut [i16], src: &[i16]) {
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
    for s in &mut dst[n..] {
        *s = 0;
    }
}

/// Feed every active recorder on this channel one tick's worth of audio.
///
/// For stereo recorders (`num_channels == 2`) the left channel is the
/// channel's own inbound (`samples`) and the right channel is the mix
/// peer's inbound (`peer_samples`, when present). Matches C++ call-
/// recording semantics where a mixed 2-leg call is written as a true
/// stereo file — left = this leg, right = far leg — so playback lets
/// you hear each party on a separate ear.
///
/// When `peer_samples` is `None` (Local mode, prebuffer flush, N≥3 mix
/// with no canonical peer), the right channel falls back to the same
/// samples as the left — a functional but less informative stereo.
///
/// If `peer_samples` is shorter than `samples`, missing positions are
/// zero-filled rather than truncating the left channel.
async fn feed_recorders(
    recorders: &mut Vec<Recorder>,
    samples: &[i16],
    peer_samples: Option<&[i16]>,
    channel_in_count: u64,
    pending_events: &mut Vec<Event>,
) {
    // Silence stand-in for a direction=out recorder on a tick where the
    // peer produced nothing — keeps the file's timeline coherent.
    let peer_silence: Vec<i16>;
    let peer_or_silence: &[i16] = match peer_samples {
        Some(p) => p,
        None => {
            peer_silence = vec![0i16; samples.len()];
            &peer_silence
        }
    };

    let mut i = 0;
    while i < recorders.len() {
        let rec = &mut recorders[i];
        let prev_state = rec.state();
        // In a mix, "in" is this leg's own inbound and "out" is what this
        // leg is sent — the mix peer's inbound.
        let single: Option<&[i16]> = match rec.direction() {
            RecordDirection::In => Some(samples),
            RecordDirection::Out => Some(peer_or_silence),
            RecordDirection::Both => None,
        };
        let frame: Vec<i16> = if rec.num_channels() == 2 {
            let mut inter = Vec::with_capacity(samples.len() * 2);
            match single {
                // Single-leg stereo — duplicate across L/R, same convention
                // as the mono-direction audio reader.
                Some(side) => {
                    for &s in side {
                        inter.push(s);
                        inter.push(s);
                    }
                }
                None => match peer_samples {
                    Some(peer) => {
                        for (idx, &s) in samples.iter().enumerate() {
                            inter.push(s);
                            inter.push(peer.get(idx).copied().unwrap_or(0));
                        }
                    }
                    None => {
                        // No peer available — duplicate-mono fallback.
                        for &s in samples {
                            inter.push(s);
                            inter.push(s);
                        }
                    }
                },
            }
            inter
        } else {
            match single {
                Some(side) => side.to_vec(),
                // Mono both: saturated sum of self leg + peer leg, matching
                // C++ `soundfilewriter::write` where mono advances buf by 1
                // in both loops so the second leg is `*buf += outval`.
                None => match peer_samples {
                    Some(peer) => samples
                        .iter()
                        .enumerate()
                        .map(|(idx, &s)| {
                            let a = s as i32;
                            let b = peer.get(idx).copied().unwrap_or(0) as i32;
                            (a + b).clamp(i16::MIN as i32, i16::MAX as i32) as i16
                        })
                        .collect(),
                    None => samples.to_vec(),
                },
            }
        };
        // Power calc on the narrowband slice of the leg(s) recorded — self
        // inbound for "in"/"both" (matches C++ `codecx::power()`), the peer
        // leg for "out" so a gated out-only recording can still trigger.
        let power_s: &[i16] = match rec.direction() {
            RecordDirection::Out => peer_or_silence,
            _ => samples,
        };
        let _ = rec
            .write_frame(&frame, power_s, Some(channel_in_count))
            .await;
        let new_state = rec.state();
        let file_str = rec.file().to_string_lossy().into_owned();
        if prev_state == RecorderState::Pending && new_state == RecorderState::Active {
            pending_events.push(Event::Record {
                state: RecordState::Recording,
                reason: Some("abovepower".into()),
                file: Some(file_str.clone()),
                filesize: None,
            });
        }
        if rec.is_finished() {
            let reason = rec.finish_reason().cloned();
            let reason_str = match reason {
                Some(FinishReason::Completed) => "completed",
                Some(FinishReason::MaxDurationReached) => "timeout",
                Some(FinishReason::BelowPowerThreshold) => "belowpower",
                Some(FinishReason::ChannelClosed) => "channelclosed",
                Some(FinishReason::Requested) => "requested",
                None => "completed",
            };
            let size = rec.file_size();
            pending_events.push(Event::Record {
                state: RecordState::Finished,
                reason: Some(reason_str.into()),
                file: Some(file_str),
                filesize: Some(size),
            });
            recorders.remove(i);
            continue;
        }
        i += 1;
    }
}

async fn send_rtp(state: &mut ChannelState, pkt: &RtpPacket, remote: SocketAddr) {
    // Never emit plaintext on a channel that negotiated DTLS but has no keys
    // yet — a failed/in-progress handshake must not downgrade to cleartext.
    if state.secure_not_ready() {
        return;
    }
    // Payload octets (excludes the RTP header) — the RTCP SR octet count.
    let octets = pkt.payload_len() as u64;
    if let Some(ref mut ctx) = state.srtp_encrypt {
        if let Ok(encrypted) = ctx.encrypt_rtp(pkt.as_slice()) {
            if state.rtp_sock.send_to(&encrypted, remote).await.is_ok() {
                state.out_count += 1;
                state.out_octets += octets;
            }
        }
    } else if state.rtp_sock.send_to(pkt.as_slice(), remote).await.is_ok() {
        state.out_count += 1;
        state.out_octets += octets;
    }
}

async fn send_encoded(state: &mut ChannelState, remote: SocketAddr, payload: &[u8]) {
    let mut pkt = RtpPacket::new();
    pkt.init(state.ssrc);
    pkt.set_payload_type(state.remote_pt);
    pkt.set_sequence_number(state.out_sn);
    pkt.set_timestamp(state.out_ts);
    pkt.set_payload(payload);
    state.out_sn = state.out_sn.wrapping_add(1);
    // out_ts is advanced once per tick in process_inbound (mirrors
    // C++ incrtsout). Don't double-advance here.
    send_rtp(state, &pkt, remote).await;
}

async fn send_dtmf_to_remote(
    state: &mut ChannelState,
    remote: SocketAddr,
    pt: u8,
    pkt: &super::dtmf::NextDtmfPacket,
) {
    let mut out = RtpPacket::new();
    out.init(state.ssrc);
    out.set_payload_type(pt);
    out.set_sequence_number(state.out_sn);
    // Latched burst TS from the sender — crucially NOT state.out_ts,
    // which has drifted forward on every audio send this burst.
    out.set_timestamp(pkt.timestamp);
    out.set_marker(pkt.marker);
    out.set_payload(&pkt.payload);
    state.out_sn = state.out_sn.wrapping_add(1);
    send_rtp(state, &out, remote).await;
}

// ---- command forwarding ----

async fn apply_forwarded(m: &mut Member, cmd: Command) {
    match cmd {
        Command::Direction(d) => {
            m.state.direction = d;
        }
        Command::Echo { enabled } => {
            m.state.echo = enabled;
        }
        Command::Dtmf { digits } => {
            m.subs.dtmf_send.enqueue(&digits);
        }
        Command::Remote { cfg, ack } => {
            m.state.set_remote_addr(cfg.addr);
            m.state.remote_pt = cfg.payload_type;
            m.state.codecx.set_negotiated_pt(cfg.payload_type);
            if let Some(pt) = cfg.rfc2833_payload_type {
                m.state.rfc2833_pt = pt;
            }
            if let Some(pt) = cfg.ilbc_payload_type {
                m.state.codecx.set_local_ilbc_pt(pt);
            }
            if let Some(pwd) = &cfg.icepwd {
                m.state.remote_icepwd = pwd.clone();
            }
            m.state.remote = Some(cfg);
            m.state.remote_confirmed = true;
            let _ = ack.send(());
        }
        Command::Play { cfg, ack } => {
            if m.subs.player.is_some() {
                m.subs.player = None;
                m.subs.bargein = None;
                m.events.post(Event::Play {
                    state: PlayState::End,
                    reason: Some("replaced".into()),
                });
            }
            // Bare `play` supersedes any pending playrecord recorder. No
            // Recording event was emitted yet, so no matching Finished is owed.
            m.subs.pending_recorder = None;
            m.subs.prebuffer.clear();
            m.subs.player = Some(Player::new(cfg));
            m.events.post(Event::Play {
                state: PlayState::Start,
                reason: Some("new".into()),
            });
            let _ = ack.send(());
        }
        Command::Record { cfg, ack } => {
            // Record at the channel's native rate (16k for G.722, else 8k).
            let mut cfg = cfg;
            cfg.sample_rate = m.state.codecx.native_samplerate();
            m.subs.pending_recorder = None;
            m.subs.prebuffer.clear();
            let file_str = cfg.file.to_string_lossy().into_owned();
            let is_gated = cfg.start_above_power.is_some();
            // If an existing recorder at the same path is paused, resume it
            // instead of replacing it. This preserves the recording file so
            // both segments end up in one WAV.
            if let Some(rec) = m
                .subs
                .recorders
                .iter_mut()
                .find(|r| r.file() == cfg.file && r.state() == RecorderState::Paused)
            {
                rec.resume();
                m.events.post(Event::Record {
                    state: RecordState::Recording,
                    reason: None,
                    file: Some(file_str),
                    filesize: None,
                });
            } else {
                match Recorder::open(cfg.clone()).await {
                    Ok(rec) => {
                        if let Some(idx) =
                            m.subs.recorders.iter().position(|r| r.file() == rec.file())
                        {
                            let mut old = m.subs.recorders.remove(idx);
                            let size = old.file_size();
                            old.close(FinishReason::ChannelClosed);
                            m.events.post(Event::Record {
                                state: RecordState::Finished,
                                reason: Some("channelclosed".into()),
                                file: Some(file_str.clone()),
                                filesize: Some(size),
                            });
                        }
                        m.subs.recorders.push(rec);
                        if !is_gated {
                            m.events.post(Event::Record {
                                state: RecordState::Recording,
                                reason: None,
                                file: Some(file_str),
                                filesize: None,
                            });
                        }
                    }
                    Err(e) => {
                        m.events.post(Event::Record {
                            state: RecordState::Finished,
                            reason: Some(format!("open-failed: {e}")),
                            file: Some(file_str),
                            filesize: None,
                        });
                    }
                }
            }
            let _ = ack.send(());
        }
        Command::CreateReadStream { id, cfg, sender } => {
            m.subs
                .readers
                .push(super::audio_reader::AudioReader::new(id, cfg, sender));
        }
        Command::DestroyReadStream { id } => {
            m.subs.readers.retain(|r| r.id() != id);
        }
        Command::CreateWriteStream { id, cfg, receiver } => {
            // Same supersession semantics as `Command::Play` in mix mode
            // — active player yields to the writer.
            if m.subs.player.is_some() {
                m.subs.player = None;
                m.subs.bargein = None;
                m.events.post(Event::Play {
                    state: PlayState::End,
                    reason: Some("replaced".into()),
                });
            }
            m.subs.pending_recorder = None;
            m.subs.prebuffer.clear();
            m.subs.writer = Some(super::audio_writer::AudioWriter::new(id, cfg, receiver));
        }
        Command::DestroyWriteStream { id } => {
            if let Some(w) = m.subs.writer.as_ref() {
                if w.id() == id {
                    m.subs.writer = None;
                }
            }
        }
        Command::RecordFinish { file } => {
            if let Some(idx) = m.subs.recorders.iter().position(|r| r.file() == file) {
                let mut rec = m.subs.recorders.remove(idx);
                let file_str = rec.file().to_string_lossy().into_owned();
                let size = rec.file_size();
                rec.close(FinishReason::Requested);
                m.events.post(Event::Record {
                    state: RecordState::Finished,
                    reason: Some("requested".into()),
                    file: Some(file_str),
                    filesize: Some(size),
                });
            }
        }
        Command::RecordSetPaused { file, paused } => {
            if let Some(rec) = m.subs.recorders.iter_mut().find(|r| r.file() == file) {
                if paused {
                    rec.pause();
                } else {
                    rec.resume();
                }
            }
        }
        Command::PlayRecord { cfg, ack } => {
            if m.subs.player.is_some() {
                m.subs.player = None;
                m.subs.bargein = None;
                m.events.post(Event::Play {
                    state: PlayState::End,
                    reason: Some("replaced".into()),
                });
            }
            // Supersede any previously-queued pending recorder — matches the
            // local-mode handler. No Record event is owed since no file was
            // ever opened.
            m.subs.pending_recorder = None;
            m.subs.prebuffer.clear();

            m.subs.player = Some(Player::new(cfg.player));
            m.events.post(Event::Play {
                state: PlayState::Start,
                reason: Some("new".into()),
            });
            // Concurrent mode disables energy barge-in (see local-mode handler).
            if cfg.interrupt && !cfg.concurrent {
                if let Some(threshold) = cfg.bargein_power {
                    let mut ma = crate::firfilter::MaFilter::new();
                    if let Some(n) = cfg.bargein_packets {
                        ma.reset(n as usize);
                    }
                    m.subs.bargein = Some(super::actor::BargeInState {
                        power_threshold: threshold,
                        power_ma: ma,
                    });
                }
            }
            // Queue the recorder — opened on play-end or barge-in via
            // `activate_pending_recorder`. Parity with local-mode handler.
            // Record at the channel's native rate (16k for G.722, else 8k).
            let mut recorder_cfg = cfg.recorder;
            recorder_cfg.sample_rate = m.state.codecx.native_samplerate();
            let file_str = recorder_cfg.file.to_string_lossy().into_owned();
            m.subs.pending_recorder = Some(super::actor::PendingRecorder {
                cfg: recorder_cfg,
                file_str,
            });
            // Concurrent: open the recorder now so it runs alongside the player
            // (parity with the local-mode handler).
            if cfg.concurrent {
                let mut evs = Vec::new();
                let _ = activate_pending_recorder(&mut m.subs, &mut evs).await;
                for ev in evs {
                    m.events.post(ev);
                }
            }
            let _ = ack.send(());
        }
        Command::StopPlay => {
            if m.subs.player.is_some() {
                m.subs.player = None;
                m.subs.bargein = None;
                m.events.post(Event::Play {
                    state: PlayState::End,
                    reason: Some("stopped".into()),
                });
                let mut evs = Vec::new();
                let _ = activate_pending_recorder(&mut m.subs, &mut evs).await;
                for ev in evs {
                    m.events.post(ev);
                }
            }
        }
        Command::PausePlay { pause } => {
            // Freeze/unfreeze the player in place — mirrors the Local-mode
            // handler: recorders untouched, no play/end emitted.
            if let Some(p) = m.subs.player.as_mut() {
                if p.set_paused(pause) {
                    m.events.post(Event::Play {
                        state: if pause {
                            PlayState::Paused
                        } else {
                            PlayState::Resumed
                        },
                        reason: None,
                    });
                }
            }
        }
        Command::EnterMix { .. } | Command::LeaveMix { .. } | Command::Close { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::commands::Direction;
    use super::super::tick::IDLE_TICK_LIMIT;
    use super::*;
    use tokio::net::UdpSocket;

    struct NullSink;
    impl EventSink for NullSink {
        fn post(&self, _ev: Event) {}
    }

    async fn member(id: ChannelId, owner: mpsc::Sender<Command>, idle: bool) -> Box<Member> {
        let rtp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rtp_addr = rtp_sock.local_addr().unwrap();
        let rtcp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut state = ChannelState::new(id, rtp_addr, rtp_sock, rtcp_sock, 1);
        state.direction = Direction {
            send: true,
            recv: true,
        };
        state.remote_confirmed = true;
        if idle {
            state.ticks_without_rtp = IDLE_TICK_LIMIT;
        }
        Box::new(Member::new(
            Box::new(state),
            Subsystems::default(),
            Arc::new(NullSink),
            owner,
        ))
    }

    /// The mixer doesn't drop an idle member itself: it asks the member's
    /// actor, once, to close it, and keeps mixing it until the actor takes
    /// it out and closes it the way it closes any channel (RTP-37).
    #[tokio::test]
    async fn idle_member_asks_its_actor_to_close_once() {
        let (idletx, mut idlerx) = mpsc::channel(4);
        let (livetx, mut liverx) = mpsc::channel(4);
        let mut members: HashMap<ChannelId, Box<Member>> = HashMap::new();
        members.insert(1, member(1, idletx, true).await);
        members.insert(2, member(2, livetx, false).await);

        close_idle_members(&mut members);
        close_idle_members(&mut members);

        match idlerx.try_recv() {
            Ok(Command::Close { reason }) => assert_eq!(reason, "idle"),
            _ => panic!("the idle member's actor was not asked to close"),
        }
        assert!(idlerx.try_recv().is_err(), "asked to close more than once");
        assert!(
            liverx.try_recv().is_err(),
            "a live member was asked to close"
        );
        assert!(
            members.contains_key(&1),
            "the mixer dropped the idle member"
        );
        assert!(members.contains_key(&2));
    }

    /// A full actor queue is asked again on the next tick. A closed one
    /// (the actor already gone) stops the member being mixed.
    #[tokio::test]
    async fn idle_member_retries_a_full_queue_and_leaves_a_closed_one() {
        let (fulltx, mut fullrx) = mpsc::channel(1);
        fulltx
            .try_send(Command::Close {
                reason: "filler".into(),
            })
            .unwrap();
        let (closedtx, closedrx) = mpsc::channel(1);
        drop(closedrx);
        let mut members: HashMap<ChannelId, Box<Member>> = HashMap::new();
        members.insert(1, member(1, fulltx, true).await);
        members.insert(2, member(2, closedtx, true).await);

        close_idle_members(&mut members);
        assert!(
            !members[&1].close_requested,
            "a full queue counted as asked"
        );
        assert!(
            !members.contains_key(&2),
            "a closed actor's member still mixed"
        );

        let _ = fullrx.try_recv();
        close_idle_members(&mut members);
        match fullrx.try_recv() {
            Ok(Command::Close { reason }) => assert_eq!(reason, "idle"),
            _ => panic!("a full queue was not asked again"),
        }
        assert!(members[&1].close_requested);
    }
}
