//! A stream in its own window, embeddable in any winit event loop: the
//! test client runs one alone, the desktop app opens one from its web view.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use luma_stream::input::{modifiers, mouse_button, InputFeedback, InputState, MouseMode, Rect};
use luma_stream::keymap::vk_for_code;
use luma_stream::stats::Report;
use luma_stream::{DecodedFrame, FrameSink, InputSender, Session, SessionEvent, StreamOptions};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{DeviceEvent, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Icon, Window, WindowId};

use crate::keyhook::KeyboardHook;
use crate::gamepad::{self, PadCommand};
use crate::render::{letterbox, Gpu};
use crate::{handle_event, Outcome, START_TIMEOUT};

/// What the stream needs the event loop to deliver back to [`StreamView::handle`].
pub enum StreamEvent {
    NewFrame,
    Session(SessionEvent),
    /// A key Windows would have kept (Alt+Tab, the Windows key) while the
    /// game has the input.
    SystemKey { code: KeyCode, down: bool },
}

/// Wakes the event loop (usually an `EventLoopProxy::send_event`).
pub type Notify = Arc<dyn Fn(StreamEvent) + Send + Sync>;

#[derive(Default, Clone)]
pub struct ViewOptions {
    /// Stop this long after the stream is up (`None`: until closed).
    pub seconds: Option<Duration>,
    pub icon: Option<Icon>,
    pub fullscreen: bool,
}

/// Keeps only the newest decoded picture; the window shows it as soon as it can.
struct WindowSink {
    latest: Mutex<Option<DecodedFrame>>,
    pending: AtomicBool,
    notify: Notify,
}

impl FrameSink for WindowSink {
    fn on_frame(&self, frame: DecodedFrame) {
        if let Ok(mut latest) = self.latest.lock() {
            *latest = Some(frame);
        }
        if !self.pending.swap(true, Ordering::AcqRel) {
            (self.notify)(StreamEvent::NewFrame);
        }
    }
}

/// Something the stream window asks its owner to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewRequest {
    /// Ctrl+Alt+Shift+M in the game: open or close the quick controls.
    TogglePanel,
    /// Esc held down (when [`StreamView::set_esc_hold_menu`] is on).
    Menu,
}

/// Esc held this long opens the menu (fallback without the web panel).
pub const ESC_HOLD: Duration = Duration::from_millis(1000);

/// How a stream ended, with its numbers.
pub struct Finished {
    pub outcome: Outcome,
    pub report: Report,
    pub streamed: Option<Duration>,
}

pub struct StreamView {
    sink: Arc<WindowSink>,
    session: Session,
    sender: InputSender,
    input: Arc<Mutex<InputState>>,
    pad_tx: std_mpsc::Sender<PadCommand>,
    pad_thread: Option<JoinHandle<()>>,
    opts: StreamOptions,
    notify: Notify,
    generation: Arc<AtomicU64>,
    window: Arc<Window>,
    gpu: Gpu,
    started: Instant,
    up_at: Option<Instant>,
    seconds: Option<Duration>,
    outcome: Option<Outcome>,
    captured: bool,
    fullscreen: bool,
    keys: HashSet<KeyCode>,
    video_rect: Rect,
    /// The host's last fatal log line: the best explanation when it fails.
    last_fatal: Option<String>,
    requests: Vec<ViewRequest>,
    /// Another layer (the quick controls) has the mouse and keyboard.
    web_input: bool,
    esc_hold_menu: bool,
    esc_down_at: Option<Instant>,
    /// Alive exactly while the game has the mouse.
    keyboard_hook: Option<KeyboardHook>,
}

impl StreamView {
    /// Opens the window and starts the stream.
    pub fn open(rt: &tokio::runtime::Runtime, event_loop: &ActiveEventLoop, opts: StreamOptions, notify: Notify, view: ViewOptions) -> Result<StreamView> {
        let attrs = Window::default_attributes()
            .with_title("Luma Arcade")
            .with_inner_size(LogicalSize::new(1280.0, 720.0))
            .with_window_icon(view.icon.clone());
        // The video keeps painting under the transparent quick controls laid
        // over it (a child window); clipped, everything behind them is black.
        #[cfg(windows)]
        let attrs = winit::platform::windows::WindowAttributesExtWindows::with_clip_children(attrs, false);
        let window = Arc::new(event_loop.create_window(attrs).context("creating the window")?);
        let gpu = pollster::block_on(Gpu::new(window.clone())).context("graphics")?;

        let sink = Arc::new(WindowSink { latest: Mutex::new(None), pending: AtomicBool::new(false), notify: notify.clone() });
        let started = Instant::now();
        let generation = Arc::new(AtomicU64::new(0));
        let session = start_session(rt, opts.clone(), sink.clone(), notify.clone(), generation.clone())?;
        let input = Arc::new(Mutex::new(InputState::new()));
        let sender = session.input();
        let (pad_tx, pad_thread) = start_pads(input.clone(), sender.clone())?;
        let mut this = StreamView {
            sink,
            session,
            sender,
            input,
            pad_tx,
            pad_thread: Some(pad_thread),
            opts,
            notify,
            generation,
            window,
            gpu,
            started,
            up_at: None,
            seconds: view.seconds,
            outcome: None,
            captured: false,
            fullscreen: false,
            keys: HashSet::new(),
            video_rect: Rect { left: 0.0, top: 0.0, width: 0.0, height: 0.0 },
            last_fatal: None,
            requests: Vec::new(),
            web_input: false,
            esc_hold_menu: false,
            esc_down_at: None,
            keyboard_hook: None,
        };
        if view.fullscreen {
            this.toggle_fullscreen();
        }
        this.update_video_rect();
        Ok(this)
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    pub fn window(&self) -> &Window {
        &self.window
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Ends the stream as if the window was closed.
    pub fn end(&mut self) {
        self.finish(Outcome::Done);
    }

    /// The options the current stream was started with.
    pub fn options(&self) -> &StreamOptions {
        &self.opts
    }

    /// What the window asked for since the last call.
    pub fn take_requests(&mut self) -> Vec<ViewRequest> {
        std::mem::take(&mut self.requests)
    }

    /// Another layer takes the mouse and keyboard (true) or gives them back.
    /// Taking them lets go of the mouse and of every key the host holds.
    pub fn set_web_input(&mut self, web: bool) {
        if web && !self.web_input {
            self.set_captured(false);
            self.release_keys();
        }
        self.web_input = web;
    }

    pub fn web_input(&self) -> bool {
        self.web_input
    }

    /// Holding Esc asks for the menu ([`ViewRequest::Menu`]).
    pub fn set_esc_hold_menu(&mut self, on: bool) {
        self.esc_hold_menu = on;
    }

    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    pub fn set_fullscreen(&mut self, on: bool) {
        if on != self.fullscreen {
            self.toggle_fullscreen();
        }
    }

    /// A key press sent as is (Alt+Tab and Send keys from the quick controls).
    pub fn send_key(&self, down: bool, vk: u16, mods: u8) {
        if let Some(Some(packet)) = self.with_input(|i| i.key(down, vk, mods)) {
            self.sender.send(packet);
        }
    }

    /// Whether the Windows key stays off the PC (it opens the Start menu over
    /// the game). Either way this PC doesn't act on it while the game has the
    /// input.
    pub fn set_windows_key_blocked(&mut self, blocked: bool) {
        self.with_input(|i| i.block_windows_key = blocked);
    }

    /// Lets go of every key the host holds.
    pub fn release_all_keys(&mut self) {
        self.release_keys();
    }

    /// Stops this stream and starts another with `opts` in the same window
    /// (a quality change, or reconnecting as the player). The picture stays
    /// on the last frame meanwhile.
    pub fn restart(&mut self, rt: &tokio::runtime::Runtime, opts: StreamOptions) -> Result<()> {
        self.release_keys();
        let _ = self.pad_tx.send(PadCommand::Stop);
        if let Some(t) = self.pad_thread.take() {
            let _ = t.join();
        }
        // The old session's events (its close among them) go nowhere now.
        self.generation.fetch_add(1, Ordering::AcqRel);
        rt.block_on(self.session.stop());
        self.session = start_session(rt, opts.clone(), self.sink.clone(), self.notify.clone(), self.generation.clone())?;
        self.sender = self.session.input();
        let (pad_tx, pad_thread) = start_pads(self.input.clone(), self.sender.clone())?;
        self.pad_tx = pad_tx;
        self.pad_thread = Some(pad_thread);
        self.opts = opts;
        self.started = Instant::now();
        self.up_at = None;
        self.last_fatal = None;
        Ok(())
    }

    /// Since when the picture is up (`None` while connecting).
    pub fn up_since(&self) -> Option<Instant> {
        self.up_at
    }

    /// Set once the stream is over; the owner then calls [`StreamView::close`].
    pub fn outcome(&self) -> Option<&Outcome> {
        self.outcome.as_ref()
    }

    fn finish(&mut self, outcome: Outcome) {
        if self.outcome.is_none() {
            self.outcome = Some(outcome);
        }
    }

    /// When [`StreamView::tick`] next needs to run.
    pub fn deadline(&self) -> Instant {
        let limit = match (self.up_at, self.seconds) {
            (Some(up), Some(s)) => up + s,
            (Some(_), None) => Instant::now() + Duration::from_secs(3600),
            (None, _) => self.started + START_TIMEOUT,
        };
        match self.esc_down_at {
            Some(at) if self.esc_hold_menu => limit.min(at + ESC_HOLD),
            _ => limit,
        }
    }

    /// Checks the time limits.
    pub fn tick(&mut self) {
        if let Some(at) = self.esc_down_at {
            if self.esc_hold_menu && at.elapsed() >= ESC_HOLD {
                self.esc_down_at = None;
                self.release_keys();
                self.set_captured(false);
                self.requests.push(ViewRequest::Menu);
            }
        }
        if Instant::now() >= self.deadline() {
            let outcome = if self.up_at.is_some() {
                Outcome::Done
            } else {
                Outcome::Failed(format!("the stream didn't start within {} s", START_TIMEOUT.as_secs()))
            };
            self.finish(outcome);
        }
    }

    /// Ends the stream (Stop to the host), closes the window.
    pub fn close(mut self, rt: &tokio::runtime::Runtime) -> Finished {
        self.set_captured(false);
        let _ = self.pad_tx.send(PadCommand::Stop);
        if let Some(t) = self.pad_thread.take() {
            let _ = t.join();
        }
        rt.block_on(self.session.stop());
        let report = self.session.stats().report();
        let mut outcome = self.outcome.take().unwrap_or(Outcome::Done);
        // A close without its own reason: the host's fatal line says more.
        if let (Some(fatal), Outcome::Ended(code, reason)) = (self.last_fatal.take(), &outcome) {
            if reason.is_empty() || reason == luma_stream::protocol::close_codes::describe(*code) {
                outcome = Outcome::Failed(fatal);
            }
        }
        Finished { outcome, report, streamed: self.up_at.map(|t| t.elapsed()) }
    }

    pub fn handle(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::NewFrame => {
                self.sink.pending.store(false, Ordering::Release);
                self.render();
            }
            StreamEvent::SystemKey { code, down } => {
                // One still on its way when the input was given up.
                if self.captured && !self.web_input {
                    self.on_key(code, down);
                }
            }
            StreamEvent::Session(event) => {
                match &event {
                    SessionEvent::ConnectionComplete(cc) => {
                        self.with_input(|i| i.set_streamer_size(cc.width, cc.height));
                    }
                    SessionEvent::Feedback(InputFeedback::Rumble { host_slot, low, high }) => {
                        let _ = self.pad_tx.send(PadCommand::Rumble { host_slot: *host_slot, low: *low, high: *high });
                    }
                    SessionEvent::HdrMode(on) => log::info!("host HDR mode: {on}"),
                    SessionEvent::Log { message, ty: Some(ty) } if format!("{ty:?}").starts_with("Fatal") => {
                        self.last_fatal = Some(message.clone());
                    }
                    _ => {}
                }
                if let Some(outcome) = handle_event(&event, &mut self.up_at) {
                    self.finish(outcome);
                }
            }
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
        if captured == self.captured {
            return;
        }
        let window = self.window.clone();
        if captured {
            let grabbed = window.set_cursor_grab(CursorGrabMode::Locked).or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined));
            if let Err(e) = grabbed {
                log::warn!("couldn't capture the mouse: {e}");
                return;
            }
            window.set_cursor_visible(false);
            self.with_input(|i| i.mouse_mode = MouseMode::Relative);
            window.set_title("Luma Arcade (Ctrl+Alt+Shift+Q releases the mouse)");
            let notify = self.notify.clone();
            self.keyboard_hook = window_handle(&window).and_then(|h| KeyboardHook::install(h, move |code, down| notify(StreamEvent::SystemKey { code, down })));
        } else {
            self.keyboard_hook = None;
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
        let size = self.window.inner_size();
        self.video_rect = letterbox(size.width, size.height, self.gpu.frame_size.0, self.gpu.frame_size.1);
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
        let all = modifiers::CTRL | modifiers::ALT | modifiers::SHIFT;
        if code == KeyCode::Escape {
            self.esc_down_at = if down { self.esc_down_at.or(Some(Instant::now())) } else { None };
        }
        // The browser's quick-controls shortcut (stream/panel_shortcut.js):
        // it never reaches the PC, and what the PC holds is let go.
        if code == KeyCode::KeyM && mods & all == all && mods & modifiers::META == 0 {
            if down {
                self.release_keys();
                self.set_captured(false);
                self.requests.push(ViewRequest::TogglePanel);
            }
            return;
        }
        if down && code == KeyCode::KeyQ && mods & all == all {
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
        self.fullscreen = !self.fullscreen;
        self.window.set_fullscreen(self.fullscreen.then_some(Fullscreen::Borderless(None)));
    }

    fn render(&mut self) {
        let frame = self.sink.latest.lock().ok().and_then(|mut l| l.take());
        let received = frame.as_ref().map(|f| f.received_at);
        let resized = match &frame {
            Some(f) => self.gpu.upload(f),
            None => false,
        };
        let size = self.window.inner_size();
        if self.gpu.present(size.width, size.height) {
            if let Some(received) = received {
                self.session.stats().record_presented(received, Instant::now());
            }
        }
        if resized {
            self.update_video_rect();
        }
    }

    pub fn window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.finish(Outcome::Done),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.update_video_rect();
                self.render();
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::Focused(false) => {
                self.esc_down_at = None;
                self.release_keys();
                self.set_captured(false);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if self.web_input {
                    return;
                }
                if event.repeat && event.state == ElementState::Pressed && matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyM)) {
                    return;
                }
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.on_key(code, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::CursorMoved { position: PhysicalPosition { x, y }, .. } => {
                if !self.captured && !self.web_input {
                    let rect = self.video_rect;
                    if let Some(Some(packet)) = self.with_input(|i| i.mouse_position(x, y, &rect)) {
                        self.sender.send(packet);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.web_input {
                    return;
                }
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
            WindowEvent::MouseWheel { delta, .. } if !self.web_input => {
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

    pub fn device_event(&mut self, event: DeviceEvent) {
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

/// Starts a session whose events reach `notify` while `generation` is still
/// `mine` (a restarted stream's old session goes quiet).
fn start_session(rt: &tokio::runtime::Runtime, opts: StreamOptions, sink: Arc<WindowSink>, notify: Notify, generation: Arc<AtomicU64>) -> Result<Session> {
    let mine = generation.fetch_add(1, Ordering::AcqRel) + 1;
    let mut session = rt.block_on(Session::start(opts, sink))?;
    let mut events = session.take_events();
    rt.spawn(async move {
        while let Some(event) = events.recv().await {
            if generation.load(Ordering::Acquire) != mine {
                break;
            }
            notify(StreamEvent::Session(event));
        }
    });
    Ok(session)
}

fn window_handle(window: &Window) -> Option<isize> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

fn start_pads(input: Arc<Mutex<InputState>>, sender: InputSender) -> Result<(std_mpsc::Sender<PadCommand>, JoinHandle<()>)> {
    let (pad_tx, pad_rx) = std_mpsc::channel();
    let thread = std::thread::Builder::new().name("controllers".into()).spawn(move || gamepad::run(input, sender, pad_rx))?;
    Ok((pad_tx, thread))
}
