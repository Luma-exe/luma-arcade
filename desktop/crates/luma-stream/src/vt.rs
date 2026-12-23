//! H.264 and H.265 decoding by the Mac itself (VideoToolbox), read back as
//! NV12. Without a hardware decoder for H.264 VideoToolbox does it on the
//! processor by itself; H.265 is only asked for when the hardware has it.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, bail, ensure, Result};

use crate::decoder::{VideoDecoder, YuvFrame};
use crate::h264::Codec;
use crate::hevc;

type Ref = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct OutputCallback {
    call: extern "C" fn(*mut c_void, *mut c_void, i32, u32, Ref, CMTime, CMTime),
    refcon: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFBooleanTrue: Ref;
    fn CFDictionaryCreate(alloc: Ref, keys: *const Ref, values: *const Ref, count: isize, kc: *const c_void, vc: *const c_void) -> Ref;
    fn CFNumberCreate(alloc: Ref, ty: isize, value: *const c_void) -> Ref;
    fn CFRelease(v: Ref);
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(alloc: Ref, count: usize, sets: *const *const u8, sizes: *const usize, nal_header: i32, out: *mut Ref) -> i32;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(alloc: Ref, count: usize, sets: *const *const u8, sizes: *const usize, nal_header: i32, ext: Ref, out: *mut Ref) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn CMBlockBufferCreateWithMemoryBlock(alloc: Ref, block: *mut c_void, len: usize, block_alloc: Ref, source: *const c_void, offset: usize, data_len: usize, flags: u32, out: *mut Ref) -> i32;
    fn CMBlockBufferReplaceDataBytes(src: *const c_void, buffer: Ref, offset: usize, len: usize) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn CMSampleBufferCreateReady(alloc: Ref, data: Ref, format: Ref, samples: isize, timings: isize, timing: *const c_void, sizes: isize, size: *const usize, out: *mut Ref) -> i32;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: Ref;
    fn CVPixelBufferLockBaseAddress(b: Ref, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(b: Ref, flags: u64) -> i32;
    fn CVPixelBufferGetPixelFormatType(b: Ref) -> u32;
    fn CVPixelBufferGetWidth(b: Ref) -> usize;
    fn CVPixelBufferGetHeight(b: Ref) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(b: Ref, plane: usize) -> *const u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(b: Ref, plane: usize) -> usize;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTDecompressionPropertyKey_RealTime: Ref;
    fn VTDecompressionSessionCreate(alloc: Ref, format: Ref, spec: Ref, attrs: Ref, callback: *const OutputCallback, out: *mut Ref) -> i32;
    fn VTDecompressionSessionDecodeFrame(session: Ref, sample: Ref, flags: u32, frame: *mut c_void, info: *mut u32) -> i32;
    fn VTDecompressionSessionInvalidate(session: Ref);
    fn VTSessionSetProperty(session: Ref, key: Ref, value: Ref) -> i32;
    fn VTIsHardwareDecodeSupported(codec: u32) -> u8;
}

/// NV12, limited range: what the host sends and the renderer expects.
const NV12: u32 = u32::from_be_bytes(*b"420v");
const HEVC: u32 = u32::from_be_bytes(*b"hvc1");
const CF_NUMBER_SINT32: isize = 3;
const ASSURE_MEMORY_NOW: u32 = 1;
const READ_ONLY: u64 = 1;

/// A Core Foundation object this owns.
struct Owned(Ref);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: made by a Create function, released once.
            unsafe { CFRelease(self.0) }
        }
    }
}

fn check(what: &str, status: i32) -> Result<()> {
    ensure!(status == 0, "{what}: {status}");
    Ok(())
}

static NO_H265: AtomicBool = AtomicBool::new(false);

pub fn h265_supported() -> bool {
    // SAFETY: a plain question.
    !NO_H265.load(Ordering::Relaxed) && unsafe { VTIsHardwareDecodeSupported(HEVC) != 0 }
}

pub fn give_up() {
    NO_H265.store(true, Ordering::Relaxed);
}

struct Session {
    session: Owned,
    format: Owned,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: ours, and released right after.
        unsafe { VTDecompressionSessionInvalidate(self.session.0) }
    }
}

/// Where the callback puts the picture; decoding is synchronous, so it is
/// only used while `decode` waits.
struct Target<'a> {
    out: &'a mut YuvFrame,
    result: Option<Result<()>>,
}

pub struct VtDecoder {
    codec: Codec,
    /// VPS (H.265 only), SPS and PPS as last seen.
    sets: Vec<Vec<u8>>,
    session: Option<Session>,
    data: Vec<u8>,
}

// SAFETY: VideoToolbox sessions may be used from any one thread at a time.
unsafe impl Send for VtDecoder {}

impl VtDecoder {
    pub fn new(codec: Codec) -> Result<Self> {
        let sets = vec![Vec::new(); if codec == Codec::H265 { 3 } else { 2 }];
        Ok(Self { codec, sets, session: None, data: Vec::new() })
    }

    /// Which parameter set a NAL unit is, if any.
    fn set_index(&self, nal: &[u8]) -> Option<usize> {
        match self.codec {
            Codec::H264 => match nal[0] & 31 {
                7 => Some(0),
                8 => Some(1),
                _ => None,
            },
            Codec::H265 => match hevc::nal_type(nal[0]) {
                t @ 32..=34 => Some(t as usize - 32),
                _ => None,
            },
        }
    }

    fn is_slice(&self, nal: &[u8]) -> bool {
        match self.codec {
            Codec::H264 => (1..=5).contains(&(nal[0] & 31)),
            Codec::H265 => hevc::nal_type(nal[0]) < 32,
        }
    }

    fn open(&mut self) -> Result<()> {
        self.session = None;
        ensure!(self.sets.iter().all(|s| !s.is_empty()), "no parameter sets yet");
        let sets: Vec<*const u8> = self.sets.iter().map(|s| s.as_ptr()).collect();
        let sizes: Vec<usize> = self.sets.iter().map(|s| s.len()).collect();
        // SAFETY: every pointer lives through the calls; what is created is
        // owned by the wrappers.
        unsafe {
            let mut format = Owned(null());
            let status = match self.codec {
                Codec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(null(), sets.len(), sets.as_ptr(), sizes.as_ptr(), 4, &mut format.0),
                Codec::H265 => CMVideoFormatDescriptionCreateFromHEVCParameterSets(null(), sets.len(), sets.as_ptr(), sizes.as_ptr(), 4, null(), &mut format.0),
            };
            check("reading the parameter sets", status)?;
            let nv12 = NV12 as i32;
            let number = Owned(CFNumberCreate(null(), CF_NUMBER_SINT32, (&nv12 as *const i32).cast()));
            let (keys, values) = ([kCVPixelBufferPixelFormatTypeKey], [number.0]);
            let attrs = Owned(CFDictionaryCreate(null(), keys.as_ptr(), values.as_ptr(), 1, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks));
            let callback = OutputCallback { call: on_picture, refcon: null_mut() };
            let mut session = Owned(null());
            check("opening the decoder", VTDecompressionSessionCreate(null(), format.0, null(), attrs.0, &callback, &mut session.0))?;
            let _ = VTSessionSetProperty(session.0, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
            self.session = Some(Session { session, format });
        }
        Ok(())
    }
}

extern "C" fn on_picture(_: *mut c_void, frame: *mut c_void, status: i32, _flags: u32, image: Ref, _pts: CMTime, _duration: CMTime) {
    // SAFETY: `frame` is the Target of the decode call that is waiting for this.
    let target = unsafe { &mut *frame.cast::<Target>() };
    target.result = Some(if status != 0 {
        check("decoding", status)
    } else if image.is_null() {
        Err(anyhow!("no picture"))
    } else {
        read(image, target.out)
    });
}

fn read(image: Ref, out: &mut YuvFrame) -> Result<()> {
    // SAFETY: a pixel buffer that lives through the callback, read while locked.
    unsafe {
        let kind = CVPixelBufferGetPixelFormatType(image);
        ensure!(kind == NV12, "pictures in format {kind:#x}");
        check("reading the picture", CVPixelBufferLockBaseAddress(image, READ_ONLY))?;
        let (w, h) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
        let (uv_width, uv_rows) = (w.div_ceil(2) * 2, h.div_ceil(2));
        out.width = w as u32;
        out.height = h as u32;
        copy(CVPixelBufferGetBaseAddressOfPlane(image, 0), CVPixelBufferGetBytesPerRowOfPlane(image, 0), w, h, &mut out.y);
        copy(CVPixelBufferGetBaseAddressOfPlane(image, 1), CVPixelBufferGetBytesPerRowOfPlane(image, 1), uv_width, uv_rows, &mut out.u);
        CVPixelBufferUnlockBaseAddress(image, READ_ONLY);
        out.v.clear();
        out.y_stride = w;
        out.uv_stride = uv_width;
        out.nv12 = true;
    }
    Ok(())
}

/// # Safety
/// `from` has `rows` rows of `stride` >= `width` bytes.
unsafe fn copy(from: *const u8, stride: usize, width: usize, rows: usize, to: &mut Vec<u8>) {
    to.clear();
    to.reserve(width * rows);
    for row in 0..rows {
        to.extend_from_slice(std::slice::from_raw_parts(from.add(row * stride), width));
    }
}

impl VideoDecoder for VtDecoder {
    fn name(&self) -> &'static str {
        "VideoToolbox"
    }

    fn decode(&mut self, annex_b: &[u8], out: &mut YuvFrame) -> Result<bool> {
        let mut changed = false;
        self.data.clear();
        for nal in hevc::nals(annex_b).into_iter().filter(|n| n.len() > 2) {
            if let Some(i) = self.set_index(nal) {
                if self.sets[i] != nal {
                    self.sets[i] = nal.to_vec();
                    changed = true;
                }
            } else if self.is_slice(nal) {
                // VideoToolbox wants lengths where the stream has start codes.
                self.data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                self.data.extend_from_slice(nal);
            }
        }
        if changed || self.session.is_none() {
            self.open()?;
        }
        let Some(session) = &self.session else { bail!("no decoder") };
        if self.data.is_empty() {
            return Ok(false);
        }
        let mut target = Target { out, result: None };
        // SAFETY: the block buffer owns a copy of the data; `target` outlives
        // the call, which is synchronous (no flags: the callback has run by
        // the time it returns).
        let status = unsafe {
            let len = self.data.len();
            let mut block = Owned(null());
            check("making a buffer", CMBlockBufferCreateWithMemoryBlock(null(), null_mut(), len, null(), null(), 0, len, ASSURE_MEMORY_NOW, &mut block.0))?;
            check("filling the buffer", CMBlockBufferReplaceDataBytes(self.data.as_ptr().cast(), block.0, 0, len))?;
            let mut sample = Owned(null());
            check("making a sample", CMSampleBufferCreateReady(null(), block.0, session.format.0, 1, 0, null(), 1, &len, &mut sample.0))?;
            VTDecompressionSessionDecodeFrame(session.session.0, sample.0, 0, (&mut target as *mut Target).cast(), null_mut())
        };
        let result = target.result.take();
        if status != 0 {
            // (A session can be lost, e.g. after sleep: a new one next time.)
            self.session = None;
            check("decoding", status)?;
        }
        match result {
            Some(r) => r.map(|()| true),
            None => Ok(false),
        }
    }
}
