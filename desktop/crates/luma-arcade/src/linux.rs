//! The web views on Linux run on GTK, which has its own events: they are
//! handled between winit's.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::Window;
use wry::dpi::{PhysicalPosition, PhysicalSize};

/// How long GTK's events may wait.
const PUMP_EVERY: Duration = Duration::from_millis(8);

/// Before the event loop starts.
pub fn prepare() -> Result<()> {
    std::env::set_var("GDK_BACKEND", "x11");
    // WebKit's faster way of drawing leaves the page blank with some graphics drivers.
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
    gtk::init().context("starting GTK (is there an X11 or XWayland display?)")?;
    // GTK's and WebKit's X errors would otherwise come up in winit's calls.
    winit::platform::x11::register_xlib_error_hook(Box::new(|_, _| true));
    Ok(())
}

pub fn pump() {
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
}

pub fn wake_soon(event_loop: &ActiveEventLoop) {
    let soon = Instant::now() + PUMP_EVERY;
    let wake = match event_loop.control_flow() {
        ControlFlow::WaitUntil(at) => at.min(soon),
        _ => soon,
    };
    event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
}

pub fn full_size(window: &Window) -> wry::Rect {
    let size = window.inner_size();
    wry::Rect { position: PhysicalPosition::new(0, 0).into(), size: PhysicalSize::new(size.width, size.height).into() }
}
