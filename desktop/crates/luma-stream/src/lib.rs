//! Streaming engine for the Luma Arcade native clients.
//!
//! It speaks exactly the protocol the browser client speaks (see
//! PROTOCOL.md at the repository root): the same sign-in cookie, the same
//! control WebSocket through Luma's `/stream` proxy, WebRTC with H.264 or H.265 video
//! and Opus audio, and input over the same data channels in the same binary
//! formats. Every Luma rule (turns, seats, co-op, play time, AFK) applies
//! unchanged because the server can't tell it from a browser.

pub mod audio;
#[cfg(windows)]
mod d3d;
pub mod decoder;
#[cfg(windows)]
pub mod dxva;
pub mod h264;
pub mod hevc;
pub mod http;
pub mod ice;
pub mod input;
pub mod keymap;
#[cfg(windows)]
pub mod mf;
pub mod protocol;
pub mod session;
pub mod signaling;
pub mod stats;
#[cfg(target_os = "macos")]
pub mod vt;

pub use session::{DecodedFrame, FrameSink, InputSender, NullSink, Session, SessionEvent, StreamOptions};

/// Log filter directives that hide webrtc-rs warnings which are normal for
/// this connection (simultaneous SCTP open, DTLS server name, early ICE
/// pings). Append to an env_logger filter.
pub const QUIET_LOGS: &str =
    "rtc_sctp::endpoint=error,rtc_dtls::config=error,rtc_ice::agent=error,webrtc::peer_connection::transport::turn_relayer=off";
