//! The stream in a window: winit + wgpu. Decoded I420 planes go up as three
//! R8 textures and a shader converts them (BT.709 limited range, what the
//! host encodes). Input is turned into packets by `luma_stream::input`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use luma_stream::input::{modifiers, mouse_button, InputFeedback, InputState, MouseMode, Rect};
use luma_stream::keymap::vk_for_code;
use luma_stream::{DecodedFrame, FrameSink, InputSender, Session, SessionEvent, StreamOptions};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

use crate::gamepad::{self, PadCommand};
use crate::{handle_event, outcome_code, print_report, Outcome, START_TIMEOUT};

pub enum UserEvent {
    NewFrame,
    Session(SessionEvent),
}

/// Keeps only the newest decoded picture; the window shows it as soon as it can.
struct WindowSink {
    latest: Mutex<Option<DecodedFrame>>,
    pending: AtomicBool,
    proxy: EventLoopProxy<UserEvent>,
}

impl FrameSink for WindowSink {
    fn on_frame(&self, frame: DecodedFrame) {
        if let Ok(mut latest) = self.latest.lock() {
            *latest = Some(frame);
        }
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.proxy.send_event(UserEvent::NewFrame);
        }
    }
}

pub fn run(rt: tokio::runtime::Runtime, opts: StreamOptions, seconds: Option<Duration>) -> Result<u8> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build().context("creating the event loop")?;
    let proxy = event_loop.create_proxy();
    let sink = Arc::new(WindowSink { latest: Mutex::new(None), pending: AtomicBool::new(false), proxy: proxy.clone() });

    let started = Instant::now();
    let mut session = rt.block_on(Session::start(opts, sink.clone()))?;
    let mut events = session.take_events();
    rt.spawn(async move {
        while let Some(event) = events.recv().await {
            if proxy.send_event(UserEvent::Session(event)).is_err() {
                break;
            }
        }
    });

    let input_state = Arc::new(Mutex::new(InputState::new()));
    let sender = session.input();
    let (pad_tx, pad_rx) = std_mpsc::channel();
    let pad_thread = {
        let input_state = input_state.clone();
        let sender = sender.clone();
        std::thread::Builder::new().name("controllers".into()).spawn(move || gamepad::run(input_state, sender, pad_rx))?
    };

    let mut app = App {
        sink,
        session: &session,
        sender,
        input: input_state,
        pad_tx: pad_tx.clone(),
        window: None,
        gpu: None,
        started,
        up_at: None,
        seconds,
        outcome: None,
        captured: false,
        fullscreen: false,
        keys: HashSet::new(),
        video_rect: Rect { left: 0.0, top: 0.0, width: 0.0, height: 0.0 },
    };
    let run_result = event_loop.run_app(&mut app);
    let outcome = app.outcome.take().unwrap_or(Outcome::Done);
    let up_at = app.up_at;
    drop(app);

    let _ = pad_tx.send(PadCommand::Stop);
    let _ = pad_thread.join();
    rt.block_on(session.stop());
    run_result.context("event loop")?;
    let report = session.stats().report();
    print_report(&report, up_at.map(|t| t.elapsed()), true);
    Ok(outcome_code(&outcome))
}

struct App<'s> {
    sink: Arc<WindowSink>,
    session: &'s Session,
    sender: InputSender,
    input: Arc<Mutex<InputState>>,
    pad_tx: std_mpsc::Sender<PadCommand>,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    started: Instant,
    up_at: Option<Instant>,
    seconds: Option<Duration>,
    outcome: Option<Outcome>,
    captured: bool,
    fullscreen: bool,
    keys: HashSet<KeyCode>,
    video_rect: Rect,
}

impl App<'_> {
    fn finish(&mut self, event_loop: &ActiveEventLoop, outcome: Outcome) {
        if self.outcome.is_none() {
            self.outcome = Some(outcome);
        }
        event_loop.exit();
    }

    fn deadline(&self) -> Instant {
        match (self.up_at, self.seconds) {
            (Some(up), Some(s)) => up + s,
            (Some(_), None) => Instant::now() + Duration::from_secs(3600),
            (None, _) => self.started + START_TIMEOUT,
        }
    }

    fn modifiers(&self) -> u8 {
        let has = |a: KeyCode, b: KeyCode| self.keys.contains(&a) || self.keys.contains(&b);
        let mut m = 0;
        if has(KeyCode::ShiftLeft, KeyCode::ShiftRight) {
            m |= modifiers::SHIFT;
        }
        if has(KeyCode::ControlLeft, KeyCode::ControlRight) {
            m |= modifiers::CTRL;
        }
        if has(KeyCode::AltLeft, KeyCode::AltRight) {
            m |= modifiers::ALT;
        }
        if has(KeyCode::SuperLeft, KeyCode::SuperRight) {
            m |= modifiers::META;
        }
        m
    }

    fn with_input<R>(&self, f: impl FnOnce(&mut InputState) -> R) -> Option<R> {
        self.input.lock().ok().map(|mut i| f(&mut i))
    }

    fn set_captured(&mut self, captured: bool) {
        let Some(window) = self.window.clone() else { return };
        if captured == self.captured {
            return;
        }
        if captured {
            let grabbed = window.set_cursor_grab(CursorGrabMode::Locked).or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined));
            if let Err(e) = grabbed {
                log::warn!("couldn't capture the mouse: {e}");
                return;
            }
            window.set_cursor_visible(false);
            self.with_input(|i| i.mouse_mode = MouseMode::Relative);
            window.set_title("Luma Arcade (Ctrl+Alt+Shift+Q releases the mouse)");
        } else {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
            self.with_input(|i| i.mouse_mode = MouseMode::Follow);
            window.set_title("Luma Arcade");
        }
        self.captured = captured;
    }

    fn release_keys(&mut self) {
        self.keys.clear();
        if let Some(packets) = self.with_input(|i| i.raise_all_keys()) {
            self.sender.send_all(packets);
        }
    }

    fn update_video_rect(&mut self) {
        let (Some(window), Some(gpu)) = (&self.window, &self.gpu) else { return };
        let size = window.inner_size();
        self.video_rect = letterbox(size.width, size.height, gpu.frame_size.0, gpu.frame_size.1);
    }

    fn on_key(&mut self, code: KeyCode, down: bool) {
        if down {
            self.keys.insert(code);
        } else {
            self.keys.remove(&code);
        }
        let mods = self.modifiers();
        if down && code == KeyCode::F11 {
            self.toggle_fullscreen();
            return;
        }
        if down && code == KeyCode::KeyQ && mods & (modifiers::CTRL | modifiers::ALT | modifiers::SHIFT) == (modifiers::CTRL | modifiers::ALT | modifiers::SHIFT) {
            self.set_captured(false);
            self.release_keys();
            return;
        }
        let Some(vk) = vk_for_code(&format!("{code:?}")) else { return };
        if let Some(Some(packet)) = self.with_input(|i| i.key(down, vk, mods)) {
            self.sender.send(packet);
        }
    }

    fn toggle_fullscreen(&mut self) {
        let Some(window) = &self.window else { return };
        self.fullscreen = !self.fullscreen;
        window.set_fullscreen(self.fullscreen.then_some(Fullscreen::Borderless(None)));
    }

    fn render(&mut self) {
        let frame = self.sink.latest.lock().ok().and_then(|mut l| l.take());
        let (Some(window), Some(gpu)) = (&self.window, &mut self.gpu) else { return };
        let received = frame.as_ref().map(|f| f.received_at);
        let resized = match &frame {
            Some(f) => gpu.upload(f),
            None => false,
        };
        let size = window.inner_size();
        if gpu.present(size.width, size.height) {
            if let Some(received) = received {
                self.session.stats().record_presented(received, Instant::now());
            }
        }
        if resized {
            self.update_video_rect();
        }
    }
}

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

impl ApplicationHandler<UserEvent> for App<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes().with_title("Luma Arcade").with_inner_size(LogicalSize::new(1280.0, 720.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => return self.finish(event_loop, Outcome::Failed(format!("creating the window: {e}"))),
        };
        match pollster::block_on(Gpu::new(window.clone())) {
            Ok(gpu) => self.gpu = Some(gpu),
            Err(e) => return self.finish(event_loop, Outcome::Failed(format!("graphics: {e:#}"))),
        }
        self.window = Some(window);
        self.update_video_rect();
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.deadline()));
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::NewFrame => {
                self.sink.pending.store(false, Ordering::Release);
                self.render();
            }
            UserEvent::Session(event) => {
                match &event {
                    SessionEvent::ConnectionComplete(cc) => {
                        self.with_input(|i| i.set_streamer_size(cc.width, cc.height));
                    }
                    SessionEvent::Feedback(InputFeedback::Rumble { host_slot, low, high }) => {
                        let _ = self.pad_tx.send(PadCommand::Rumble { host_slot: *host_slot, low: *low, high: *high });
                    }
                    SessionEvent::HdrMode(on) => log::info!("host HDR mode: {on}"),
                    _ => {}
                }
                if let Some(outcome) = handle_event(&event, &mut self.up_at) {
                    self.finish(event_loop, outcome);
                }
                event_loop.set_control_flow(ControlFlow::WaitUntil(self.deadline()));
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if Instant::now() >= self.deadline() {
            let outcome = if self.up_at.is_some() {
                Outcome::Done
            } else {
                Outcome::Failed(format!("the stream didn't start within {} s", START_TIMEOUT.as_secs()))
            };
            self.finish(event_loop, outcome);
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.deadline()));
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.finish(event_loop, Outcome::Done),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.update_video_rect();
                self.render();
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::Focused(false) => {
                self.release_keys();
                self.set_captured(false);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.on_key(code, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::CursorMoved { position: PhysicalPosition { x, y }, .. } => {
                if !self.captured {
                    let rect = self.video_rect;
                    if let Some(Some(packet)) = self.with_input(|i| i.mouse_position(x, y, &rect)) {
                        self.sender.send(packet);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let down = state == ElementState::Pressed;
                if down && button == MouseButton::Left && !self.captured {
                    self.set_captured(true);
                }
                let b = match button {
                    MouseButton::Left => mouse_button::LEFT,
                    MouseButton::Right => mouse_button::RIGHT,
                    MouseButton::Middle => mouse_button::MIDDLE,
                    MouseButton::Back => mouse_button::X1,
                    MouseButton::Forward => mouse_button::X2,
                    MouseButton::Other(_) => return,
                };
                if let Some(packet) = self.with_input(|i| i.mouse_button(down, b)) {
                    self.sender.send(packet);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // To browser WheelEvent terms (+deltaY = scroll down, 120 per notch).
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x as f64 * 120.0, -y as f64 * 120.0),
                    MouseScrollDelta::PixelDelta(p) => (-p.x, -p.y),
                };
                if let Some(Some(packet)) = self.with_input(|i| i.wheel(dx, dy)) {
                    self.sender.send(packet);
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            if self.captured {
                let rect = self.video_rect;
                if let Some(Some(packet)) = self.with_input(|i| i.mouse_move(dx, dy, &rect)) {
                    self.sender.send(packet);
                }
            }
        }
    }
}

// -- renderer self-test (no server): a generated picture for a few seconds

struct SelfTest {
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    until: Instant,
    frames: u64,
    error: Option<String>,
}

/// Opens the window and draws colour bars, to check the GPU path on this PC.
pub fn self_test(seconds: Duration) -> Result<u8> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let mut app = SelfTest { window: None, gpu: None, until: Instant::now() + seconds, frames: 0, error: None };
    event_loop.run_app(&mut app)?;
    if let Some(e) = app.error {
        anyhow::bail!(e);
    }
    println!("renderer self-test: presented {} frames in {:.1} s", app.frames, seconds.as_secs_f64());
    Ok(0)
}

/// 75% colour bars in BT.709 limited-range I420.
pub fn color_bars(width: u32, height: u32) -> luma_stream::decoder::YuvFrame {
    // (Y, U, V) for white, yellow, cyan, green, magenta, red, blue.
    const BARS: [(u8, u8, u8); 7] =
        [(180, 128, 128), (168, 44, 136), (145, 147, 44), (133, 63, 52), (63, 193, 204), (51, 109, 212), (28, 212, 120)];
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let bar = |x: u32, w: u32| BARS[(x as usize * BARS.len() / w as usize).min(BARS.len() - 1)];
    let mut f = luma_stream::decoder::YuvFrame {
        width,
        height,
        y: vec![0; (width * height) as usize],
        u: vec![0; (cw * ch) as usize],
        v: vec![0; (cw * ch) as usize],
        y_stride: width as usize,
        uv_stride: cw as usize,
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

impl ApplicationHandler<UserEvent> for SelfTest {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes().with_title("Luma Arcade").with_inner_size(LogicalSize::new(960.0, 540.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.error = Some(format!("creating the window: {e}"));
                return event_loop.exit();
            }
        };
        match pollster::block_on(Gpu::new(window.clone())) {
            Ok(mut gpu) => {
                let now = Instant::now();
                let frame = DecodedFrame { yuv: color_bars(1280, 720), received_at: now, decoded_at: now, rtp_timestamp: 0 };
                gpu.upload(&frame);
                self.gpu = Some(gpu);
            }
            Err(e) => {
                self.error = Some(format!("graphics: {e:#}"));
                return event_loop.exit();
            }
        }
        self.window = Some(window);
        event_loop.set_control_flow(ControlFlow::Poll);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if Instant::now() >= self.until {
            return event_loop.exit();
        }
        if let (Some(window), Some(gpu)) = (&self.window, &mut self.gpu) {
            let size = window.inner_size();
            if gpu.present(size.width, size.height) {
                self.frames += 1;
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let WindowEvent::CloseRequested = event {
            event_loop.exit();
        }
    }
}

// -- rendering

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
    // BT.709, limited range.
    let y = (textureSample(tex_y, samp, in.uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    let u = (textureSample(tex_u, samp, in.uv).r - 128.0 / 255.0) * (255.0 / 224.0);
    let v = (textureSample(tex_v, samp, in.uv).r - 128.0 / 255.0) * (255.0 / 224.0);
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
    v: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    planes: Option<Planes>,
    frame_size: (u32, u32),
}

impl Gpu {
    async fn new(window: Arc<Window>) -> Result<Gpu> {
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
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
                entry_point: Some("fs"),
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
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yuv"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Ok(Gpu { surface, device, queue, config, pipeline, layout, sampler, planes: None, frame_size: (0, 0) })
    }

    fn plane(&self, label: &str, w: u32, h: u32) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }

    /// Uploads a picture; returns true when its size changed.
    fn upload(&mut self, frame: &DecodedFrame) -> bool {
        let yuv = &frame.yuv;
        if yuv.width == 0 || yuv.height == 0 {
            return false;
        }
        let (cw, ch) = yuv.chroma_size();
        let resized = self.frame_size != (yuv.width, yuv.height) || self.planes.is_none();
        if resized {
            let y = self.plane("y", yuv.width, yuv.height);
            let u = self.plane("u", cw, ch);
            let v = self.plane("v", cw, ch);
            let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
            let (vy, vu, vv) = (view(&y), view(&u), view(&v));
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
            let needed = stride * (h as usize - 1) + w as usize;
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
        write(&planes.v, &yuv.v, yuv.uv_stride, cw, ch);
        resized
    }

    /// Draws the current picture; returns true when a frame was presented.
    fn present(&mut self, width: u32, height: u32) -> bool {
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
                    pass.set_pipeline(&self.pipeline);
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
