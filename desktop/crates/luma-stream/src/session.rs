//! One stream: control socket, WebRTC peer, media pipelines, input and
//! Luma's activity reports. The order of messages is the browser's
//! (PROTOCOL.md section 2.1): Init -> (Setup) -> SetTransport -> StartStream
//! -> (offer) -> answer, with ICE candidates trickled both ways.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use bytes::BytesMut;
use tokio::sync::mpsc;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelState};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceCandidateInit,
    RTCIceServer, RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSessionDescription, Registry, SettingEngineBuilder,
};

use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use rtc::rtp_transceiver::rtp_sender::RTCPFeedback;

use crate::audio::{AudioPlayer, OpusDecoder, OpusLayout, Volume};
use crate::decoder::{give_up_h265, wanted_codecs, VideoDecoder, YuvFrame};
use crate::h264::{AssemblerConfig, AssemblerEvent, Codec, Frame, FrameAssembler, RtpPacket};
use crate::http::{self, ActivityAnswer, ActivityReport, CoopStream, QualitySample, ServerUrls};
use crate::input::{self, channel, InputFeedback, Packet};
use crate::protocol::{
    codecs, decode_json_frame, encode_general, ClientMessage, ConnectionComplete, GeneralClientMessage, GeneralServerMessage, IceCandidate,
    IceServer, LogMessageType, ServerMessage, SessionDescription, SignalingMessage, StatsMessage, StreamSettings, TransportType,
};
use crate::signaling::{self, SignalingEvent, SignalingSender};
use crate::stats::Stats;

/// Relay routes are held back this long so direct routes win
/// (transport/webrtc.js:32-37).
pub const RELAY_HOLD: Duration = Duration::from_millis(2500);
/// The browser gives up on WebRTC after this long (stream/index.js:54).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Luma's activity report interval (component/activity.js:11).
pub const ACTIVITY_REPORT_INTERVAL: Duration = Duration::from_secs(30);

pub type DecoderFactory = Arc<dyn Fn(Codec) -> Result<Box<dyn VideoDecoder>> + Send + Sync>;

#[derive(Clone)]
pub struct StreamOptions {
    pub urls: ServerUrls,
    /// The `mlSession` cookie value.
    pub session: String,
    pub host_id: u32,
    pub app_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub video_frame_queue_size: u32,
    pub audio_sample_queue_size: u32,
    pub play_audio_local: bool,
    pub relay_hold: Duration,
    pub audio: bool,
    /// How loud it plays; clones share the user's level.
    pub volume: Volume,
    pub activity_reports: bool,
    /// Joining someone's game (co-op): Luma decides what a guest may do; this
    /// client then sends no keyboard or mouse, no controllers until told it
    /// plays, and doesn't report the stream as its own.
    pub guest: bool,
    /// The first report waits this long (a session that may never take over
    /// must not speak for the stream).
    pub report_after: Duration,
    /// When the player last touched anything, shared with the session this one
    /// replaces so a quality switch doesn't count as playing.
    pub last_input: Option<Arc<Mutex<Instant>>>,
    pub decoder: DecoderFactory,
}

impl StreamOptions {
    /// The browser's defaults (static/default_settings.js) for the rest.
    pub fn new(urls: ServerUrls, session: String, host_id: u32, app_id: u32) -> Self {
        Self {
            urls,
            session,
            host_id,
            app_id,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20000,
            video_frame_queue_size: 3,
            audio_sample_queue_size: 20,
            play_audio_local: false,
            relay_hold: RELAY_HOLD,
            audio: true,
            volume: Volume::default(),
            activity_reports: true,
            guest: false,
            report_after: Duration::ZERO,
            last_input: None,
            decoder: Arc::new(crate::decoder::default_decoder),
        }
    }

    /// What to ask the host for, with the [`codecs`] it may pick from.
    pub fn stream_settings(&self, supported_codecs: u32) -> StreamSettings {
        StreamSettings {
            bitrate_kbps: self.bitrate_kbps,
            fps: self.fps,
            width: self.width,
            height: self.height,
            play_audio_local: self.play_audio_local,
            supported_codecs,
            hdr: false,
        }
    }
}

/// A decoded picture and when its data arrived.
pub struct DecodedFrame {
    pub yuv: YuvFrame,
    /// When the frame's last RTP packet was received.
    pub received_at: Instant,
    pub decoded_at: Instant,
    pub rtp_timestamp: u32,
}

/// Where decoded pictures go (a window, or nowhere when headless).
pub trait FrameSink: Send + Sync + 'static {
    fn on_frame(&self, frame: DecodedFrame);
}

/// Throws pictures away (headless runs still decode and time them).
pub struct NullSink;
impl FrameSink for NullSink {
    fn on_frame(&self, _frame: DecodedFrame) {}
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    Log { message: String, ty: Option<LogMessageType> },
    PeerState(RTCPeerConnectionState),
    /// The WebRTC peer connected.
    Connected,
    ConnectionComplete(ConnectionComplete),
    HdrMode(bool),
    ConnectionStatus(String),
    Feedback(InputFeedback),
    Activity(ActivityAnswer),
    /// The host ended the stream.
    Terminated { error_code: i64 },
    /// The control socket closed (4xxx = Luma ended it on purpose).
    Closed { code: u16, reason: String },
    Failed(String),
    /// H.265 doesn't decode here. Nothing more will be shown; a new session
    /// gets H.264.
    CodecTrouble,
}

/// Sends input packets; also tracks the last input for Luma's idle time.
#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::UnboundedSender<Packet>,
    last_input: Arc<Mutex<Instant>>,
}

impl InputSender {
    pub fn send(&self, packet: Packet) {
        self.touch();
        let _ = self.tx.send(packet);
    }

    pub fn send_all(&self, packets: impl IntoIterator<Item = Packet>) {
        for p in packets {
            self.send(p);
        }
    }

    /// Sends without counting it as player input (a pad's state can change
    /// by drift; the caller decides what counts, like activity.js does).
    pub fn send_untracked(&self, packet: Packet) {
        let _ = self.tx.send(packet);
    }

    /// Count something as player input without sending anything.
    pub fn touch(&self) {
        if let Ok(mut t) = self.last_input.lock() {
            *t = Instant::now();
        }
    }
}

struct ChannelTable {
    channels: Vec<Option<Arc<dyn DataChannel>>>,
    open: Vec<bool>,
    pending: Vec<Vec<Vec<u8>>>,
}

struct Shared {
    opts: StreamOptions,
    signaling: SignalingSender,
    events: mpsc::UnboundedSender<SessionEvent>,
    stats: Arc<Stats>,
    sink: Arc<dyn FrameSink>,
    channels: Mutex<ChannelTable>,
    peer: Mutex<Option<Arc<dyn PeerConnection>>>,
    remote_description_set: AtomicBool,
    pending_candidates: Mutex<Vec<IceCandidate>>,
    last_input: Arc<Mutex<Instant>>,
    connection: Mutex<Option<ConnectionComplete>>,
    stopping: AtomicBool,
    connected: AtomicBool,
}

impl Shared {
    fn emit(&self, event: SessionEvent) {
        let _ = self.events.send(event);
    }

    fn peer(&self) -> Option<Arc<dyn PeerConnection>> {
        self.peer.lock().ok().and_then(|p| p.clone())
    }
}

pub struct Session {
    pub events: mpsc::UnboundedReceiver<SessionEvent>,
    input: InputSender,
    shared: Arc<Shared>,
}

impl Session {
    /// Connects and starts the stream. Returns once the control socket is
    /// open and `Init` is sent; everything else arrives as [`SessionEvent`]s.
    pub async fn start(opts: StreamOptions, sink: Arc<dyn FrameSink>) -> Result<Session> {
        let (signaling, mut ws_events) = signaling::connect(&opts.urls, &opts.session).await?;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Packet>();
        let last_input = opts.last_input.clone().unwrap_or_else(|| Arc::new(Mutex::new(Instant::now())));
        let stats = Arc::new(Stats::default());
        stats.with(|s| s.started_at = Some(Instant::now()));

        let shared = Arc::new(Shared {
            opts: opts.clone(),
            signaling: signaling.clone(),
            events: events_tx,
            stats: stats.clone(),
            sink,
            channels: Mutex::new(ChannelTable {
                channels: vec![None; channel::COUNT],
                open: vec![false; channel::COUNT],
                pending: vec![Vec::new(); channel::COUNT],
            }),
            peer: Mutex::new(None),
            remote_description_set: AtomicBool::new(false),
            pending_candidates: Mutex::new(Vec::new()),
            last_input: last_input.clone(),
            connection: Mutex::new(None),
            stopping: AtomicBool::new(false),
            connected: AtomicBool::new(false),
        });

        // 1. Init, first thing on the socket (stream/index.js:304-313).
        signaling.send(&ClientMessage::Init {
            host_id: opts.host_id,
            app_id: opts.app_id,
            video_frame_queue_size: opts.video_frame_queue_size,
            audio_sample_queue_size: opts.audio_sample_queue_size,
        });

        // Asking the graphics card takes a moment the first time: start now.
        let (width, height) = (opts.width, opts.height);
        tokio::task::spawn_blocking(move || wanted_codecs(width, height));

        // Control messages.
        {
            let shared = shared.clone();
            tokio::spawn(async move {
                while let Some(event) = ws_events.recv().await {
                    match event {
                        SignalingEvent::Message(message) => {
                            if let Err(e) = on_server_message(&shared, message).await {
                                log::warn!("{e:#}");
                                shared.emit(SessionEvent::Failed(format!("{e:#}")));
                            }
                        }
                        SignalingEvent::Closed { code, reason } => {
                            shared.emit(SessionEvent::Closed { code, reason });
                            break;
                        }
                    }
                }
            });
        }

        // Input packets -> data channels.
        {
            let weak = Arc::downgrade(&shared);
            tokio::spawn(async move {
                while let Some((id, data)) = input_rx.recv().await {
                    let Some(shared) = weak.upgrade() else { break };
                    send_on_channel(&shared, id, data).await;
                }
            });
        }

        // The selected route's numbers, once a second.
        {
            let weak = Arc::downgrade(&shared);
            tokio::spawn(route_loop(weak));
        }

        // Luma's activity report every 30 s (AFK rules, PROTOCOL.md 3.1).
        if opts.activity_reports {
            let weak = Arc::downgrade(&shared);
            tokio::spawn(activity_loop(weak));
        }

        // The browser falls back after 15 s without a connection.
        {
            let weak = Arc::downgrade(&shared);
            tokio::spawn(async move {
                tokio::time::sleep(CONNECT_TIMEOUT).await;
                let Some(shared) = weak.upgrade() else { return };
                if !shared.connected.load(Ordering::Relaxed) && !shared.stopping.load(Ordering::Relaxed) {
                    shared.emit(SessionEvent::Failed(format!("WebRTC didn't connect within {} s", CONNECT_TIMEOUT.as_secs())));
                }
            });
        }

        Ok(Session { events: events_rx, input: InputSender { tx: input_tx, last_input }, shared })
    }

    pub fn input(&self) -> InputSender {
        self.input.clone()
    }

    /// Takes the event stream (to hand it to another task); afterwards
    /// `events` is empty.
    pub fn take_events(&mut self) -> mpsc::UnboundedReceiver<SessionEvent> {
        let (_tx, empty) = mpsc::unbounded_channel();
        std::mem::replace(&mut self.events, empty)
    }

    pub fn stats(&self) -> Arc<Stats> {
        self.shared.stats.clone()
    }

    /// Bytes sent on a data channel that the streamer hasn't acknowledged
    /// yet (`None`: channel not open). On a reliable channel, 0 after a send
    /// means the streamer's SCTP stack received it.
    pub async fn unacknowledged(&self, channel: u8) -> Option<usize> {
        let dc = {
            let table = self.shared.channels.lock().ok()?;
            if !*table.open.get(channel as usize)? {
                return None;
            }
            table.channels.get(channel as usize)?.clone()?
        };
        dc.outstanding_bytes().await.ok()
    }

    /// Sends one packet now (not through the input queue) and returns the
    /// channel's unacknowledged byte count right after handing it to SCTP.
    pub async fn send_now(&self, channel: u8, data: &[u8]) -> Result<usize> {
        let dc = {
            let table = self.shared.channels.lock().map_err(|_| anyhow!("poisoned"))?;
            table.channels.get(channel as usize).cloned().flatten().ok_or_else(|| anyhow!("channel {channel} isn't open"))?
        };
        dc.send(BytesMut::from(data)).await?;
        Ok(dc.outstanding_bytes().await.unwrap_or(0))
    }

    /// Whether a data channel delivers reliably (retransmits until acknowledged).
    pub async fn channel_is_reliable(&self, channel: u8) -> Option<bool> {
        let dc = self.shared.channels.lock().ok()?.channels.get(channel as usize)?.clone()?;
        let retransmits = dc.max_retransmits().await.ok()?;
        let lifetime = dc.max_packet_life_time().await.ok()?;
        Some(retransmits.is_none() && lifetime.is_none())
    }

    pub fn connection(&self) -> Option<ConnectionComplete> {
        self.shared.connection.lock().ok().and_then(|c| c.clone())
    }

    /// Ends the stream the way the browser's Exit does: `"Stop"` on GENERAL
    /// (ends this stream's session on the host, not the game), a moment
    /// for it to leave, then the peer and the socket close.
    pub async fn stop(&self) {
        self.stopper().await
    }

    /// [`Session::stop`] as a task of its own, to end a replaced session
    /// without waiting for it.
    pub fn stopper(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        stop(self.shared.clone())
    }
}

async fn stop(shared: Arc<Shared>) {
    if shared.stopping.swap(true, Ordering::Relaxed) {
        return;
    }
    let dc = shared.channels.lock().ok().and_then(|t| t.channels[channel::GENERAL as usize].clone());
    if let Some(dc) = dc {
        let _ = dc.send(BytesMut::from(&encode_general(&GeneralClientMessage::Stop)[..])).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if let Some(peer) = shared.peer() {
        let _ = peer.close().await;
    }
    shared.signaling.close();
}

async fn on_server_message(shared: &Arc<Shared>, message: ServerMessage) -> Result<()> {
    match message {
        ServerMessage::Setup { ice_servers } => {
            let urls: Vec<String> = ice_servers.iter().flat_map(|s| s.urls.clone()).collect();
            log::info!("ICE servers: {}", urls.join(", "));
            let peer = create_peer(shared, &ice_servers).await?;
            *shared.peer.lock().unwrap() = Some(peer);
            // 3. + 4. (stream/index.js:507-509, 730-771)
            shared.signaling.send(&ClientMessage::SetTransport(TransportType::WebRTC));
            let (width, height) = (shared.opts.width, shared.opts.height);
            let codecs = tokio::task::spawn_blocking(move || wanted_codecs(width, height)).await?;
            shared.signaling.send(&ClientMessage::StartStream { settings: shared.opts.stream_settings(codecs) });
        }
        ServerMessage::WebRtc(SignalingMessage::Description(desc)) => on_remote_description(shared, desc).await?,
        ServerMessage::WebRtc(SignalingMessage::AddIceCandidate(candidate)) => {
            if shared.remote_description_set.load(Ordering::Acquire) {
                add_remote_candidate(shared, candidate);
            } else {
                shared.pending_candidates.lock().unwrap().push(candidate);
            }
        }
        ServerMessage::ConnectionComplete(cc) => {
            log::info!(
                "stream up: {} {}x{}@{} audio {} Hz x{}",
                codecs::name(cc.format).unwrap_or("?"),
                cc.width,
                cc.height,
                cc.fps,
                cc.audio_sample_rate,
                cc.audio_channel_count
            );
            if !matches!(cc.format, codecs::H264 | codecs::H265) {
                shared.emit(SessionEvent::Failed(format!("host picked {}, which this client can't decode", codecs::name(cc.format).unwrap_or("an unknown codec"))));
            }
            *shared.connection.lock().unwrap() = Some(cc.clone());
            shared.emit(SessionEvent::ConnectionComplete(cc));
        }
        ServerMessage::ConnectionTerminated { error_code } => {
            if !shared.stopping.load(Ordering::Relaxed) {
                shared.emit(SessionEvent::Terminated { error_code });
            }
        }
        ServerMessage::DebugLog { message, ty } => shared.emit(SessionEvent::Log { message, ty }),
        ServerMessage::UpdateApp { app } => log::info!("app update: {app}"),
    }
    Ok(())
}

// -- WebRTC peer

fn video_feedback() -> Vec<RTCPFeedback> {
    ["nack", "nack pli", "goog-remb"]
        .iter()
        .map(|f| {
            let (typ, parameter) = f.split_once(' ').unwrap_or((f, ""));
            RTCPFeedback { typ: typ.to_string(), parameter: parameter.to_string() }
        })
        .collect()
}

fn media_engine() -> Result<MediaEngine> {
    let mut media = MediaEngine::default();
    // What the streamer offers for H.264 (Constrained Baseline id) and H.265
    // (Main); the host encodes whatever StartStream allowed (PROTOCOL.md 4.1).
    for (mime_type, payload_type, fmtp) in
        [(MIME_TYPE_H264, 96, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"), (MIME_TYPE_HEVC, 98, "")]
    {
        media.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: mime_type.to_owned(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: fmtp.to_owned(),
                    rtcp_feedback: video_feedback(),
                },
                payload_type,
                ..Default::default()
            },
            RtpCodecKind::Video,
        )?;
    }
    media.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 111,
            ..Default::default()
        },
        RtpCodecKind::Audio,
    )?;
    Ok(media)
}

async fn create_peer(shared: &Arc<Shared>, ice_servers: &[IceServer]) -> Result<Arc<dyn PeerConnection>> {
    let mut media = media_engine()?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(
            ice_servers
                .iter()
                .map(|s| RTCIceServer { urls: s.urls.clone(), username: s.username.clone(), credential: s.credential.clone(), ..Default::default() })
                .collect(),
        )
        .build();
    let handler = Arc::new(Handler { shared: Arc::downgrade(shared) });
    let mut settings = SettingEngineBuilder::new();
    if let Some(filter) = crate::ice::ip_filter(shared.opts.urls.host().as_deref()) {
        settings = settings.with_ip_filter(filter);
    }
    if let Some(tls) = crate::ice::turn_tls() {
        settings = settings.with_turn_tls(tls);
    }
    let peer = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_setting_engine(settings.build())
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_udp_addrs(vec!["0.0.0.0:0"])
        .build()
        .await
        .context("creating the WebRTC peer")?;
    Ok(Arc::new(peer))
}

/// A remote candidate on loopback / link-local: we never gather on those,
/// so every check to it fails (os error 10049).
pub fn remote_candidate_usable(candidate: &str) -> bool {
    // candidate:<foundation> <component> <proto> <priority> <address> <port> typ ...
    match candidate.split_whitespace().nth(4).and_then(|a| a.parse::<std::net::IpAddr>().ok()) {
        Some(ip) => crate::ice::usable(ip),
        None => true, // mDNS names etc.
    }
}

fn is_relay(candidate: &str) -> bool {
    candidate.split_whitespace().collect::<Vec<_>>().windows(2).any(|w| w[0] == "typ" && w[1] == "relay")
}

/// Takes `typ relay` candidates out of an SDP, to add later (webrtc.js:145-171).
pub fn strip_relay_candidates(sdp: &str) -> (String, Vec<IceCandidate>) {
    let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut mids: Vec<Option<String>> = Vec::new();
    let mut mline: i32 = -1;
    let mut kept = Vec::new();
    let mut held: Vec<(String, usize)> = Vec::new();
    for line in sdp.split(eol) {
        if line.starts_with("m=") {
            mline += 1;
            mids.push(None);
        } else if let (Some(mid), true) = (line.strip_prefix("a=mid:"), mline >= 0) {
            mids[mline as usize] = Some(mid.to_string());
        }
        if mline >= 0 && line.starts_with("a=candidate:") && is_relay(line) {
            held.push((line[2..].to_string(), mline as usize));
            continue;
        }
        kept.push(line);
    }
    let held = held
        .into_iter()
        .map(|(candidate, m)| IceCandidate { candidate, sdp_mid: mids[m].clone(), sdp_mline_index: Some(m as u16), username_fragment: None })
        .collect();
    (kept.join(eol), held)
}

async fn on_remote_description(shared: &Arc<Shared>, desc: SessionDescription) -> Result<()> {
    let peer = shared.peer().ok_or_else(|| anyhow!("got a description before Setup"))?;
    if desc.ty != "offer" {
        // The server makes the offers; anything else is unexpected.
        log::warn!("ignoring remote description of type {}", desc.ty);
        return Ok(());
    }
    log::trace!("remote offer:\n{}", desc.sdp);
    let (sdp, held) = strip_relay_candidates(&desc.sdp);
    peer.set_remote_description(RTCSessionDescription::offer(sdp)?).await.context("set_remote_description")?;
    shared.remote_description_set.store(true, Ordering::Release);
    let answer = peer.create_answer(None).await.context("create_answer")?;
    peer.set_local_description(answer.clone()).await.context("set_local_description")?;
    let local = peer.local_description().await.unwrap_or(answer);
    log::trace!("local answer:\n{}", local.sdp);
    shared.signaling.send(&ClientMessage::WebRtc(SignalingMessage::Description(SessionDescription { ty: "answer".into(), sdp: local.sdp })));

    for candidate in held {
        add_remote_candidate_after(shared, candidate, shared.opts.relay_hold);
    }
    let pending = std::mem::take(&mut *shared.pending_candidates.lock().unwrap());
    for candidate in pending {
        add_remote_candidate(shared, candidate);
    }
    Ok(())
}

fn add_remote_candidate(shared: &Arc<Shared>, candidate: IceCandidate) {
    let delay = if is_relay(&candidate.candidate) { shared.opts.relay_hold } else { Duration::ZERO };
    add_remote_candidate_after(shared, candidate, delay);
}

fn add_remote_candidate_after(shared: &Arc<Shared>, candidate: IceCandidate, delay: Duration) {
    let weak = Arc::downgrade(shared);
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let Some(peer) = weak.upgrade().and_then(|s| s.peer()) else { return };
        if candidate.candidate.is_empty() || !remote_candidate_usable(&candidate.candidate) {
            return;
        }
        let init = RTCIceCandidateInit {
            candidate: candidate.candidate.clone(),
            sdp_mid: candidate.sdp_mid.clone(),
            sdp_mline_index: candidate.sdp_mline_index,
            username_fragment: candidate.username_fragment.clone(),
            ..Default::default()
        };
        if let Err(e) = peer.add_ice_candidate(init).await {
            log::debug!("add_ice_candidate({}): {e}", candidate.candidate);
        }
    });
}

struct Handler {
    shared: Weak<Shared>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        let Some(shared) = self.shared.upgrade() else { return };
        let Ok(init) = event.candidate.to_json() else { return };
        let candidate =
            IceCandidate { candidate: init.candidate, sdp_mid: init.sdp_mid, sdp_mline_index: init.sdp_mline_index, username_fragment: init.username_fragment };
        let delay = if is_relay(&candidate.candidate) { shared.opts.relay_hold } else { Duration::ZERO };
        log::debug!("local candidate: {}", candidate.candidate);
        let signaling = shared.signaling.clone();
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            signaling.send(&ClientMessage::WebRtc(SignalingMessage::AddIceCandidate(candidate)));
        });
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let Some(shared) = self.shared.upgrade() else { return };
        log::info!("peer connection: {state}");
        shared.emit(SessionEvent::PeerState(state));
        match state {
            RTCPeerConnectionState::Connected => {
                shared.connected.store(true, Ordering::Relaxed);
                shared.emit(SessionEvent::Connected);
            }
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                shared.connected.store(false, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let Some(shared) = self.shared.upgrade() else { return };
        tokio::spawn(data_channel_task(Arc::downgrade(&shared), dc));
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let Some(shared) = self.shared.upgrade() else { return };
        let kind = track.kind().await;
        log::debug!("on_track: kind {kind:?}, id {:?}, ssrcs {:?}", track.track_id().await, track.ssrcs().await);
        match kind {
            RtpCodecKind::Video => {
                tokio::spawn(video_task(shared, track));
            }
            RtpCodecKind::Audio => {
                if shared.opts.audio {
                    tokio::spawn(audio_task(shared, track));
                } else {
                    tokio::spawn(async move { while track.poll().await.is_some() {} });
                }
            }
            other => log::warn!("ignoring a {other:?} track"),
        }
    }
}

// -- data channels

async fn data_channel_task(shared: Weak<Shared>, dc: Arc<dyn DataChannel>) {
    let label = dc.label().await.unwrap_or_default();
    let Some(id) = channel::from_label(&label) else {
        log::debug!("unknown data channel {label:?}");
        return;
    };
    log::debug!("data channel {label} ({id})");
    {
        let Some(s) = shared.upgrade() else { return };
        s.channels.lock().unwrap().channels[id as usize] = Some(dc.clone());
        if matches!(dc.ready_state().await, Ok(RTCDataChannelState::Open)) {
            mark_open(&s, id).await;
        }
    }
    while let Some(event) = dc.poll().await {
        let Some(s) = shared.upgrade() else { return };
        match event {
            DataChannelEvent::OnOpen => mark_open(&s, id).await,
            DataChannelEvent::OnMessage(message) => {
                if message.is_string {
                    log::warn!("text message on data channel {label}");
                    continue;
                }
                on_channel_message(&s, id, &dc, &message.data).await;
            }
            DataChannelEvent::OnClose => break,
            _ => {}
        }
    }
    if let Some(s) = shared.upgrade() {
        let mut table = s.channels.lock().unwrap();
        table.open[id as usize] = false;
    }
}

async fn mark_open(shared: &Arc<Shared>, id: u8) {
    log::debug!("data channel {id} open");
    let (dc, pending) = {
        let mut table = shared.channels.lock().unwrap();
        table.open[id as usize] = true;
        (table.channels[id as usize].clone(), std::mem::take(&mut table.pending[id as usize]))
    };
    if let Some(dc) = dc {
        for data in pending {
            let _ = dc.send(BytesMut::from(&data[..])).await;
        }
    }
}

async fn send_on_channel(shared: &Arc<Shared>, id: u8, data: Vec<u8>) {
    let dc = {
        let mut table = shared.channels.lock().unwrap();
        let idx = id as usize;
        if idx >= channel::COUNT {
            return;
        }
        if !table.open[idx] || table.channels[idx].is_none() {
            // Queued until the channel opens, like the browser (webrtc.js:819-835).
            table.pending[idx].push(data);
            return;
        }
        table.channels[idx].clone().expect("checked")
    };
    if let Err(e) = dc.send(BytesMut::from(&data[..])).await {
        log::debug!("send on channel {id}: {e}");
    }
}

async fn on_channel_message(shared: &Arc<Shared>, id: u8, dc: &Arc<dyn DataChannel>, data: &[u8]) {
    match id {
        channel::RTT => {
            if let Some(reply) = input::rtt_reply(data) {
                let _ = dc.send(BytesMut::from(&reply[..])).await;
            }
        }
        channel::GENERAL => match decode_json_frame(data).map(serde_json::from_str::<GeneralServerMessage>) {
            Some(Ok(GeneralServerMessage::HdrModeUpdate { enabled })) => shared.emit(SessionEvent::HdrMode(enabled)),
            Some(Ok(GeneralServerMessage::ConnectionStatusUpdate { status })) => shared.emit(SessionEvent::ConnectionStatus(status)),
            other => log::debug!("general message not understood: {other:?}"),
        },
        channel::STATS => {
            if let Some(Ok(message)) = decode_json_frame(data).map(serde_json::from_str::<StatsMessage>) {
                record_streamer_stats(&shared.stats, message);
            }
        }
        channel::CONTROLLERS => {
            if let Some(feedback) = input::parse_controllers_feedback(data) {
                shared.emit(SessionEvent::Feedback(feedback));
            }
        }
        channel::TOUCH => {
            if let Some(feedback) = input::parse_touch_feedback(data) {
                shared.emit(SessionEvent::Feedback(feedback));
            }
        }
        _ => {}
    }
}

// -- video

/// After a loss, frames are held back until a key frame comes, but not
/// longer than this (in case the host answers PLIs with recovery frames).
const KEYFRAME_WAIT: Duration = Duration::from_millis(1000);
const PLI_INTERVAL: Duration = Duration::from_millis(250);

async fn video_task(shared: Arc<Shared>, track: Arc<dyn TrackRemote>) {
    let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
    // The host said what it encodes before it offered the track.
    let codec = match shared.connection.lock().unwrap().as_ref().map(|c| c.format) {
        Some(codecs::H265) => Codec::H265,
        _ => Codec::H264,
    };
    log::info!("{codec:?} video track (ssrc {ssrc})");
    let need_keyframe = Arc::new(AtomicBool::new(false));
    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<Frame>();
    {
        let shared = shared.clone();
        let need_keyframe = need_keyframe.clone();
        std::thread::Builder::new()
            .name("luma-video-decode".into())
            .spawn(move || decode_thread(shared, codec, frame_rx, need_keyframe))
            .expect("spawn decoder thread");
    }
    let mut assembler = FrameAssembler::new(AssemblerConfig { codec, ..Default::default() });
    // Start on a key frame (the host sends one first).
    let mut waiting_keyframe: Option<Instant> = Some(Instant::now());
    let mut last_pli: Option<Instant> = None;
    let mut jitter = crate::stats::Jitter::default();
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let send_pli = |last_pli: &mut Option<Instant>| {
        let now = Instant::now();
        if last_pli.is_some_and(|t| now.duration_since(t) < PLI_INTERVAL) {
            return;
        }
        *last_pli = Some(now);
        shared.stats.with(|s| s.plis_sent += 1);
        let track = track.clone();
        tokio::spawn(async move {
            let _ = track.write_rtcp(vec![Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc: ssrc })]).await;
        });
    };

    loop {
        let events = tokio::select! {
            event = track.poll() => match event {
                Some(TrackRemoteEvent::OnRtpPacket(packet)) => {
                    let now = Instant::now();
                    let jitter_ms = jitter.packet(now, packet.header.timestamp, 90000.0);
                    shared.stats.with(|s| {
                        s.jitter_ms = Some(jitter_ms);
                        s.video_packets += 1;
                        s.video_bytes += packet.payload.len() as u64 + 12;
                    });
                    assembler.push(RtpPacket {
                        sequence_number: packet.header.sequence_number,
                        timestamp: packet.header.timestamp,
                        marker: packet.header.marker,
                        payload: packet.payload,
                        received_at: now,
                    })
                }
                Some(TrackRemoteEvent::OnEnded) | None => break,
                Some(_) => continue,
            },
            _ = tick.tick() => assembler.poll(Instant::now()),
        };
        for event in events {
            match event {
                AssemblerEvent::Frame(frame) => {
                    shared.stats.with(|s| s.frames_assembled += 1);
                    if need_keyframe.swap(false, Ordering::AcqRel) && waiting_keyframe.is_none() {
                        waiting_keyframe = Some(Instant::now());
                        send_pli(&mut last_pli);
                    }
                    if let Some(since) = waiting_keyframe {
                        if frame.is_keyframe() {
                            waiting_keyframe = None;
                        } else if since.elapsed() < KEYFRAME_WAIT {
                            shared.stats.with(|s| s.frames_dropped += 1);
                            send_pli(&mut last_pli);
                            continue;
                        } else {
                            log::debug!("no key frame after {KEYFRAME_WAIT:?}; decoding anyway");
                            waiting_keyframe = None;
                        }
                    }
                    if frame.is_keyframe() {
                        shared.stats.with(|s| s.keyframes += 1);
                    }
                    if frame_tx.send(frame).is_err() {
                        // Nothing decodes them any more. They still arrive
                        // until the session closes and must go somewhere.
                        while track.poll().await.is_some() {}
                        return;
                    }
                }
                AssemblerEvent::Lost { packets } => {
                    shared.stats.with(|s| s.packets_lost += packets);
                    if waiting_keyframe.is_none() {
                        waiting_keyframe = Some(Instant::now());
                    }
                    send_pli(&mut last_pli);
                }
            }
        }
    }
    log::info!("video track ended");
}

/// H.265 is given up on when this many key frames in a row don't decode, or
/// when pictures take too long for this many on average.
const H265_BAD_KEYFRAMES: u32 = 2;
const H265_SLOW_PICTURES: u32 = 120;

/// Watches whether H.265 works out on this PC.
struct H265Watch {
    bad_keyframes: u32,
    pictures: u32,
    spent: Duration,
    /// Longer than this on average and the stream can't keep up.
    limit: Duration,
}

impl H265Watch {
    fn new(fps: u32) -> Self {
        // Some old cards only pretend to decode H.265 and can take longer
        // than a frame. H.264 wouldn't be much quicker below 12 ms.
        let limit = Duration::from_secs_f64(1.0 / fps.max(1) as f64).max(Duration::from_millis(12));
        Self { bad_keyframes: 0, pictures: 0, spent: Duration::ZERO, limit }
    }

    /// False once it doesn't.
    fn works(&mut self, keyframe: bool, decoded: bool, took: Duration) -> bool {
        if keyframe {
            self.bad_keyframes = if decoded { 0 } else { self.bad_keyframes + 1 };
        }
        if decoded {
            self.pictures += 1;
            self.spent += took;
        }
        let mut slow = false;
        if self.pictures == H265_SLOW_PICTURES {
            slow = self.spent / self.pictures > self.limit;
            (self.pictures, self.spent) = (0, Duration::ZERO);
        }
        self.bad_keyframes < H265_BAD_KEYFRAMES && !slow
    }
}

fn decode_thread(shared: Arc<Shared>, codec: Codec, frames: std::sync::mpsc::Receiver<Frame>, need_keyframe: Arc<AtomicBool>) {
    let mut decoder = match (shared.opts.decoder)(codec) {
        Ok(d) => d,
        Err(e) if codec == Codec::H265 => {
            log::warn!("no H.265 decoder ({e:#}); H.264 it is");
            give_up_h265();
            shared.emit(SessionEvent::CodecTrouble);
            return;
        }
        Err(e) => {
            shared.emit(SessionEvent::Failed(format!("no video decoder: {e:#}")));
            return;
        }
    };
    let mut watch = (codec == Codec::H265).then(|| H265Watch::new(shared.opts.fps));
    let mut yuv = YuvFrame::default();
    while let Ok(frame) = frames.recv() {
        let started = Instant::now();
        let result = decoder.decode(&frame.data, &mut yuv);
        if let Some(watch) = &mut watch {
            if !watch.works(frame.is_keyframe(), result.is_ok(), started.elapsed()) {
                log::warn!("H.265 isn't working out here ({}); H.264 it is", result.map_or_else(|e| format!("{e:#}"), |_| "too slow".into()));
                give_up_h265();
                shared.emit(SessionEvent::CodecTrouble);
                return;
            }
        }
        // It can change while streaming (see WithFallback).
        shared.stats.with(|s| s.decoder = Some(decoder.name()));
        match result {
            Ok(true) => {
                let now = Instant::now();
                shared.stats.record_decoded(frame.last_packet_at, now - started, now, yuv.width, yuv.height);
                shared.sink.on_frame(DecodedFrame {
                    yuv: std::mem::take(&mut yuv),
                    received_at: frame.last_packet_at,
                    decoded_at: now,
                    rtp_timestamp: frame.timestamp,
                });
            }
            Ok(false) => {}
            Err(e) => {
                log::debug!("decode error: {e:#}");
                shared.stats.with(|s| s.decode_errors += 1);
                need_keyframe.store(true, Ordering::Release);
            }
        }
    }
}

// -- audio

async fn audio_task(shared: Arc<Shared>, track: Arc<dyn TrackRemote>) {
    log::info!("audio track");
    let (tx, rx) = std::sync::mpsc::channel::<(u16, bytes::Bytes)>();
    {
        let shared = shared.clone();
        std::thread::Builder::new().name("luma-audio".into()).spawn(move || audio_thread(shared, rx)).expect("spawn audio thread");
    }
    while let Some(event) = track.poll().await {
        match event {
            TrackRemoteEvent::OnRtpPacket(packet) => {
                shared.stats.with(|s| s.audio_packets += 1);
                if tx.send((packet.header.sequence_number, packet.payload)).is_err() {
                    break;
                }
            }
            TrackRemoteEvent::OnEnded => break,
            _ => {}
        }
    }
}

fn audio_thread(shared: Arc<Shared>, packets: std::sync::mpsc::Receiver<(u16, bytes::Bytes)>) {
    // The WebRTC Opus track is stereo; ConnectionComplete describes the
    // host's layout, which only matters for surround.
    let layout = OpusLayout::default();
    let mut decoder = match OpusDecoder::new(&layout) {
        Ok(d) => d,
        Err(e) => {
            log::warn!("no audio: {e:#}");
            return;
        }
    };
    let mut player = match AudioPlayer::new(layout.sample_rate, decoder.channels(), shared.opts.volume.clone()) {
        Ok(p) => {
            log::info!("audio output: {}", p.device_description());
            shared.stats.with(|s| s.audio_output = Some(p.device_description()));
            Some(p)
        }
        Err(e) => {
            log::warn!("no audio output ({e:#}); decoding only");
            None
        }
    };
    let mut last_seq: Option<u16> = None;
    while let Ok((seq, payload)) = packets.recv() {
        if let Some(prev) = last_seq {
            let gap = seq.wrapping_sub(prev);
            if gap == 0 || gap > 0x8000 {
                continue; // duplicate or late
            }
            // Conceal up to 3 lost packets.
            for _ in 1..gap.min(4) {
                if let (Ok(pcm), Some(p)) = (decoder.decode(None), player.as_mut()) {
                    p.push(pcm);
                }
            }
        }
        last_seq = Some(seq);
        match decoder.decode(Some(&payload)) {
            Ok(pcm) => {
                let peak = pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
                shared.stats.with(|s| {
                    s.audio_decoded += 1;
                    s.audio_peak = s.audio_peak.max(peak);
                    if let Some(p) = player.as_ref() {
                        s.audio_underruns = p.underruns();
                    }
                });
                if let Some(p) = player.as_mut() {
                    p.push(pcm);
                }
            }
            Err(e) => log::debug!("{e:#}"),
        }
    }
    if let Some(p) = player {
        shared.stats.with(|s| s.audio_underruns = p.underruns());
    }
}

// -- streamer and route stats

/// What the streamer sends on the STATS channel (stream/stats.js onMessage).
pub fn record_streamer_stats(stats: &Stats, message: StatsMessage) {
    stats.with(|s| match message {
        StatsMessage::Rtt { rtt_ms, rtt_variance_ms } => {
            s.rtt_ms = Some(rtt_ms);
            s.rtt_variance_ms = Some(rtt_variance_ms);
        }
        StatsMessage::Video { host_processing_latency, min_streamer_processing_time_ms, max_streamer_processing_time_ms, avg_streamer_processing_time_ms } => {
            s.host_latency_ms = host_processing_latency.as_ref().and_then(|v| {
                let f = |k: &str| v.get(k).and_then(|x| x.as_f64());
                Some([f("min_host_processing_latency_ms")?, f("max_host_processing_latency_ms")?, f("avg_host_processing_latency_ms")?])
            });
            s.streamer_time_ms = Some([min_streamer_processing_time_ms, max_streamer_processing_time_ms, avg_streamer_processing_time_ms]);
        }
        StatsMessage::BrowserRtt { rtt_ms } => s.browser_rtt_ms = Some(rtt_ms),
    });
}

/// The selected candidate pair's RTT and candidate types, like the browser's
/// getStats() candidate-pair entry (transport/webrtc.js).
async fn route_loop(shared: Weak<Shared>) {
    use rtc::statistics::report::RTCStatsReportEntry;
    use rtc::statistics::StatsSelector;
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        interval.tick().await;
        let Some(s) = shared.upgrade() else { return };
        if s.stopping.load(Ordering::Relaxed) {
            return;
        }
        if !s.connected.load(Ordering::Relaxed) {
            continue;
        }
        let Some(peer) = s.peer() else { continue };
        let report = peer.get_stats(Instant::now(), StatsSelector::None).await;
        let pair = report
            .transport()
            .and_then(|t| report.get(&t.selected_candidate_pair_id))
            .and_then(|e| match e {
                RTCStatsReportEntry::IceCandidatePair(p) => Some(p),
                _ => None,
            })
            .or_else(|| report.candidate_pairs().find(|p| p.nominated));
        let Some(pair) = pair else { continue };
        let rtt = pair.current_round_trip_time;
        let candidate = |id: &str| match report.get(id) {
            Some(RTCStatsReportEntry::LocalCandidate(c)) | Some(RTCStatsReportEntry::RemoteCandidate(c)) => Some((c.candidate_type.to_string(), c.protocol.clone())),
            _ => None,
        };
        let local = candidate(&pair.local_candidate_id);
        let remote = candidate(&pair.remote_candidate_id);
        s.stats.with(|st| {
            if rtt > 0.0 {
                st.ice_rtt_ms = Some((rtt * 1000.0 * 10.0).round() / 10.0);
            }
            st.local_candidate = local.as_ref().map(|c| c.0.clone());
            st.remote_candidate = remote.as_ref().map(|c| c.0.clone());
            st.ice_protocol = local.as_ref().map(|c| c.1.clone()).filter(|p| !p.is_empty());
            st.relay = st.local_candidate.as_deref() == Some("relay") || st.remote_candidate.as_deref() == Some("relay");
        });
    }
}

// -- activity reports

async fn activity_loop(shared: Weak<Shared>) {
    let mut previous: Option<(Instant, crate::stats::StatsInner)> = None;
    let Some(delay) = shared.upgrade().map(|s| s.opts.report_after) else { return };
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + delay, ACTIVITY_REPORT_INTERVAL);
    let Ok(http) = http::client() else { return };
    loop {
        interval.tick().await;
        let Some(s) = shared.upgrade() else { return };
        if s.stopping.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let idle_ms = s.last_input.lock().map(|t| now.duration_since(*t).as_millis() as u64).unwrap_or(0);
        let snapshot = s.stats.with(|st| crate::stats::StatsInner {
            video_bytes: st.video_bytes,
            frames_decoded: st.frames_decoded,
            frames_dropped: st.frames_dropped,
            video_packets: st.video_packets,
            packets_lost: st.packets_lost,
            width: st.width,
            height: st.height,
            rtt_ms: st.rtt_ms,
            relay: st.relay,
            ..Default::default()
        });
        let quality = previous.as_ref().and_then(|(at, before)| {
            let secs = now.duration_since(*at).as_secs_f64();
            if secs <= 0.0 || snapshot.video_bytes < before.video_bytes {
                return None;
            }
            let frames = snapshot.frames_decoded - before.frames_decoded;
            Some(QualitySample {
                kbps: (((snapshot.video_bytes - before.video_bytes) * 8) as f64 / 1000.0 / secs).round() as u64,
                fps: ((frames as f64 / secs) * 10.0).round() / 10.0,
                rtt_ms: snapshot.rtt_ms,
                frames,
                dropped: snapshot.frames_dropped.saturating_sub(before.frames_dropped),
                packets: snapshot.video_packets.saturating_sub(before.video_packets),
                lost: snapshot.packets_lost.saturating_sub(before.packets_lost),
                width: snapshot.width,
                height: snapshot.height,
                relay: snapshot.relay,
                target_kbps: Some(s.opts.bitrate_kbps),
                target_fps: Some(s.opts.fps),
            })
        });
        let report = ActivityReport {
            idle_ms,
            quality,
            ice: None,
            stream: (!s.opts.guest).then(|| CoopStream {
                host_id: s.opts.host_id,
                app_id: s.opts.app_id,
                width: s.opts.width,
                height: s.opts.height,
                fps: s.opts.fps,
            }),
        };
        previous = Some((now, snapshot));
        match http::report_activity(&http, &s.opts.urls, &s.opts.session, &report).await {
            Ok(answer) => s.emit(SessionEvent::Activity(answer)),
            Err(e) => log::debug!("{e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h265_is_given_up_on_when_it_fails_or_drags() {
        let quick = Duration::from_millis(3);
        let mut w = H265Watch::new(60);
        // Errors after a loss are normal, and so is one bad key frame.
        for _ in 0..50 {
            assert!(w.works(false, false, quick));
        }
        assert!(w.works(true, false, quick));
        assert!(w.works(true, true, quick));
        assert!(w.works(true, false, quick));
        assert!(!w.works(true, false, quick));

        let mut w = H265Watch::new(60);
        assert!((0..1000).all(|_| w.works(false, true, Duration::from_millis(15))));
        assert!(!(0..240).all(|_| w.works(false, true, Duration::from_millis(18))));
    }
}
