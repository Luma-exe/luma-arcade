//! Checks the quick controls layer without a server: colour bars as the
//! video, a small page over them, and whether what should show and take
//! clicks does. For a person or CI:
//! cargo run -p luma-arcade --example panel_check [seconds per step] [page address]
//! Prints each step ("STEP closed", "STEP open", ...) for screenshots, and on
//! a Mac asks the window itself who would get a click. Exit code 1: failed.

#[path = "../src/layer.rs"]
#[allow(dead_code)]
mod layer;
#[cfg(target_os = "linux")]
#[path = "../src/linux.rs"]
#[allow(dead_code)]
mod linux;
#[path = "../src/overlay.rs"]
#[allow(dead_code)]
mod overlay;

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use luma_stream::DecodedFrame;
use luma_view::render::{color_bars, Gpu};
use overlay::{Overlay, PageMessage};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};
use wry::WebContext;

const PAGE: &str = r#"<!DOCTYPE html><meta charset="utf-8"><style>
html,body{margin:0;background:transparent;font:16px sans-serif}
#handle{position:fixed;left:0;top:200px;width:60px;height:100px;background:#08f}
#panel{position:fixed;left:0;top:0;width:300px;height:100%;background:#ece9d8;display:none}
</style><div id="handle">handle</div><div id="panel">panel <input id="i"></div><script>
const app = window.chrome.webview, post = (m) => app.postMessage(JSON.stringify(m));
let open = false;
const layout = () => post(open
  ? { type: "layout", web: true, rects: [], cover: [[0, 0, 300, innerHeight]], dpr: devicePixelRatio }
  : { type: "layout", web: false, rects: [[0, 200, 60, 100]], dpr: devicePixelRatio });
app.addEventListener("message", (e) => {
  if (e.data.type !== "togglePanel") return;
  open = !open;
  panel.style.display = open ? "block" : "none";
  layout();
});
addEventListener("mousedown", (e) => post({ type: "key", down: true, key: 1000 + Math.round(e.clientX), modifiers: 0 }));
addEventListener("keydown", (e) => post({ type: "key", down: false, key: 2000 + e.keyCode, modifiers: 0 }));
post({ type: "ready", version: 2 });
layout();
</script>"#;

struct Check {
    url: String,
    step: Duration,
    proxy: EventLoopProxy<String>,
    context: WebContext,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    panel: Option<Overlay>,
    steps: Vec<&'static str>,
    next: Option<Instant>,
    started: Instant,
    failed: bool,
}

/// One page, over and over.
fn serve() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.read(&mut [0; 4096]);
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}", PAGE.len());
        }
    });
    url
}

fn main() {
    env_logger::Builder::new().filter_level(log::LevelFilter::Info).init();
    #[cfg(target_os = "linux")]
    linux::prepare().unwrap();
    #[allow(unused_mut)]
    let mut events = EventLoop::<String>::with_user_event();
    #[cfg(target_os = "linux")]
    winit::platform::x11::EventLoopBuilderExtX11::with_x11(&mut events);
    let events = events.build().unwrap();
    let mut args = std::env::args().skip(1);
    let step = Duration::from_secs(args.next().map_or(2, |s| s.parse().unwrap()));
    let url = args.next().unwrap_or_else(serve);
    let mut check = Check {
        url,
        step,
        proxy: events.create_proxy(),
        context: WebContext::new(Some(std::env::temp_dir().join("luma-panel-check"))),
        window: None,
        gpu: None,
        panel: None,
        steps: vec!["done", "resized", "closed again", "open", "closed"],
        next: None,
        started: Instant::now(),
        failed: false,
    };
    events.run_app(&mut check).unwrap();
    std::process::exit(check.failed as i32);
}

impl Check {
    /// Who AppKit would give a click at (x, y) from the top left: the page or the game.
    #[cfg(target_os = "macos")]
    fn expect(&mut self, x: f64, y: f64, page: bool) {
        use objc2_app_kit::NSView;
        use objc2_foundation::NSPoint;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let window = self.window.as_ref().unwrap();
        let RawWindowHandle::AppKit(h) = window.window_handle().unwrap().as_raw() else { return };
        // SAFETY: winit's view, alive with the window.
        let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
        let point = NSPoint::new(x, if view.isFlipped() { y } else { view.bounds().size.height - y });
        // SAFETY: as above; the superview outlives the call.
        let point = view.convertPoint_toView(point, unsafe { view.superview() }.as_deref());
        let hit = view.hitTest(point);
        let got_page = hit.is_some_and(|v| !std::ptr::eq(&*v, view));
        let ok = got_page == page;
        self.failed |= !ok;
        println!("click at {x},{y}: {} {}", if got_page { "page" } else { "game" }, if ok { "ok" } else { "WRONG" });
    }
    #[cfg(not(target_os = "macos"))]
    fn expect(&mut self, _x: f64, _y: f64, _page: bool) {}

    fn advance(&mut self, event_loop: &ActiveEventLoop) {
        let Some(step) = self.steps.pop() else { return event_loop.exit() };
        match step {
            "open" | "closed again" => self.panel.as_ref().unwrap().post(&overlay::toggle_panel_message()),
            "resized" => {
                let _ = self.window.as_ref().unwrap().request_inner_size(LogicalSize::new(1100.0, 600.0));
            }
            "done" => return event_loop.exit(),
            _ => {}
        }
        println!("STEP {step}");
        let _ = std::io::stdout().flush();
        self.next = Some(Instant::now() + self.step);
    }
}

impl ApplicationHandler<String> for Check {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window = Arc::new(event_loop.create_window(Window::default_attributes().with_title("panel check").with_inner_size(LogicalSize::new(960.0, 540.0))).unwrap());
        let mut gpu = pollster::block_on(Gpu::new(window.clone())).unwrap();
        let now = Instant::now();
        gpu.upload(&DecodedFrame { yuv: color_bars(1280, 720), received_at: now, decoded_at: now, rtp_timestamp: 0 });
        let proxy = self.proxy.clone();
        let agent = "Mozilla/5.0 AppleWebKit/605.1.15 LumaArcadeDesktop/1.10.0".to_string();
        let panel = Overlay::new(&mut self.context, &window, &self.url, agent, String::new(), move |m| {
            let _ = proxy.send_event(m);
        });
        self.panel = Some(panel.unwrap());
        self.gpu = Some(gpu);
        self.window = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, message: String) {
        println!("page: {message}");
        let Some(panel) = &mut self.panel else { return };
        match PageMessage::parse(&message) {
            Some(PageMessage::Ready { .. }) => {
                panel.set_ready();
                self.advance(event_loop);
            }
            Some(PageMessage::Layout { web, rects, cover, dpr }) => {
                panel.apply_layout(web, &rects, &cover, dpr);
                self.expect(30.0, 250.0, true);
                self.expect(200.0, 250.0, web);
                if !web {
                    self.expect(30.0, 20.0, false);
                }
            }
            _ => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::MouseInput { state: ElementState::Pressed, .. } => println!("game: click"),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => println!("game: key {:?}", event.physical_key),
            WindowEvent::Resized(size) => {
                if let Some(panel) = &self.panel {
                    panel.resize(size.width, size.height);
                }
            }
            WindowEvent::CloseRequested => event_loop.exit(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "linux")]
        linux::pump();
        if let (Some(window), Some(gpu)) = (&self.window, &mut self.gpu) {
            let size = window.inner_size();
            gpu.present(size.width, size.height);
        }
        if self.next.is_some_and(|at| Instant::now() >= at) {
            self.advance(event_loop);
        } else if self.next.is_none() && self.started.elapsed() > Duration::from_secs(30) {
            println!("the page never said it was ready");
            self.failed = true;
            event_loop.exit();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(8)));
    }
}
