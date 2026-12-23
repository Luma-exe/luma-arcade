//! Decodes two short clips (ffmpeg's testsrc2) and compares every picture
//! with ffmpeg's: H.264 and H.265 each have only one right answer. H.264 with
//! OpenH264 everywhere; both with VideoToolbox on a Mac.

use luma_stream::decoder::{OpenH264Decoder, VideoDecoder, YuvFrame};
use sha2::{Digest, Sha256};

const H264: &[u8] = include_bytes!("fixtures/clip.h264");
#[cfg(target_os = "macos")]
const H265: &[u8] = include_bytes!("fixtures/clip.h265");

fn expected(codec: &str) -> Vec<String> {
    let all: serde_json::Value = serde_json::from_str(include_str!("fixtures/clips.json")).unwrap();
    all[codec].as_array().unwrap().iter().map(|h| h.as_str().unwrap().to_string()).collect()
}

/// The access units: each starts with a delimiter (first byte after the start code).
fn units(data: &[u8], delimiter: u8) -> Vec<&[u8]> {
    let starts: Vec<usize> = data.windows(5).enumerate().filter(|(_, w)| w[..4] == [0, 0, 0, 1] && w[4] == delimiter).map(|(i, _)| i).collect();
    starts.iter().enumerate().map(|(i, &s)| &data[s..starts.get(i + 1).copied().unwrap_or(data.len())]).collect()
}

/// The picture as NV12.
fn hash(f: &YuvFrame) -> String {
    let mut h = Sha256::new();
    h.update(&f.y);
    if f.nv12 {
        h.update(&f.u);
    } else {
        h.update(f.u.iter().zip(&f.v).flat_map(|(u, v)| [*u, *v]).collect::<Vec<u8>>());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn compare(mut decoder: Box<dyn VideoDecoder>, units: Vec<&[u8]>, expected: Vec<String>) {
    assert_eq!(units.len(), expected.len());
    let mut out = YuvFrame::default();
    for (i, (unit, right)) in units.into_iter().zip(expected).enumerate() {
        assert!(decoder.decode(unit, &mut out).unwrap(), "{}: no picture {i}", decoder.name());
        assert_eq!((out.width, out.height), (640, 360));
        assert_eq!(hash(&out), right, "{}: picture {i} is wrong", decoder.name());
    }
}

#[test]
fn h264_on_the_processor() {
    compare(Box::new(OpenH264Decoder::new().unwrap()), units(H264, 9), expected("h264"));
}

#[cfg(target_os = "macos")]
#[test]
fn h264_with_videotoolbox() {
    use luma_stream::{h264::Codec, vt::VtDecoder};
    compare(Box::new(VtDecoder::new(Codec::H264).unwrap()), units(H264, 9), expected("h264"));
}

#[cfg(target_os = "macos")]
#[test]
fn h265_with_videotoolbox() {
    use luma_stream::{h264::Codec, vt::VtDecoder};
    println!("hardware H.265: {}", luma_stream::vt::h265_supported());
    compare(Box::new(VtDecoder::new(Codec::H265).unwrap()), units(H265, 70), expected("h265"));
}
