//! Messages on the control WebSocket (`/stream/api/host/stream`) and on the
//! GENERAL / STATS data channels. See PROTOCOL.md, sections 2 and 5.
//!
//! All enums are serde's default "externally tagged" form, which is what the
//! server uses: `{"Variant": payload}`, or a bare `"Variant"` string for a
//! unit variant.

use serde::{Deserialize, Serialize};

/// Client -> server on the control WebSocket (`StreamClientMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMessage {
    Init {
        host_id: u32,
        app_id: u32,
        video_frame_queue_size: u32,
        audio_sample_queue_size: u32,
    },
    WebRtc(SignalingMessage),
    SetTransport(TransportType),
    StartStream { settings: StreamSettings },
}

/// Server -> client on the control WebSocket (`StreamServerMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    Setup {
        ice_servers: Vec<IceServer>,
    },
    WebRtc(SignalingMessage),
    UpdateApp {
        app: serde_json::Value,
    },
    DebugLog {
        message: String,
        #[serde(default)]
        ty: Option<LogMessageType>,
    },
    ConnectionComplete(ConnectionComplete),
    ConnectionTerminated {
        error_code: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportType {
    WebRTC,
    WebSocket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogMessageType {
    Fatal,
    IfErrorDescription,
    FatalDescription,
    Recover,
    InformError,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SignalingMessage {
    Description(SessionDescription),
    AddIceCandidate(IceCandidate),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDescription {
    /// `"offer"`, `"answer"`, `"pranswer"`, `"rollback"` or `"unspecified"`.
    pub ty: String,
    pub sdp: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceCandidate {
    pub candidate: String,
    pub sdp_mid: Option<String>,
    pub sdp_mline_index: Option<u16>,
    pub username_fragment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub credential: String,
}

/// `StartStream.settings` (`StreamSettings`), stream/index.js:743-751.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSettings {
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub play_audio_local: bool,
    /// Bit mask of [`codecs`].
    pub supported_codecs: u32,
    pub hdr: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionComplete {
    pub capabilities: StreamCapabilities,
    /// One bit of [`codecs`]: the codec the host picked.
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_sample_rate: u32,
    pub audio_channel_count: u32,
    pub audio_streams: u32,
    pub audio_coupled_streams: u32,
    pub audio_samples_per_frame: u32,
    pub audio_mapping: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StreamCapabilities {
    #[serde(default)]
    pub touch: bool,
}

/// `StreamSupportedVideoCodecs` (static/api_bindings.js:3).
pub mod codecs {
    pub const H264: u32 = 1;
    pub const H264_HIGH8_444: u32 = 4;
    pub const H265: u32 = 256;
    pub const H265_MAIN10: u32 = 512;
    pub const H265_REXT8_444: u32 = 1024;
    pub const H265_REXT10_444: u32 = 2048;
    pub const AV1_MAIN8: u32 = 4096;
    pub const AV1_MAIN10: u32 = 8192;
    pub const AV1_HIGH8_444: u32 = 16384;
    pub const AV1_HIGH10_444: u32 = 32768;

    pub fn name(format: u32) -> Option<&'static str> {
        Some(match format {
            H264 => "H264",
            H264_HIGH8_444 => "H264_HIGH8_444",
            H265 => "H265",
            H265_MAIN10 => "H265_MAIN10",
            H265_REXT8_444 => "H265_REXT8_444",
            H265_REXT10_444 => "H265_REXT10_444",
            AV1_MAIN8 => "AV1_MAIN8",
            AV1_MAIN10 => "AV1_MAIN10",
            AV1_HIGH8_444 => "AV1_HIGH8_444",
            AV1_HIGH10_444 => "AV1_HIGH10_444",
            _ => return None,
        })
    }
}

/// Client -> server on the GENERAL data channel (`GeneralClientMessage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GeneralClientMessage {
    /// Ends this stream's session on the host (never the game).
    Stop,
}

/// Server -> client on the GENERAL data channel (`GeneralServerMessage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GeneralServerMessage {
    HdrModeUpdate { enabled: bool },
    ConnectionStatusUpdate { status: String },
}

/// Server -> client on the STATS data channel (`StreamerStatsUpdate`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StatsMessage {
    Rtt {
        rtt_ms: f64,
        rtt_variance_ms: f64,
    },
    Video {
        host_processing_latency: Option<serde_json::Value>,
        #[serde(default)]
        min_streamer_processing_time_ms: f64,
        #[serde(default)]
        max_streamer_processing_time_ms: f64,
        #[serde(default)]
        avg_streamer_processing_time_ms: f64,
    },
    BrowserRtt {
        rtt_ms: f64,
    },
}

/// Luma closes the control socket with these (PROTOCOL.md 2.3). Any 4xxx is
/// deliberate: never reconnect after one.
pub mod close_codes {
    pub const NO_APP_ACCESS: u16 = 4003;
    pub const PC_IN_USE: u16 = 4009;
    pub const OUT_OF_PLAY_TIME: u16 = 4012;
    pub const WRONG_COOP_GAME: u16 = 4013;
    pub const KICKED: u16 = 4014;
    pub const MOVED: u16 = 4015;

    pub fn is_deliberate(code: u16) -> bool {
        (4000..5000).contains(&code)
    }

    pub fn describe(code: u16) -> &'static str {
        match code {
            NO_APP_ACCESS => "no access to that app",
            PC_IN_USE => "someone else is using this PC or seat",
            OUT_OF_PLAY_TIME => "out of play time",
            WRONG_COOP_GAME => "join the co-op game from its invite",
            KICKED => "ended by an admin",
            MOVED => "this stream moved to another device",
            _ if is_deliberate(code) => "ended by Luma Arcade",
            _ => "connection closed",
        }
    }
}

/// `u16` length + UTF-8 JSON, as GENERAL and STATS frame their messages.
///
/// The length is the JSON text's UTF-16 length, exactly as the browser
/// writes it (`buffer.putU16(text.length)`, stream/index.js:493-495); for
/// the ASCII messages this client sends it equals the byte length.
pub fn encode_json_frame(json: &str) -> Vec<u8> {
    let utf16_len = json.encode_utf16().count();
    let mut out = Vec::with_capacity(2 + json.len());
    out.extend_from_slice(&(utf16_len as u16).to_be_bytes());
    out.extend_from_slice(json.as_bytes());
    out
}

/// Reads a `u16` length + UTF-8 JSON frame (the server writes the byte length).
pub fn decode_json_frame(data: &[u8]) -> Option<&str> {
    if data.len() < 2 {
        return None;
    }
    let len = u16::from_be_bytes([data[0], data[1]]) as usize;
    let text = data.get(2..2 + len)?;
    std::str::from_utf8(text).ok()
}

pub fn encode_general(message: &GeneralClientMessage) -> Vec<u8> {
    encode_json_frame(&serde_json::to_string(message).expect("serializable"))
}
