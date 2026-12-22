//! A stream in its own window, embeddable in any winit event loop: the
//! test client runs one alone, the desktop app opens one from its web view.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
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

use crate::gamepad::{self, PadCommand};
use crate::render::{letterbox, Gpu};
use crate::{handle_event, Outcome, START_TIMEOUT};

/// What the stream needs the event loop to deliver back to [`StreamView::handle`].
pub enum StreamEvent {
    NewFrame,
    Session(SessionEvent),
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
}

impl StreamView {
    /// Opens the window and starts the stream.
    pub fn open(rt: &tokio::runtime::Runtime, event_loop: &ActiveEventLoop, opts: StreamOptions, notify: Notify, view: ViewOptions) -> Result<StreamView> {
        let attrs = Window::default_attributes()
            .with_title("Luma Arcade")
            .with_inner_size(LogicalSize::new(1280.0, 720.0))
            .with_window_icon(view.icon.clone());
        let window = Arc::new(event_loop.create_window(attrs).context("creating the window")?);
        let gpu = pollster::block_on(Gpu::new(window.clone())).context("graphics")?;

        let sink = Arc::new(WindowSink { latest: Mutex::new(None), pending: AtomicBool::new(false), notify: notify.clone() });
        let started = Instant::now();
        let mut session = rt.block_on(Session::start(opts, sink.clone()))?;
        let mut events = session.take_events();
        rt.spawn(async move {
            while let Some(event) = events.recv().await {
                notify(StreamEvent::Session(event));
            }
        });

        let input = Arc::new(Mutex::new(InputState::new()));
        let sender = session.input();
        let (pad_tx, pad_rx) = std_mpsc::channel();
        let pad_thread = {
            let input = input.clone();
            let sender = sender.clone();
            std::thread::Builder::new().name("controllers".into()).spawn(move || gamepad::run(input, sender, pad_rx))?
        };
        let mut this = StreamView {
            sink,
            session,
            sender,
            input,
            pad_tx,
            pad_thread: Some(pad_thread),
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
        match (self.up_at, self.seconds) {
            (Some(up), Some(s)) => up + s,
            (Some(_), None) => Instant::now() + Duration::from_secs(3600),
            (None, _) => self.started + START_TIMEOUT,
        }
    }

    /// Checks the time limits.
    pub fn tick(&mut self) {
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
