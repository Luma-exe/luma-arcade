//! Counters and per-frame timings for the CLI report and Luma's activity
//! report.

use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct StatsInner {
    pub started_at: Option<Instant>,
    pub first_frame_at: Option<Instant>,
    pub last_frame_at: Option<Instant>,
    pub frames_assembled: u64,
    pub frames_decoded: u64,
    pub frames_presented: u64,
    pub frames_dropped: u64,
    pub keyframes: u64,
    pub decode_errors: u64,
    pub plis_sent: u64,
    pub video_packets: u64,
    pub video_bytes: u64,
    pub packets_lost: u64,
    pub audio_packets: u64,
    pub audio_underruns: u64,
    /// Opus frames decoded, the loudest sample seen (0..1), the output device.
    pub audio_decoded: u64,
    pub audio_peak: f32,
    pub audio_output: Option<String>,
    /// Last RTP packet of a frame received -> decoded, ms.
    pub receive_to_decoded_ms: Vec<f32>,
    /// Time inside the decoder, ms.
    pub decode_ms: Vec<f32>,
    /// Last RTP packet of a frame received -> presented (window only), ms.
    pub receive_to_present_ms: Vec<f32>,
    pub width: u32,
    pub height: u32,
    pub rtt_ms: Option<f64>,
    pub relay: bool,
    pub decoder: Option<&'static str>,
    /// The streamer's other numbers (STATS channel): RTT variance, the host's
    /// and the streamer's processing time (min, max, avg ms), its RTT to us.
    pub rtt_variance_ms: Option<f64>,
    pub host_latency_ms: Option<[f64; 3]>,
    pub streamer_time_ms: Option<[f64; 3]>,
    pub browser_rtt_ms: Option<f64>,
    /// The selected ICE pair: its round trip and both candidate types.
    /// The video packets' interarrival jitter (RFC 3550), as `getStats()` has it.
    pub jitter_ms: Option<f64>,
    pub ice_rtt_ms: Option<f64>,
    pub local_candidate: Option<String>,
    pub remote_candidate: Option<String>,
    pub ice_protocol: Option<String>,
}

#[derive(Debug, Default)]
pub struct Stats {
    inner: Mutex<StatsInner>,
}

/// Mean and 90th percentile of a set of samples.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Summary {
    pub count: usize,
    pub avg: f64,
    pub p90: f64,
    pub max: f64,
}

pub fn summarize(samples: &[f32]) -> Summary {
    if samples.is_empty() {
        return Summary::default();
    }
    let mut sorted: Vec<f32> = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let sum: f64 = sorted.iter().map(|v| *v as f64).sum();
    let idx = ((sorted.len() as f64 * 0.9).ceil() as usize).clamp(1, sorted.len()) - 1;
    Summary { count: sorted.len(), avg: sum / sorted.len() as f64, p90: sorted[idx] as f64, max: *sorted.last().unwrap() as f64 }
}

/// Keep the sample vectors bounded on long sessions.
const MAX_SAMPLES: usize = 200_000;

impl Stats {
    pub fn with<R>(&self, f: impl FnOnce(&mut StatsInner) -> R) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    pub fn record_decoded(&self, received: Instant, decode: Duration, now: Instant, width: u32, height: u32) {
        self.with(|s| {
            s.frames_decoded += 1;
            s.first_frame_at.get_or_insert(now);
            s.last_frame_at = Some(now);
            s.width = width;
            s.height = height;
            if s.decode_ms.len() < MAX_SAMPLES {
                s.decode_ms.push(decode.as_secs_f32() * 1000.0);
                s.receive_to_decoded_ms.push(now.duration_since(received).as_secs_f32() * 1000.0);
            }
        });
    }

    pub fn record_presented(&self, received: Instant, now: Instant) {
        self.with(|s| {
            s.frames_presented += 1;
            if s.receive_to_present_ms.len() < MAX_SAMPLES {
                s.receive_to_present_ms.push(now.duration_since(received).as_secs_f32() * 1000.0);
            }
        });
    }

    pub fn report(&self) -> Report {
        self.with(|s| {
            let fps = match (s.first_frame_at, s.last_frame_at) {
                (Some(a), Some(b)) if b > a && s.frames_decoded > 1 => (s.frames_decoded - 1) as f64 / b.duration_since(a).as_secs_f64(),
                _ => 0.0,
            };
            Report {
                frames: s.frames_decoded,
                presented: s.frames_presented,
                dropped: s.frames_dropped,
                keyframes: s.keyframes,
                decode_errors: s.decode_errors,
                plis: s.plis_sent,
                fps,
                width: s.width,
                height: s.height,
                video_packets: s.video_packets,
                video_bytes: s.video_bytes,
                lost: s.packets_lost,
                audio_packets: s.audio_packets,
                audio_decoded: s.audio_decoded,
                audio_peak: s.audio_peak,
                audio_output: s.audio_output.clone(),
                audio_underruns: s.audio_underruns,
                receive_to_decoded: summarize(&s.receive_to_decoded_ms),
                decode: summarize(&s.decode_ms),
                receive_to_present: summarize(&s.receive_to_present_ms),
                decoder: s.decoder.unwrap_or("-"),
                time_to_first_frame: match (s.started_at, s.first_frame_at) {
                    (Some(a), Some(b)) => Some(b.duration_since(a)),
                    _ => None,
                },
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub frames: u64,
    pub presented: u64,
    pub dropped: u64,
    pub keyframes: u64,
    pub decode_errors: u64,
    pub plis: u64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub video_packets: u64,
    pub video_bytes: u64,
    pub lost: u64,
    pub audio_packets: u64,
    pub audio_decoded: u64,
    pub audio_peak: f32,
    pub audio_output: Option<String>,
    pub audio_underruns: u64,
    pub receive_to_decoded: Summary,
    pub decode: Summary,
    pub receive_to_present: Summary,
    pub decoder: &'static str,
    pub time_to_first_frame: Option<Duration>,
}

/// Interarrival jitter of an RTP stream (RFC 3550, 6.4.1).
#[derive(Default)]
pub struct Jitter {
    first: Option<Instant>,
    last: Option<(Instant, u32)>,
    /// Sent since the first packet, by the timestamps, in ms.
    sent_ms: f64,
    ms: f64,
}

impl Jitter {
    /// One packet; `clock_rate` in Hz. Returns the jitter so far in ms. Like
    /// browsers, only the first packet of each frame counts.
    pub fn packet(&mut self, at: Instant, timestamp: u32, clock_rate: f64) -> f64 {
        let first = *self.first.get_or_insert(at);
        let Some((last_at, last_ts)) = self.last else {
            self.last = Some((at, timestamp));
            return self.ms;
        };
        if timestamp == last_ts {
            return self.ms;
        }
        self.last = Some((at, timestamp));
        let arrived = at.saturating_duration_since(last_at).as_secs_f64() * 1000.0;
        let mut sent = timestamp.wrapping_sub(last_ts) as i32 as f64 * 1000.0 / clock_rate;
        self.sent_ms += sent;
        // The streaming server's video timestamps can run many times faster
        // than the clock they claim, which would read as constant jitter.
        // Over a second and more, both clocks have to agree.
        let elapsed = at.saturating_duration_since(first).as_secs_f64() * 1000.0;
        if elapsed < 1000.0 || self.sent_ms <= 0.0 {
            return self.ms;
        }
        let scale = elapsed / self.sent_ms;
        if !(0.5..2.0).contains(&scale) {
            sent *= scale;
        }
        self.ms += ((arrived - sent).abs() - self.ms) / 16.0;
        self.ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_follows_uneven_arrivals() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Every 10 ms as sent, across the timestamp's wrap: none.
        let mut j = Jitter::default();
        let start = u32::MAX - 1000;
        let even = (0..50).map(|i| j.packet(at(i * 10), start.wrapping_add(i as u32 * 900), 90000.0)).last().unwrap();
        assert!(even < 0.001, "{even}");
        // Alternately 8 ms late: settles near 8 ms.
        let mut j = Jitter::default();
        let uneven = (0..400).map(|i| j.packet(at(i * 10 + (i % 2) * 8), i as u32 * 900, 90000.0)).last().unwrap();
        assert!((uneven - 8.0).abs() < 0.1, "{uneven}");
        // Timestamps on a clock 11 times too fast: still none.
        let mut j = Jitter::default();
        let fast = (0..200).map(|i| j.packet(at(i * 10), i as u32 * 900 * 11, 90000.0)).last().unwrap();
        assert!(fast < 0.1, "{fast}");
    }
}
