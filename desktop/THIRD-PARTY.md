# Third-party notes

Luma Arcade Desktop is licensed under the GNU General Public License v3.0
(see `LICENSE`).

## Protocol sources

The wire protocol in `PROTOCOL.md` was read from, and is compatible with:

- **moonlight-web-stream** by MrCreativ3001
  (<https://github.com/MrCreativ3001/moonlight-web-stream>), GPL-3.0. The
  browser client's JavaScript and the streamer's Rust types define the
  control-socket messages, data channels and binary input formats this
  client reproduces. No code from it is copied in, except the key-code table in
  `crates/luma-stream/src/keymap.rs`, generated from its `keyboard.js`;
  `tools/gen_input_fixtures.mjs`
  runs that JavaScript (from a local checkout, at test-fixture generation
  time only) to record the reference bytes in `crates/luma-stream/tests/fixtures/`.
- **Luma Arcade** (the server this client talks to), GPL-3.0: its `/stream`
  proxy rules, activity reports and close codes.
- The host side ultimately streams from **Sunshine**
  (<https://github.com/LizardByte/Sunshine>, GPL-3.0) through the Moonlight
  protocol, which moonlight-web-stream bridges to WebRTC.

## Rust crates compiled into the binaries

Main direct dependencies and their licenses (each crate's full license text
ships with its source; run `cargo tree` for the complete graph):

| Crate | License | Used for |
|---|---|---|
| webrtc, rtc (webrtc-rs) | MIT OR Apache-2.0 | WebRTC peer, RTP/RTCP, data channels |
| openh264 / openh264-sys2 | BSD-2-Clause | H.264 decoding (builds Cisco's OpenH264 from source, BSD-2-Clause) |
| audiopus_sys | ISC | Opus decoding (builds libopus, BSD-3-Clause) |
| cpal | Apache-2.0 | Audio output |
| tokio, tokio-tungstenite, reqwest, url | MIT (/ Apache-2.0) | Async runtime, WebSocket, HTTP |
| serde, serde_json, anyhow, thiserror, log, bytes, futures-util, async-trait | MIT OR Apache-2.0 | Plumbing |
| wgpu | MIT OR Apache-2.0 | Rendering (window mode) |
| windows | MIT OR Apache-2.0 | Windows' own video decoder (Media Foundation, Direct3D 11) |
| winit | Apache-2.0 | Window and input events |
| gilrs | MIT OR Apache-2.0 | Controllers |
| sha2 | MIT OR Apache-2.0 | Checking downloaded updates |
| clap, env_logger, pollster, bytemuck | MIT OR Apache-2.0 | CLI |

OpenH264 is built from source here, so Cisco's patent-license binary
arrangement does not apply; whoever distributes binaries is responsible for
H.264 licensing in their jurisdiction.
