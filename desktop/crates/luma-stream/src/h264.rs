//! RTP H.264 (RFC 6184, packetization mode 1) to Annex-B access units.
//!
//! [`depacketize`] turns one RTP payload into Annex-B bytes (single NAL,
//! STAP-A, FU-A). [`FrameAssembler`] puts packets back in sequence order,
//! groups them into frames (same timestamp, ending with the marker bit) and
//! reports losses, so the caller can drop broken frames and ask for a key
//! frame (RTCP PLI), as a browser does. It does the same for H.265, whose
//! packets are read in [`crate::hevc`].

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const START_CODE: [u8; 4] = [0, 0, 0, 1];

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_STAP_A: u8 = 24;
pub const NAL_STAP_B: u8 = 25;
pub const NAL_MTAP16: u8 = 26;
pub const NAL_MTAP24: u8 = 27;
pub const NAL_FU_A: u8 = 28;
pub const NAL_FU_B: u8 = 29;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DepacketizeError {
    #[error("empty RTP payload")]
    Empty,
    #[error("truncated {0} packet")]
    Truncated(&'static str),
    #[error("FU-A continuation without its start")]
    FuWithoutStart,
    #[error("unsupported NAL unit type {0}")]
    Unsupported(u8),
}

/// Whether a payload begins with an SPS (alone, or first in a STAP-A).
pub fn starts_with_sps(payload: &[u8]) -> bool {
    match payload.first().map(|h| h & 0x1F) {
        Some(NAL_SPS) => true,
        Some(NAL_STAP_A) => payload.get(3).is_some_and(|h| h & 0x1F == NAL_SPS),
        _ => false,
    }
}

/// State carried between the FU-A fragments of one NAL unit.
#[derive(Debug, Default, Clone)]
pub struct FuState {
    pub(crate) in_fragment: bool,
}

impl FuState {
    pub fn reset(&mut self) {
        self.in_fragment = false;
    }
}

/// Appends the Annex-B form of one RTP payload to `out`. Returns the NAL
/// unit types that started in this payload.
pub fn depacketize(payload: &[u8], fu: &mut FuState, out: &mut Vec<u8>) -> Result<NalTypes, DepacketizeError> {
    let mut types = NalTypes::default();
    let header = *payload.first().ok_or(DepacketizeError::Empty)?;
    let nal_type = header & 0x1F;
    match nal_type {
        1..=23 => {
            fu.reset();
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(payload);
            types.push(nal_type);
        }
        NAL_STAP_A => {
            fu.reset();
            if payload.len() < 3 {
                return Err(DepacketizeError::Truncated("STAP-A"));
            }
            let mut rest = &payload[1..];
            while !rest.is_empty() {
                if rest.len() < 2 {
                    return Err(DepacketizeError::Truncated("STAP-A"));
                }
                let size = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                let nal = rest.get(2..2 + size).ok_or(DepacketizeError::Truncated("STAP-A"))?;
                if let Some(first) = nal.first() {
                    out.extend_from_slice(&START_CODE);
                    out.extend_from_slice(nal);
                    types.push(first & 0x1F);
                }
                rest = &rest[2 + size..];
            }
        }
        NAL_FU_A => {
            if payload.len() < 2 {
                return Err(DepacketizeError::Truncated("FU-A"));
            }
            let fu_header = payload[1];
            let start = fu_header & 0x80 != 0;
            let end = fu_header & 0x40 != 0;
            let inner_type = fu_header & 0x1F;
            if start {
                out.extend_from_slice(&START_CODE);
                out.push((header & 0xE0) | inner_type);
                types.push(inner_type);
                fu.in_fragment = true;
            } else if !fu.in_fragment {
                return Err(DepacketizeError::FuWithoutStart);
            }
            out.extend_from_slice(&payload[2..]);
            if end {
                fu.in_fragment = false;
            }
        }
        other => return Err(DepacketizeError::Unsupported(other)),
    }
    Ok(types)
}

/// A small set of NAL unit types.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NalTypes(u64);

impl NalTypes {
    pub fn push(&mut self, t: u8) {
        self.0 |= 1 << (t & 0x3F);
    }
    pub fn contains(&self, t: u8) -> bool {
        self.0 & (1 << (t & 0x3F)) != 0
    }
    pub fn merge(&mut self, other: NalTypes) {
        self.0 |= other.0;
    }
}

/// What the video is encoded with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    fn starts_keyframe(self, payload: &[u8]) -> bool {
        match self {
            Codec::H264 => starts_with_sps(payload),
            Codec::H265 => crate::hevc::starts_with_parameters(payload),
        }
    }

    fn depacketize(self, payload: &[u8], fu: &mut FuState, out: &mut Vec<u8>) -> Result<NalTypes, DepacketizeError> {
        match self {
            Codec::H264 => depacketize(payload, fu, out),
            Codec::H265 => crate::hevc::depacketize(payload, fu, out),
        }
    }

    fn is_keyframe(self, types: NalTypes) -> bool {
        match self {
            Codec::H264 => types.contains(NAL_IDR),
            Codec::H265 => (0..64).any(|t| crate::hevc::is_irap(t) && types.contains(t)),
        }
    }
}

/// One RTP packet as the assembler needs it.
#[derive(Debug, Clone)]
pub struct RtpPacket {
    pub sequence_number: u16,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: bytes::Bytes,
    pub received_at: Instant,
}

/// A complete access unit in Annex-B form.
#[derive(Debug, Clone)]
pub struct Frame {
    pub data: Vec<u8>,
    pub timestamp: u32,
    pub nal_types: NalTypes,
    pub keyframe: bool,
    pub packets: usize,
    /// When the frame's last packet (in arrival order) was received.
    pub last_packet_at: Instant,
    /// When its first packet was received.
    pub first_packet_at: Instant,
}

impl Frame {
    pub fn is_keyframe(&self) -> bool {
        self.keyframe
    }
}

#[derive(Debug, Clone)]
pub enum AssemblerEvent {
    Frame(Frame),
    /// Packets went missing (or a frame couldn't be depacketized): the
    /// frames until the next key frame can't be decoded cleanly.
    Lost { packets: u64 },
}

#[derive(Debug, Clone, Copy)]
pub struct AssemblerConfig {
    pub codec: Codec,
    /// How long a gap may stay open waiting for a late / retransmitted packet.
    pub max_wait: Duration,
    /// Most packets held while waiting.
    pub max_buffered: usize,
}

impl Default for AssemblerConfig {
    fn default() -> Self {
        Self { codec: Codec::H264, max_wait: Duration::from_millis(40), max_buffered: 4096 }
    }
}

/// Reorders RTP packets and cuts them into frames.
#[derive(Debug)]
pub struct FrameAssembler {
    config: AssemblerConfig,
    /// Extended sequence number -> packet.
    buffer: BTreeMap<u64, RtpPacket>,
    /// Highest extended sequence number seen.
    highest: Option<u64>,
    /// Extended sequence number of the next frame's first packet, once
    /// synced to a frame boundary.
    next: Option<u64>,
    /// When the gap at `next` was first noticed.
    gap_since: Option<Instant>,
    pub stats: AssemblerStats,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AssemblerStats {
    pub packets: u64,
    pub late_or_duplicate: u64,
    pub lost: u64,
    pub frames: u64,
    pub broken_frames: u64,
}

impl FrameAssembler {
    pub fn new(config: AssemblerConfig) -> Self {
        Self { config, buffer: BTreeMap::new(), highest: None, next: None, gap_since: None, stats: AssemblerStats::default() }
    }

    fn extend(&self, seq: u16) -> u64 {
        match self.highest {
            None => (1u64 << 32) + seq as u64,
            Some(h) => {
                let base = h & !0xFFFF;
                let candidates = [base.wrapping_sub(0x10000), base, base + 0x10000];
                let mut best = base + seq as u64;
                let mut best_dist = u64::MAX;
                for c in candidates {
                    let v = c + seq as u64;
                    let d = v.abs_diff(h);
                    if d < best_dist {
                        best_dist = d;
                        best = v;
                    }
                }
                best
            }
        }
    }

    /// Feeds one packet; returns the frames (and losses) it completed.
    pub fn push(&mut self, packet: RtpPacket) -> Vec<AssemblerEvent> {
        let now = packet.received_at;
        self.stats.packets += 1;
        let ext = self.extend(packet.sequence_number);
        if self.highest.is_none_or(|h| ext > h) {
            self.highest = Some(ext);
        }
        let mut events = Vec::new();
        match self.next {
            None if self.buffer.is_empty() && self.config.codec.starts_keyframe(&packet.payload) => {
                // The very first packet opens a key frame (SPS first, as the
                // server's packetizer sends it): start right here.
                self.next = Some(ext);
            }
            None => {
                // Not synced yet: start after the first marker seen (the
                // stream may have been joined mid-frame).
                if packet.marker {
                    self.next = Some(ext + 1);
                    self.buffer.retain(|k, _| *k > ext);
                } else {
                    self.buffer.insert(ext, packet);
                }
                self.drain(now, &mut events);
                return events;
            }
            Some(next) if ext < next => {
                self.stats.late_or_duplicate += 1;
                return events;
            }
            _ => {}
        }
        if self.buffer.insert(ext, packet).is_some() {
            self.stats.late_or_duplicate += 1;
        }
        self.drain(now, &mut events);
        events
    }

    /// Call now and then (e.g. every few ms without packets) so a gap that
    /// never fills is given up on.
    pub fn poll(&mut self, now: Instant) -> Vec<AssemblerEvent> {
        let mut events = Vec::new();
        self.drain(now, &mut events);
        events
    }

    fn drain(&mut self, now: Instant, events: &mut Vec<AssemblerEvent>) {
        loop {
            let Some(next) = self.next else { return };
            match self.try_take_frame(next) {
                Take::Frame(frame, last) => {
                    self.next = Some(last + 1);
                    self.gap_since = None;
                    self.stats.frames += 1;
                    match frame {
                        Ok(frame) => events.push(AssemblerEvent::Frame(frame)),
                        Err(_) => {
                            self.stats.broken_frames += 1;
                            events.push(AssemblerEvent::Lost { packets: 0 });
                        }
                    }
                }
                Take::Incomplete => {
                    let since = *self.gap_since.get_or_insert(now);
                    let waited_too_long = now.duration_since(since) >= self.config.max_wait;
                    let too_many = self.buffer.len() > self.config.max_buffered;
                    if !(waited_too_long || too_many) {
                        return;
                    }
                    // Give up on the frame at `next`: skip to just after the
                    // first marker beyond the gap.
                    let Some((&marker, _)) = self.buffer.iter().find(|(_, p)| p.marker) else {
                        if too_many {
                            self.buffer.clear();
                        }
                        return;
                    };
                    let present = self.buffer.range(next..=marker).count() as u64;
                    let missing = (marker + 1 - next).saturating_sub(present);
                    self.buffer.retain(|k, _| *k > marker);
                    self.next = Some(marker + 1);
                    self.gap_since = None;
                    self.stats.lost += missing;
                    self.stats.broken_frames += 1;
                    events.push(AssemblerEvent::Lost { packets: missing });
                }
                Take::Empty => {
                    self.gap_since = None;
                    return;
                }
            }
        }
    }

    fn try_take_frame(&mut self, next: u64) -> Take {
        let Some(first) = self.buffer.get(&next) else {
            return if self.buffer.is_empty() { Take::Empty } else { Take::Incomplete };
        };
        let ts = first.timestamp;
        let mut seq = next;
        loop {
            match self.buffer.get(&seq) {
                None => return Take::Incomplete,
                Some(p) if p.timestamp != ts => {
                    // The next frame started without a marker on this one:
                    // treat the boundary as the end of the frame.
                    return self.take_range(next, seq - 1);
                }
                Some(p) if p.marker => return self.take_range(next, seq),
                Some(_) => seq += 1,
            }
        }
    }

    fn take_range(&mut self, from: u64, to: u64) -> Take {
        let mut data = Vec::new();
        let mut fu = FuState::default();
        let mut types = NalTypes::default();
        let mut error = None;
        let mut first_at = None;
        let mut last_at = None;
        let mut timestamp = 0;
        let mut packets = 0;
        for seq in from..=to {
            let p = self.buffer.remove(&seq).expect("checked contiguous");
            packets += 1;
            timestamp = p.timestamp;
            first_at = Some(first_at.map_or(p.received_at, |t: Instant| t.min(p.received_at)));
            last_at = Some(last_at.map_or(p.received_at, |t: Instant| t.max(p.received_at)));
            if error.is_none() {
                match self.config.codec.depacketize(&p.payload, &mut fu, &mut data) {
                    Ok(t) => types.merge(t),
                    Err(e) => error = Some(e),
                }
            }
        }
        let frame = match error {
            Some(e) => Err(e),
            None => Ok(Frame {
                data,
                timestamp,
                nal_types: types,
                keyframe: self.config.codec.is_keyframe(types),
                packets,
                last_packet_at: last_at.expect("at least one packet"),
                first_packet_at: first_at.expect("at least one packet"),
            }),
        };
        Take::Frame(frame, to)
    }
}

enum Take {
    Frame(Result<Frame, DepacketizeError>, u64),
    Incomplete,
    Empty,
}
