//! Video decoding behind a trait, so a hardware decoder (D3D11VA / DXVA,
//! Media Foundation) can replace the software one without touching the rest.

use anyhow::{anyhow, Result};

/// A decoded picture in planar YUV 4:2:0 (I420), 8-bit.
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
}

impl YuvFrame {
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }
}

/// Decodes Annex-B H.264 access units.
pub trait VideoDecoder: Send {
    /// A short name for logs and stats ("openh264", "d3d11va" ...).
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
        "openh264"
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

/// The decoder to use by default.
pub fn default_decoder() -> Result<Box<dyn VideoDecoder>> {
    Ok(Box::new(OpenH264Decoder::new()?))
}
