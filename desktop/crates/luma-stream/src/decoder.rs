//! Video decoding behind a trait: the graphics card's decoders (`mf` for
//! H.264, `dxva` for H.265, `vt` for both on a Mac) when there is one, and OpenH264 on the processor
//! otherwise, which is why H.265 is only asked for when the card can do it.

use anyhow::{anyhow, Result};

use crate::h264::Codec;
use crate::protocol::codecs;

/// A decoded picture in YUV 4:2:0, 8-bit: planar (I420), or NV12 when `nv12`
/// is set, where `u` holds U and V in pairs and `v` is empty.
#[derive(Debug, Default, Clone)]
pub struct YuvFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// Bytes per row of `y`.
    pub y_stride: usize,
    /// Bytes per row of `u` and `v`.
    pub uv_stride: usize,
    pub nv12: bool,
}

impl YuvFrame {
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }
}

/// Decodes Annex-B access units.
pub trait VideoDecoder: Send {
    /// A short name for logs and stats ("OpenH264", "graphics card").
    fn name(&self) -> &'static str;

    /// Decodes one access unit. On `Ok(true)` the picture is in `out`
    /// (whose buffers are reused between calls); `Ok(false)` means the
    /// decoder consumed the data without producing a picture yet.
    fn decode(&mut self, annex_b: &[u8], out: &mut YuvFrame) -> Result<bool>;
}

/// Cisco's OpenH264, in software. Handles Constrained Baseline and, in
/// practice, the Main/High progressive streams GPU encoders produce; not
/// 4:4:4.
pub struct OpenH264Decoder {
    inner: openh264::decoder::Decoder,
}

impl OpenH264Decoder {
    pub fn new() -> Result<Self> {
        let inner = openh264::decoder::Decoder::new().map_err(|e| anyhow!("openh264: {e}"))?;
        Ok(Self { inner })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn name(&self) -> &'static str {
        "OpenH264"
    }

    fn decode(&mut self, annex_b: &[u8], out: &mut YuvFrame) -> Result<bool> {
        use openh264::formats::YUVSource;
        let Some(picture) = self.inner.decode(annex_b).map_err(|e| anyhow!("openh264: {e}"))? else {
            return Ok(false);
        };
        let (w, h) = picture.dimensions();
        let (ys, us, vs) = picture.strides();
        if us != vs {
            return Err(anyhow!("openh264: U and V strides differ"));
        }
        out.width = w as u32;
        out.height = h as u32;
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        // Tightly packed copies: the renderer uploads them as they are.
        copy_plane(picture.y(), ys, w, h, &mut out.y);
        copy_plane(picture.u(), us, cw, ch, &mut out.u);
        copy_plane(picture.v(), vs, cw, ch, &mut out.v);
        out.y_stride = w;
        out.uv_stride = cw;
        out.nv12 = false;
        Ok(true)
    }
}

fn copy_plane(src: &[u8], stride: usize, width: usize, height: usize, dst: &mut Vec<u8>) {
    dst.clear();
    dst.reserve(width * height);
    for row in 0..height {
        let start = row * stride;
        dst.extend_from_slice(&src[start..start + width]);
    }
}

/// Pictures in a row that may fail or come late before the processor takes over.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
const PATIENCE: u32 = 10;

/// The graphics card's decoder until it lets us down, then OpenH264.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
struct WithFallback {
    inner: Box<dyn VideoDecoder>,
    fallback: Option<fn() -> Result<Box<dyn VideoDecoder>>>,
    bad: u32,
}

impl VideoDecoder for WithFallback {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn decode(&mut self, annex_b: &[u8], out: &mut YuvFrame) -> Result<bool> {
        let result = self.inner.decode(annex_b, out);
        self.bad = if matches!(result, Ok(true)) { 0 } else { self.bad + 1 };
        if self.bad >= PATIENCE {
            if let Some(make) = self.fallback.take() {
                log::warn!("decoding on the {} isn't working ({}); using the processor", self.inner.name(), match &result {
                    Err(e) => format!("{e:#}"),
                    Ok(_) => "pictures come late".into(),
                });
                self.inner = make()?;
                // An error makes the caller ask for a keyframe, which the
                // new decoder needs.
                return Err(anyhow!("changed the video decoder"));
            }
        }
        result
    }
}

fn software() -> Result<Box<dyn VideoDecoder>> {
    Ok(Box::new(OpenH264Decoder::new()?))
}

/// LUMA_ARCADE_DECODER=software skips the graphics card.
#[cfg(any(windows, target_os = "macos"))]
fn graphics_card_allowed() -> bool {
    std::env::var("LUMA_ARCADE_DECODER").as_deref() != Ok("software")
}

/// The codecs to ask the host for ([`codecs`]) at this size: H.265 looks
/// better at the same bitrate, so the host picks it if it can. H.264 always
/// works. LUMA_ARCADE_CODEC=h264 leaves it at that.
pub fn wanted_codecs(width: u32, height: u32) -> u32 {
    #[cfg(windows)]
    if graphics_card_allowed() && std::env::var("LUMA_ARCADE_CODEC").as_deref() != Ok("h264") && crate::dxva::supported(width, height) {
        return codecs::H264 | codecs::H265;
    }
    #[cfg(target_os = "macos")]
    if graphics_card_allowed() && std::env::var("LUMA_ARCADE_CODEC").as_deref() != Ok("h264") && crate::vt::h265_supported() {
        return codecs::H264 | codecs::H265;
    }
    let _ = (width, height);
    codecs::H264
}

/// H.265 doesn't work here after all: [`wanted_codecs`] stops offering it.
pub fn give_up_h265() {
    #[cfg(windows)]
    crate::dxva::give_up();
    #[cfg(target_os = "macos")]
    crate::vt::give_up();
}

/// The decoder to use by default.
pub fn default_decoder(codec: Codec) -> Result<Box<dyn VideoDecoder>> {
    if codec == Codec::H265 {
        #[cfg(windows)]
        return Ok(Box::new(crate::dxva::HevcDecoder::new()?));
        #[cfg(target_os = "macos")]
        return Ok(Box::new(crate::vt::VtDecoder::new(codec)?));
        #[cfg(not(any(windows, target_os = "macos")))]
        return Err(anyhow!("no H.265 decoder"));
    }
    #[cfg(windows)]
    if graphics_card_allowed() {
        match crate::mf::MfDecoder::new() {
            Ok(d) => return Ok(Box::new(WithFallback { inner: Box::new(d), fallback: Some(software), bad: 0 })),
            Err(e) => log::info!("no video decoding on the graphics card ({e:#}); using the processor"),
        }
    }
    #[cfg(target_os = "macos")]
    if graphics_card_allowed() {
        return Ok(Box::new(WithFallback { inner: Box::new(crate::vt::VtDecoder::new(codec)?), fallback: Some(software), bad: 0 }));
    }
    software()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Broken(bool);
    impl VideoDecoder for Broken {
        fn name(&self) -> &'static str {
            "broken"
        }
        fn decode(&mut self, _: &[u8], _: &mut YuvFrame) -> Result<bool> {
            if self.0 { Err(anyhow!("no")) } else { Ok(false) }
        }
    }

    #[test]
    fn falls_back_when_the_graphics_card_fails_or_lags() {
        for errors in [true, false] {
            let mut d = WithFallback { inner: Box::new(Broken(errors)), fallback: Some(software), bad: 0 };
            let mut out = YuvFrame::default();
            for _ in 0..PATIENCE - 1 {
                let _ = d.decode(&[], &mut out);
                assert_eq!(d.name(), "broken");
            }
            assert!(d.decode(&[], &mut out).is_err(), "asks for a keyframe");
            assert_eq!(d.name(), "OpenH264");
        }
    }
}
