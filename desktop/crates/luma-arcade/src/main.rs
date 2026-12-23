//! Luma Arcade for Windows, macOS and Linux: the server's own web app in a
//! window, with streams opened in a native window instead of the browser player.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod config;
mod layer;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac_menu;
mod menu;
mod overlay;
mod setup;
mod update;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use luma_stream::http::{self, ServerUrls};
use luma_stream::audio::Volume;
use luma_stream::StreamOptions;
use luma_view::{Notify, StreamEvent, StreamView, ViewOptions, ViewRequest};
use overlay::{Overlay, PageMessage, StartStream, StatsCursor};
use serde_json::Value;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Icon, Window, WindowId};
use wry::{WebContext, WebView, WebViewBuilder};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PREFIX: &str = "/stream";

pub enum ShellEvent {
    Stream(StreamEvent),
    /// The page is going to stream.html.
    OpenStream(String),
    /// Whether the server's stream page can hand a stream to the app: it
    /// does the asking first then (URL, yes or no).
    LaunchChecked(String, bool),
    /// A message from a page in the main window: its address, the message.
    Ipc(String, String),
    /// The address check finished: Ok(normalized server) or Err(message).
    ServerChecked(Result<String, String>),
    /// A stream target resolved (intent=new picked a seat), or failed.
    StreamResolved(Result<(u32, u32), String>),
    /// Whether the server's stream page has native mode (its URL), or not.
    PanelChecked(Option<String>),
    /// A message from the quick controls layer.
    Panel(String),
    /// A newer version of the app is out.
    UpdateFound(update::Update),
    /// Percent downloaded.
    UpdateProgress(u8),
    /// The new version is in place (the exe to start), or why not.
    UpdateInstalled(Result<std::path::PathBuf, String>),
    /// A page finished loading in the main window.
    PageLoaded,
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
    #[cfg(target_os = "linux")]
    linux::prepare()?;
    #[allow(unused_mut)]
    let mut event_loop = EventLoop::<ShellEvent>::with_user_event();
    // The web views can only be put into X11 windows (Wayland desktops have XWayland for those).
    #[cfg(target_os = "linux")]
    winit::platform::x11::EventLoopBuilderExtX11::with_x11(&mut event_loop);
    let event_loop = event_loop.build().context("creating the event loop")?;
    let proxy = event_loop.create_proxy();
    let config = config::Config::load();
    update::clean_up();
    watch_for_updates(&rt, proxy.clone());
    let mut app = Shell {
        update: None,
        update_dialog: None,
        rt,
        proxy,
        config,
        icon: load_icon(),
        window: None,
        webview: None,
        web_context: WebContext::new(Some(config::data_dir().join("WebView2"))),
        stream: None,
        allowed: Arc::default(),
        launched: false,
        took_over: false,
        pending: None,
        panel: None,
        fallback: false,
        title_stats: false,
        stats_cursor: StatsCursor::default(),
        next_stats: Instant::now(),
        last_state: None,
        config_changed: false,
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

/// The web view's own user agent plus ours, so the web app knows it's in the app.
fn user_agent() -> String {
    if cfg!(not(windows)) {
        let system = if cfg!(target_os = "macos") { "Macintosh; Intel Mac OS X 10_15_7" } else { "X11; Linux x86_64" };
        return format!("Mozilla/5.0 ({system}) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15 LumaArcadeDesktop/{VERSION}");
    }
    let version = wry::webview_version().unwrap_or_else(|_| "131.0.0.0".into());
    let major = version.split('.').next().unwrap_or("131");
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36 Edg/{version} LumaArcadeDesktop/{VERSION}"
    )
}

/// Is this the server's stream page?
pub fn is_stream_page(url: &str, server: &str) -> bool {
    let (Ok(url), Ok(base)) = (url::Url::parse(url), url::Url::parse(server)) else { return false };
    url.origin() == base.origin() && url.path() == format!("{PREFIX}/stream.html")
}

fn same_origin(a: &str, b: &str) -> bool {
    matches!((url::Url::parse(a), url::Url::parse(b)), (Ok(a), Ok(b)) if a.origin() == b.origin())
}

/// For a server whose stream page can't hand its stream over (older web
/// clients): `…/stream/stream.html?hostId=1&appId=2&intent=new` -> the
/// request, if it is one this app starts by itself. Co-op invites and the
/// "someone else is on this PC" choices then stay with the web page's own
/// player.
pub fn stream_request(url: &str, server: &str) -> Option<StreamRequest> {
    if !is_stream_page(url, server) {
        return None;
    }
    let url = url::Url::parse(url).ok()?;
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
    /// The one stream page address the main window may open next, once it's
    /// settled that the page does the starting.
    allowed: Arc<Mutex<Option<String>>>,
    /// The stream page in the main window started this stream and waits to
    /// hear how it ends.
    launched: bool,
    /// A guest took the PC over: the page starts them again as the player.
    took_over: bool,
    /// The stream being prepared (session cookie, request).
    pending: Option<(String, StreamRequest)>,
    /// The quick controls over the stream window (the server's page).
    panel: Option<Overlay>,
    /// No web panel for this stream: the app's own menu instead.
    fallback: bool,
    /// The fallback shows stats in the window title.
    title_stats: bool,
    stats_cursor: StatsCursor,
    next_stats: Instant,
    last_state: Option<Value>,
    /// The settings file is behind (saved once a second at most).
    config_changed: bool,
    /// A newer version of the app, and what its dialog shows (None: put off
    /// until the next start).
    update: Option<update::Update>,
    update_dialog: Option<update::Dialog>,
}

/// Asks GitHub for a newer version now and every few hours. No answer is no
/// news: being offline is no reason to bother anyone.
fn watch_for_updates(rt: &tokio::runtime::Runtime, proxy: EventLoopProxy<ShellEvent>) {
    rt.spawn(async move {
        loop {
            match update::check().await {
                Ok(Some(found)) => {
                    log::info!("version {} is out", found.version);
                    let _ = proxy.send_event(ShellEvent::UpdateFound(found));
                }
                Ok(None) => log::info!("up to date ({VERSION})"),
                Err(e) => log::info!("couldn't look for updates: {e:#}"),
            }
            tokio::time::sleep(update::CHECK_EVERY).await;
        }
    });
}

/// Browser arguments: the same for every web view on the one WebView2 profile.
fn browser_args() -> String {
    let mut args = String::from("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required");
    // LUMA_ARCADE_DEBUG_PORT=9222: DevTools protocol on that port, for testing.
    if let Ok(port) = std::env::var("LUMA_ARCADE_DEBUG_PORT") {
        if let Ok(port) = port.parse::<u16>() {
            args.push_str(&format!(" --remote-debugging-port={port}"));
        }
    }
    args
}

impl Shell {
    fn home_url(&self) -> Option<String> {
        self.config.server.as_ref().map(|s| format!("{s}{PREFIX}/"))
    }

    fn build_webview(&mut self, window: &Window) -> Result<WebView> {
        let nav_proxy = self.proxy.clone();
        let server = self.config.server.clone();
        let ipc_proxy = self.proxy.clone();
        let allowed = self.allowed.clone();
        let load_proxy = self.proxy.clone();
        let home = self.home_url();
        let builder = WebViewBuilder::new_with_web_context(&mut self.web_context)
            .with_user_agent(user_agent())
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(move |url| {
                let Some(server) = &server else { return true };
                if !is_stream_page(&url, server) {
                    return true;
                }
                if allowed.lock().is_ok_and(|mut a| a.as_deref() == Some(url.as_str()) && a.take().is_some()) {
                    return true;
                }
                let _ = nav_proxy.send_event(ShellEvent::OpenStream(url));
                false
            })
            .with_ipc_handler(move |req| {
                let _ = ipc_proxy.send_event(ShellEvent::Ipc(req.uri().to_string(), req.body().clone()));
            })
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, wry::PageLoadEvent::Finished) {
                    let _ = load_proxy.send_event(ShellEvent::PageLoaded);
                }
            });
        let builder = layer::prepare(builder, &browser_args());
        let builder = match home {
            Some(url) => builder.with_url(url),
            None => builder.with_html(setup::page(None, "")),
        };
        // (There, one that fills the window by itself doesn't follow its size.)
        #[cfg(target_os = "linux")]
        return builder.with_bounds(linux::full_size(window)).build_as_child(window).context("creating the web view");
        #[cfg(not(target_os = "linux"))]
        builder.build(window).context(if cfg!(windows) { "creating the web view (is the WebView2 runtime installed?)" } else { "creating the web view" })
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

    fn on_ipc(&mut self, event_loop: &ActiveEventLoop, from: &str, body: String) {
        if let Some(start) = StartStream::parse(&body) {
            // Only the server's own page starts streams.
            if self.config.server.as_deref().is_some_and(|s| same_origin(from, s)) {
                self.on_start_stream(event_loop, start);
            }
            return;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&body) else { return };
        if let Some(choice) = msg.get("update").and_then(|s| s.as_str()) {
            self.on_update_choice(choice);
            return;
        }
        if let Some(server) = msg.get("server").and_then(|s| s.as_str()) {
            let proxy = self.proxy.clone();
            let input = server.to_string();
            self.rt.spawn(async move {
                let result = config::check_server(&input).await.map_err(|e| format!("{e:#}"));
                let _ = proxy.send_event(ShellEvent::ServerChecked(result));
            });
        }
    }

    /// Draws the update dialog in the main window, never while a game is
    /// starting or running: it waits for the way back to the games list.
    fn show_update(&self) {
        let (Some(update), Some(dialog), Some(webview)) = (&self.update, &self.update_dialog, &self.webview) else { return };
        let on_stream_page = match (webview.url(), &self.config.server) {
            (Ok(url), Some(server)) => is_stream_page(&url, server),
            _ => false,
        };
        if self.stream.is_some() || self.pending.is_some() || on_stream_page {
            return;
        }
        let _ = webview.evaluate_script(&update::dialog_script(&update.version, dialog));
    }

    fn on_update_found(&mut self, found: update::Update) {
        // Already asked about this one, or busy with it.
        if self.update.as_ref() == Some(&found) || matches!(self.update_dialog, Some(update::Dialog::Downloading(_))) {
            return;
        }
        self.update = Some(found);
        self.update_dialog = Some(update::Dialog::Ask);
        self.show_update();
    }

    fn on_update_choice(&mut self, choice: &str) {
        match (choice, &self.update_dialog) {
            ("now", Some(update::Dialog::Ask | update::Dialog::Failed(_))) if self.stream.is_none() => {
                let Some(update) = self.update.clone() else { return };
                self.update_dialog = Some(update::Dialog::Downloading(0));
                self.show_update();
                let proxy = self.proxy.clone();
                self.rt.spawn(async move {
                    let progress = |p| {
                        let _ = proxy.send_event(ShellEvent::UpdateProgress(p));
                    };
                    let result = update::install(&update, progress).await.map_err(|e| {
                        log::warn!("updating: {e:#}");
                        e.to_string()
                    });
                    let _ = proxy.send_event(ShellEvent::UpdateInstalled(result));
                });
            }
            ("page", Some(update::Dialog::Failed(_))) => update::open_page(),
            ("later", Some(update::Dialog::Ask | update::Dialog::Failed(_))) => self.update_dialog = None,
            _ => {}
        }
    }

    fn on_update_installed(&mut self, event_loop: &ActiveEventLoop, result: Result<std::path::PathBuf, String>) {
        match result {
            // A game started meanwhile: the new version is there at the next start.
            Ok(_) if self.stream.is_some() || self.pending.is_some() => self.update_dialog = None,
            Ok(exe) => match update::start(&exe) {
                Ok(_) => event_loop.exit(),
                Err(e) => {
                    log::error!("starting the new version: {e}");
                    self.update_dialog = None;
                    self.show_web(Some("Luma Arcade is updated. Close it and open it again to use the new version.".into()));
                }
            },
            Err(why) => {
                self.update_dialog = Some(update::Dialog::Failed(why));
                self.show_update();
            }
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

    /// The main window wants the stream page. A page that can hand its stream
    /// to the app opens and asks everything first (whose turn it is, joining
    /// a game, saves, quality); an older one is only asked for the player.
    fn on_open_stream(&mut self, url: String) {
        if self.stream.is_some() || self.pending.is_some() {
            return;
        }
        let Some(server) = self.config.server.clone() else { return };
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let launch = match page_html(&format!("{server}{PREFIX}/stream.html")).await {
                Ok(html) => overlay::page_supports_launch(&html),
                Err(e) => {
                    log::warn!("couldn't read the stream page: {e:#}");
                    false
                }
            };
            let _ = proxy.send_event(ShellEvent::LaunchChecked(url, launch));
        });
    }

    fn on_launch_checked(&mut self, url: String, launch: bool) {
        if self.stream.is_some() || self.pending.is_some() {
            return;
        }
        let Some(server) = self.config.server.clone() else { return };
        if let (false, Some(req)) = (launch, stream_request(&url, &server)) {
            self.open_by_itself(&server, req);
            return;
        }
        if let Ok(mut allowed) = self.allowed.lock() {
            *allowed = Some(url.clone());
        }
        if let Some(webview) = &self.webview {
            if let Err(e) = webview.load_url(&url) {
                log::warn!("couldn't open the stream page: {e}");
            }
        }
    }

    fn open_by_itself(&mut self, server: &str, req: StreamRequest) {
        let Some(session) = self.mlsession() else {
            self.show_web(Some("Sign in first.".into()));
            return;
        };
        let Ok(urls) = ServerUrls::new(server, PREFIX) else { return };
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

    /// The stream page settled everything: play what it says.
    fn on_start_stream(&mut self, event_loop: &ActiveEventLoop, start: StartStream) {
        if self.stream.is_some() || self.pending.is_some() {
            return;
        }
        self.launched = true;
        self.took_over = false;
        let Some(server) = self.config.server.clone() else { return };
        let (Some(session), Ok(urls)) = (self.mlsession(), ServerUrls::new(&server, PREFIX)) else {
            self.back_to_web(Some("Sign in first.".into()));
            return;
        };
        let mut opts = StreamOptions::new(urls, session, start.host_id, start.app_id);
        opts.guest = start.guest;
        opts.bitrate_kbps = start.bitrate.clamp(500, 150_000);
        opts.fps = start.fps.clamp(10, 240);
        opts.width = start.width;
        opts.height = start.height;
        opts.video_frame_queue_size = start.buffer.unwrap_or(opts.video_frame_queue_size).clamp(1, 10);
        opts.audio_sample_queue_size = start.audio_buffer.unwrap_or(opts.audio_sample_queue_size).clamp(1, 200);
        opts.play_audio_local = start.play_audio_local;
        self.open_view(event_loop, &server, opts, start.fullscreen);
    }

    /// The stream is over: the page that started it takes it from there, or
    /// the web app comes back with a notice.
    fn back_to_web(&mut self, message: Option<String>) {
        if !std::mem::take(&mut self.launched) {
            self.show_web(message);
            return;
        }
        self.show_web(None);
        if let Some(webview) = &self.webview {
            layer::post_json(webview, &overlay::stream_ended_message(message.as_deref(), std::mem::take(&mut self.took_over)));
        }
    }

    fn start_stream(&mut self, event_loop: &ActiveEventLoop, host_id: u32, app_id: u32) {
        let Some((session, _)) = self.pending.take() else { return };
        let Some(server) = self.config.server.clone() else { return };
        let Ok(urls) = ServerUrls::new(&server, PREFIX) else { return };
        let opts = StreamOptions::new(urls, session, host_id, app_id);
        self.open_view(event_loop, &server, opts, false);
    }

    fn open_view(&mut self, event_loop: &ActiveEventLoop, server: &str, mut opts: StreamOptions, fullscreen: bool) {
        let (host_id, app_id, guest) = (opts.host_id, opts.app_id, opts.guest);
        // As the user left it, before the page has loaded to say so itself.
        opts.volume = Volume::new(self.config.volume.unwrap_or(100) as f32 / 100.0);
        let proxy = self.proxy.clone();
        let notify: Notify = Arc::new(move |e| {
            let _ = proxy.send_event(ShellEvent::Stream(e));
        });
        // LUMA_ARCADE_STREAM_SECONDS=N ends streams after N s (for testing).
        let seconds = std::env::var("LUMA_ARCADE_STREAM_SECONDS").ok().and_then(|s| s.parse().ok()).map(std::time::Duration::from_secs);
        let view = ViewOptions { icon: self.icon.clone(), seconds, fullscreen };
        match StreamView::open(&self.rt, event_loop, opts, notify, view) {
            Ok(stream) => {
                if let Some(window) = &self.window {
                    window.set_visible(false);
                }
                stream.window().focus_window();
                self.stream = Some(stream);
                self.panel = None;
                self.fallback = false;
                self.title_stats = false;
                self.last_state = None;
                self.stats_cursor = StatsCursor::default();
                self.check_panel(server, host_id, app_id, guest);
            }
            Err(e) => self.back_to_web(Some(format!("Couldn't start the stream: {e:#}"))),
        }
    }

    /// Looks for native mode in the server's stream page (the panel origin
    /// can be another server's for testing: LUMA_ARCADE_PANEL_ORIGIN).
    fn check_panel(&self, server: &str, host_id: u32, app_id: u32, guest: bool) {
        let origin = std::env::var("LUMA_ARCADE_PANEL_ORIGIN").ok().map(|o| o.trim_end_matches('/').to_string()).unwrap_or_else(|| server.to_string());
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let page = format!("{origin}{PREFIX}/stream.html");
            let url = match page_html(&page).await {
                Ok(html) if overlay::page_supports_native(&html) => Some(overlay::panel_url(&origin, PREFIX, host_id, app_id, guest)),
                Ok(_) => {
                    log::info!("{page} has no native mode: using the app's own menu");
                    None
                }
                Err(e) => {
                    log::warn!("couldn't read {page}: {e:#}");
                    None
                }
            };
            let _ = proxy.send_event(ShellEvent::PanelChecked(url));
        });
    }

    fn on_panel_checked(&mut self, url: Option<String>) {
        let Some(stream) = &self.stream else { return };
        let Some(url) = url else {
            self.use_fallback();
            return;
        };
        let proxy = self.proxy.clone();
        match Overlay::new(&mut self.web_context, stream.window(), &url, user_agent(), browser_args(), move |body| {
            let _ = proxy.send_event(ShellEvent::Panel(body));
        }) {
            Ok(panel) => {
                log::info!("quick controls: {url}");
                if let Some(stream) = &mut self.stream {
                    stream.layer_added();
                }
                self.panel = Some(panel);
            }
            Err(e) => {
                log::warn!("{e:#}");
                self.use_fallback();
            }
        }
    }

    fn use_fallback(&mut self) {
        if let Some(panel) = self.panel.take() {
            panel.hide();
        }
        self.fallback = true;
        if let Some(stream) = &mut self.stream {
            stream.set_esc_hold_menu(true);
            // Its menu has no volume.
            stream.options().volume.set(1.0);
        }
    }

    fn post(&self, message: &Value) {
        if let Some(panel) = self.panel.as_ref().filter(|p| p.is_ready()) {
            panel.post(message);
        }
    }

    fn state_message(&self) -> Option<Value> {
        let stream = self.stream.as_ref()?;
        let o = stream.options();
        let (w, h) = stream.session().connection().map(|c| (c.width, c.height)).unwrap_or((o.width, o.height));
        Some(overlay::state_message(stream.up_since().is_some(), stream.is_fullscreen(), w, h, o.fps, o.bitrate_kbps, stream.controller_count()))
    }

    /// Sends `state` when it changed.
    fn sync_state(&mut self) {
        let Some(state) = self.state_message() else { return };
        if self.last_state.as_ref() != Some(&state) && self.panel.as_ref().is_some_and(|p| p.is_ready()) {
            self.post(&state);
            self.last_state = Some(state);
        }
    }

    fn on_panel_message(&mut self, body: String) {
        let Some(msg) = PageMessage::parse(&body) else {
            log::debug!("quick controls said something else: {body}");
            return;
        };
        log::debug!("quick controls: {msg:?}");
        let Some(stream) = &mut self.stream else { return };
        match msg {
            PageMessage::Ready { version } => {
                log::info!("quick controls ready (protocol {version})");
                if version < 2 {
                    // An older page's slider doesn't reach the app: never leave it quiet with no way back.
                    stream.options().volume.set(1.0);
                }
                if let Some(panel) = &mut self.panel {
                    panel.set_ready();
                }
                self.last_state = None;
                self.next_stats = Instant::now();
                self.sync_state();
            }
            PageMessage::Layout { web, rects, cover, dpr } => {
                if let Some(panel) = &mut self.panel {
                    if let Some(web) = panel.apply_layout(web, &rects, &cover, dpr) {
                        stream.set_web_input(web);
                        if !web {
                            stream.window().focus_window();
                        }
                    }
                }
            }
            PageMessage::FocusGame => {
                if let Some(panel) = &mut self.panel {
                    panel.focus_game();
                }
                stream.window().focus_window();
            }
            PageMessage::Exit | PageMessage::HandedOver => stream.end(),
            PageMessage::TookOver => {
                // The stream page starts them again, as the player.
                self.took_over = true;
                stream.end();
            }
            PageMessage::Seat { role, slot_base, pad_limit } => stream.set_seat(role.as_deref() == Some("player2"), slot_base, pad_limit),
            PageMessage::Quality { bitrate, fps, width, height, id, buffer, .. } => {
                let mut opts = stream.options().clone();
                opts.bitrate_kbps = bitrate.clamp(500, 150_000);
                // A guest shares the player's screen: only the bitrate is theirs.
                if !opts.guest {
                    opts.fps = fps.clamp(10, 240);
                }
                if !opts.guest && width >= 320 && height >= 200 {
                    opts.width = width;
                    opts.height = height;
                }
                if let Some(frames) = buffer {
                    opts.video_frame_queue_size = frames.clamp(1, 10);
                }
                log::info!("quality: {}x{} {} fps {} kbps", opts.width, opts.height, opts.fps, opts.bitrate_kbps);
                self.switch(opts, id);
            }
            PageMessage::Fullscreen { on } => {
                stream.set_fullscreen(on);
                self.sync_state();
            }
            PageMessage::Keyboard => {
                self.post(&overlay::notify_message("Type on your own keyboard: the app sends every key to the PC.", "info"));
            }
            PageMessage::Key { down, key, modifiers } => stream.send_key(down, key, modifiers),
            PageMessage::ReleaseKeys => stream.release_all_keys(),
            PageMessage::WindowsKey { locked } => stream.set_windows_key_blocked(locked),
            PageMessage::Volume { level } => {
                stream.options().volume.set(level / 100.0);
                let level = level.clamp(0.0, 100.0).round() as u8;
                if self.config.volume != Some(level) {
                    self.config.volume = Some(level);
                    self.config_changed = true;
                }
            }
        }
    }

    /// Another quality for the running stream; the page hears how it went.
    fn switch(&mut self, opts: StreamOptions, id: Option<u32>) {
        let Some(stream) = &mut self.stream else { return };
        if !stream.switch(&self.rt, opts, id.unwrap_or(0)) {
            self.on_switched(id.unwrap_or(0), false);
        }
    }

    fn on_switched(&mut self, id: u32, ok: bool) {
        self.stats_cursor = StatsCursor::default();
        self.last_state = None;
        self.sync_state();
        if id != 0 {
            let state = self.state_message().unwrap_or_default();
            self.post(&overlay::quality_result_message(id, ok, &state));
        } else if !ok {
            // An older page took the change for granted.
            self.post(&overlay::notify_message("Couldn't switch to the new quality, so the stream kept its old one.", "error"));
        }
    }

    fn on_view_request(&mut self, request: ViewRequest) {
        match request {
            ViewRequest::TogglePanel if self.panel.as_ref().is_some_and(|p| p.is_ready()) => self.post(&overlay::toggle_panel_message()),
            ViewRequest::TogglePanel | ViewRequest::Menu if self.fallback => self.show_menu(),
            // The page didn't ask for it.
            ViewRequest::Switched { tag: luma_view::CODEC_SWITCH, .. } => self.on_switched(0, true),
            ViewRequest::Switched { tag, ok } => self.on_switched(tag, ok),
            _ => {}
        }
    }

    /// The fallback menu: stats in the title, exit.
    fn show_menu(&mut self) {
        let Some(stream) = &mut self.stream else { return };
        match menu::show(stream.window(), self.title_stats) {
            Some(menu::Choice::Stats) => {
                self.title_stats = !self.title_stats;
                if !self.title_stats {
                    stream.window().set_title("Luma Arcade");
                }
            }
            Some(menu::Choice::Fullscreen) => stream.set_fullscreen(!stream.is_fullscreen()),
            Some(menu::Choice::Exit) => stream.end(),
            None => {}
        }
    }

    /// Once a second: stats to the page (or the title), the ready timeout.
    fn every_second(&mut self) {
        let now = Instant::now();
        if self.panel.as_ref().is_some_and(|p| p.timed_out()) {
            log::info!("the quick controls page didn't answer: using the app's own menu");
            self.use_fallback();
        }
        if now < self.next_stats {
            return;
        }
        self.next_stats = now + Duration::from_secs(1);
        self.save_config();
        self.sync_state();
        let Some(stream) = &self.stream else { return };
        let (codec, target_fps) = stream.session().connection().map(|c| (codec_name(c.format), c.fps)).unwrap_or(("H264", stream.options().fps));
        let stats = stream.session().stats();
        if self.panel.as_ref().is_some_and(|p| p.is_ready()) {
            let message = stats.with(|s| overlay::stats_message(s, codec, target_fps, false, &mut self.stats_cursor, now));
            self.post(&message);
        } else if self.fallback && self.title_stats {
            let line = stats.with(|s| overlay::title_stats(s, &mut self.stats_cursor, now));
            stream.window().set_title(&format!("Luma Arcade · {line}"));
        }
    }

    fn save_config(&mut self) {
        if std::mem::take(&mut self.config_changed) {
            if let Err(e) = self.config.save() {
                log::warn!("couldn't save the settings: {e:#}");
            }
        }
    }

    fn after_stream_event(&mut self, event_loop: &ActiveEventLoop) {
        if self.stream.is_some() {
            let requests = self.stream.as_mut().map(|s| s.take_requests()).unwrap_or_default();
            for request in requests {
                self.on_view_request(request);
            }
            self.every_second();
        }
        let Some(stream) = &mut self.stream else {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        };
        stream.tick();
        if stream.outcome().is_some() {
            if let Some(panel) = self.panel.take() {
                panel.hide();
            }
            self.fallback = false;
            self.save_config();
            let stream = self.stream.take().expect("stream");
            let finished = stream.close(&self.rt);
            let r = &finished.report;
            log::info!(
                "stream ended: {} frames, {:.1} fps, packet->present avg {:.1} ms",
                r.frames,
                r.fps,
                r.receive_to_present.avg
            );
            self.back_to_web(finished.outcome.message());
            event_loop.set_control_flow(ControlFlow::Wait);
        } else {
            let mut wake = stream.deadline().min(self.next_stats);
            if let Some(ready) = self.panel.as_ref().and_then(|p| p.ready_deadline()) {
                wake = wake.min(ready);
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
        }
    }
}

async fn page_html(url: &str) -> Result<String> {
    let res = http::client()?.get(url).send().await?;
    anyhow::ensure!(res.status().is_success(), "HTTP {}", res.status());
    Ok(res.text().await?)
}

/// The streamer's codec numbers (protocol.rs `codecs`), as the browser names them.
fn codec_name(format: u32) -> &'static str {
    match format {
        f if f & 0x0F00 != 0 => "H265",
        f if f & 0xF000 != 0 => "AV1",
        _ => "H264",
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
        #[cfg(target_os = "macos")]
        mac_menu::add_edit_menu();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ShellEvent) {
        match event {
            ShellEvent::Stream(e) => {
                if let Some(stream) = &mut self.stream {
                    stream.handle(e);
                }
            }
            ShellEvent::OpenStream(url) => self.on_open_stream(url),
            ShellEvent::LaunchChecked(url, launch) => self.on_launch_checked(url, launch),
            ShellEvent::StreamResolved(Ok((host, app))) => self.start_stream(event_loop, host, app),
            ShellEvent::StreamResolved(Err(message)) => {
                self.pending = None;
                self.show_web(Some(message));
            }
            ShellEvent::Ipc(from, body) => self.on_ipc(event_loop, &from, body),
            ShellEvent::ServerChecked(Ok(server)) => {
                self.config.server = Some(server);
                if let Err(e) = self.config.save() {
                    log::warn!("couldn't save the settings: {e:#}");
                }
                self.reload_webview();
            }
            ShellEvent::PanelChecked(url) => self.on_panel_checked(url),
            ShellEvent::PageLoaded => self.show_update(),
            ShellEvent::UpdateFound(found) => self.on_update_found(found),
            ShellEvent::UpdateProgress(percent) => {
                if matches!(self.update_dialog, Some(update::Dialog::Downloading(_))) {
                    self.update_dialog = Some(update::Dialog::Downloading(percent));
                    self.show_update();
                }
            }
            ShellEvent::UpdateInstalled(result) => self.on_update_installed(event_loop, result),
            ShellEvent::Panel(body) => self.on_panel_message(body),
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
                if let WindowEvent::Resized(size) = &event {
                    if let Some(panel) = &self.panel {
                        panel.resize(size.width, size.height);
                    }
                }
                stream.window_event(event);
                self.after_stream_event(event_loop);
                return;
            }
        }
        if self.window.as_ref().is_some_and(|w| w.id() == id) {
            #[cfg(target_os = "linux")]
            if let (WindowEvent::Resized(_), Some(window), Some(webview)) = (&event, &self.window, &self.webview) {
                let _ = webview.set_bounds(linux::full_size(window));
            }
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
        #[cfg(target_os = "linux")]
        linux::pump();
        self.after_stream_event(event_loop);
        #[cfg(target_os = "linux")]
        linux::wake_soon(event_loop);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // The layer lives in the stream window: it goes first.
        self.panel = None;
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
        // Every one of them is the stream page, for a server whose page hands streams over.
        assert!(is_stream_page("https://arcade.example.com/stream/stream.html?hostId=1&appId=2&coop=abc", S));
        assert!(!is_stream_page("https://arcade.example.com/stream/index.html", S));
        assert!(!is_stream_page("https://evil.example.com/stream/stream.html?hostId=1&appId=2", S));
        assert!(same_origin("https://arcade.example.com/stream/stream.html", S) && !same_origin("https://evil.example.com/", S));
        // Not a stream.
        assert!(stream_request("https://arcade.example.com/stream/index.html", S).is_none());
        assert!(stream_request("https://arcade.example.com/stream/stream.html?hostId=1", S).is_none());
        assert!(stream_request("https://evil.example.com/stream/stream.html?hostId=1&appId=2", S).is_none());
    }
}
