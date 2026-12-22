//! The server's stream page in "native host" mode, laid over the stream
//! window as a transparent WebView2: the browser's quick controls, stats
//! overlay, notifications and dialogs, drawn by the web client itself.
//!
//! The page opens no connection of its own. It talks to us through the
//! WebView2 message channel (PROTOCOL.md section 7): it posts JSON strings
//! (`ready`, `layout`, `exit`, `quality`, ...), we post JSON objects back
//! (`stats`, `state`, `togglePanel`, `notify`, `closed`).
//!
//! Where the page needs the mouse it says with `layout`: everything (panel or
//! a dialog open) or a few boxes (the panel's handle, the stats box, toasts).
//! The web view's window region is cut to those boxes, so the rest of the
//! window, the video, gets the clicks.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use luma_stream::stats::StatsInner;
use serde::Deserialize;
use serde_json::{json, Value};
use winit::window::Window;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows};

/// The page has this long after it loaded to say `ready`; after that the app
/// falls back to its own small menu (an older server's web client).
pub const READY_TIMEOUT: Duration = Duration::from_secs(3);
/// ...and at most this long in all, should it never finish loading.
pub const LOAD_TIMEOUT: Duration = Duration::from_secs(15);

/// `<meta name="luma-native-host" content="1">` in stream.html: this server's
/// web client has native mode. Without it the page would start a stream of
/// its own, so it is never loaded.
pub fn page_supports_native(html: &str) -> bool {
    has_meta(html, "luma-native-host")
}

/// `<meta name="luma-native-launch" content="1">`: opened in the app's main
/// window, the stream page settles everything before the stream (whose turn
/// it is, joining a game, saves, quality) and then says `startStream`.
pub fn page_supports_launch(html: &str) -> bool {
    has_meta(html, "luma-native-launch")
}

fn has_meta(html: &str, name: &str) -> bool {
    let name = format!("name=\"{name}\"");
    html.split('<').any(|tag| {
        let tag = tag.to_ascii_lowercase();
        tag.starts_with("meta") && tag.contains(&name) && tag.contains("content=\"1\"")
    })
}

/// The page in native mode for this stream.
pub fn panel_url(origin: &str, prefix: &str, host_id: u32, app_id: u32, guest: bool) -> String {
    let coop = if guest { "&coop=1" } else { "" };
    format!("{origin}{prefix}/stream.html?hostId={host_id}&appId={app_id}&native=1{coop}")
}

/// A message from the page.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PageMessage {
    Ready {
        #[serde(default)]
        version: u32,
    },
    Layout {
        web: bool,
        #[serde(default)]
        rects: Vec<[f64; 4]>,
        #[serde(default = "one")]
        dpr: f64,
    },
    Exit,
    Quality {
        bitrate: u32,
        fps: u32,
        width: u32,
        height: u32,
        #[serde(default)]
        codec: Option<String>,
        #[serde(default)]
        preset: Option<String>,
        /// Answered with `qualityResult` carrying the same number.
        #[serde(default)]
        id: Option<u32>,
        /// Frames the host may queue (Video buffer).
        #[serde(default)]
        buffer: Option<u32>,
    },
    Fullscreen {
        on: bool,
    },
    Keyboard,
    Key {
        down: bool,
        key: u16,
        #[serde(default)]
        modifiers: u8,
    },
    ReleaseKeys,
    HandedOver,
    TookOver,
    FocusGame,
    /// This person's part in the game (the People panel). `role`: a guest's
    /// ("player2", "spectator"), none for the player.
    #[serde(rename_all = "camelCase")]
    Seat {
        #[serde(default)]
        role: Option<String>,
        slot_base: u8,
        #[serde(default)]
        pad_limit: Option<usize>,
    },
    /// The Windows key switch: `locked` keeps the key off the PC.
    WindowsKey {
        locked: bool,
    },
    /// The volume slider and Mute: 0-100.
    Volume {
        level: f32,
    },
}

fn one() -> f64 {
    1.0
}

impl PageMessage {
    /// The page posts JSON strings; anything else is ignored.
    pub fn parse(body: &str) -> Option<PageMessage> {
        serde_json::from_str(body).ok()
    }
}

/// The boxes in physical pixels of the web view.
pub fn physical_rects(rects: &[[f64; 4]], dpr: f64) -> Vec<[i32; 4]> {
    let dpr = if dpr.is_finite() && dpr > 0.0 { dpr } else { 1.0 };
    rects
        .iter()
        .filter(|r| r.iter().all(|v| v.is_finite()) && r[2] > 0.0 && r[3] > 0.0)
        .map(|r| {
            let x0 = (r[0] * dpr).floor() as i32;
            let y0 = (r[1] * dpr).floor() as i32;
            let x1 = ((r[0] + r[2]) * dpr).ceil() as i32;
            let y1 = ((r[1] + r[3]) * dpr).ceil() as i32;
            [x0, y0, x1, y1]
        })
        .collect()
}

pub struct Overlay {
    webview: WebView,
    created: Instant,
    /// When the page finished loading.
    loaded: Arc<Mutex<Option<Instant>>>,
    ready: bool,
    /// The page has every mouse event (panel or a dialog open).
    web: bool,
}

impl Overlay {
    /// A transparent child web view over `window`, loading `url`. `on_message`
    /// gets every message the page posts.
    pub fn new(context: &mut WebContext, window: &Window, url: &str, user_agent: String, browser_args: String, on_message: impl Fn(String) + 'static) -> Result<Overlay> {
        let size = window.inner_size();
        let page = url.to_string();
        let loaded = Arc::new(Mutex::new(None));
        let loaded_in = loaded.clone();
        let builder = WebViewBuilder::new_with_web_context(context)
            .with_user_agent(user_agent)
            .with_transparent(true)
            .with_background_color((0, 0, 0, 0))
            .with_devtools(cfg!(debug_assertions))
            .with_focused(false)
            .with_bounds(Rect { position: PhysicalPosition::new(0, 0).into(), size: PhysicalSize::new(size.width, size.height).into() })
            // Only the page itself: it must never wander off (to the games
            // list, say) inside the stream window.
            .with_navigation_handler(move |to| to == page)
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            .with_ipc_handler(move |req| on_message(req.body().clone()))
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, wry::PageLoadEvent::Finished) {
                    if let Ok(mut at) = loaded_in.lock() {
                        at.get_or_insert_with(Instant::now);
                    }
                }
            })
            .with_additional_browser_args(browser_args)
            .with_url(url);
        let webview = builder.build_as_child(window).context("creating the quick controls layer")?;
        let overlay = Overlay { webview, created: Instant::now(), loaded, ready: false, web: false };
        // Nothing shows, and nothing takes a click, until the page says where.
        overlay.set_region(&[]);
        Ok(overlay)
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// No `ready` in time: the page isn't one that knows native mode.
    pub fn timed_out(&self) -> bool {
        self.ready_deadline().is_some_and(|d| Instant::now() >= d)
    }

    /// When the page will have taken too long to say `ready`.
    pub fn ready_deadline(&self) -> Option<Instant> {
        if self.ready {
            return None;
        }
        let cap = self.created + LOAD_TIMEOUT;
        Some(match self.loaded.lock().ok().and_then(|l| *l) {
            Some(at) => (at + READY_TIMEOUT).min(cap),
            None => cap,
        })
    }

    pub fn set_ready(&mut self) {
        self.ready = true;
    }

    /// Applies a `layout` message. Returns whether the page now has (true) or
    /// gave back (false) the keyboard and mouse, when that changed.
    pub fn apply_layout(&mut self, web: bool, rects: &[[f64; 4]], dpr: f64) -> Option<bool> {
        if web {
            self.set_full();
        } else {
            self.set_region(&physical_rects(rects, dpr));
        }
        if web == self.web {
            return None;
        }
        self.web = web;
        if web {
            let _ = self.webview.focus();
        } else {
            let _ = self.webview.focus_parent();
        }
        Some(web)
    }

    /// Gives the keyboard back to the game window.
    pub fn focus_game(&mut self) {
        let _ = self.webview.focus_parent();
    }

    pub fn resize(&self, width: u32, height: u32) {
        let _ = self.webview.set_bounds(Rect { position: PhysicalPosition::new(0, 0).into(), size: PhysicalSize::new(width, height).into() });
    }

    pub fn hide(&self) {
        let _ = self.webview.set_visible(false);
    }

    /// Posts `message` to the page (its "message" event gets the object).
    pub fn post(&self, message: &Value) {
        post_json(&self.webview, message);
    }

    fn hwnd(&self) -> windows_sys::Win32::Foundation::HWND {
        self.webview.hwnd().0 as _
    }

    fn set_full(&self) {
        // SAFETY: our own child window; a null region means the whole window.
        unsafe {
            windows_sys::Win32::Graphics::Gdi::SetWindowRgn(self.hwnd(), std::ptr::null_mut(), 1);
        }
    }

    fn set_region(&self, rects: &[[i32; 4]]) {
        use windows_sys::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, RGN_OR};
        // SAFETY: plain GDI region calls on our own child window; the system
        // owns the region after SetWindowRgn succeeds.
        unsafe {
            let region = CreateRectRgn(0, 0, 0, 0);
            for r in rects {
                let part = CreateRectRgn(r[0], r[1], r[2], r[3]);
                CombineRgn(region, region, part, RGN_OR);
                DeleteObject(part);
            }
            if SetWindowRgn(self.hwnd(), region, 1) == 0 {
                DeleteObject(region);
            }
        }
    }
}

/// Posts `message` to a page of ours.
pub fn post_json(webview: &WebView, message: &Value) {
    let text: Vec<u16> = message.to_string().encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `text` is a NUL-terminated UTF-16 string that outlives the call.
    let result = unsafe { webview.webview().PostWebMessageAsJson(windows_core::PCWSTR(text.as_ptr())) };
    if let Err(e) = result {
        log::debug!("couldn't post to the page: {e}");
    }
}

/// `startStream` from the stream page in the main window: play this.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartStream {
    pub host_id: u32,
    pub app_id: u32,
    /// Playing along or watching (Luma knows which; the page passes it on).
    pub guest: bool,
    pub bitrate: u32,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub buffer: Option<u32>,
    pub audio_buffer: Option<u32>,
    #[serde(default)]
    pub play_audio_local: bool,
    #[serde(default)]
    pub fullscreen: bool,
}

impl StartStream {
    pub fn parse(body: &str) -> Option<StartStream> {
        let value: Value = serde_json::from_str(body).ok()?;
        if value.get("type")?.as_str()? != "startStream" {
            return None;
        }
        serde_json::from_value(value).ok()
    }
}

/// Tells the main window's stream page that its stream ended, and why.
pub fn stream_ended_message(message: Option<&str>, took_over: bool) -> Value {
    json!({ "type": "streamEnded", "message": message, "tookOver": took_over })
}

/// Counters from the previous stats message, for the per-second numbers.
#[derive(Default, Clone, Copy)]
pub struct StatsCursor {
    at: Option<Instant>,
    frames: u64,
    decode_samples: usize,
}

/// The stream's numbers in the shape of the browser's
/// `StreamStats.getCurrentStats()` (stream/stats.js), so the page's stats
/// overlay shows them unchanged.
pub fn stats_message(s: &StatsInner, codec: &str, target_fps: u32, hdr: bool, cursor: &mut StatsCursor, now: Instant) -> Value {
    let fps = cursor.at.and_then(|at| {
        let secs = now.duration_since(at).as_secs_f64();
        (secs > 0.2 && s.frames_decoded >= cursor.frames).then(|| ((s.frames_decoded - cursor.frames) as f64 / secs * 10.0).round() / 10.0)
    });
    let fresh = s.decode_ms.get(cursor.decode_samples.min(s.decode_ms.len())..).unwrap_or(&[]);
    let recent = if fresh.is_empty() { &s.decode_ms[s.decode_ms.len().saturating_sub(60)..] } else { fresh };
    let decode = (!recent.is_empty()).then(|| (recent.iter().map(|v| *v as f64).sum::<f64>() / recent.len() as f64 * 100.0).round() / 100.0);
    *cursor = StatsCursor { at: Some(now), frames: s.frames_decoded, decode_samples: s.decode_ms.len() };
    let triple = |t: Option<[f64; 3]>, i: usize| t.map(|t| t[i]);
    json!({
        "type": "stats",
        "stats": {
            "videoCodec": codec,
            "videoWidth": (s.width > 0).then_some(s.width),
            "videoHeight": (s.height > 0).then_some(s.height),
            "videoFps": target_fps,
            "videoPipeline": s.decoder.map(|d| format!("native {d}")),
            "audioPipeline": s.audio_output.as_ref().map(|d| format!("native opus -> {d}")),
            "hdrEnabled": hdr,
            "streamerRttMs": s.rtt_ms,
            "streamerRttVarianceMs": s.rtt_variance_ms,
            "minHostProcessingLatencyMs": triple(s.host_latency_ms, 0),
            "maxHostProcessingLatencyMs": triple(s.host_latency_ms, 1),
            "avgHostProcessingLatencyMs": triple(s.host_latency_ms, 2),
            "minStreamerProcessingTimeMs": triple(s.streamer_time_ms, 0),
            "maxStreamerProcessingTimeMs": triple(s.streamer_time_ms, 1),
            "avgStreamerProcessingTimeMs": triple(s.streamer_time_ms, 2),
            "browserRtt": s.browser_rtt_ms,
            "transport": {
                "webrtcFps": fps,
                "webrtcRttMs": s.ice_rtt_ms,
                "webrtcJitterMs": s.jitter_ms.map(|j| (j * 100.0).round() / 100.0),
                "webrtcPacketsReceived": s.video_packets,
                "webrtcPacketsLost": s.packets_lost,
                "webrtcBytesReceived": s.video_bytes,
                "webrtcFramesReceived": s.frames_assembled,
                "webrtcFramesDecoded": s.frames_decoded,
                "webrtcFramesDropped": s.frames_dropped,
                "webrtcKeyFramesDecoded": s.keyframes,
                "webrtcTotalDecodeTimeMs": decode,
                "webrtcLocalCandidateType": s.local_candidate,
                "webrtcRemoteCandidateType": s.remote_candidate,
                "webrtcProtocol": s.ice_protocol,
            },
            "video": {},
            "audio": {},
        }
    })
}

/// The `state` message: what's streaming and how it's shown.
pub fn state_message(live: bool, fullscreen: bool, width: u32, height: u32, fps: u32, bitrate: u32, pads: usize) -> Value {
    json!({ "type": "state", "live": live, "fullscreen": fullscreen, "width": width, "height": height, "fps": fps, "bitrate": bitrate, "codec": "h264", "pads": pads })
}

/// How the `quality` message `id` went, with what streams now.
pub fn quality_result_message(id: u32, ok: bool, state: &Value) -> Value {
    json!({ "type": "qualityResult", "id": id, "ok": ok, "width": state["width"], "height": state["height"], "fps": state["fps"], "bitrate": state["bitrate"] })
}

pub fn toggle_panel_message() -> Value {
    json!({ "type": "togglePanel" })
}

pub fn notify_message(message: &str, level: &str) -> Value {
    json!({ "type": "notify", "message": message, "level": level })
}

/// The fallback's stats: a few numbers for the window title.
pub fn title_stats(s: &StatsInner, cursor: &mut StatsCursor, now: Instant) -> String {
    let v = stats_message(s, "", 0, false, cursor, now);
    let t = &v["stats"]["transport"];
    let mut parts = Vec::new();
    if let Some(fps) = t["webrtcFps"].as_f64() {
        parts.push(format!("{fps:.0} fps"));
    }
    if let Some(d) = t["webrtcTotalDecodeTimeMs"].as_f64() {
        parts.push(format!("decode {d:.1} ms"));
    }
    if let Some(rtt) = t["webrtcRttMs"].as_f64().or(s.rtt_ms) {
        parts.push(format!("ping {rtt:.0} ms"));
    }
    parts.push(format!("{} lost", s.packets_lost));
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_mode_marker() {
        assert!(page_supports_native(r#"<head><meta charset="UTF-8"><meta name="luma-native-host" content="1"></head>"#));
        assert!(page_supports_native(r#"<META NAME="luma-native-host" CONTENT="1" />"#));
        assert!(!page_supports_native(r#"<head><meta name="google" content="notranslate"></head>"#));
        assert!(!page_supports_native(r#"<meta name="luma-native-host" content="0">"#));
        assert_eq!(panel_url("https://a.example", "/stream", 7, 9, false), "https://a.example/stream/stream.html?hostId=7&appId=9&native=1");
        assert!(panel_url("https://a.example", "/stream", 7, 9, true).ends_with("&native=1&coop=1"));
        assert!(page_supports_launch(r#"<meta name="luma-native-launch" content="1">"#));
        assert!(!page_supports_launch(r#"<meta name="luma-native-host" content="1">"#));
    }

    #[test]
    fn page_messages() {
        assert_eq!(PageMessage::parse(r#"{"type":"ready","version":1}"#), Some(PageMessage::Ready { version: 1 }));
        assert_eq!(
            PageMessage::parse(r#"{"type":"layout","web":false,"rects":[[0,10,40,80]],"dpr":1.5}"#),
            Some(PageMessage::Layout { web: false, rects: vec![[0.0, 10.0, 40.0, 80.0]], dpr: 1.5 })
        );
        assert_eq!(
            PageMessage::parse(r#"{"type":"quality","bitrate":6000,"fps":60,"width":1280,"height":720,"codec":"h264","preset":"low"}"#),
            Some(PageMessage::Quality { bitrate: 6000, fps: 60, width: 1280, height: 720, codec: Some("h264".into()), preset: Some("low".into()), id: None, buffer: None })
        );
        assert_eq!(PageMessage::parse(r#"{"type":"key","down":true,"key":164,"modifiers":4}"#), Some(PageMessage::Key { down: true, key: 164, modifiers: 4 }));
        assert_eq!(PageMessage::parse(r#"{"type":"fullscreen","on":true}"#), Some(PageMessage::Fullscreen { on: true }));
        assert_eq!(PageMessage::parse(r#"{"type":"volume","level":35}"#), Some(PageMessage::Volume { level: 35.0 }));
        assert_eq!(PageMessage::parse(r#"{"type":"windowsKey","locked":false}"#), Some(PageMessage::WindowsKey { locked: false }));
        assert_eq!(
            PageMessage::parse(r#"{"type":"seat","role":"spectator","slotBase":0,"padLimit":0}"#),
            Some(PageMessage::Seat { role: Some("spectator".into()), slot_base: 0, pad_limit: Some(0) })
        );
        assert_eq!(PageMessage::parse(r#"{"type":"seat","role":null,"slotBase":0,"padLimit":4}"#), Some(PageMessage::Seat { role: None, slot_base: 0, pad_limit: Some(4) }));
        for t in ["exit", "keyboard", "releaseKeys", "handedOver", "tookOver", "focusGame"] {
            assert!(PageMessage::parse(&format!(r#"{{"type":"{t}"}}"#)).is_some(), "{t}");
        }
        assert_eq!(PageMessage::parse(r#"{"type":"nope"}"#), None);
        assert_eq!(PageMessage::parse("not json"), None);
    }

    #[test]
    fn quality_results() {
        let state = state_message(true, false, 1280, 720, 60, 6000, 2);
        assert_eq!(state["pads"], 2);
        assert_eq!(quality_result_message(7, true, &state), json!({ "type": "qualityResult", "id": 7, "ok": true, "width": 1280, "height": 720, "fps": 60, "bitrate": 6000 }));
        let msg = PageMessage::parse(r#"{"type":"quality","bitrate":6000,"fps":60,"width":1280,"height":720,"id":7,"buffer":3}"#);
        assert!(matches!(msg, Some(PageMessage::Quality { id: Some(7), buffer: Some(3), .. })));
    }

    #[test]
    fn start_stream() {
        let body = r#"{"type":"startStream","hostId":2729871756,"appId":3,"guest":true,"bitrate":9000,"fps":120,"width":2560,"height":1440,"buffer":3,"audioBuffer":20,"playAudioLocal":false,"fullscreen":false}"#;
        let s = StartStream::parse(body).unwrap();
        assert_eq!((s.host_id, s.guest, s.width, s.fps, s.buffer), (2729871756, true, 2560, 120, Some(3)));
        assert_eq!(StartStream::parse(r#"{"server":"arcade.example.com"}"#), None);
        assert_eq!(StartStream::parse(r#"{"type":"startStream","hostId":1}"#), None);
        assert_eq!(stream_ended_message(None, false), json!({ "type": "streamEnded", "message": null, "tookOver": false }));
    }

    #[test]
    fn rects_to_pixels() {
        assert_eq!(physical_rects(&[[10.0, 20.0, 30.5, 40.0]], 1.5), vec![[15, 30, 61, 90]]);
        assert!(physical_rects(&[[0.0, 0.0, 0.0, 5.0], [f64::NAN, 0.0, 1.0, 1.0]], 1.0).is_empty());
    }

    #[test]
    fn stats_shape() {
        let t0 = Instant::now();
        let mut cursor = StatsCursor::default();
        let mut s = StatsInner { width: 1920, height: 1080, frames_decoded: 100, video_packets: 500, video_bytes: 1_000_000, decode_ms: vec![2.0, 4.0], decoder: Some("Media Foundation"), ..Default::default() };
        s.local_candidate = Some("host".into());
        let first = stats_message(&s, "H264", 60, false, &mut cursor, t0);
        assert_eq!(first["type"], "stats");
        let st = &first["stats"];
        assert_eq!(st["videoCodec"], "H264");
        assert_eq!(st["videoWidth"], 1920);
        assert_eq!(st["transport"]["webrtcFps"], Value::Null);
        assert_eq!(st["transport"]["webrtcTotalDecodeTimeMs"], 3.0);
        assert_eq!(st["transport"]["webrtcLocalCandidateType"], "host");
        assert!(st["video"].is_object() && st["audio"].is_object() && st["transport"].is_object());
        s.frames_decoded = 160;
        s.decode_ms.push(5.0);
        let second = stats_message(&s, "H264", 60, false, &mut cursor, t0 + Duration::from_secs(1));
        assert_eq!(second["stats"]["transport"]["webrtcFps"], 60.0);
        assert_eq!(second["stats"]["transport"]["webrtcTotalDecodeTimeMs"], 5.0);
    }
}
