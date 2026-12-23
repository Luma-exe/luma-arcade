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
| wry | MIT OR Apache-2.0 | The web view |
| clap, env_logger, pollster, bytemuck | MIT OR Apache-2.0 | CLI |
| objc2 and its framework crates | Zlib OR Apache-2.0 OR MIT | macOS only: AppKit, VideoToolbox |
| rfd | MIT | macOS and Linux: dialogs |
| gtk, gdkx11, webkit2gtk (gtk-rs bindings), x11rb | MIT (/ Apache-2.0) | Linux only |

## Libraries inside the Linux AppImage

The AppImage carries unmodified libraries from Ubuntu 22.04's packages (in
WebKitGTK, only the path it finds its helper programs at is changed; see
`packaging/linux/appimage.sh`). The main ones:

| Library | License |
|---|---|
| WebKitGTK, JavaScriptCore, libsoup | LGPL-2.0-or-later, BSD-2-Clause |
| GTK 3, GLib, Pango, ATK, GdkPixbuf, librsvg | LGPL-2.0-or-later / LGPL-2.1-or-later |
| GStreamer | LGPL-2.1-or-later |
| GnuTLS, glib-networking, nettle | LGPL-2.1-or-later (nettle: LGPL-3.0-or-later OR GPL-2.0-or-later) |
| Cairo | LGPL-2.1 OR MPL-1.1 |
| ICU, HarfBuzz, libxkbcommon, libwayland, OpenSSL | Unicode, MIT, MIT, MIT, Apache-2.0 |

Every library's own copyright file is in the AppImage under `usr/share/doc`
(`./LumaArcadePlayer-linux.AppImage --appimage-extract` unpacks it). Their
source code is in Ubuntu's archive: <https://packages.ubuntu.com/jammy/>
("Download Source Package"). To use a changed library, unpack the AppImage,
replace the file in `usr/lib` and run `AppRun`.

OpenH264 is built from source here, so Cisco's patent-license binary
arrangement does not apply; whoever distributes binaries is responsible for
H.264 licensing in their jurisdiction.
