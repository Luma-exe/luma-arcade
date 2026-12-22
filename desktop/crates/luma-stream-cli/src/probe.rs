//! `--probe-input`: proves mouse input reaches the host by watching the
//! host's cursor move in the decoded video. Only moves the pointer (no
//! clicks, no keys): absolute to two points, then a relative nudge.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use luma_stream::input::{channel, encode};
use luma_stream::input::modifiers;
use luma_stream::{DecodedFrame, FrameSink, InputSender, Session};

/// Keeps the newest luma plane.
#[derive(Default)]
pub struct ProbeSink {
    latest: Mutex<Option<(u32, u32, Vec<u8>)>>,
}

impl FrameSink for ProbeSink {
    fn on_frame(&self, frame: DecodedFrame) {
        let y = &frame.yuv;
        let mut plane = Vec::with_capacity((y.width * y.height) as usize);
        for row in 0..y.height as usize {
            plane.extend_from_slice(&y.y[row * y.y_stride..row * y.y_stride + y.width as usize]);
        }
        if let Ok(mut l) = self.latest.lock() {
            *l = Some((y.width, y.height, plane));
        }
    }
}

impl ProbeSink {
    fn snapshot(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.latest.lock().ok()?.clone()
    }
}

/// Changed pixels between two frames, as 16x16 blocks: their centres.
fn changed_blocks(a: &[u8], b: &[u8], w: u32, h: u32) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for by in (0..h).step_by(16) {
        for bx in (0..w).step_by(16) {
            let mut diff = 0u32;
            for y in by..(by + 16).min(h) {
                for x in bx..(bx + 16).min(w) {
                    let i = (y * w + x) as usize;
                    if a[i].abs_diff(b[i]) > 40 {
                        diff += 1;
                    }
                }
            }
            if diff >= 4 {
                out.push((bx + 8, by + 8));
            }
        }
    }
    out
}

fn near(blocks: &[(u32, u32)], x: f64, y: f64, radius: f64) -> bool {
    blocks.iter().any(|&(bx, by)| (bx as f64 - x).abs() < radius && (by as f64 - y).abs() < radius)
}

/// Sends harmless input on the reliable channels (pointer moves on
/// MOUSE_RELIABLE, one Shift tap on KEYBOARD) and checks the streamer's SCTP
/// stack acknowledged every byte.
pub async fn delivery(session: &Session) -> String {
    let mut lines = Vec::new();
    for (ch, name) in [(channel::MOUSE_RELIABLE, "MOUSE_RELIABLE"), (channel::KEYBOARD, "KEYBOARD")] {
        let reliable = session.channel_is_reliable(ch).await;
        let packets: Vec<Vec<u8>> = if ch == channel::KEYBOARD {
            // VK_LSHIFT down + up.
            vec![encode::key(true, 0xA0, modifiers::SHIFT), encode::key(false, 0xA0, 0)]
        } else {
            (0..20).map(|i| encode::mouse_position((0.40 + i as f64 * 0.005) * 4096.0, 0.5 * 4096.0, 4096.0, 4096.0)).collect()
        };
        let mut in_flight = 0;
        let mut errors = 0;
        for p in &packets {
            match session.send_now(ch, p).await {
                Ok(n) => in_flight = in_flight.max(n),
                Err(_) => errors += 1,
            }
        }
        let mut left = session.unacknowledged(ch).await;
        for _ in 0..40 {
            if left == Some(0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            left = session.unacknowledged(ch).await;
        }
        lines.push(format!(
            "{name} ({}): {} sent ({errors} failed), up to {in_flight} bytes in flight, {} unacknowledged after",
            match reliable {
                Some(true) => "reliable",
                Some(false) => "unreliable",
                None => "?",
            },
            packets.len(),
            left.map(|l| l.to_string()).unwrap_or_else(|| "?".into())
        ));
    }
    format!("input delivery: {}", lines.join("; "))
}

/// Runs the probe; returns a line for the report.
pub async fn run(sink: Arc<ProbeSink>, input: InputSender, stream_size: (u32, u32)) -> String {
    let (sw, sh) = (stream_size.0 as f64, stream_size.1 as f64);
    let settle = Duration::from_millis(800);
    let to = |fx: f64, fy: f64| (channel::MOUSE_ABSOLUTE, encode::mouse_position(fx * 4096.0, fy * 4096.0, 4096.0, 4096.0));

    input.send(to(0.25, 0.30));
    tokio::time::sleep(settle).await;
    let Some((w, h, a)) = sink.snapshot() else { return "input probe: no video".into() };
    input.send(to(0.70, 0.65));
    tokio::time::sleep(settle).await;
    let Some((_, _, b)) = sink.snapshot() else { return "input probe: no video".into() };
    // Relative: 160 px right on the host's scale.
    input.send((channel::MOUSE_RELATIVE, encode::mouse_move(160.0, 0.0)));
    tokio::time::sleep(settle).await;
    let Some((_, _, c)) = sink.snapshot() else { return "input probe: no video".into() };

    if let Ok(dir) = std::env::var("LUMA_PROBE_DIR") {
        for (name, plane) in [("a", &a), ("b", &b), ("c", &c)] {
            let mut pgm = format!("P5\n{w} {h}\n255\n").into_bytes();
            pgm.extend_from_slice(plane);
            let _ = std::fs::write(std::path::Path::new(&dir).join(format!("probe-{name}.pgm")), pgm);
        }
    }
    let fw = w as f64 / sw;
    let _ = sh;
    let ab = changed_blocks(&a, &b, w, h);
    let bc = changed_blocks(&b, &c, w, h);
    let r = 64.0;
    let abs_ok = near(&ab, 0.25 * w as f64, 0.30 * h as f64, r) && near(&ab, 0.70 * w as f64, 0.65 * h as f64, r);
    let rel_ok = near(&bc, 0.70 * w as f64, 0.65 * h as f64, r) && near(&bc, 0.70 * w as f64 + 160.0 * fw, 0.65 * h as f64, r);
    format!(
        "input probe: absolute move {} ({} changed blocks), relative move {} ({} changed blocks)",
        if abs_ok { "SEEN on the host" } else { "not seen" },
        ab.len(),
        if rel_ok { "SEEN on the host" } else { "not seen" },
        bc.len()
    )
}
