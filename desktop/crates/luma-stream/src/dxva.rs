//! H.265 decoding on the graphics card, straight through Direct3D 11.
//!
//! Windows' own H.265 decoder is an add-on from the Store that many PCs don't
//! have, so this talks to the card itself: `hevc` reads the headers and keeps
//! track of the reference pictures, the card does the rest.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::{bail, ensure, Context, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;

use crate::d3d::{first_adapter, video_device, Readback};
use crate::decoder::{VideoDecoder, YuvFrame};
use crate::hevc::{self, is_idr, is_irap, nal_type, Kept, Parameters, PictureOrder, Pps, References, Slice, Sps};

const PROFILE: windows::core::GUID = D3D11_DECODER_PROFILE_HEVC_VLD_MAIN;

/// It turned out not to work here, whatever the card said.
static GIVEN_UP: AtomicBool = AtomicBool::new(false);

/// No more H.265 until the app restarts.
pub fn give_up() {
    GIVEN_UP.store(true, Ordering::Relaxed);
}

/// Whether a graphics card here decodes H.265 of this size. The first answer
/// takes a moment; it is remembered.
pub fn supported(width: u32, height: u32) -> bool {
    static KNOWN: Mutex<Option<HashMap<(u32, u32), bool>>> = Mutex::new(None);
    if GIVEN_UP.load(Ordering::Relaxed) {
        return false;
    }
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    *known.get_or_insert_default().entry((width, height)).or_insert_with(|| {
        // SAFETY: plain COM calls.
        let found = unsafe { first_adapter(0, |a| Card::new(a)?.config(width, height).map(|_| ())) };
        if let Err(e) = &found {
            log::info!("no H.265 decoding here ({e:#})");
        }
        found.is_ok()
    })
}

/// A graphics card's video decoding.
struct Card {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
}

impl Card {
    unsafe fn new(adapter: &IDXGIAdapter1) -> Result<Card> {
        let (device, context) = video_device(adapter)?;
        let video: ID3D11VideoDevice = device.cast().context("no video device")?;
        ensure!(video.CheckVideoDecoderFormat(&PROFILE, DXGI_FORMAT_NV12)?.as_bool(), "it can't decode H.265");
        Ok(Card { device, context, video })
    }

    unsafe fn config(&self, width: u32, height: u32) -> Result<(D3D11_VIDEO_DECODER_DESC, D3D11_VIDEO_DECODER_CONFIG)> {
        let desc = D3D11_VIDEO_DECODER_DESC { Guid: PROFILE, SampleWidth: width, SampleHeight: height, OutputFormat: DXGI_FORMAT_NV12 };
        let count = self.video.GetVideoDecoderConfigCount(&desc).with_context(|| format!("no H.265 at {width}x{height}"))?;
        for i in 0..count {
            let mut config = D3D11_VIDEO_DECODER_CONFIG::default();
            self.video.GetVideoDecoderConfig(&desc, i, &mut config)?;
            // The one way of handing over slices there is for H.265.
            if config.ConfigBitstreamRaw == 1 {
                return Ok((desc, config));
            }
        }
        bail!("no H.265 at {width}x{height}")
    }
}

/// The decoder and its pictures for one video size.
struct Target {
    decoder: ID3D11VideoDecoder,
    texture: ID3D11Texture2D,
    views: Vec<ID3D11VideoDecoderOutputView>,
    size: (u32, u32),
}

impl Target {
    unsafe fn new(card: &Card, width: u32, height: u32, pictures: u32) -> Result<Target> {
        let (desc, config) = card.config(width, height)?;
        let decoder = card.video.CreateVideoDecoder(&desc, &config).context("creating the H.265 decoder")?;
        let texture = D3D11_TEXTURE2D_DESC {
            Width: width.next_multiple_of(128),
            Height: height.next_multiple_of(128),
            MipLevels: 1,
            ArraySize: pictures,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut t = None;
        card.device.CreateTexture2D(&texture, None, Some(&mut t)).context("the decoder's pictures")?;
        let texture = t.context("no texture")?;
        let views = (0..pictures)
            .map(|i| {
                let desc = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                    DecodeProfile: PROFILE,
                    ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VDOV { ArraySlice: i } },
                };
                let mut view = None;
                card.video.CreateVideoDecoderOutputView(&texture, &desc, Some(&mut view))?;
                view.context("no output view")
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Target { decoder, texture, views, size: (width, height) })
    }
}

pub struct HevcDecoder {
    card: Card,
    context: ID3D11VideoContext,
    readback: Readback,
    parameters: Parameters,
    order: PictureOrder,
    kept: Vec<Kept>,
    target: Option<Target>,
    /// Nothing can be decoded before the next key frame.
    need_keyframe: bool,
    report: u32,
    bitstream: Vec<u8>,
}

// SAFETY: the Direct3D 11 objects are free-threaded (with multithread
// protection on) and only used through `&mut self`.
unsafe impl Send for HevcDecoder {}

impl HevcDecoder {
    /// On the first graphics card that decodes H.265.
    pub fn new() -> Result<Self> {
        Self::from_adapter(0)
    }

    /// The same, leaving out the first `first` graphics cards (for testing).
    pub fn from_adapter(first: u32) -> Result<Self> {
        // SAFETY: plain COM calls.
        unsafe {
            first_adapter(first, |adapter| {
                let card = Card::new(adapter)?;
                Ok(HevcDecoder {
                    context: card.context.cast().context("no video context")?,
                    readback: Readback::new(card.device.clone(), card.context.clone()),
                    card,
                    parameters: Parameters::default(),
                    order: PictureOrder::default(),
                    kept: Vec::new(),
                    target: None,
                    need_keyframe: true,
                    report: 0,
                    bitstream: Vec::new(),
                })
            })
        }
    }

    unsafe fn picture(&mut self, data: &[u8], out: &mut YuvFrame) -> Result<bool> {
        let nals = hevc::nals(data);
        for nal in &nals {
            self.parameters.read(nal)?;
        }
        let slices: Vec<&[u8]> = nals.into_iter().filter(|n| nal_type(n[0]) < 32).collect();
        let Some(first) = slices.first() else { return Ok(false) };
        let slice = self.parameters.slice(first)?;
        let restart = is_idr(slice.nal_type) || (self.need_keyframe && is_irap(slice.nal_type));
        ensure!(restart || !self.need_keyframe, "waiting for a key frame");
        // Until this one is through, the next can't count on it.
        self.need_keyframe = true;

        let (sps, pps) = self.parameters.of(&slice)?;
        let poc = self.order.next(&slice, sps.log2_max_poc_lsb, restart);
        if restart {
            self.kept.clear();
        }
        let references = hevc::references(&mut self.kept, &slice, poc, sps.log2_max_poc_lsb)?;
        let pictures = sps.max_dec_pic_buffering + 1;
        if !self.target.as_ref().is_some_and(|t| t.size == (sps.width, sps.height) && t.views.len() as u32 >= pictures) {
            ensure!(restart, "the picture's size changed without a key frame");
            self.target = None;
            self.target = Some(Target::new(&self.card, sps.width, sps.height, pictures)?);
        }
        let target = self.target.as_ref().expect("just made");
        let surface = (0..target.views.len()).find(|i| self.kept.iter().all(|k| k.surface != *i)).context("no free picture")?;

        self.report = self.report.wrapping_add(1).max(1);
        let picture = PicParams::new(sps, pps, &slice, poc, surface, &self.kept, &references, self.report);
        // The card reads each slice from its start code on, and wants the
        // whole to end on a multiple of 128 bytes.
        self.bitstream.clear();
        let mut control = Vec::with_capacity(slices.len());
        for s in &slices {
            let location = self.bitstream.len() as u32;
            self.bitstream.extend_from_slice(&[0, 0, 1]);
            self.bitstream.extend_from_slice(s);
            control.push(SliceShort { location, bytes: s.len() as u32 + 3, chopping: 0 });
        }
        let full = self.bitstream.len().next_multiple_of(128);
        control.last_mut().expect("a slice").bytes += (full - self.bitstream.len()) as u32;
        self.bitstream.resize(full, 0);

        self.submit(target, surface, &picture, &control)?;
        self.kept.push(Kept { surface, poc, long_term: false });
        self.need_keyframe = false;
        self.readback.read(&target.texture, surface as u32, sps.visible, out)?;
        Ok(true)
    }

    unsafe fn submit(&self, target: &Target, surface: usize, picture: &PicParams, slices: &[SliceShort]) -> Result<()> {
        // The card may still be busy with the picture before.
        let mut tries = 0;
        while let Err(e) = self.context.DecoderBeginFrame(&target.decoder, &target.views[surface], 0, None) {
            tries += 1;
            if tries > 50 {
                return Err(e).context("DecoderBeginFrame");
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let sent = (|| {
            let mut buffers = Vec::new();
            for (kind, data) in [
                (D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, bytes(std::slice::from_ref(picture))),
                (D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, &self.bitstream[..]),
                (D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, bytes(slices)),
            ] {
                let (mut size, mut to) = (0, std::ptr::null_mut());
                self.context.GetDecoderBuffer(&target.decoder, kind, &mut size, &mut to).context("GetDecoderBuffer")?;
                let fits = data.len() <= size as usize && !to.is_null();
                if fits {
                    std::ptr::copy_nonoverlapping(data.as_ptr(), to as *mut u8, data.len());
                }
                self.context.ReleaseDecoderBuffer(&target.decoder, kind).context("ReleaseDecoderBuffer")?;
                ensure!(fits, "{} bytes don't fit the decoder's {size}", data.len());
                buffers.push(D3D11_VIDEO_DECODER_BUFFER_DESC { BufferType: kind, DataSize: data.len() as u32, ..Default::default() });
            }
            self.context.SubmitDecoderBuffers(&target.decoder, &buffers).context("SubmitDecoderBuffers")
        })();
        let ended = self.context.DecoderEndFrame(&target.decoder).context("DecoderEndFrame");
        sent.and(ended)
    }
}

impl VideoDecoder for HevcDecoder {
    fn name(&self) -> &'static str {
        "graphics card"
    }

    fn decode(&mut self, annex_b: &[u8], out: &mut YuvFrame) -> Result<bool> {
        // SAFETY: COM calls on objects this owns.
        unsafe { self.picture(annex_b, out) }
    }
}

fn bytes<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: only used for the padding-free structures below.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

/// DXVA_Slice_HEVC_Short (dxva.h).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct SliceShort {
    location: u32,
    bytes: u32,
    chopping: u16,
}

const NONE: u8 = 0xFF;

/// DXVA_PicParams_HEVC (dxva.h), with its bit fields as whole numbers.
#[repr(C)]
#[derive(Clone, Copy)]
struct PicParams {
    width_in_min_cbs: u16,
    height_in_min_cbs: u16,
    format: u16,
    current: u8,
    max_dec_pic_buffering_minus1: u8,
    log2_min_cb_minus3: u8,
    log2_diff_cb: u8,
    log2_min_tb_minus2: u8,
    log2_diff_tb: u8,
    depth_inter: u8,
    depth_intra: u8,
    short_term_sets: u8,
    long_term_pics: u8,
    refs_l0_minus1: u8,
    refs_l1_minus1: u8,
    init_qp_minus26: i8,
    predicted_from: u8,
    rps_bits: u16,
    reserved2: u16,
    tools: u32,
    settings: u32,
    cb_qp_offset: i8,
    cr_qp_offset: i8,
    columns_minus1: u8,
    rows_minus1: u8,
    column_widths: [u16; 19],
    row_heights: [u16; 21],
    cu_qp_delta_depth: u8,
    beta_offset: i8,
    tc_offset: i8,
    log2_merge_level_minus2: u8,
    poc: i32,
    pictures: [u8; 15],
    reserved5: u8,
    pocs: [i32; 15],
    before: [u8; 8],
    after: [u8; 8],
    long_term: [u8; 8],
    reserved6: u16,
    reserved7: u16,
    report: u32,
}

const _: () = assert!(std::mem::size_of::<PicParams>() == 232 && std::mem::size_of::<SliceShort>() == 10);

/// Packs fields of (bits, value), the first in the lowest bits.
fn pack(fields: &[(u32, u32)]) -> u32 {
    fields.iter().rev().fold(0, |all, (bits, v)| all << bits | v & ((1 << bits) - 1))
}

impl PicParams {
    #[allow(clippy::too_many_arguments)]
    fn new(s: &Sps, p: &Pps, slice: &Slice, poc: i32, surface: usize, kept: &[Kept], refs: &References, report: u32) -> PicParams {
        let on = |b: bool| (1, b as u32);
        let irap = is_irap(slice.nal_type);
        let mut out = PicParams {
            width_in_min_cbs: (s.width >> s.log2_min_cb) as u16,
            height_in_min_cbs: (s.height >> s.log2_min_cb) as u16,
            // 4:2:0, one plane set, 8 bits; then the POC's low bits.
            format: pack(&[(2, 1), (1, 0), (3, 0), (3, 0), (4, s.log2_max_poc_lsb - 4)]) as u16,
            current: surface as u8,
            max_dec_pic_buffering_minus1: s.max_dec_pic_buffering as u8 - 1,
            log2_min_cb_minus3: s.log2_min_cb as u8 - 3,
            log2_diff_cb: s.log2_diff_cb as u8,
            log2_min_tb_minus2: s.log2_min_tb as u8 - 2,
            log2_diff_tb: s.log2_diff_tb as u8,
            depth_inter: s.depth_inter as u8,
            depth_intra: s.depth_intra as u8,
            short_term_sets: s.sets.len() as u8,
            long_term_pics: s.long_term_pics.len() as u8,
            refs_l0_minus1: p.refs_l0 as u8,
            refs_l1_minus1: p.refs_l1 as u8,
            init_qp_minus26: p.init_qp as i8,
            predicted_from: if slice.rps_bits.is_some() { slice.rps.predicted_from as u8 } else { 0 },
            rps_bits: slice.rps_bits.unwrap_or(0) as u16,
            reserved2: 0,
            tools: pack(&[
                (1, 0), // scaling lists
                on(s.amp),
                on(s.sao),
                on(s.pcm),
                (4, s.pcm_bits_luma),
                (4, s.pcm_bits_chroma),
                (2, s.log2_min_pcm),
                (2, s.log2_diff_pcm),
                on(s.pcm_no_loop_filter),
                on(s.long_term),
                on(s.temporal_mvp),
                on(s.strong_intra),
                on(p.dependent_slices),
                on(p.output_flag),
                (3, p.extra_slice_bits),
                on(p.sign_hiding),
                on(p.cabac_init),
            ]),
            settings: pack(&[
                on(p.constrained_intra),
                on(p.transform_skip),
                on(p.cu_qp_delta),
                on(p.slice_chroma_qp),
                on(p.weighted_pred),
                on(p.weighted_bipred),
                on(p.transquant_bypass),
                on(p.tiles),
                on(p.entropy_sync),
                on(p.uniform_tiles),
                on(p.filter_across_tiles),
                on(p.filter_across_slices),
                on(p.deblocking_override),
                on(p.deblocking_off),
                on(p.lists_modification),
                on(p.slice_extension),
                on(irap),
                on(is_idr(slice.nal_type)),
                on(irap),
            ]),
            cb_qp_offset: p.cb_qp_offset as i8,
            cr_qp_offset: p.cr_qp_offset as i8,
            columns_minus1: p.columns as u8,
            rows_minus1: p.rows as u8,
            column_widths: [0; 19],
            row_heights: [0; 21],
            cu_qp_delta_depth: p.cu_qp_delta_depth as u8,
            beta_offset: p.beta_offset as i8,
            tc_offset: p.tc_offset as i8,
            log2_merge_level_minus2: p.log2_merge_level as u8,
            poc,
            pictures: [NONE; 15],
            reserved5: 0,
            pocs: [0; 15],
            before: [NONE; 8],
            after: [NONE; 8],
            long_term: [NONE; 8],
            reserved6: 0,
            reserved7: 0,
            report,
        };
        out.column_widths.iter_mut().zip(&p.column_widths).for_each(|(to, v)| *to = *v as u16);
        out.row_heights.iter_mut().zip(&p.row_heights).for_each(|(to, v)| *to = *v as u16);
        for (i, k) in kept.iter().enumerate().take(15) {
            out.pictures[i] = k.surface as u8 | (k.long_term as u8) << 7;
            out.pocs[i] = k.poc;
        }
        for (to, from) in [(&mut out.before, &refs.before), (&mut out.after, &refs.after), (&mut out.long_term, &refs.long_term)] {
            to.iter_mut().zip(from).for_each(|(to, i)| *to = *i);
        }
        out
    }
}
