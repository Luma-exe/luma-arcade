//! The stream window shared by the Luma Arcade clients: rendering, input,
//! controllers, and what a stream's end means.

pub mod gamepad;
#[cfg_attr(not(windows), allow(dead_code))]
mod keyhook;
pub mod render;
pub mod view;

use std::time::{Duration, Instant};

use luma_stream::protocol::close_codes;
use luma_stream::stats::Report;
use luma_stream::SessionEvent;

pub use view::{CODEC_SWITCH, Finished, Notify, StreamEvent, StreamView, ViewOptions, ViewRequest, ESC_HOLD};

/// What a stream ended with, for the exit code.
pub enum Outcome {
    Done,
    /// Luma or the host ended it (code, reason).
    Ended(u16, String),
    Failed(String),
}

/// Handles a session event; returns `Some` when the stream is over.
pub fn handle_event(event: &SessionEvent, up_at: &mut Option<Instant>) -> Option<Outcome> {
    match event {
        SessionEvent::Log { message, ty } => {
            match ty {
                Some(t) => log::warn!("host: {message} ({t:?})"),
                None => log::info!("host: {message}"),
            }
            None
        }
        SessionEvent::ConnectionComplete(cc) => {
            log::info!("stream started: {}x{} @ {} fps", cc.width, cc.height, cc.fps);
            up_at.get_or_insert_with(Instant::now);
            None
        }
        SessionEvent::Connected => {
            log::info!("WebRTC connected");
            None
        }
        SessionEvent::ConnectionStatus(status) => {
            log::info!("connection status: {status}");
            None
        }
        SessionEvent::Activity(answer) => {
            if let Some(ms) = answer.away_kick_in_ms {
                if ms < 150_000.0 {
                    log::warn!("Luma: disconnecting for being away in {:.0} s", ms / 1000.0);
                }
            }
            if let Some(ms) = answer.remaining_ms {
                if ms < 600_000.0 {
                    log::warn!("Luma: {:.0} min of play time left", ms / 60_000.0);
                }
            }
            None
        }
        SessionEvent::Terminated { error_code } => Some(Outcome::Ended(0, format!("the host ended the stream (code {error_code})"))),
        SessionEvent::Closed { code, reason } => {
            let why = if reason.is_empty() { close_codes::describe(*code).to_string() } else { reason.clone() };
            Some(Outcome::Ended(*code, why))
        }
        SessionEvent::Failed(why) => Some(Outcome::Failed(why.clone())),
        _ => None,
    }
}

pub fn outcome_code(outcome: &Outcome) -> u8 {
    match outcome {
        Outcome::Done => 0,
        Outcome::Ended(code, reason) => {
            if close_codes::is_deliberate(*code) {
                eprintln!("Luma ended the stream ({code}): {reason}");
                2
            } else {
                eprintln!("stream ended ({code}): {reason}");
                3
            }
        }
        Outcome::Failed(why) => {
            eprintln!("stream failed: {why}");
            1
        }
    }
}

/// How long to wait for the stream to come up.
pub const START_TIMEOUT: Duration = Duration::from_secs(40);

impl Outcome {
    /// A line for the user, or `None` when the stream simply ended.
    pub fn message(&self) -> Option<String> {
        match self {
            Outcome::Done => None,
            Outcome::Ended(code, reason) if close_codes::is_deliberate(*code) => Some(reason.clone()),
            Outcome::Ended(_, reason) => Some(format!("The stream ended: {reason}")),
            Outcome::Failed(why) => Some(format!("The stream failed: {why}")),
        }
    }
}

pub fn print_report(r: &Report, streamed: Option<Duration>, window: bool) {
    println!();
    println!("== luma-stream report ==");
    if let Some(d) = streamed {
        println!("streamed:            {:.1} s", d.as_secs_f64());
    }
    if let Some(t) = r.time_to_first_frame {
        println!("first frame after:   {:.0} ms (from connecting)", t.as_secs_f64() * 1000.0);
    }
    println!("video:               {}x{}, decoder {}", r.width, r.height, r.decoder);
    println!("frames decoded:      {}", r.frames);
    println!("fps:                 {:.1}", r.fps);
    println!("key frames:          {}", r.keyframes);
    println!("dropped (loss):      {} frames, {} packets lost, {} PLIs, {} decode errors", r.dropped, r.lost, r.plis, r.decode_errors);
    println!("video packets:       {} ({:.1} MB)", r.video_packets, r.video_bytes as f64 / 1e6);
    let peak = if r.audio_peak > 1e-5 { format!("{:.1} dBFS", 20.0 * r.audio_peak.log10()) } else { "silent".into() };
    println!(
        "audio:               {} packets, {} decoded, peak {peak}, output {}, {} underruns",
        r.audio_packets,
        r.audio_decoded,
        r.audio_output.as_deref().unwrap_or("none"),
        r.audio_underruns
    );
    if r.audio_packets == 0 && r.frames > 0 {
        // The host only sends audio while something plays on it: Sunshine's
        // loopback capture yields nothing when no app has an audio stream open.
        println!("                     (the host sent no audio: nothing was playing on it)");
    }
    let s = |name: &str, v: &luma_stream::stats::Summary| {
        println!("{name:<21}avg {:.2} ms, p90 {:.2} ms, max {:.2} ms ({} frames)", v.avg, v.p90, v.max, v.count);
    };
    s("last packet->decoded:", &r.receive_to_decoded);
    s("decode:", &r.decode);
    if window {
        println!("frames presented:    {}", r.presented);
        s("last packet->present:", &r.receive_to_present);
    }
}
