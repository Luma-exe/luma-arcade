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

use crate::keyhook::KeyboardHook;
use crate::gamepad::{self, PadCommand};
use crate::render::{letterbox, Gpu};
use crate::{handle_event, Outcome, START_TIMEOUT};

/// What the stream needs the event loop to deliver back to [`StreamView::handle`].
///
/// Each session has a number: during a quality switch two are up at once.
pub enum StreamEvent {
    NewFrame(u64),
    Session(u64, SessionEvent),
    /// A switch's new session reached the server, or didn't.
    Started(u64, Result<Box<Session>, String>),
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
    id: u64,
}

impl WindowSink {
    fn new(id: u64, notify: Notify) -> Arc<Self> {
        Arc::new(Self { latest: Mutex::new(None), pending: AtomicBool::new(false), notify, id })
    }
}

impl FrameSink for WindowSink {
    fn on_frame(&self, frame: DecodedFrame) {
        if let Ok(mut latest) = self.latest.lock() {
            *latest = Some(frame);
        }
        if !self.pending.swap(true, Ordering::AcqRel) {
            (self.notify)(StreamEvent::NewFrame(self.id));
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
    /// The switch asked for as `tag` ended: the stream has the new quality
    /// (true), or carries on with the one it had.
    Switched { tag: u32, ok: bool },
}

/// The new session gets this long to show a picture (stream/switch.js).
pub const SWITCH_TIMEOUT: Duration = Duration::from_secs(20);
/// When the new session is told about the controllers: the PC drops the old
/// session's first, and ignores a repeat (stream/switch.js).
const PAD_HANDOFF: [Duration; 4] = [Duration::from_millis(150), Duration::from_millis(500), Duration::from_millis(1200), Duration::from_millis(2500)];

/// The tag of a switch the view started itself, from H.265 to H.264.
pub const CODEC_SWITCH: u32 = u32::MAX;

/// A session on its way to replace the one that's playing.
struct Switching {
    id: u64,
    tag: u32,
    opts: StreamOptions,
    sink: Arc<WindowSink>,
    session: Option<Box<Session>>,
    /// Its first picture is waiting in `sink`.
    has_picture: bool,
    deadline: Instant,
    /// Back to the old quality after a failed switch had already closed it.
    restoring: bool,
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
    /// Which session is on screen, and the last number given out.
    id: u64,
    last_id: u64,
    switching: Option<Switching>,
    /// The session on screen is closed; its last picture stays up until the
    /// switch under way brings a new one.
    released: bool,
    /// When to tell a new session about the controllers again.
    pad_handoff: Vec<Instant>,
    window: Arc<Window>,
    gpu: Gpu,
    /// Pictures shown since a layer came over the video ([`Self::layer_added`]).
    layer_shown: Option<u32>,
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
    rt: Option<tokio::runtime::Handle>,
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

        let mut opts = opts;
        opts.last_input = Some(Arc::new(Mutex::new(Instant::now())));
        let sink = WindowSink::new(1, notify.clone());
        let started = Instant::now();
        let session = rt.block_on(start_session(opts.clone(), sink.clone(), notify.clone(), 1))?;
        let mut state = InputState::new();
        if opts.guest {
            // Until Luma says whether this guest plays ([`StreamView::set_seat`]).
            state.set_controllers_only(true);
            state.set_controllers_blocked(true);
            state.set_controller_slot_offset(8);
        }
        let input = Arc::new(Mutex::new(state));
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
            id: 1,
            last_id: 1,
            switching: None,
            released: false,
            pad_handoff: Vec::new(),
            window,
            gpu,
            layer_shown: None,
            started,
            up_at: None,
            seconds: view.seconds,
            outcome: None,
            captured: false,
            fullscreen: false,
            keys: HashSet::new(),
            video_rect: Rect { left: 0.0, top: 0.0, width: 0.0, height: 0.0 },
            last_fatal: None,
            rt: Some(rt.handle().clone()),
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

    /// A web view was laid over the video. If that happens before the first
    /// picture, Windows never shows any: the window stays black until its
    /// surface is connected anew, which has to come after a picture.
    pub fn layer_added(&mut self) {
        self.layer_shown = Some(0);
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

    /// This person's part, as Luma has it: the controller numbers they use on
    /// the PC, how many they may have in the game, and for a guest whether
    /// they play (else they only watch). The player keeps numbers from 0.
    pub fn set_seat(&mut self, plays: bool, slot_base: u8, limit: Option<usize>) {
        let guest = self.opts.guest;
        let packets = self.with_input(|i| {
            let mut out = Vec::new();
            if guest {
                out.extend(i.set_controller_slot_offset(slot_base));
                out.extend(i.set_controllers_blocked(!plays));
            }
            i.set_controller_limit(limit);
            out
        });
        for p in packets.unwrap_or_default() {
            self.sender.send_untracked(p);
        }
    }

    /// Controllers this person has in the game.
    pub fn controller_count(&self) -> usize {
        self.with_input(|i| i.controller_count()).unwrap_or(0)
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

    /// Moves to another quality without a break in the picture, the way the
    /// browser does (stream/switch.js): a second session with `opts` starts
    /// unseen and unheard, and takes over with its first picture. For a lower
    /// bitrate the line is struggling, so the old session lets go of it first
    /// and its last picture stays up meanwhile. The outcome arrives as
    /// [`ViewRequest::Switched`]. False when a switch is already under way.
    pub fn switch(&mut self, rt: &tokio::runtime::Runtime, opts: StreamOptions, tag: u32) -> bool {
        if self.switching.is_some() || self.outcome.is_some() {
            return false;
        }
        if opts.bitrate_kbps < self.opts.bitrate_kbps && self.up_at.is_some() {
            self.release_session(rt.handle());
        }
        self.start_switch(rt.handle(), opts, tag, false);
        true
    }

    pub fn is_switching(&self) -> bool {
        self.switching.is_some()
    }

    fn start_switch(&mut self, rt: &tokio::runtime::Handle, mut opts: StreamOptions, tag: u32, restoring: bool) {
        self.last_id += 1;
        let id = self.last_id;
        opts.volume = self.opts.volume.held();
        opts.last_input = self.opts.last_input.clone();
        opts.report_after = SWITCH_TIMEOUT;
        // Behind a relay the direct routes have already lost.
        if self.session.stats().with(|s| s.relay) {
            opts.relay_hold = Duration::from_millis(250);
        }
        let sink = WindowSink::new(id, self.notify.clone());
        let notify = self.notify.clone();
        let start = start_session(opts.clone(), sink.clone(), notify.clone(), id);
        rt.spawn(async move {
            let result = start.await.map(Box::new).map_err(|e| format!("{e:#}"));
            notify(StreamEvent::Started(id, result));
        });
        self.rt = Some(rt.clone());
        self.switching = Some(Switching { id, tag, opts, sink, session: None, has_picture: false, deadline: Instant::now() + SWITCH_TIMEOUT, restoring });
    }

    /// Closes the session on screen; its last picture stays.
    fn release_session(&mut self, rt: &tokio::runtime::Handle) {
        if self.released {
            return;
        }
        self.release_keys();
        self.opts.volume.hold();
        self.released = true;
        let stop = self.session.stopper();
        rt.spawn(async move {
            // Its sound fades out first.
            tokio::time::sleep(Duration::from_millis(40)).await;
            stop.await;
        });
    }

    fn log_shown(&self) {
        let (decoded, shown) = self.session.stats().with(|s| (s.frames_decoded, s.frames_presented));
        log::info!("session {}: {decoded} pictures decoded, {shown} shown", self.id);
    }

    /// The new session has a picture: it is the stream now.
    fn take_over(&mut self) {
        if !self.switching.as_ref().is_some_and(|s| s.has_picture && s.session.is_some()) {
            return;
        }
        let (Some(next), Some(rt)) = (self.switching.take(), self.rt.clone()) else { return };
        self.log_shown();
        self.release_session(&rt);
        self.session = *next.session.expect("checked");
        self.sink = next.sink;
        // Its first picture was announced while the old session was on; from
        // here on it has to announce the next ones.
        self.sink.pending.store(false, Ordering::Release);
        self.id = next.id;
        self.opts = next.opts;
        self.released = false;
        self.last_fatal = None;
        self.up_at.get_or_insert_with(Instant::now);
        self.sender = self.session.input();
        if let Some(cc) = self.session.connection() {
            self.with_input(|i| i.set_streamer_size(cc.width, cc.height));
        }
        let _ = self.pad_tx.send(PadCommand::Sender(self.sender.clone()));
        let now = Instant::now();
        self.pad_handoff = PAD_HANDOFF.iter().map(|d| now + *d).collect();
        self.opts.volume.release();
        self.requests.push(ViewRequest::Switched { tag: next.tag, ok: !next.restoring });
        self.render();
    }

    /// The new session didn't make it: the old one just goes on, or, when it
    /// was closed already, comes back at the quality it had.
    fn switch_failed(&mut self, why: Outcome) {
        let (Some(next), Some(rt)) = (self.switching.take(), self.rt.clone()) else { return };
        log::warn!("the new session didn't take over: {}", why.message().unwrap_or_default());
        if let Some(session) = &next.session {
            rt.spawn(session.stopper());
        }
        if next.tag == CODEC_SWITCH {
            // The old one shows nothing any more.
            self.finish(why);
            return;
        }
        if !self.released {
            self.requests.push(ViewRequest::Switched { tag: next.tag, ok: false });
            return;
        }
        let refused = matches!(&why, Outcome::Ended(code, _) if luma_stream::protocol::close_codes::is_deliberate(*code));
        if next.restoring || refused {
            self.finish(why);
            return;
        }
        self.start_switch(&rt, self.opts.clone(), next.tag, true);
    }

    fn on_switching_event(&mut self, event: SessionEvent) {
        match &event {
            SessionEvent::Log { message, ty: Some(ty) } if format!("{ty:?}").starts_with("Fatal") => {
                self.switch_failed(Outcome::Failed(message.clone()));
            }
            SessionEvent::CodecTrouble => self.switch_failed(Outcome::Failed("the picture can't be decoded".into())),
            // It hasn't started for the user yet: that's take_over's to say.
            SessionEvent::ConnectionComplete(_) => {}
            _ => {
                if let Some(why) = handle_event(&event, &mut None) {
                    self.switch_failed(why);
                }
            }
        }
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

    /// When the stream ends by itself.
    fn time_limit(&self) -> Instant {
        match (self.up_at, self.seconds) {
            (Some(up), Some(s)) => up + s,
            (Some(_), None) => Instant::now() + Duration::from_secs(3600),
            (None, _) => self.started + START_TIMEOUT,
        }
    }

    /// When [`StreamView::tick`] next needs to run.
    pub fn deadline(&self) -> Instant {
        let limit = self.time_limit();
        let limit = self.pad_handoff.iter().copied().chain(self.switching.as_ref().map(|s| s.deadline)).fold(limit, Instant::min);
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
        let now = Instant::now();
        if self.pad_handoff.first().is_some_and(|at| now >= *at) {
            self.pad_handoff.retain(|at| now < *at);
            if let Some(packets) = self.with_input(|i| i.reannounce_controllers()) {
                for p in packets {
                    self.sender.send_untracked(p);
                }
            }
        }
        if self.switching.as_ref().is_some_and(|s| now >= s.deadline) {
            self.switch_failed(Outcome::Failed(format!("the stream didn't start within {} s", SWITCH_TIMEOUT.as_secs())));
        }
        if now >= self.time_limit() {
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
        if let Some(session) = self.switching.take().and_then(|s| s.session) {
            rt.block_on(session.stop());
        }
        rt.block_on(self.session.stop());
        let report = self.session.stats().report();
        self.log_shown();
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
            StreamEvent::NewFrame(id) if id != self.id => {
                if let Some(next) = self.switching.as_mut().filter(|s| s.id == id) {
                    next.has_picture = true;
                    self.take_over();
                }
            }
            StreamEvent::NewFrame(_) => {
                self.sink.pending.store(false, Ordering::Release);
                self.render();
            }
            StreamEvent::SystemKey { code, down } => {
                // One still on its way when the input was given up.
                if self.captured && !self.web_input {
                    self.on_key(code, down);
                }
            }
            StreamEvent::Started(id, result) => match (self.switching.as_mut().filter(|s| s.id == id), result) {
                (Some(next), Ok(session)) => {
                    next.session = Some(session);
                    self.take_over();
                }
                (Some(_), Err(why)) => self.switch_failed(Outcome::Failed(why)),
                // Given up on meanwhile.
                (None, Ok(session)) => {
                    if let Some(rt) = &self.rt {
                        rt.spawn(session.stopper());
                    }
                }
                (None, Err(_)) => {}
            },
            StreamEvent::Session(id, event) if id != self.id => {
                if self.switching.as_ref().is_some_and(|s| s.id == id) {
                    self.on_switching_event(event);
                }
            }
            // Closed to make room for the next one: what it still says is old news.
            StreamEvent::Session(..) if self.released => {}
            StreamEvent::Session(_, event) => {
                match &event {
                    // The same again, which now gets H.264. A switch under
                    // way does already.
                    SessionEvent::CodecTrouble => {
                        if let (None, Some(rt)) = (&self.switching, self.rt.clone()) {
                            self.start_switch(&rt, self.opts.clone(), CODEC_SWITCH, false);
                        }
                    }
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
                    use luma_stream::protocol::close_codes;
                    let refused = matches!(&outcome, Outcome::Ended(code, _) if close_codes::is_deliberate(*code) && *code != close_codes::MOVED);
                    match (&self.switching, self.rt.clone()) {
                        // The next session is on its way already.
                        (Some(_), Some(rt)) if !refused => self.release_session(&rt),
                        _ => self.finish(outcome),
                    }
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
            if let Some(shown) = &mut self.layer_shown {
                *shown += 1;
                // Once more a little later, should the layer still have been
                // settling in the first time.
                if matches!(*shown, 1 | 30) {
                    self.gpu.reconnect();
                }
                if *shown == 30 {
                    self.layer_shown = None;
                }
            }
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
                // (A guest has no mouse in the game.)
                if down && button == MouseButton::Left && !self.captured && !self.opts.guest {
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
                if let Some(Some(packet)) = self.with_input(|i| i.mouse_button(down, b)) {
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

/// Starts a session whose events reach `notify` with its number.
async fn start_session(opts: StreamOptions, sink: Arc<WindowSink>, notify: Notify, id: u64) -> Result<Session> {
    let mut session = Session::start(opts, sink).await?;
    let mut events = session.take_events();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            notify(StreamEvent::Session(id, event));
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
