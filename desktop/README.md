# Luma Arcade player (desktop app)

An app for Windows, macOS and Linux for playing on a Luma Arcade server, next to the browser version. Part of [Luma Arcade](../README.md).
Sign in, see your PCs and games exactly as on the website, and play in a native window.

Download for **[Windows](https://github.com/Luma-exe/luma-arcade/releases/latest/download/LumaArcadePlayer.exe)** (10 or 11, 64-bit), **[Mac](https://github.com/Luma-exe/luma-arcade/releases/latest/download/LumaArcadePlayer-mac.zip)** (macOS 12 or newer, Apple or Intel) or **[Linux](https://github.com/Luma-exe/luma-arcade/releases/latest/download/LumaArcadePlayer-linux.AppImage)** (64-bit PC, glibc 2.35 or newer). No install needed: open it, type your Luma Arcade address, sign in.

On test streams of moving 1080p gameplay, a frame was decoded and handed to Windows about 4 ms after its last packet arrived. That can't be compared with a browser's own numbers, which are taken at other points.
Early preview, and not code-signed: Windows warns about an unknown publisher, macOS wants **System Settings > Privacy & Security > Open Anyway** once, and the Linux file needs `chmod +x`.

### What differs per system

The text below describes Windows. The others are the same app, except:

| | Windows | macOS | Linux |
|---|---|---|---|
| Web view | WebView2 | WKWebView | WebKitGTK 4.1, in the AppImage |
| Video | Graphics card (Media Foundation), H.265 and H.264 | VideoToolbox, H.265 and H.264 | Processor (OpenH264), H.264 only |
| Quick controls | See-through layer | See-through layer | Cut to its boxes: X11 can't blend it. On Wayland the app runs through XWayland |
| Alt+Tab and the Windows key go to the PC | Yes | No | No |
| Settings file | `%APPDATA%\Luma Arcade\config.json` | `~/Library/Application Support/Luma Arcade/config.json` | `~/.local/share/luma-arcade/config.json` |
| Update file | `LumaArcadePlayer.exe` | `LumaArcadePlayer-mac.zip` | `LumaArcadePlayer-linux.AppImage` |

## How it works

The streaming engine below is a native client for Luma Arcade.

It connects to a Luma Arcade server exactly the way the browser does: same
`mlSession` sign-in cookie, same control WebSocket through Luma's `/stream`
proxy, WebRTC with H.264 or H.265 video and Opus audio, and input over the same data
channels in the same binary formats. The server can't tell it from a
browser, so every Luma rule (turns, seats, co-op, play time, AFK) applies
unchanged. `PROTOCOL.md` documents the protocol, with citations into the
browser client's source.

Status: the engine, a test client, and `luma-arcade`, the desktop app.

## The desktop app

`target/release/luma-arcade.exe`. On first run it asks for the server
address (any Luma Arcade server; it checks that `{server}/stream/` serves the
app) and remembers it in `%APPDATA%\Luma Arcade\config.json`. After that it
shows the server's own web app in a WebView2 window, so signing in, PCs,
games and settings look exactly like the website. Starting a game opens the
native stream window instead of the browser player, using the web view's
sign-in; closing the stream (or the host ending it) brings the web view back.

- Everything before a stream is the web client's: whose turn it is, joining a
  game or watching, waiting in line, taking over, a new session, moving saves,
  automatic quality's starting point. Then the app plays it. Player 2 sends
  controllers only (their keyboard and mouse stay off, as in the browser) and
  a spectator sends nothing. Who may do what is decided by the server.
  On an older server only "Start a new session" and plain streams open in the
  app; the rest stays in the web page's own player.
- The web view's user agent ends in `LumaArcadeDesktop/<version>`, so the web
  app can tell it runs in the desktop client.
- **H.265** is what the app asks for when this PC's graphics card decodes it (the
  host picks it if it can encode it). It needs no codec from the Microsoft
  Store. If it fails or can't keep up, the stream goes on in H.264 by itself.
  `LUMA_ARCADE_CODEC=h264` leaves it out.
- **Video decoding** happens on the graphics card. If there's none that can, or it
  fails or lags during a game, the processor takes over by itself (H.264). Detailed
  stats show which one is in use. `LUMA_ARCADE_DECODER=software` forces the
  processor.
- **Updates:** at its start and every six hours it asks GitHub for the latest
  release. If that is newer and has this system's file, a dialog offers it
  (never during a game). "Update now" downloads it, checks it against the
  release's `SHA256SUMS.txt`, swaps it in and restarts. The app's version must
  therefore match the release's tag. `LUMA_ARCADE_UPDATE_FEED` points it at a
  feed on 127.0.0.1 for testing.
- To change server, delete `%APPDATA%\Luma Arcade\config.json`.

### Quick controls in the stream window

The stream window shows the server's own quick-controls panel, stats
overlay, notifications and dialogs, exactly as the browser does: the server's
stream page runs in "native host" mode in a transparent web view over the
video (PROTOCOL.md section 7). Open it like in the browser: the handle at the
window's edge, or **Ctrl+Alt+Shift+M**. While it's open the page has the
mouse and keyboard and the game gets none; closing it gives them back.
All of its controls work:

- Volume and Mute set the app's own sound and are remembered.
- Quality, by hand or automatic: the new stream takes over once it has a
  picture. When the bitrate goes down, the old one closes first and its last
  picture stays up until then.
- While the game has the mouse, Alt+Tab, Alt+Esc and Ctrl+Esc go to the PC
  instead of this computer, and so does the Windows key when its switch is
  unlocked (locked, neither computer acts on it). Releasing the mouse, opening
  the panel or leaving the window gives them back at once.

A server whose web client predates native mode gets a small menu instead:
Ctrl+Alt+Shift+M or hold Esc (stats in the title bar, fullscreen, exit).

For testing, `LUMA_ARCADE_PANEL_ORIGIN=http://127.0.0.1:4700` loads the page
from another server (e.g. a local copy of the web client) while streaming
from the configured one, and `LUMA_ARCADE_STREAM_SECONDS=N` ends streams
after N s.
- Needs the Microsoft Edge WebView2 runtime (part of Windows 11 and current
  Windows 10).
- `LUMA_ARCADE_DEBUG_PORT=9222` exposes the web view's DevTools protocol on
  that port (for testing).

## Layout

| Path | What |
|---|---|
| `crates/luma-stream` | Library: signaling (tokio-tungstenite), WebRTC (webrtc-rs), RTP H.264 depacketizer and frame assembler, H.264 decoding on the graphics card (Media Foundation + Direct3D 11) with OpenH264 as the fallback, Opus decode + playback (libopus, cpal), input encoders, Luma activity reports |
| `crates/luma-view` | The stream window (winit + wgpu): YUV rendering, keyboard/mouse/controller input, stream outcomes |
| `crates/luma-stream-cli` | `luma-stream-cli`: headless timing runs, `--probe-input`, or `--window` |
| `crates/luma-arcade` | `luma-arcade`: the desktop app (WebView2 shell + native streams) |
| `tools/gen_input_fixtures.mjs` | Runs the browser client's own JS input encoders under Node to record the byte fixtures the Rust tests compare against |
| `PROTOCOL.md` | The wire protocol |

## Build

Needs Rust (stable, MSVC toolchain), Visual Studio 2022 Build Tools and
CMake (libopus is built from source). No LLVM, NASM or FFmpeg.

```
cargo build --release
cargo test
```

The binaries are `target/release/luma-arcade` (the app) and `luma-stream-cli`.

- **macOS:** Xcode's command line tools and CMake. `packaging/mac/app.sh <folder>` makes the zip.
- **Linux:** build in `packaging/linux/Dockerfile`; `packaging/linux/appimage.sh <folder>` makes the AppImage.
- The "Player app" workflow (`.github/workflows/player.yml`) does both and tests them.
- `cargo run -p luma-arcade --example panel_check` shows the quick controls layer over a test picture, without a server.

## Use

Copy the `mlSession` cookie from a signed-in browser (DevTools > Application
> Cookies), then:

```
# what can I stream?
luma-stream-cli --server https://arcade.lumaplayground.com --cookie <mlSession> --list

# headless: stream 20 s, print frame timings
luma-stream-cli --server https://arcade.lumaplayground.com --cookie <mlSession> --host <hostId> --app <appId> --seconds 20

# in a window, with audio and input
luma-stream-cli --server https://arcade.lumaplayground.com --cookie <mlSession> --host <hostId> --app <appId> --window
```

`hostId` and `appId` are the numbers in the browser's
`stream.html?hostId=...&appId=...` URL. Instead of `--cookie` you can sign
in with `--user <name> --password-env <VAR>` (the password is read from
that environment variable).

Other options: `--width/--height/--fps/--bitrate` (default 1920x1080, 60
fps, 20000 kbps), `--no-audio`, `--no-activity` (stop sending Luma's
30-second activity reports; you'll be AFK-kicked after 20 minutes),
`--relay-hold-ms`, `-v`/`-vv`. Run `--help` for all of them.

The report at the end:

| Line | Meaning |
|---|---|
| frames decoded, fps | Decoded pictures and their rate while streaming |
| dropped / lost / PLIs | Frames lost to packet loss, packets missing, key-frame requests sent |
| last packet->decoded | From the frame's last RTP packet arriving to the decoded picture (avg / p90 / max) |
| decode | Decoder time per frame |
| last packet->present | (window) From the last RTP packet to the frame being presented |
| audio | Opus packets received and decoded, the loudest sample, the output device |

Window controls: click to capture the mouse (relative movement, like the
browser's pointer lock); **Ctrl+Alt+Shift+Q** releases it; **F11** toggles
fullscreen. Controllers join when you press a button, as in the browser.
Closing the window stops the stream (it sends `Stop`, which ends the
session on the host, never the game).

Exit codes: 0 done, 1 failure, 2 Luma ended the stream on purpose (4xxx
close: no access, PC in use, out of time, kicked, moved), 3 any other close.

`audio: 0 packets` means the host sent none: Sunshine only sends audio
while some app on the host has an audio stream open (an idle desktop, or a
front end with its sounds off, is silent on the wire). Audio starts by
itself as soon as something plays.

`--probe-input` also sends 20 pointer moves and a Shift press/release on
the reliable input channels and reports how many bytes the host's SCTP
stack has acknowledged.

`luma-stream-cli --renderer-self-test` checks the GPU path without a server
(draws colour bars for 3 s). `--probe-input` (headless) moves the host's
pointer, without clicking, and checks the move shows in the video.

ICE gathers host candidates only on the addresses Windows routes to the
internet and to the server, skipping WSL/Hyper-V switches and VPN overlays
whose checks always fail; set `LUMA_ICE_ALL_INTERFACES=1` to use every
interface. `turns:` servers are used, trusting the Windows certificate store.

## Tests

`cargo test` needs no server. It covers:

- input encoding, byte for byte against the browser's JS (51 recorded cases
  plus the key-code table), controller joining and feedback parsing;
- control-socket and data-channel JSON in both directions, close codes,
  URLs/cookies, the activity report, relay-candidate holding;
- RTP H.264 depacketizing (single NAL, STAP-A, FU-A, errors) from hand-made
  fixtures, frame assembly with reordering, loss, duplicates and sequence
  wrap, and an encode -> packetize -> assemble -> decode round trip;
- Opus decode and loss concealment.

To regenerate the input fixtures from a browser-client checkout:
`node tools/gen_input_fixtures.mjs <path/to/static>`.

## License

GPL-3.0. See `LICENSE` and `THIRD-PARTY.md`.
