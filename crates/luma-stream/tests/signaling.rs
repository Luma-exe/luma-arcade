//! Control-socket and data-channel JSON, in the exact shapes the browser
//! sends and the server sends (PROTOCOL.md section 2).

use luma_stream::http::{self, ActivityReport, CoopStream, QualitySample, ServerUrls};
use luma_stream::protocol::*;
use luma_stream::session::strip_relay_candidates;

fn json(msg: &ClientMessage) -> String {
    serde_json::to_string(msg).unwrap()
}

#[test]
fn client_messages_serialize_like_the_browser() {
    let init = ClientMessage::Init { host_id: 1, app_id: 881448767, video_frame_queue_size: 3, audio_sample_queue_size: 20 };
    assert_eq!(
        json(&init),
        r#"{"Init":{"host_id":1,"app_id":881448767,"video_frame_queue_size":3,"audio_sample_queue_size":20}}"#
    );
    assert_eq!(json(&ClientMessage::SetTransport(TransportType::WebRTC)), r#"{"SetTransport":"WebRTC"}"#);
    let start = ClientMessage::StartStream {
        settings: StreamSettings {
            bitrate_kbps: 20000,
            fps: 60,
            width: 1920,
            height: 1080,
            play_audio_local: false,
            supported_codecs: codecs::H264,
            hdr: false,
        },
    };
    assert_eq!(
        json(&start),
        r#"{"StartStream":{"settings":{"bitrate_kbps":20000,"fps":60,"width":1920,"height":1080,"play_audio_local":false,"supported_codecs":1,"hdr":false}}}"#
    );
    let answer = ClientMessage::WebRtc(SignalingMessage::Description(SessionDescription { ty: "answer".into(), sdp: "v=0\r\n".into() }));
    assert_eq!(json(&answer), r#"{"WebRtc":{"Description":{"ty":"answer","sdp":"v=0\r\n"}}}"#);
    let cand = ClientMessage::WebRtc(SignalingMessage::AddIceCandidate(IceCandidate {
        candidate: "candidate:1 1 udp 2130706431 192.168.1.2 50000 typ host".into(),
        sdp_mid: Some("0".into()),
        sdp_mline_index: Some(0),
        username_fragment: Some("abcd".into()),
    }));
    assert_eq!(
        json(&cand),
        r#"{"WebRtc":{"AddIceCandidate":{"candidate":"candidate:1 1 udp 2130706431 192.168.1.2 50000 typ host","sdp_mid":"0","sdp_mline_index":0,"username_fragment":"abcd"}}}"#
    );
    // The browser sends null for a missing mid / index / ufrag.
    let bare = ClientMessage::WebRtc(SignalingMessage::AddIceCandidate(IceCandidate {
        candidate: "candidate:x".into(),
        sdp_mid: None,
        sdp_mline_index: None,
        username_fragment: None,
    }));
    assert!(json(&bare).contains(r#""sdp_mid":null,"sdp_mline_index":null,"username_fragment":null"#));
}

#[test]
fn server_messages_parse() {
    let setup: ServerMessage =
        serde_json::from_str(r#"{"Setup":{"ice_servers":[{"urls":["stun:stun.l.google.com:19302"]},{"urls":["turn:t:3478"],"username":"u","credential":"p"}]}}"#)
            .unwrap();
    match setup {
        ServerMessage::Setup { ice_servers } => {
            assert_eq!(ice_servers.len(), 2);
            assert_eq!(ice_servers[0].username, "");
            assert_eq!(ice_servers[1].credential, "p");
        }
        other => panic!("{other:?}"),
    }

    let offer: ServerMessage = serde_json::from_str(r#"{"WebRtc":{"Description":{"ty":"offer","sdp":"v=0"}}}"#).unwrap();
    assert_eq!(offer, ServerMessage::WebRtc(SignalingMessage::Description(SessionDescription { ty: "offer".into(), sdp: "v=0".into() })));

    let cc: ServerMessage = serde_json::from_str(
        r#"{"ConnectionComplete":{"capabilities":{"touch":true},"format":1,"width":1920,"height":1080,"fps":60,"audio_sample_rate":48000,"audio_channel_count":2,"audio_streams":1,"audio_coupled_streams":1,"audio_samples_per_frame":240,"audio_mapping":[0,1]}}"#,
    )
    .unwrap();
    match cc {
        ServerMessage::ConnectionComplete(cc) => {
            assert!(cc.capabilities.touch);
            assert_eq!(codecs::name(cc.format), Some("H264"));
            assert_eq!((cc.width, cc.height, cc.fps), (1920, 1080, 60));
            assert_eq!(cc.audio_mapping, vec![0, 1]);
        }
        other => panic!("{other:?}"),
    }

    for (text, want) in [
        (r#"{"DebugLog":{"message":"hi","ty":null}}"#, None),
        (r#"{"DebugLog":{"message":"hi"}}"#, None),
        (r#"{"DebugLog":{"message":"hi","ty":"fatal"}}"#, Some(LogMessageType::Fatal)),
        (r#"{"DebugLog":{"message":"hi","ty":"ifErrorDescription"}}"#, Some(LogMessageType::IfErrorDescription)),
        (r#"{"DebugLog":{"message":"hi","ty":"informError"}}"#, Some(LogMessageType::InformError)),
    ] {
        let msg: ServerMessage = serde_json::from_str(text).unwrap();
        assert_eq!(msg, ServerMessage::DebugLog { message: "hi".into(), ty: want }, "{text}");
    }

    let term: ServerMessage = serde_json::from_str(r#"{"ConnectionTerminated":{"error_code":-1}}"#).unwrap();
    assert_eq!(term, ServerMessage::ConnectionTerminated { error_code: -1 });
    let upd: ServerMessage = serde_json::from_str(r#"{"UpdateApp":{"app":{"app_id":5,"title":"x"}}}"#).unwrap();
    assert!(matches!(upd, ServerMessage::UpdateApp { .. }));
}

#[test]
fn data_channel_json() {
    let frame = encode_general(&GeneralClientMessage::Stop);
    assert_eq!(frame, b"\x00\x06\"Stop\"");
    assert_eq!(decode_json_frame(&frame), Some("\"Stop\""));
    assert_eq!(decode_json_frame(&[0, 9, b'{']), None, "short frame");

    let status: GeneralServerMessage = serde_json::from_str(r#"{"ConnectionStatusUpdate":{"status":"Poor"}}"#).unwrap();
    assert_eq!(status, GeneralServerMessage::ConnectionStatusUpdate { status: "Poor".into() });

    let rtt: StatsMessage = serde_json::from_str(r#"{"Rtt":{"rtt_ms":3.5,"rtt_variance_ms":0.5}}"#).unwrap();
    assert_eq!(rtt, StatsMessage::Rtt { rtt_ms: 3.5, rtt_variance_ms: 0.5 });
    let video: StatsMessage = serde_json::from_str(r#"{"Video":{"host_processing_latency":null,"min_streamer_processing_time_ms":1.0}}"#).unwrap();
    assert!(matches!(video, StatsMessage::Video { .. }));
}

#[test]
fn close_codes_mean_dont_reconnect() {
    for code in [4003, 4009, 4012, 4013, 4014, 4015, 4999] {
        assert!(close_codes::is_deliberate(code), "{code}");
    }
    for code in [1000, 1006, 1011] {
        assert!(!close_codes::is_deliberate(code), "{code}");
    }
    assert_eq!(close_codes::describe(4012), "out of play time");
}

#[test]
fn urls_and_cookies() {
    let urls = ServerUrls::new("https://arcade.lumaplayground.com/", "/stream").unwrap();
    assert_eq!(urls.stream_socket().as_str(), "wss://arcade.lumaplayground.com/stream/api/host/stream");
    assert_eq!(urls.api("/login").as_str(), "https://arcade.lumaplayground.com/stream/api/login");
    assert_eq!(urls.luma_api("/sessions/activity").as_str(), "https://arcade.lumaplayground.com/stream/luma-api/sessions/activity");
    assert_eq!(urls.origin_header(), "https://arcade.lumaplayground.com");
    let local = ServerUrls::new("http://127.0.0.1:4500", "/stream").unwrap();
    assert_eq!(local.stream_socket().as_str(), "ws://127.0.0.1:4500/stream/api/host/stream");

    assert_eq!(http::session_from_set_cookie("mlSession=abc123; Path=/; HttpOnly"), Some("abc123".into()));
    assert_eq!(http::session_from_set_cookie("other=1; Path=/"), None);
    assert_eq!(http::normalize_cookie("abc"), "abc");
    assert_eq!(http::normalize_cookie("mlSession=abc"), "abc");
    assert_eq!(http::normalize_cookie("x=1; mlSession=abc; y=2"), "abc");
    assert_eq!(http::cookie_header("abc"), "mlSession=abc");
}

#[test]
fn activity_report_shape() {
    let report = ActivityReport {
        idle_ms: 1234,
        quality: Some(QualitySample {
            kbps: 18000,
            fps: 59.9,
            rtt_ms: Some(3.1),
            frames: 1797,
            dropped: 0,
            packets: 60000,
            lost: 0,
            width: 1920,
            height: 1080,
            relay: false,
            target_kbps: Some(20000),
            target_fps: Some(60),
        }),
        ice: None,
        stream: Some(CoopStream { host_id: 1, app_id: 2, width: 1920, height: 1080, fps: 60 }),
    };
    let v = serde_json::to_value(&report).unwrap();
    assert_eq!(v["idleMs"], 1234);
    assert_eq!(v["quality"]["rttMs"], 3.1);
    assert_eq!(v["quality"]["targetKbps"], 20000);
    assert_eq!(v["stream"]["hostId"], 1);
    assert!(v.get("ice").is_none());
    let answer: http::ActivityAnswer = serde_json::from_str(r#"{"remainingMs":null,"awayKickInMs":90000,"announcements":[]}"#).unwrap();
    assert_eq!(answer.away_kick_in_ms, Some(90000.0));
    assert_eq!(answer.remaining_ms, None);
}

#[test]
fn relay_candidates_are_held_back() {
    let sdp = "v=0\r\n\
o=- 1 2 IN IP4 127.0.0.1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:0\r\n\
a=candidate:1 1 udp 2130706431 192.168.1.2 50000 typ host\r\n\
a=candidate:2 1 udp 16777215 203.0.113.5 3478 typ relay raddr 0.0.0.0 rport 0\r\n\
m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
a=mid:1\r\n\
a=candidate:3 1 udp 16777215 203.0.113.5 3479 typ relay raddr 0.0.0.0 rport 0\r\n";
    let (kept, held) = strip_relay_candidates(sdp);
    assert!(kept.contains("typ host"));
    assert!(!kept.contains("typ relay"));
    assert!(kept.contains("\r\n") && !kept.contains("\n\n"));
    assert_eq!(held.len(), 2);
    assert_eq!(held[0].candidate, "candidate:2 1 udp 16777215 203.0.113.5 3478 typ relay raddr 0.0.0.0 rport 0");
    assert_eq!(held[0].sdp_mid.as_deref(), Some("0"));
    assert_eq!(held[0].sdp_mline_index, Some(0));
    assert_eq!(held[1].sdp_mid.as_deref(), Some("1"));
    assert_eq!(held[1].sdp_mline_index, Some(1));
}

#[test]
fn loopback_remote_candidates_are_skipped() {
    use luma_stream::session::remote_candidate_usable;
    assert!(!remote_candidate_usable("candidate:1 1 udp 2130706431 127.0.0.1 59939 typ host"));
    assert!(!remote_candidate_usable("candidate:1 1 udp 2130706431 169.254.3.4 59939 typ host"));
    assert!(remote_candidate_usable("candidate:1 1 udp 2130706431 192.168.0.148 59930 typ host"));
    assert!(remote_candidate_usable("candidate:1 1 udp 2130706431 abcd-1234.local 59930 typ host"));
}
