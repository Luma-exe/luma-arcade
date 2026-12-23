//! wgpu rendering of decoded pictures: I420 as three R8 textures, NV12 as an
//! R8 and an RG8 one, converted
//! to RGB in a shader (BT.709 limited range, what the host encodes).

use std::sync::Arc;

use anyhow::{Context, Result};
use luma_stream::decoder::YuvFrame;
use luma_stream::input::Rect;
use luma_stream::DecodedFrame;
use winit::window::Window;

/// Where a `fw`x`fh` picture goes in a `ww`x`wh` window (aspect kept).
pub fn letterbox(ww: u32, wh: u32, fw: u32, fh: u32) -> Rect {
    let (ww, wh) = (ww as f64, wh as f64);
    if fw == 0 || fh == 0 || ww <= 0.0 || wh <= 0.0 {
        return Rect { left: 0.0, top: 0.0, width: ww, height: wh };
    }
    let scale = (ww / fw as f64).min(wh / fh as f64);
    let (w, h) = ((fw as f64 * scale).round(), (fh as f64 * scale).round());
    Rect { left: ((ww - w) / 2.0).floor(), top: ((wh - h) / 2.0).floor(), width: w, height: h }
}

/// 75% colour bars in BT.709 limited-range I420.
pub fn color_bars(width: u32, height: u32) -> YuvFrame {
    // (Y, U, V) for white, yellow, cyan, green, magenta, red, blue.
    const BARS: [(u8, u8, u8); 7] =
        [(180, 128, 128), (168, 44, 136), (145, 147, 44), (133, 63, 52), (63, 193, 204), (51, 109, 212), (28, 212, 120)];
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let bar = |x: u32, w: u32| BARS[(x as usize * BARS.len() / w as usize).min(BARS.len() - 1)];
    let mut f = YuvFrame {
        width,
        height,
        y: vec![0; (width * height) as usize],
        u: vec![0; (cw * ch) as usize],
        v: vec![0; (cw * ch) as usize],
        y_stride: width as usize,
        uv_stride: cw as usize,
        nv12: false,
    };
    for row in 0..height {
        for x in 0..width {
            f.y[(row * width + x) as usize] = bar(x, width).0;
        }
    }
    for row in 0..ch {
        for x in 0..cw {
            let (_, u, v) = bar(x, cw);
            f.u[(row * cw + x) as usize] = u;
            f.v[(row * cw + x) as usize] = v;
        }
    }
    f
}


const SHADER: &str = r#"
struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    // One triangle that covers the viewport.
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: Out;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;

@fragment
fn fs(in: Out) -> @location(0) vec4<f32> {
    return color(textureSample(tex_y, samp, in.uv).r, textureSample(tex_u, samp, in.uv).r, textureSample(tex_v, samp, in.uv).r);
}

// NV12: tex_u has U and V together.
@fragment
fn fs_nv12(in: Out) -> @location(0) vec4<f32> {
    let uv = textureSample(tex_u, samp, in.uv).rg;
    return color(textureSample(tex_y, samp, in.uv).r, uv.x, uv.y);
}

fn color(sy: f32, su: f32, sv: f32) -> vec4<f32> {
    // BT.709, limited range.
    let y = (sy - 16.0 / 255.0) * (255.0 / 219.0);
    let u = (su - 128.0 / 255.0) * (255.0 / 224.0);
    let v = (sv - 128.0 / 255.0) * (255.0 / 224.0);
    let rgb = vec3<f32>(
        y + 1.5748 * v,
        y - 0.1873 * u - 0.4681 * v,
        y + 1.8556 * u,
    );
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

struct Planes {
    y: wgpu::Texture,
    u: wgpu::Texture,
    /// None for NV12, whose `u` has both.
    v: Option<wgpu::Texture>,
    bind_group: wgpu::BindGroup,
}

pub struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    pipeline_nv12: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    planes: Option<Planes>,
    pub frame_size: (u32, u32),
}

impl Gpu {
    pub async fn new(window: Arc<Window>) -> Result<Gpu> {
        // (Without Vulkan, OpenGL on Linux needs to know the display.)
        #[cfg(target_os = "linux")]
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle(Box::new(window.clone())));
        #[cfg(not(target_os = "linux"))]
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let surface = instance.create_surface(window.clone()).context("creating the surface")?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                ..Default::default()
            })
            .await
            .context("no graphics adapter")?;
        log::info!("graphics: {} ({:?})", adapter.get_info().name, adapter.get_info().backend);
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor { label: Some("luma"), ..Default::default() })
            .await
            .context("creating the device")?;

        let size = window.inner_size();
        let caps = surface.get_capabilities(&adapter);
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("the surface isn't supported by this adapter")?;
        // The shader writes gamma-encoded values: use a non-sRGB target.
        if let Some(f) = caps.formats.iter().find(|f| f.remove_srgb_suffix() == **f) {
            config.format = *f;
        }
        config.present_mode = [wgpu::PresentMode::Immediate, wgpu::PresentMode::Mailbox, wgpu::PresentMode::Fifo]
            .into_iter()
            .find(|m| caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
        config.desired_maximum_frame_latency = 1;
        log::info!("present mode {:?}, format {:?}", config.present_mode, config.format);
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let make_pipeline = |entry| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let (pipeline, pipeline_nv12) = (make_pipeline("fs"), make_pipeline("fs_nv12"));
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yuv"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Ok(Gpu { surface, device, queue, config, pipeline, pipeline_nv12, layout, sampler, planes: None, frame_size: (0, 0) })
    }

    fn plane(&self, label: &str, w: u32, h: u32, format: wgpu::TextureFormat) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }

    /// Uploads a picture; returns true when its size changed.
    pub fn upload(&mut self, frame: &DecodedFrame) -> bool {
        let yuv = &frame.yuv;
        if yuv.width == 0 || yuv.height == 0 {
            return false;
        }
        let (cw, ch) = yuv.chroma_size();
        let resized = self.frame_size != (yuv.width, yuv.height) || self.planes.is_none();
        if resized || self.planes.as_ref().is_some_and(|p| p.v.is_none() != yuv.nv12) {
            use wgpu::TextureFormat::{R8Unorm, Rg8Unorm};
            let y = self.plane("y", yuv.width, yuv.height, R8Unorm);
            let u = self.plane("u", cw, ch, if yuv.nv12 { Rg8Unorm } else { R8Unorm });
            let v = (!yuv.nv12).then(|| self.plane("v", cw, ch, R8Unorm));
            let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
            let (vy, vu, vv) = (view(&y), view(&u), view(v.as_ref().unwrap_or(&u)));
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("yuv"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&vy) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&vu) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&vv) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                ],
            });
            self.planes = Some(Planes { y, u, v, bind_group });
            self.frame_size = (yuv.width, yuv.height);
        }
        let planes = self.planes.as_ref().expect("planes");
        let write = |tex: &wgpu::Texture, data: &[u8], stride: usize, w: u32, h: u32| {
            let needed = stride * (h as usize - 1) + (w * tex.format().block_copy_size(None).unwrap_or(1)) as usize;
            if data.len() < needed {
                return;
            }
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: Some(h) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        };
        write(&planes.y, &yuv.y, yuv.y_stride, yuv.width, yuv.height);
        write(&planes.u, &yuv.u, yuv.uv_stride, cw, ch);
        if let Some(v) = &planes.v {
            write(v, &yuv.v, yuv.uv_stride, cw, ch);
        }
        resized
    }

    /// Connects to the window anew, at the same size (see
    /// `StreamView::layer_added`).
    pub fn reconnect(&mut self) {
        self.surface.configure(&self.device, &self.config);
    }

    /// Draws the current picture; returns true when a frame was presented.
    pub fn present(&mut self, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        if self.config.width != width || self.config.height != height {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
        }
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => t,
            wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                self.queue.present(t);
                self.surface.configure(&self.device, &self.config);
                return false;
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return false;
            }
            _ => return false,
        };
        let view = texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(planes) = &self.planes {
                let r = letterbox(width, height, self.frame_size.0, self.frame_size.1);
                if r.width >= 1.0 && r.height >= 1.0 {
                    pass.set_viewport(r.left as f32, r.top as f32, r.width as f32, r.height as f32, 0.0, 1.0);
                    pass.set_pipeline(if planes.v.is_none() { &self.pipeline_nv12 } else { &self.pipeline });
                    pass.set_bind_group(0, &planes.bind_group, &[]);
                    pass.draw(0..3, 0..1);
                }
            }
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(texture);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_keeps_aspect() {
        let r = letterbox(1920, 1200, 1920, 1080);
        assert_eq!((r.left, r.top, r.width, r.height), (0.0, 60.0, 1920.0, 1080.0));
        let r = letterbox(1000, 1000, 1920, 1080);
        assert_eq!(r.width, 1000.0);
        assert_eq!(r.left, 0.0);
    }
}

