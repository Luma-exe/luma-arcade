//! RTP H.264 depacketizing (single NAL, STAP-A, FU-A) and frame assembly.

use std::time::{Duration, Instant};

use bytes::Bytes;
use luma_stream::h264::*;
use rtc::rtp::codec::h264::H264Payloader;
use rtc::rtp::packetizer::Payloader;
use serde_json::Value;

fn unhex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn fixture() -> Value {
    let path = format!("{}/tests/fixtures/h264_rtp.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn fixture_payloads_depacketize() {
    let fx = fixture();
    for case in fx["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut fu = FuState::default();
        let mut out = Vec::new();
        let mut types = NalTypes::default();
        for p in case["payloads"].as_array().unwrap() {
            let t = depacketize(&unhex(p.as_str().unwrap()), &mut fu, &mut out).unwrap_or_else(|e| panic!("{name}: {e}"));
            types.merge(t);
        }
        assert_eq!(out, unhex(case["annexb"].as_str().unwrap()), "{name}");
        for t in case["nal_types"].as_array().unwrap() {
            assert!(types.contains(t.as_u64().unwrap() as u8), "{name}: NAL type {t}");
        }
        assert_eq!(types.is_keyframe(), types.contains(NAL_IDR), "{name}");
    }
}

#[test]
fn fixture_errors() {
    let fx = fixture();
    for case in fx["errors"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut fu = FuState::default();
        let mut out = Vec::new();
        let mut err = None;
        for p in case["payloads"].as_array().unwrap() {
            if let Err(e) = depacketize(&unhex(p.as_str().unwrap()), &mut fu, &mut out) {
                err = Some(e);
                break;
            }
        }
        let err = err.unwrap_or_else(|| panic!("{name}: expected an error"));
        let kind = format!("{err:?}");
        assert!(kind.starts_with(case["error"].as_str().unwrap()), "{name}: got {kind}");
    }
}

// -- frame assembly

fn sps_pps_idr(idr_len: usize) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5]);
    f.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
    f.extend_from_slice(&[0, 0, 0, 1, 0x65]);
    f.extend((0..idr_len).map(|i| (i * 7 + 3) as u8 | 1));
    f
}

fn p_frame(len: usize, seed: u8) -> Vec<u8> {
    let mut f = vec![0, 0, 0, 1, 0x41];
    f.extend((0..len).map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed) | 1));
    f
}

/// Packetizes like the server does (webrtc-rs's H.264 payloader, MTU 1200).
fn packetize(payloader: &mut H264Payloader, frame: &[u8], seq: &mut u16, ts: u32, at: Instant) -> Vec<RtpPacket> {
    let payloads = payloader.payload(1200, &Bytes::copy_from_slice(frame)).unwrap();
    let n = payloads.len();
    payloads
        .into_iter()
        .enumerate()
        .map(|(i, payload)| {
            let p = RtpPacket { sequence_number: *seq, timestamp: ts, marker: i + 1 == n, payload, received_at: at };
            *seq = seq.wrapping_add(1);
            p
        })
        .collect()
}

fn frames(events: Vec<AssemblerEvent>) -> Vec<Frame> {
    events
        .into_iter()
        .filter_map(|e| match e {
            AssemblerEvent::Frame(f) => Some(f),
            AssemblerEvent::Lost { .. } => None,
        })
        .collect()
}

#[test]
fn payloader_round_trip_through_the_assembler() {
    let mut payloader = H264Payloader::default();
    let mut asm = FrameAssembler::new(AssemblerConfig::default());
    let now = Instant::now();
    let mut seq = 65530; // wraps during the test
    let key = sps_pps_idr(5000);
    let p1 = p_frame(3000, 1);
    let p2 = p_frame(100, 2);
    let mut got = Vec::new();
    for (i, f) in [&key, &p1, &p2].iter().enumerate() {
        for packet in packetize(&mut payloader, f, &mut seq, 1000 + i as u32 * 1500, now) {
            got.extend(frames(asm.push(packet)));
        }
    }
    assert_eq!(got.len(), 3, "the first packet opens a key frame, so nothing is skipped");
    assert_eq!(got[0].data, key);
    assert!(got[0].is_keyframe());
    assert!(got[0].packets > 1, "a 5 kB IDR is fragmented (FU-A)");
    assert_eq!(got[1].data, p1);
    assert!(!got[1].is_keyframe());
    assert_eq!(got[2].data, p2);
    assert_eq!(got[2].timestamp, 4000);
    assert_eq!(asm.stats.lost, 0);
}

#[test]
fn reordered_packets_are_put_back_in_order() {
    let mut payloader = H264Payloader::default();
    let mut asm = FrameAssembler::new(AssemblerConfig::default());
    let now = Instant::now();
    let mut seq = 100;
    let key = sps_pps_idr(4000);
    let mut packets = packetize(&mut payloader, &key, &mut seq, 0, now);
    // First packet stays first (it syncs the assembler); shuffle the rest.
    packets[1..].reverse();
    let mut got = Vec::new();
    for p in packets {
        got.extend(frames(asm.push(p)));
    }
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].data, key);
}

#[test]
fn a_lost_packet_drops_the_frame_after_max_wait() {
    let mut payloader = H264Payloader::default();
    let config = AssemblerConfig { max_wait: Duration::from_millis(40), ..AssemblerConfig::default() };
    let mut asm = FrameAssembler::new(config);
    let t0 = Instant::now();
    let mut seq = 0;
    let key = sps_pps_idr(500);
    let big = p_frame(4000, 9);
    let next = p_frame(200, 4);
    let mut got = Vec::new();
    for p in packetize(&mut payloader, &key, &mut seq, 0, t0) {
        got.extend(frames(asm.push(p)));
    }
    let mut broken = packetize(&mut payloader, &big, &mut seq, 1500, t0);
    broken.remove(1); // lose a middle fragment
    for p in broken {
        got.extend(frames(asm.push(p)));
    }
    for p in packetize(&mut payloader, &next, &mut seq, 3000, t0 + Duration::from_millis(5)) {
        got.extend(frames(asm.push(p)));
    }
    assert_eq!(got.len(), 1, "waiting for the missing packet");
    let events = asm.poll(t0 + Duration::from_millis(100));
    let lost: u64 = events.iter().map(|e| if let AssemblerEvent::Lost { packets } = e { *packets } else { 0 }).sum();
    assert_eq!(lost, 1);
    let after = frames(events);
    assert_eq!(after.len(), 1, "the frame after the gap still comes out");
    assert_eq!(after[0].data, next);
}

#[test]
fn joining_mid_frame_syncs_on_the_next_marker() {
    let mut payloader = H264Payloader::default();
    let mut asm = FrameAssembler::new(AssemblerConfig::default());
    let now = Instant::now();
    let mut seq = 7;
    let first = p_frame(3000, 1);
    let second = p_frame(50, 2);
    let mut packets = packetize(&mut payloader, &first, &mut seq, 0, now);
    packets.remove(0); // joined after the frame's first packet
    let mut got = Vec::new();
    for p in packets {
        got.extend(frames(asm.push(p)));
    }
    assert!(got.is_empty());
    for p in packetize(&mut payloader, &second, &mut seq, 1500, now) {
        got.extend(frames(asm.push(p)));
    }
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].data, second);
}

#[test]
fn duplicates_and_late_packets_are_ignored() {
    let mut payloader = H264Payloader::default();
    let mut asm = FrameAssembler::new(AssemblerConfig::default());
    let now = Instant::now();
    let mut seq = 1;
    let key = sps_pps_idr(10);
    let packets = packetize(&mut payloader, &key, &mut seq, 0, now);
    let mut got = Vec::new();
    for p in packets.iter().cloned() {
        got.extend(frames(asm.push(p)));
    }
    for p in packets {
        got.extend(frames(asm.push(p)));
    }
    assert_eq!(got.len(), 1);
    assert!(asm.stats.late_or_duplicate >= 1);
}

#[test]
fn sps_detection() {
    assert!(starts_with_sps(&unhex("6742c028")));
    assert!(starts_with_sps(&unhex("7800046742c028")));
    assert!(!starts_with_sps(&unhex("7c85aa")));
    assert!(!starts_with_sps(&[]));
}

/// Encoder -> server-style packetizer -> assembler -> our decoder, end to end.
#[test]
fn encoded_frames_decode_after_the_round_trip() {
    use luma_stream::decoder::{OpenH264Decoder, VideoDecoder, YuvFrame};
    use openh264::encoder::Encoder;
    use openh264::formats::YUVBuffer;

    let (w, h) = (320usize, 180usize);
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = OpenH264Decoder::new().unwrap();
    let mut payloader = H264Payloader::default();
    let mut asm = FrameAssembler::new(AssemblerConfig::default());
    let now = Instant::now();
    let mut seq = 40000u16;
    let mut decoded = 0;
    let mut out = YuvFrame::default();
    for i in 0..10u32 {
        // Flat grey picture with a moving bright bar; Y=128 / U=V=128.
        let mut yuv = vec![128u8; w * h * 3 / 2];
        for row in 0..h {
            for x in (i as usize * 8)..(i as usize * 8 + 16).min(w) {
                yuv[row * w + x] = 235;
            }
        }
        let bitstream = encoder.encode(&YUVBuffer::from_vec(yuv, w, h)).unwrap().to_vec();
        for packet in packetize(&mut payloader, &bitstream, &mut seq, i * 3000, now) {
            for frame in frames(asm.push(packet)) {
                if decoder.decode(&frame.data, &mut out).unwrap() {
                    decoded += 1;
                    assert_eq!((out.width, out.height), (w as u32, h as u32));
                    assert_eq!(out.y.len(), w * h);
                    assert_eq!(out.u.len(), (w / 2) * (h / 2));
                    // Background stays near grey.
                    let corner = out.y[(h - 1) * w + (w - 1)];
                    assert!((118..=138).contains(&corner), "corner luma {corner}");
                }
            }
        }
    }
    assert!(decoded >= 9, "decoded {decoded} of 10");
}
