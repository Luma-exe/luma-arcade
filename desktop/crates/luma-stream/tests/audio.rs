//! Opus decoding (the playback device itself needs real hardware).

use std::os::raw::c_int;

use luma_stream::audio::{OpusDecoder, OpusLayout};

#[test]
fn opus_round_trip_and_concealment() {
    let mut err: c_int = 0;
    let enc = unsafe { audiopus_sys::opus_encoder_create(48000, 2, audiopus_sys::OPUS_APPLICATION_RESTRICTED_LOWDELAY, &mut err) };
    assert!(!enc.is_null() && err == audiopus_sys::OPUS_OK);
    let mut dec = OpusDecoder::new(&OpusLayout::default()).unwrap();
    assert_eq!(dec.channels(), 2);

    let frame = 240; // 5 ms, what the host sends
    let mut energy = 0.0f32;
    for n in 0..40 {
        let pcm: Vec<f32> = (0..frame * 2)
            .map(|i| {
                let t = (n * frame + i / 2) as f32 / 48000.0;
                (t * 440.0 * std::f32::consts::TAU).sin() * 0.5
            })
            .collect();
        let mut packet = vec![0u8; 1500];
        let len = unsafe { audiopus_sys::opus_encode_float(enc, pcm.as_ptr(), frame as c_int, packet.as_mut_ptr(), packet.len() as i32) };
        assert!(len > 0, "encode failed {len}");
        let out = dec.decode(Some(&packet[..len as usize])).unwrap();
        assert_eq!(out.len(), frame * 2);
        if n > 20 {
            energy += out.iter().map(|s| s * s).sum::<f32>();
        }
    }
    assert!(energy > 1.0, "the tone survives the round trip (energy {energy})");
    // A lost packet conceals one frame, not 120 ms.
    let plc = dec.decode(None).unwrap();
    assert_eq!(plc.len(), frame * 2);
    unsafe { audiopus_sys::opus_encoder_destroy(enc) };
}
