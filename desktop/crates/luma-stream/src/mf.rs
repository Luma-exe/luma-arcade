//! H.264 decoding on the graphics card: Windows' own decoder (Media
//! Foundation) on a Direct3D 11 device, read back as NV12.
//!
//! mfplat.dll is loaded by hand, because Windows N editions and some servers
//! don't have it and the app must still start there.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, ensure, Context, Result};
use windows::core::{s, w, Interface, HRESULT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

use crate::d3d::Readback;
use crate::decoder::{VideoDecoder, YuvFrame};

type Create = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;

struct Mf {
    media_type: Create,
    sample: Create,
    buffer: unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT,
    manager: unsafe extern "system" fn(*mut u32, *mut *mut c_void) -> HRESULT,
}

/// Media Foundation's entry points, started once for the whole process.
fn mf() -> Result<&'static Mf> {
    static MF: OnceLock<std::result::Result<Mf, String>> = OnceLock::new();
    MF.get_or_init(|| load().map_err(|e| format!("{e:#}"))).as_ref().map_err(|e| anyhow!("{e}"))
}

fn load() -> Result<Mf> {
    // SAFETY: the signatures are mfapi.h's; the library is never unloaded.
    unsafe {
        let dll = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).context("Media Foundation isn't installed")?;
        macro_rules! entry {
            ($name:literal) => {
                std::mem::transmute(GetProcAddress(dll, s!($name)).context(concat!("no ", $name))?)
            };
        }
        let startup: unsafe extern "system" fn(u32, u32) -> HRESULT = entry!("MFStartup");
        startup(MF_VERSION, MFSTARTUP_LITE).ok().context("MFStartup")?;
        Ok(Mf {
            media_type: entry!("MFCreateMediaType"),
            sample: entry!("MFCreateSample"),
            buffer: entry!("MFCreateMemoryBuffer"),
            manager: entry!("MFCreateDXGIDeviceManager"),
        })
    }
}

/// Runs a creating function and takes ownership of what it returned.
fn created<T: Interface>(f: impl FnOnce(*mut *mut c_void) -> HRESULT) -> Result<T> {
    let mut p = std::ptr::null_mut();
    f(&mut p).ok()?;
    ensure!(!p.is_null(), "nothing was created");
    // SAFETY: on success `p` is a new reference to a `T`.
    Ok(unsafe { T::from_raw(p) })
}

pub struct MfDecoder {
    transform: IMFTransform,
    readback: Readback,
    _manager: IMFDXGIDeviceManager,
    mf: &'static Mf,
    /// The visible part of the picture: x, y, width, height.
    visible: (u32, u32, u32, u32),
    /// Access units given to the decoder; also their timestamps.
    fed: i64,
}

// SAFETY: every object here is free-threaded (Media Foundation in the MTA,
// Direct3D 11 with multithread protection) and only used through `&mut self`.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    /// The first graphics card that decodes H.264.
    pub fn new() -> Result<Self> {
        Self::from_adapter(0)
    }

    /// The same, leaving out the first `first` graphics cards (for testing).
    pub fn from_adapter(first: u32) -> Result<Self> {
        let mf = mf()?;
        // SAFETY: plain COM calls. S_FALSE (already initialised) is fine, and
        // so is another apartment: the decoder works in both.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            crate::d3d::first_adapter(first, |adapter| Self::on(mf, adapter))
        }
    }

    unsafe fn on(mf: &'static Mf, adapter: &IDXGIAdapter1) -> Result<Self> {
        let (device, context) = crate::d3d::video_device(adapter)?;
        let video: ID3D11VideoDevice = device.cast().context("no video device")?;
        ensure!(video.CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_H264_VLD_NOFGT, DXGI_FORMAT_NV12)?.as_bool(), "it can't decode H.264");

        let mut token = 0;
        let manager: IMFDXGIDeviceManager = created(|p| (mf.manager)(&mut token, p))?;
        manager.ResetDevice(&device, token)?;

        let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).context("Windows has no H.264 decoder")?;
        let attributes = transform.GetAttributes()?;
        ensure!(attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0, "the decoder can't use Direct3D 11");
        // Every picture out as soon as it is in.
        attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
        transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        let input: IMFMediaType = created(|p| (mf.media_type)(p))?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        transform.SetInputType(0, &input, 0).context("input type")?;

        let mut d = MfDecoder { transform, readback: Readback::new(device, context), _manager: manager, mf, visible: (0, 0, 0, 0), fed: 0 };
        d.set_output()?;
        d.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        d.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok(d)
    }

    /// Takes NV12 output and notes the picture's size.
    unsafe fn set_output(&mut self) -> Result<()> {
        for i in 0.. {
            let t = self.transform.GetOutputAvailableType(0, i).context("no NV12 output")?;
            if t.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                continue;
            }
            self.transform.SetOutputType(0, &t, 0).context("output type")?;
            let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            self.visible = (0, 0, (size >> 32) as u32, size as u32);
            // 1080p is coded as 1088 rows; this is the part to show.
            let mut area = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut(&mut area as *mut MFVideoArea as *mut u8, std::mem::size_of::<MFVideoArea>());
            if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None).is_ok() && area.Area.cx > 0 && area.Area.cy > 0 {
                self.visible = (area.OffsetX.value.max(0) as u32, area.OffsetY.value.max(0) as u32, area.Area.cx as u32, area.Area.cy as u32);
            }
            return Ok(());
        }
        unreachable!()
    }

    unsafe fn feed(&mut self, data: &[u8]) -> Result<()> {
        let len = u32::try_from(data.len())?;
        let buffer: IMFMediaBuffer = created(|p| (self.mf.buffer)(len, p))?;
        let mut to = std::ptr::null_mut();
        buffer.Lock(&mut to, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        let sample: IMFSample = created(|p| (self.mf.sample)(p))?;
        sample.AddBuffer(&buffer)?;
        self.fed += 1;
        sample.SetSampleTime(self.fed)?;
        sample.SetSampleDuration(1)?;
        self.transform.ProcessInput(0, &sample, 0).context("ProcessInput")
    }

    /// The next finished picture, if there is one.
    unsafe fn next(&mut self) -> Result<Option<IMFSample>> {
        // A new size makes it ask for a new output type first.
        for _ in 0..4 {
            let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, &mut out, &mut status);
            let [out] = out;
            let sample = ManuallyDrop::into_inner(out.pSample);
            drop(ManuallyDrop::into_inner(out.pEvents));
            match result {
                Ok(()) => return Ok(sample),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.set_output()?,
                Err(e) => return Err(e).context("ProcessOutput"),
            }
        }
        bail!("the output type keeps changing")
    }

    unsafe fn read(&mut self, sample: &IMFSample, out: &mut YuvFrame) -> Result<()> {
        // Not a texture means Windows decoded it on the processor, which
        // OpenH264 does with less delay.
        let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast().context("not decoded on the graphics card")?;
        let texture: ID3D11Texture2D = created(|p| match buffer.GetResource(&ID3D11Texture2D::IID, p) {
            Ok(()) => HRESULT(0),
            Err(e) => e.code(),
        })?;
        let index = buffer.GetSubresourceIndex()?;
        self.readback.read(&texture, index, self.visible, out)
    }
}

impl VideoDecoder for MfDecoder {
    fn name(&self) -> &'static str {
        "graphics card"
    }

    fn decode(&mut self, annex_b: &[u8], out: &mut YuvFrame) -> Result<bool> {
        // SAFETY: COM calls on objects this owns.
        unsafe {
            self.feed(annex_b)?;
            // Only the newest matters if there is ever more than one.
            let mut newest = None;
            while let Some(sample) = self.next()? {
                newest = Some(sample);
            }
            let Some(sample) = newest else { return Ok(false) };
            // It must be this access unit's picture: an older one means the
            // decoder holds pictures back, which is delay.
            let current = sample.GetSampleTime()? == self.fed;
            self.read(&sample, out)?;
            Ok(current)
        }
    }
}
