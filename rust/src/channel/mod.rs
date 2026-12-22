// Channel — per-channel actor + mixer group actor.
//
// See /home/nick/.claude/plans/lively-whistling-honey.md and the design note
// in the task-7 conversation for the overall shape.
//
// Port-order within Task #7:
//   1. rtp            — packet data type (done)
//   2. jitter         — reorder buffer
//   3. state          — ChannelState struct
//   4. commands       — Command enum + Handle
//   5. dtls_session   — DTLS handshake + SRTP keying (webrtc-dtls/-srtp)
//   6. tick           — the per-tick pipeline
//   8. player / recorder / dtmf — media subsystems
//   9. actor          — the tokio task
//  10. mixer          — mix group actor
//  11. #[napi] facade — openchannel()

pub mod actor;
pub mod audio_reader;
pub mod audio_writer;
pub mod commands;
pub mod dtls_session;
pub mod dtmf;
pub mod facade;
pub mod jitter;
pub mod mixer;
pub mod player;
pub mod recorder;
pub mod recv_loop;
pub mod relay;
pub mod relay_limits;
pub mod rtcp;
pub mod rtcp_loop;
pub mod rtcp_stats;
pub mod rtcp_tx;
pub mod rtp;
pub mod source;
pub mod state;
pub mod tick;
pub mod video_dims;
