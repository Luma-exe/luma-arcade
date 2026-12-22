//! Opus decoding (libopus multistream, through `audiopus_sys`) and playback
//! with cpal. Audio is played on its own and never holds video back, like
//! the browser client does (it gives audio its own media stream id so the
//! browser doesn't lip-sync, transport/webrtc.js:12-31).

use std::collections::VecDeque;
use std::ffi::c_int;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// The Opus layout from `ConnectionComplete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusLayout {
    pub sample_rate: u32,
    pub channels: u32,
    pub streams: u32,
    pub coupled_streams: u32,
    pub samples_per_frame: u32,
    pub mapping: Vec<u8>,
}

impl Default for OpusLayout {
    /// Stereo, what the WebRTC Opus track carries.
    fn default() -> Self {
        Self { sample_rate: 48000, channels: 2, streams: 1, coupled_streams: 1, samples_per_frame: 240, mapping: vec![0, 1] }
    }
}

pub struct OpusDecoder {
    raw: *mut audiopus_sys::OpusMSDecoder,
    channels: usize,
    pcm: Vec<f32>,
    /// Samples per channel in the last good frame: how much PLC fills in.
    last_frame: usize,
}

// The decoder is only ever used from one thread at a time.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub fn new(layout: &OpusLayout) -> Result<Self> {
        let channels = layout.channels.max(1) as usize;
        let mut mapping = layout.mapping.clone();
        mapping.resize(channels, 0);
        if layout.mapping.len() < channels {
            for (i, m) in mapping.iter_mut().enumerate() {
                *m = i as u8;
            }
        }
        let mut error: c_int = 0;
        let raw = unsafe {
            audiopus_sys::opus_multistream_decoder_create(
                layout.sample_rate as i32,
                channels as c_int,
                layout.streams.max(1) as c_int,
                layout.coupled_streams as c_int,
                mapping.as_ptr(),
                &mut error,
            )
        };
        if raw.is_null() || error != audiopus_sys::OPUS_OK {
            return Err(anyhow!("opus_multistream_decoder_create failed ({error})"));
        }
        // 120 ms is the longest Opus frame.
        let max_samples = layout.sample_rate as usize * 120 / 1000;
        Ok(Self { raw, channels, pcm: vec![0.0; max_samples * channels], last_frame: (layout.samples_per_frame.max(120) as usize).min(max_samples) })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Decodes one packet to interleaved f32; `None` = packet loss
    /// concealment for one frame.
    pub fn decode(&mut self, packet: Option<&[u8]>) -> Result<&[f32]> {
        // With no packet, Opus conceals exactly `frame_size` samples, so
        // ask for one frame's worth, not the whole buffer.
        let (ptr, len, max_frame) = match packet {
            Some(p) => (p.as_ptr(), p.len() as i32, (self.pcm.len() / self.channels) as c_int),
            None => (std::ptr::null(), 0, self.last_frame as c_int),
        };
        let n = unsafe { audiopus_sys::opus_multistream_decode_float(self.raw, ptr, len, self.pcm.as_mut_ptr(), max_frame, 0) };
        if n < 0 {
            return Err(anyhow!("opus decode failed ({n})"));
        }
        if packet.is_some() && n > 0 {
            self.last_frame = n as usize;
        }
        Ok(&self.pcm[..n as usize * self.channels])
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe { audiopus_sys::opus_multistream_decoder_destroy(self.raw) };
    }
}

/// How loud a stream plays: the user's volume (shared by every session of a
/// window, so a quality switch keeps it) and a per-session mute that keeps a
/// session silent until it takes over.
#[derive(Debug, Clone)]
pub struct Volume {
    level: Arc<AtomicU32>,
    held: Arc<AtomicBool>,
}

impl Default for Volume {
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl Volume {
    /// `level`: 0..1, linear like an `<audio>` element's volume.
    pub fn new(level: f32) -> Self {
        let v = Self { level: Arc::new(AtomicU32::new(0)), held: Arc::new(AtomicBool::new(false)) };
        v.set(level);
        v
    }

    pub fn set(&self, level: f32) {
        let level = if level.is_finite() { level.clamp(0.0, 1.0) } else { 1.0 };
        self.level.store(level.to_bits(), Ordering::Relaxed);
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// The same user volume for another session, silent until [`Volume::release`].
    pub fn held(&self) -> Self {
        Self { level: self.level.clone(), held: Arc::new(AtomicBool::new(true)) }
    }

    /// Silences this session only.
    pub fn hold(&self) {
        self.held.store(true, Ordering::Relaxed);
    }

    /// Lets this session be heard.
    pub fn release(&self) {
        self.held.store(false, Ordering::Relaxed);
    }

    /// The factor samples end up multiplied by.
    pub fn gain(&self) -> f32 {
        if self.held.load(Ordering::Relaxed) {
            0.0
        } else {
            self.level()
        }
    }
}

/// Moves toward the wanted gain a little per frame, so a change never clicks.
struct Ramp {
    volume: Volume,
    current: f32,
    step: f32,
    channels: usize,
}

/// Silence to full volume in this long (the browser's AUDIO_FADE_MS).
const FADE_MS: f32 = 40.0;

impl Ramp {
    fn new(volume: Volume, rate: u32, channels: usize) -> Self {
        let current = volume.gain();
        Self { volume, current, step: 1000.0 / (rate.max(1) as f32 * FADE_MS), channels: channels.max(1) }
    }

    /// The gain for the next frame, given the wanted one.
    fn next(&mut self, target: f32) -> f32 {
        let gap = target - self.current;
        self.current = if gap.abs() <= self.step { target } else { self.current + self.step * gap.signum() };
        self.current
    }
}

/// Interleaved samples waiting for the sound card.
struct Ring {
    samples: VecDeque<f32>,
    /// Most samples kept: older ones are dropped to keep latency down.
    max: usize,
    /// Wait for this many before (re)starting after running dry.
    start_level: usize,
    playing: bool,
    underruns: u64,
}

/// Plays decoded audio on the default output device.
pub struct AudioPlayer {
    ring: Arc<Mutex<Ring>>,
    _stream: cpal::Stream,
    device_rate: u32,
    device_channels: usize,
    source_rate: u32,
    source_channels: usize,
    resample_pos: f64,
    last_frame: Vec<f32>,
}

impl AudioPlayer {
    /// `source_rate` / `source_channels`: what the decoder produces.
    pub fn new(source_rate: u32, source_channels: usize, volume: Volume) -> Result<Self> {
        let host = cpal::default_host();
        let device = host.default_output_device().context("no audio output device")?;
        let supported = device.default_output_config().context("no default audio output config")?;
        let sample_format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let device_rate = config.sample_rate as u32;
        let device_channels = config.channels as usize;
        let per_ms = device_rate as usize * device_channels / 1000;
        let ring = Arc::new(Mutex::new(Ring {
            samples: VecDeque::with_capacity(per_ms * 200),
            max: per_ms * 80,
            start_level: per_ms * 20,
            playing: false,
            underruns: 0,
        }));
        let mut ramp = Ramp::new(volume, device_rate, device_channels);
        let err = |e| log::warn!("audio output: {e}");
        let stream = match sample_format {
            cpal::SampleFormat::F32 => {
                let ring = ring.clone();
                device.build_output_stream::<f32, _, _>(config, move |data, _| fill(&ring, &mut ramp, data, |s| s), err, None)?
            }
            cpal::SampleFormat::I16 => {
                let ring = ring.clone();
                device.build_output_stream::<i16, _, _>(config, move |data, _| fill(&ring, &mut ramp, data, |s| (s.clamp(-1.0, 1.0) * 32767.0) as i16), err, None)?
            }
            cpal::SampleFormat::I32 => {
                let ring = ring.clone();
                device.build_output_stream::<i32, _, _>(config, move |data, _| fill(&ring, &mut ramp, data, |s| (s.clamp(-1.0, 1.0) as f64 * 2147483647.0) as i32), err, None)?
            }
            other => return Err(anyhow!("unsupported audio sample format {other:?}")),
        };
        stream.play()?;
        Ok(Self {
            ring,
            _stream: stream,
            device_rate,
            device_channels,
            source_rate,
            source_channels: source_channels.max(1),
            resample_pos: 0.0,
            last_frame: vec![0.0; source_channels.max(1)],
        })
    }

    pub fn device_description(&self) -> String {
        format!("{} Hz, {} channels", self.device_rate, self.device_channels)
    }

    pub fn underruns(&self) -> u64 {
        self.ring.lock().map(|r| r.underruns).unwrap_or(0)
    }

    /// Queues interleaved samples at the source rate / channel count.
    pub fn push(&mut self, samples: &[f32]) {
        let sc = self.source_channels;
        let dc = self.device_channels;
        let frames = samples.len() / sc;
        let mut converted = Vec::with_capacity(frames * dc * self.device_rate as usize / self.source_rate.max(1) as usize + dc);
        let map = |frame: &[f32], out: &mut Vec<f32>| {
            for c in 0..dc {
                let v = if sc == 1 {
                    frame[0]
                } else if c < sc {
                    frame[c]
                } else {
                    0.0
                };
                out.push(v);
            }
        };
        if self.device_rate == self.source_rate {
            for f in 0..frames {
                map(&samples[f * sc..f * sc + sc], &mut converted);
            }
        } else {
            // Linear resampling, carrying the phase across packets.
            let step = self.source_rate as f64 / self.device_rate as f64;
            let mut frame = vec![0.0f32; sc];
            while self.resample_pos < frames as f64 {
                let i = self.resample_pos.floor() as isize;
                let t = (self.resample_pos - i as f64) as f32;
                for c in 0..sc {
                    let a = if i < 0 { self.last_frame[c] } else { samples[i as usize * sc + c] };
                    let b_idx = i + 1;
                    let b = if (b_idx as usize) < frames { samples[b_idx as usize * sc + c] } else { a };
                    frame[c] = a + (b - a) * t;
                }
                map(&frame, &mut converted);
                self.resample_pos += step;
            }
            self.resample_pos -= frames as f64;
            if frames > 0 {
                self.last_frame.copy_from_slice(&samples[(frames - 1) * sc..frames * sc]);
            }
        }
        if let Ok(mut ring) = self.ring.lock() {
            ring.samples.extend(converted);
            let max = ring.max;
            let len = ring.samples.len();
            if len > max {
                let drop = (len - max) / dc * dc;
                ring.samples.drain(..drop);
            }
        }
    }
}

fn fill<T: Copy>(ring: &Mutex<Ring>, ramp: &mut Ramp, data: &mut [T], convert: impl Fn(f32) -> T) {
    let Ok(mut ring) = ring.lock() else { return };
    if !ring.playing && ring.samples.len() >= ring.start_level {
        ring.playing = true;
    }
    let target = ramp.volume.gain();
    let mut gain = ramp.current;
    for (i, out) in data.iter_mut().enumerate() {
        if i % ramp.channels == 0 {
            gain = ramp.next(target);
        }
        let s = if ring.playing {
            match ring.samples.pop_front() {
                Some(s) => s,
                None => {
                    ring.playing = false;
                    ring.underruns += 1;
                    0.0
                }
            }
        } else {
            0.0
        };
        *out = convert(s * gain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(samples: impl IntoIterator<Item = f32>) -> Mutex<Ring> {
        Mutex::new(Ring { samples: samples.into_iter().collect(), max: 1 << 20, start_level: 0, playing: false, underruns: 0 })
    }

    fn play(ramp: &mut Ramp, frames: usize) -> Vec<f32> {
        let ring = ring(vec![1.0; frames * 2]);
        let mut out = vec![0f32; frames * 2];
        fill(&ring, ramp, &mut out, |s| s);
        out
    }

    #[test]
    fn volume_scales_the_samples() {
        for (level, want) in [(1.0, 1.0), (0.25, 0.25), (0.0, 0.0), (7.0, 1.0), (-1.0, 0.0)] {
            let mut ramp = Ramp::new(Volume::new(level), 48000, 2);
            assert!(play(&mut ramp, 64).iter().all(|s| *s == want), "{level}");
        }
    }

    #[test]
    fn a_change_fades_without_a_jump_and_lands_exactly() {
        let volume = Volume::new(1.0);
        let mut ramp = Ramp::new(volume.clone(), 48000, 2);
        volume.set(0.0);
        let out = play(&mut ramp, 48 * 45);
        assert!(out[0] < 1.0 && out[0] > 0.99);
        // Both channels of a frame get the same gain; no step is audible.
        assert!(out.chunks(2).all(|f| f[0] == f[1]));
        assert!(out.chunks(2).collect::<Vec<_>>().windows(2).all(|w| (w[0][0] - w[1][0]).abs() < 0.001));
        assert_eq!(*out.last().unwrap(), 0.0);
        volume.set(0.5);
        assert_eq!(*play(&mut ramp, 48 * 45).last().unwrap(), 0.5);
    }

    #[test]
    fn a_held_session_is_silent_until_released() {
        let volume = Volume::new(0.5);
        let next = volume.held();
        assert_eq!((volume.gain(), next.gain()), (0.5, 0.0));
        let mut ramp = Ramp::new(next.clone(), 48000, 2);
        assert!(play(&mut ramp, 64).iter().all(|s| *s == 0.0));
        // The user's volume is one for both.
        volume.set(0.8);
        next.release();
        assert_eq!(next.gain(), 0.8);
        volume.hold();
        assert_eq!((volume.gain(), next.gain()), (0.0, 0.8));
    }
}
