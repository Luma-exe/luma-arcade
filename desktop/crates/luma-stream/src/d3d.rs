//! What the two graphics card decoders (`mf`, `dxva`) share: a Direct3D 11
//! device on the right card, and getting pictures back from it.

use anyhow::{anyhow, ensure, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};

use crate::decoder::YuvFrame;

/// What `f` makes on the first graphics card where it works, leaving out the
/// first `first` cards (for testing).
pub unsafe fn first_adapter<T>(first: u32, mut f: impl FnMut(&IDXGIAdapter1) -> Result<T>) -> Result<T> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1().context("DXGI")?;
    let mut last = anyhow!("no graphics card");
    for i in first.. {
        let Ok(adapter) = factory.EnumAdapters1(i) else { break };
        let Ok(desc) = adapter.GetDesc1() else { continue };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let name = String::from_utf16_lossy(&desc.Description);
        let name = name.trim_end_matches('\0');
        match f(&adapter) {
            Ok(d) => {
                log::info!("video decoding on {name}");
                return Ok(d);
            }
            Err(e) => last = e.context(name.to_string()),
        }
    }
    Err(last)
}

pub unsafe fn video_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    D3D11CreateDevice(
        adapter,
        D3D_DRIVER_TYPE_UNKNOWN,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut context),
    )
    .context("Direct3D 11")?;
    let device: ID3D11Device = device.context("no device")?;
    let context: ID3D11DeviceContext = context.context("no device context")?;
    let _ = context.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
    Ok((device, context))
}

/// Copies decoded pictures into memory.
pub struct Readback {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Readback {
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
        Self { device, context, staging: None }
    }

    /// The `visible` part (x, y, width, height) of an NV12 texture.
    pub unsafe fn read(&mut self, texture: &ID3D11Texture2D, index: u32, visible: (u32, u32, u32, u32), out: &mut YuvFrame) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        ensure!(desc.Format == DXGI_FORMAT_NV12, "not NV12");
        let (x, y, w, h) = visible;
        ensure!(w > 0 && h > 0 && x + w <= desc.Width && y + h <= desc.Height, "a {w}x{h} picture in a {}x{} texture", desc.Width, desc.Height);
        if !matches!(&self.staging, Some((_, sw, sh)) if (*sw, *sh) == (desc.Width, desc.Height)) {
            let want = D3D11_TEXTURE2D_DESC {
                ArraySize: 1,
                MipLevels: 1,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut t = None;
            self.device.CreateTexture2D(&want, None, Some(&mut t))?;
            self.staging = Some((t.context("no staging texture")?, desc.Width, desc.Height));
        }
        let (staging, ..) = self.staging.as_ref().expect("staging");
        self.context.CopySubresourceRegion(staging, 0, 0, 0, 0, texture, index, None);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).context("reading the picture back")?;
        let pitch = map.RowPitch as usize;
        // Chroma rows are pairs, so an odd width still has a whole pair.
        let (cw, ch) = (w.div_ceil(2) as usize * 2, h.div_ceil(2) as usize);
        let base = map.pData as *const u8;
        let copy = |dst: &mut Vec<u8>, first_row: usize, left: usize, width: usize, rows: usize| {
            dst.clear();
            dst.reserve(width * rows);
            for row in 0..rows {
                // SAFETY: the visible area was checked against the texture's size.
                dst.extend_from_slice(std::slice::from_raw_parts(base.add((first_row + row) * pitch + left), width));
            }
        };
        copy(&mut out.y, y as usize, x as usize, w as usize, h as usize);
        copy(&mut out.u, desc.Height as usize + y as usize / 2, x as usize / 2 * 2, cw, ch);
        self.context.Unmap(staging, 0);
        out.v.clear();
        out.nv12 = true;
        out.width = w;
        out.height = h;
        out.y_stride = w as usize;
        out.uv_stride = cw;
        Ok(())
    }
}
