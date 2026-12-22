//! `--window`: one stream in a window, then the report.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use luma_stream::{DecodedFrame, StreamOptions};
use luma_view::render::Gpu;
use luma_view::{outcome_code, print_report, StreamEvent, StreamView, ViewOptions};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

pub fn run(rt: tokio::runtime::Runtime, opts: StreamOptions, seconds: Option<Duration>) -> Result<u8> {
    let event_loop = EventLoop::<StreamEvent>::with_user_event().build().context("creating the event loop")?;
    let proxy = event_loop.create_proxy();
    let mut app = App { rt: &rt, opts: Some(opts), seconds, proxy, view: None, error: None, finished: None };
    event_loop.run_app(&mut app).context("event loop")?;
    if let Some(e) = app.error {
        anyhow::bail!(e);
    }
    let finished = app.finished.take().context("no stream")?;
    print_report(&finished.report, finished.streamed, true);
    Ok(outcome_code(&finished.outcome))
}

struct App<'r> {
    rt: &'r tokio::runtime::Runtime,
    opts: Option<StreamOptions>,
    seconds: Option<Duration>,
    proxy: winit::event_loop::EventLoopProxy<StreamEvent>,
    view: Option<StreamView>,
    error: Option<String>,
    finished: Option<luma_view::Finished>,
}

impl App<'_> {
    fn after(&mut self, event_loop: &ActiveEventLoop) {
        let Some(view) = &mut self.view else { return };
        view.tick();
        if view.outcome().is_some() {
            let view = self.view.take().expect("view");
            self.finished = Some(view.close(self.rt));
            event_loop.exit();
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(view.deadline()));
        }
    }
}

impl ApplicationHandler<StreamEvent> for App<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Some(opts) = self.opts.take() else { return };
        let proxy = self.proxy.clone();
        let notify: luma_view::Notify = Arc::new(move |e| {
            let _ = proxy.send_event(e);
        });
        match StreamView::open(self.rt, event_loop, opts, notify, ViewOptions { seconds: self.seconds, ..Default::default() }) {
            Ok(view) => self.view = Some(view),
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                event_loop.exit();
            }
        }
        self.after(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: StreamEvent) {
        if let Some(view) = &mut self.view {
            view.handle(event);
        }
        self.after(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.after(event_loop);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let Some(view) = &mut self.view {
            view.window_event(event);
        }
        self.after(event_loop);
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let Some(view) = &mut self.view {
            view.device_event(event);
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
    let event_loop = EventLoop::<StreamEvent>::with_user_event().build()?;
    let mut app = SelfTest { window: None, gpu: None, until: Instant::now() + seconds, frames: 0, error: None };
    event_loop.run_app(&mut app)?;
    if let Some(e) = app.error {
        anyhow::bail!(e);
    }
    println!("renderer self-test: presented {} frames in {:.1} s", app.frames, seconds.as_secs_f64());
    Ok(0)
}

impl ApplicationHandler<StreamEvent> for SelfTest {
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
                let frame = DecodedFrame { yuv: luma_view::render::color_bars(1280, 720), received_at: now, decoded_at: now, rtp_timestamp: 0 };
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

