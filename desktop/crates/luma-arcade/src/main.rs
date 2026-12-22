//! Luma Arcade for Windows: the server's own web app in a WebView2 window,
//! with streams opened in a native window instead of the browser player.

#![windows_subsystem = "windows"]

mod config;
mod setup;

use std::sync::Arc;

use anyhow::{Context, Result};
use luma_stream::http::{self, ServerUrls};
use luma_stream::StreamOptions;
use luma_view::{Notify, StreamEvent, StreamView, ViewOptions};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Icon, Window, WindowId};
use wry::{WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PREFIX: &str = "/stream";

pub enum ShellEvent {
    Stream(StreamEvent),
    /// The page asked for stream.html?hostId=..&appId=..
    OpenStream(StreamRequest),
    /// A message from the setup page.
    Ipc(String),
    /// The address check finished: Ok(normalized server) or Err(message).
    ServerChecked(Result<String, String>),
    /// A stream target resolved (intent=new picked a seat), or failed.
    StreamResolved(Result<(u32, u32), String>),
}

#[derive(Debug, Clone)]
pub struct StreamRequest {
    host_id: u32,
    app_id: u32,
    intent: Option<String>,
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(format!("warn,{},luma_stream=info,luma_view=info,luma_arcade=info", luma_stream::QUIET_LOGS)))
        .format_timestamp_millis()
        .init();
    if let Err(e) = run() {
        log::error!("{e:#}");
        setup::message_box("Luma Arcade", &format!("{e:#}"));
    }
}

fn run() -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build()?;
    let event_loop = EventLoop::<ShellEvent>::with_user_event().build().context("creating the event loop")?;
    let proxy = event_loop.create_proxy();
    let config = config::Config::load();
    let mut app = Shell {
        rt,
        proxy,
        config,
        icon: load_icon(),
        window: None,
        webview: None,
        web_context: WebContext::new(Some(config::data_dir().join("WebView2"))),
        stream: None,
        pending: None,
    };
    event_loop.run_app(&mut app).context("event loop")?;
    Ok(())
}

fn load_icon() -> Option<Icon> {
    let decoder = png::Decoder::new(&include_bytes!("../assets/luma-star-64.png")[..]);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    Icon::from_rgba(buf[..info.buffer_size()].to_vec(), info.width, info.height).ok()
}

/// Edge's own user agent plus ours, so the web app knows it's in the app.
fn user_agent() -> String {
    let version = wry::webview_version().unwrap_or_else(|_| "131.0.0.0".into());
    let major = version.split('.').next().unwrap_or("131");
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36 Edg/{version} LumaArcadeDesktop/{VERSION}"
    )
}

/// `…/stream/stream.html?hostId=1&appId=2&intent=new` -> the request, if it
/// is one this app streams natively. Co-op invites and the "someone else is
/// on this PC" choices stay with the web page, which knows how to ask.
pub fn stream_request(url: &str, server: &str) -> Option<StreamRequest> {
    let url = url::Url::parse(url).ok()?;
    let base = url::Url::parse(server).ok()?;
    if url.origin() != base.origin() || url.path() != format!("{PREFIX}/stream.html") {
        return None;
    }
    let mut host = None;
    let mut app = None;
    let mut intent = None;
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "hostId" => host = v.parse().ok(),
            "appId" => app = v.parse().ok(),
            "intent" => intent = Some(v.into_owned()),
            "coop" => return None,
            _ => {}
        }
    }
    if intent.as_deref().is_some_and(|i| i != "new") {
        return None;
    }
    Some(StreamRequest { host_id: host?, app_id: app?, intent })
}

struct Shell {
    rt: tokio::runtime::Runtime,
    proxy: EventLoopProxy<ShellEvent>,
    config: config::Config,
    icon: Option<Icon>,
    window: Option<Arc<Window>>,
    webview: Option<WebView>,
    web_context: WebContext,
    stream: Option<StreamView>,
    /// The stream being prepared (session cookie, request).
    pending: Option<(String, StreamRequest)>,
}

impl Shell {
    fn home_url(&self) -> Option<String> {
        self.config.server.as_ref().map(|s| format!("{s}{PREFIX}/"))
    }

    fn build_webview(&mut self, window: &Window) -> Result<WebView> {
        let nav_proxy = self.proxy.clone();
        let server = self.config.server.clone();
        let ipc_proxy = self.proxy.clone();
        let home = self.home_url();
        let builder = WebViewBuilder::new_with_web_context(&mut self.web_context)
            .with_user_agent(user_agent())
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(move |url| {
                let Some(server) = &server else { return true };
                match stream_request(&url, server) {
                    Some(req) => {
                        let _ = nav_proxy.send_event(ShellEvent::OpenStream(req));
                        false
                    }
                    None => true,
                }
            })
            .with_ipc_handler(move |req| {
                let _ = ipc_proxy.send_event(ShellEvent::Ipc(req.body().clone()));
            });
        // LUMA_ARCADE_DEBUG_PORT=9222: DevTools protocol on that port, for testing.
        let mut args = String::from("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required");
        if let Ok(port) = std::env::var("LUMA_ARCADE_DEBUG_PORT") {
            if let Ok(port) = port.parse::<u16>() {
                args.push_str(&format!(" --remote-debugging-port={port}"));
            }
        }
        let builder = builder.with_additional_browser_args(args);
        let builder = match home {
            Some(url) => builder.with_url(url),
            None => builder.with_html(setup::page(None, "")),
        };
        builder.build(window).context("creating the web view (is the WebView2 runtime installed?)")
    }

    /// Rebuilds the web view (the navigation handler captures the server).
    fn reload_webview(&mut self) {
        let Some(window) = self.window.clone() else { return };
        self.webview = None;
        match self.build_webview(&window) {
            Ok(w) => self.webview = Some(w),
            Err(e) => log::error!("{e:#}"),
        }
    }

    fn on_ipc(&mut self, body: String) {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&body) else { return };
        if let Some(server) = msg.get("server").and_then(|s| s.as_str()) {
            let proxy = self.proxy.clone();
            let input = server.to_string();
            self.rt.spawn(async move {
                let result = config::check_server(&input).await.map_err(|e| format!("{e:#}"));
                let _ = proxy.send_event(ShellEvent::ServerChecked(result));
            });
        }
    }

    fn mlsession(&self) -> Option<String> {
        let server = self.config.server.as_ref()?;
        let cookies = self.webview.as_ref()?.cookies_for_url(&format!("{server}{PREFIX}/")).ok()?;
        cookies.into_iter().find(|c| c.name() == "mlSession").map(|c| c.value().to_string())
    }

    fn show_web(&self, message: Option<String>) {
        if let Some(window) = &self.window {
            window.set_visible(true);
            window.focus_window();
        }
        if let (Some(webview), Some(message)) = (&self.webview, message) {
            let _ = webview.evaluate_script(&notice_script(&message));
        }
    }

    fn on_open_stream(&mut self, req: StreamRequest) {
        if self.stream.is_some() || self.pending.is_some() {
            return;
        }
        let Some(server) = self.config.server.clone() else { return };
        let Some(session) = self.mlsession() else {
            self.show_web(Some("Sign in first.".into()));
            return;
        };
        let Ok(urls) = ServerUrls::new(&server, PREFIX) else { return };
        self.pending = Some((session.clone(), req.clone()));
        if req.intent.as_deref() == Some("new") {
            // "Start a new session": claim a free seat, then its copy of the
            // game (stream.js goToSeat).
            let proxy = self.proxy.clone();
            self.rt.spawn(async move {
                let result = new_session_target(&urls, &session, req.host_id, req.app_id).await.map_err(|e| format!("Couldn't start a new session: {e:#}"));
                let _ = proxy.send_event(ShellEvent::StreamResolved(result));
            });
        } else {
            let _ = self.proxy.send_event(ShellEvent::StreamResolved(Ok((req.host_id, req.app_id))));
        }
    }

    fn start_stream(&mut self, event_loop: &ActiveEventLoop, host_id: u32, app_id: u32) {
        let Some((session, _)) = self.pending.take() else { return };
        let Some(server) = self.config.server.clone() else { return };
        let Ok(urls) = ServerUrls::new(&server, PREFIX) else { return };
        let opts = StreamOptions::new(urls, session, host_id, app_id);
        let proxy = self.proxy.clone();
        let notify: Notify = Arc::new(move |e| {
            let _ = proxy.send_event(ShellEvent::Stream(e));
        });
        // LUMA_ARCADE_STREAM_SECONDS=N ends streams after N s (for testing).
        let seconds = std::env::var("LUMA_ARCADE_STREAM_SECONDS").ok().and_then(|s| s.parse().ok()).map(std::time::Duration::from_secs);
        let view = ViewOptions { icon: self.icon.clone(), seconds, ..Default::default() };
        match StreamView::open(&self.rt, event_loop, opts, notify, view) {
            Ok(stream) => {
                if let Some(window) = &self.window {
                    window.set_visible(false);
                }
                stream.window().focus_window();
                self.stream = Some(stream);
            }
            Err(e) => self.show_web(Some(format!("Couldn't start the stream: {e:#}"))),
        }
    }

    fn after_stream_event(&mut self, event_loop: &ActiveEventLoop) {
        let Some(stream) = &mut self.stream else {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        };
        stream.tick();
        if stream.outcome().is_some() {
            let stream = self.stream.take().expect("stream");
            let finished = stream.close(&self.rt);
            let r = &finished.report;
            log::info!(
                "stream ended: {} frames, {:.1} fps, packet->present avg {:.1} ms",
                r.frames,
                r.fps,
                r.receive_to_present.avg
            );
            self.show_web(finished.outcome.message());
            event_loop.set_control_flow(ControlFlow::Wait);
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(stream.deadline()));
        }
    }
}

/// A balloon in the page's corner (not alert(), which blocks the page).
fn notice_script(message: &str) -> String {
    let text = serde_json::to_string(message).unwrap_or_default();
    format!(
        r##"(() => {{
  document.getElementById("luma-desktop-notice")?.remove();
  const box = document.createElement("div");
  box.id = "luma-desktop-notice";
  box.setAttribute("role", "alert");
  box.textContent = {text};
  Object.assign(box.style, {{
    position: "fixed", right: "16px", bottom: "44px", zIndex: 2147483647, maxWidth: "360px",
    padding: "10px 12px", background: "#ffffe1", color: "#000", border: "1px solid #000",
    borderRadius: "6px", boxShadow: "2px 2px 6px rgba(0,0,0,.35)", font: "12px Tahoma, 'Segoe UI', sans-serif",
    cursor: "pointer", whiteSpace: "pre-wrap"
  }});
  box.title = "Click to close";
  box.onclick = () => box.remove();
  document.body.appendChild(box);
  setTimeout(() => box.remove(), 12000);
}})()"##
    )
}

/// intent=new: a free seat PC, and the same game there (else its Desktop).
async fn new_session_target(urls: &ServerUrls, session: &str, host_id: u32, app_id: u32) -> Result<(u32, u32)> {
    let client = http::client()?;
    let seat = http::claim_seat(&client, urls, session).await?;
    let seat_host = seat.get("hostId").and_then(|v| v.as_u64()).context("the seat has no hostId")? as u32;
    let titles = |v: &serde_json::Value| -> Vec<(u32, String)> {
        v.get("apps")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|app| Some((app.get("app_id")?.as_u64()? as u32, app.get("title")?.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    };
    let here = titles(&http::apps(&client, urls, session, host_id).await?);
    let there = titles(&http::apps(&client, urls, session, seat_host).await?);
    let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    let wanted = here.iter().find(|(id, _)| *id == app_id).map(|(_, t)| t.clone());
    let target = wanted
        .as_deref()
        .and_then(|w| there.iter().find(|(_, t)| same(t, w)))
        .or_else(|| there.iter().find(|(_, t)| same(t, "Desktop")))
        .or_else(|| there.first())
        .context("the seat has no apps")?;
    Ok((seat_host, target.0))
}

impl ApplicationHandler<ShellEvent> for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Luma Arcade")
            .with_inner_size(LogicalSize::new(1280.0, 800.0))
            .with_window_icon(self.icon.clone());
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log::error!("creating the window: {e}");
                return event_loop.exit();
            }
        };
        match self.build_webview(&window) {
            Ok(webview) => self.webview = Some(webview),
            Err(e) => {
                setup::message_box("Luma Arcade", &format!("{e:#}"));
                return event_loop.exit();
            }
        }
        self.window = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ShellEvent) {
        match event {
            ShellEvent::Stream(e) => {
                if let Some(stream) = &mut self.stream {
                    stream.handle(e);
                }
            }
            ShellEvent::OpenStream(req) => self.on_open_stream(req),
            ShellEvent::StreamResolved(Ok((host, app))) => self.start_stream(event_loop, host, app),
            ShellEvent::StreamResolved(Err(message)) => {
                self.pending = None;
                self.show_web(Some(message));
            }
            ShellEvent::Ipc(body) => self.on_ipc(body),
            ShellEvent::ServerChecked(Ok(server)) => {
                self.config.server = Some(server);
                if let Err(e) = self.config.save() {
                    log::warn!("couldn't save the settings: {e:#}");
                }
                self.reload_webview();
            }
            ShellEvent::ServerChecked(Err(message)) => {
                if let Some(webview) = &self.webview {
                    let _ = webview.evaluate_script(&format!("window.showError({})", serde_json::to_string(&message).unwrap_or_default()));
                }
            }
        }
        self.after_stream_event(event_loop);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(stream) = &mut self.stream {
            if stream.window_id() == id {
                stream.window_event(event);
                self.after_stream_event(event_loop);
                return;
            }
        }
        if self.window.as_ref().is_some_and(|w| w.id() == id) {
            if let WindowEvent::CloseRequested = event {
                event_loop.exit();
            }
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let Some(stream) = &mut self.stream {
            stream.device_event(event);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.after_stream_event(event_loop);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(stream) = self.stream.take() {
            let _ = stream.close(&self.rt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "https://arcade.example.com";

    #[test]
    fn stream_links() {
        let r = stream_request("https://arcade.example.com/stream/stream.html?hostId=2729871756&appId=881448767", S).unwrap();
        assert_eq!((r.host_id, r.app_id, r.intent), (2729871756, 881448767, None));
        let r = stream_request("https://arcade.example.com/stream/stream.html?hostId=1&appId=2&intent=new", S).unwrap();
        assert_eq!(r.intent.as_deref(), Some("new"));
        assert!(stream_request("https://arcade.example.com/stream/stream.html?hostId=1&appId=2&continue=1", S).is_some());
        // Left to the web page: co-op and the handover choices.
        assert!(stream_request("https://arcade.example.com/stream/stream.html?hostId=1&appId=2&coop=abc", S).is_none());
        assert!(stream_request("https://arcade.example.com/stream/stream.html?hostId=1&appId=2&intent=spectate", S).is_none());
        // Not a stream.
        assert!(stream_request("https://arcade.example.com/stream/index.html", S).is_none());
        assert!(stream_request("https://arcade.example.com/stream/stream.html?hostId=1", S).is_none());
        assert!(stream_request("https://evil.example.com/stream/stream.html?hostId=1&appId=2", S).is_none());
    }
}
