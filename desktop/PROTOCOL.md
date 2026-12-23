# Luma Arcade streaming wire protocol (as the browser speaks it)

This is the protocol the browser client in `mlws-xp/package/static` uses to
start and run a stream through Luma Arcade's server. The native client in
this repo speaks exactly the same protocol, so every Luma rule (app access,
play time, one PC one screen, seats, co-op, AFK, keepalive) keeps working.

Paths below are relative to `C:\Users\Administrator\Desktop\Websites\`:

* `static/...` = `mlws-xp/package/static/...` (the deployed browser client:
  the source of truth for the wire format)
* `luma/...` = `luma-arcade/server/src/...` (Luma's Fastify server)
* `ref/...` = `moonlight-web-stream` at commit `07b027a^` (the last upstream
  revision whose streamer speaks this protocol; the checked-out upstream
  `HEAD` uses a different, newer protocol and must not be used as reference)

`stream.html` actually loads the esbuild bundle `static/dist/stream-L4UXM5AF.js`,
built from these sources; the Init message, `SetTransport`, `sendKey` and
`sendController` were checked to be identical in the bundle.

The deployed `web-server.exe` / `streamer.exe` embed their ts-rs type
definitions; the message shapes below were also checked against those
strings (`StreamClientMessage`, `StreamServerMessage`,
`GeneralClientMessage = "Stop"`, `GeneralServerMessage`, `StreamerStatsUpdate`).

---

## 0. URLs

Luma serves the streaming web server under the prefix `/stream`
(`luma/remote/moonlightWebStream.ts:12`, `luma/web/routes/moonlight.ts:17,45`).

| What | URL |
|---|---|
| streaming API base (`api.host_url`) | `{origin}/stream/api` (`static/api.js:47`, `static/config_.js`) |
| sign in | `POST {origin}/stream/api/login` |
| who am I | `GET {origin}/stream/api/user` |
| hosts | `GET {origin}/stream/api/hosts` (newline-delimited JSON stream, `static/api.js:162-187,390-394`) |
| apps of a host | `GET {origin}/stream/api/apps?host_id=N` (`static/api.js:437-442`) |
| stream control socket | `ws(s)://{host}/stream/api/host/stream` (`static/stream/index.js:275-277`) |
| Luma's own API, from stream pages | `{origin}/stream/luma-api/...` = Luma's `/api/...` (`static/component/access.js:6-8`, `luma/web/server.ts:125-133`) |

Luma's API is reached under `/stream/luma-api/` only because the session
cookie is scoped to `/stream` (`luma/web/server.ts:125-128`).

Unauthenticated, both `GET /stream/api/user` and `GET /stream/api/host/stream`
answer `401` (checked against the live site and `127.0.0.1:4500`).

## 1. Sign in

`POST /stream/api/login` with JSON body `{"name": "...", "password": "..."}`
(`static/api.js:222-245`, `ref/common/src/api_bindings.rs` `PostLoginRequest`).

* Success: 2xx and a `Set-Cookie: mlSession=...; Path=/stream; ...`
  (Luma rewrites the cookie to make it last, `luma/web/routes/moonlight.ts`
  `rewriteHeaders` / `sessionCookie.ts`).
* Wrong name or password: `401` (Luma turns the upstream `404` for unknown
  names into the same `401`, `luma/web/routes/moonlight.ts:113-129`).
* Too many attempts from one IP: `429` (`luma/web/routes/moonlight.ts:63-68`).

Every later request (HTTP and the WebSocket upgrade) carries
`Cookie: mlSession=<value>`. Luma identifies the person by forwarding the
whole cookie header to `GET /stream/api/user` (`luma/web/streamUser.ts`).
Browsers send it automatically (`credentials: "include"`, `static/api.js:138`).

## 2. Control WebSocket

The page opens `ws(s)://{host}/stream/api/host/stream` and immediately
queues `Init` (sent on open, `static/stream/index.js:98-99,784-789,813-821`).
All control messages are **JSON text frames**. Binary frames are only used
by the WebSocket *media* transport, which this client does not use.

**Important:** Luma's turn checks only look at text frames
(`luma/web/appAccess.ts:83` returns early for binary). The `Init` must be a
text frame, or Luma would neither check nor register the stream.

Serde externally tagged enums: a message is `{"Variant": payload}`, a unit
variant is the bare string `"Variant"`.

### 2.1 Client -> server, in order

1. **Init** (`static/stream/index.js:304-313`)
   ```json
   {"Init":{"host_id":1,"app_id":881448767,"video_frame_queue_size":3,"audio_sample_queue_size":20}}
   ```
   Defaults 3 / 20 come from `static/default_settings.js`
   (`videoFrameQueueSize`, `audioSampleQueueSize`).
   Luma checks this message (`luma/web/appAccess.ts:82-138`, hooked at
   `luma/web/routes/moonlight.ts:144-155`) and closes the socket with a 4xxx
   code if refused (section 2.3).

2. *(server answers `Setup`)*

3. **SetTransport** (`static/stream/index.js:507-509`)
   ```json
   {"SetTransport":"WebRTC"}
   ```
   (`"WebSocket"` selects the fallback media-over-WebSocket transport,
   `static/stream/index.js:564-566`; not used here.)

4. **StartStream** (`static/stream/index.js:730-771`)
   ```json
   {"StartStream":{"settings":{"bitrate_kbps":20000,"fps":60,"width":1920,"height":1080,
     "play_audio_local":false,"supported_codecs":1,"hdr":false}}}
   ```
   * `fps` is snapped to a rate the host can encode (`static/stream/size.js:148-150`).
   * `supported_codecs` is a bit mask (`static/api_bindings.js:3`):
     `H264=1, H264_HIGH8_444=4, H265=256, H265_MAIN10=512, H265_REXT8_444=1024,
     H265_REXT10_444=2048, AV1_MAIN8=4096, AV1_MAIN10=8192, AV1_HIGH8_444=16384,
     AV1_HIGH10_444=32768`. Without HDR the browser drops the 10-bit bits
     (`static/stream/index.js:737-742`). The native client sends `1` (H.264
     only; the software decoder can't do 4:4:4).

5. **WebRtc / Description (answer)** after the server's offer
   (`static/stream/transport/webrtc.js:180-194`)
   ```json
   {"WebRtc":{"Description":{"ty":"answer","sdp":"v=0\r\n..."}}}
   ```

6. **WebRtc / AddIceCandidate**, trickled (`static/stream/transport/webrtc.js:198-219`)
   ```json
   {"WebRtc":{"AddIceCandidate":{"candidate":"candidate:...","sdp_mid":"0","sdp_mline_index":0,"username_fragment":"abcd"}}}
   ```
   `sdp_mid`, `sdp_mline_index`, `username_fragment` may be `null`.
   Relay (`typ relay`) candidates are sent 2500 ms late (section 4.2).

Nothing else is sent on the socket while streaming. Ending a stream is a
`"Stop"` on the GENERAL data channel (section 5.2), then closing the socket.

### 2.2 Server -> client

Handled in `static/stream/index.js:144-243`:

| Message | Payload | Meaning |
|---|---|---|
| `{"Setup":{"ice_servers":[{"urls":["stun:..."],"username":"","credential":""}]}}` | RtcIceServer list | Create the peer with these ICE servers, then send `SetTransport` + `StartStream` (`index.js:225-231,500-527`) |
| `{"WebRtc":{"Description":{"ty":"offer","sdp":"..."}}}` | | **The server makes the offer**; the client answers (`webrtc.js:114-122,134-197`; `ref/streamer/src/transport/webrtc/mod.rs:346-384,433-437` drops client offers) |
| `{"WebRtc":{"AddIceCandidate":{...}}}` | as above | Server candidate (buffer until the remote description is set, `webrtc.js:220-248`) |
| `{"ConnectionComplete":{"capabilities":{"touch":true},"format":1,"width":1920,"height":1080,"fps":60,"audio_sample_rate":48000,"audio_channel_count":2,"audio_streams":1,"audio_coupled_streams":1,"audio_samples_per_frame":240,"audio_mapping":[0,1,...]}}` | | Host stream is up. `format` is one codec bit from the mask above (`index.js:159-212`, `static/stream/video.js:119-153`) |
| `{"ConnectionTerminated":{"error_code":N}}` | | Host ended the stream (`index.js:213-223`) |
| `{"DebugLog":{"message":"...","ty":"fatal"\|"ifErrorDescription"\|"fatalDescription"\|"recover"\|"informError"\|null}}` | | Log line for the user (`index.js:147-152`) |
| `{"UpdateApp":{"app":{...}}}` | App | App info changed (`index.js:153-158`) |

`RtcSdpType` values: `"offer"`, `"answer"`, `"pranswer"`, `"rollback"`, `"unspecified"`.

### 2.3 Close codes (Luma)

Luma closes the *browser-side* socket with a 4xxx code and a human reason
(<= 120 chars). The browser never reconnects after a 4xxx
(`static/stream/index.js:55-63,790-808`).

| Code | When | Where |
|---|---|---|
| 4003 | No access to that app | `luma/web/appAccess.ts:106-110` |
| 4009 | Someone else is using this PC / seat | `luma/web/appAccess.ts:120-128` |
| 4012 | Out of play time (at Init, or later every 30 s) | `luma/web/appAccess.ts:118,169-185` |
| 4013 | Co-op guest asked for a different host/app than the invite | `luma/web/appAccess.ts:129-135` |
| 4014 | Kicked by an admin | `luma/web/appAccess.ts:153-166` |
| 4015 | Same person opened the stream on another device (after a 25 s grace) | `luma/web/sessions.ts:248-257,276-283`, `static/stream/index.js:57-58` |

A refused stream's upstream connection is terminated before the streamer
starts anything (`luma/web/appAccess.ts:95-102`).

### 2.4 Keepalive / ping

Luma sends a WebSocket **ping every 25 s**; a socket that answers no ping
for **75 s** is terminated and the player's reconnect grace starts
(`luma/web/appAccess.ts:189-226`). Browsers answer pings by themselves. A
native client must keep reading the socket so its WebSocket library answers
with pongs (tungstenite queues the pong on read and flushes it on the next
read/write). There is no JSON-level ping on the control socket.

## 3. Luma-specific HTTP calls around a stream

These are made by `static/stream.js` and `static/component/activity.js`, all
with the `mlSession` cookie, all under `/stream/luma-api/...`:

| Call | When | Needed by the native client? |
|---|---|---|
| `POST /stream/luma-api/sessions/activity` every **30 s** | Activity report (`static/component/activity.js:11,124-199`) | **Yes**: AFK rules |
| `GET /stream/luma-api/sessions/status?...` | Before connecting, to explain refusals (`static/component/session_status.js:9-20`) | No (the Init check enforces the same rules) |
| `POST /stream/luma-api/seats/claim` | `?intent=new` ("Start a new session"), `static/stream.js:135-150` | Not yet |
| `POST /stream/luma-api/sessions/prepare` | Swap per-player saves before connecting (`static/stream.js:191-210`) | Not yet (see risks) |
| `GET /stream/luma-api/saves/where`, `POST .../saves/fetch` | Bring saves from the other PC (`static/stream.js:240-290`) | Not yet |

### 3.1 Activity report (AFK)

Body (`static/component/activity.js:178-185`):

```json
{"idleMs": 1234,
 "quality": {"kbps":18000,"fps":59.9,"rttMs":3.1,"frames":1797,"dropped":0,"packets":60000,"lost":0,
             "width":1920,"height":1080,"relay":false,"targetKbps":20000,"targetFps":60},
 "ice": {...once per connection, optional...},
 "stream": {"hostId":1,"appId":881448767,"width":1920,"height":1080,"fps":60}}
```

* `idleMs` = ms since the last keyboard / mouse / touch / controller input
  (`activity.js:21-24,130-150`). Controller input counts when the pressed
  buttons or sticks past a 0.25 dead zone change.
* `quality` may be `null` (first report). `stream` is omitted for a co-op guest.
* Answer: `{"remainingMs": n|null, "awayKickInMs": n|null, "announcements": [...]}`
  (`luma/web/routes/coop.ts:62-94`).

Luma's AFK rule (`luma/web/sessions.ts:376-412`): a player away for
**20 min** (`AFK_KICK_MS`) is disconnected; the page warns 2 min before. A
stream that never reports counts as idle from the stream's start
(`sessions.ts:389-397`), so **a client that never posts activity is kicked
after 20 minutes even while playing.** Each stream start resets the idle
streak (`sessions.ts:284-285`). The browser also uses the idle time for
handovers: a player idle for `IDLE_MS` hands over as soon as someone asks
(`sessions.ts:712-715`).

## 4. WebRTC

### 4.1 Peer setup

* ICE servers: exactly those from `Setup` (`static/stream/index.js:514-518`).
* The client creates **no** data channels, transceivers or offer of its own:
  "All Data Channels are created by the server" (`static/stream/transport/webrtc.js:311-337,367-391`).
* The server's offer has one video m-line (H.264, and H.265/AV1 if built in),
  one audio m-line (Opus 48 kHz stereo, `minptime=10;useinbandfec=1`, PT 111)
  and the SCTP application m-line (`ref/streamer/src/transport/webrtc/audio.rs:17-33`,
  `video.rs:439-480`).
* H.264 codecs offered (`ref/.../video.rs:455-480`, `static/stream/video.js:4-5`):
  `profile-level-id=42e01f` (PT 96) and `profile-level-id=640032` (4:4:4),
  both `packetization-mode=1;level-asymmetry-allowed=1`, RTCP feedback
  `nack`, `nack pli`, `goog-remb`.
* Video colour space requested from the host: Rec.709, limited range
  (`ref/streamer/src/main.rs:746-747`).

### 4.2 Browser-side tweaks (not visible to the server, but mirrored here)

* **Relay hold**: `typ relay` candidates, both those inside the offer SDP and
  trickled ones in either direction, are held back 2500 ms so direct routes
  win (`static/stream/transport/webrtc.js:32-40,145-179,198-205,220-226`).
  A reconnect from a stream already on the relay uses 250 ms (`static/stream.js:1832-1833`).
* **Audio not lip-synced to video**: the audio section's `a=msid` is
  rewritten so the browser doesn't hold video for audio
  (`webrtc.js:12-31`). A native client simply plays audio and video
  independently.
* **Playout delay 0**: `jitterBufferTarget = 0` / `playoutDelayHint = 0`,
  raised to 15-40 ms only on jitter or loss (`webrtc.js:447-507`).
* **15 s connect timeout**, then fall back to the WebSocket transport
  (`static/stream/index.js:54,528-549`).
* Key frames on a WebRTC track are requested by the receiver's RTCP PLI
  (`index.js:829-852`); the data-channel `HOST_VIDEO` IDR request (`0x00`)
  only applies to the WebSocket transport.

### 4.3 Media

* **Video**: RTP H.264, RFC 6184 packetization mode 1: single NAL units,
  STAP-A (type 24) and FU-A (type 28). Marker bit set on the last packet of
  an access unit; all packets of a frame share the RTP timestamp (90 kHz).
  The streamer's payloader is `ref/streamer/src/transport/webrtc/video/h264/payloader.rs`.
* **H.265** (PT 98, no fmtp): RTP per RFC 7798: single NAL units, aggregation
  packets (type 48) and fragmentation units (type 49), no DONL. The host picks
  it over H.264 when `supported_codecs` has both and it can encode it;
  `ConnectionComplete.format`, which comes before the offer, says which.
* **Audio**: RTP Opus, 48 kHz, stereo by default
  (`ConnectionComplete.audio_*` describes the Opus multistream layout:
  streams, coupled streams, mapping, samples per frame).

## 5. Data channels

All created by the server. The label, upper-cased, is the
`TransportChannelId` key (`static/stream/transport/webrtc.js:367-391`,
`static/api_bindings.js:2`):

| Id | Label | Reliable | Ordered | Direction / use |
|---|---|---|---|---|
| 0 | `general` | yes | yes | both: JSON messages (5.2) |
| 1 | `stats` | yes | yes | server -> client: JSON stats (5.3) |
| 2 | `HOST_VIDEO` | | | a media track, not a data channel (WebRTC) |
| 3 | `HOST_AUDIO` | | | a media track, not a data channel (WebRTC) |
| 4 | `mouse_reliable` | yes | yes | buttons, reliable absolute position |
| 5 | `mouse_absolute` | no (0 retransmits) | no | absolute position (follow mode) |
| 6 | `mouse_relative` | yes | no | relative move, wheel |
| 7 | `keyboard` | yes | yes | keys, text |
| 8 | `touch` | yes | yes | touch events; server -> client: touch supported |
| 9 | `controllers` | yes | yes | add/remove pads; server -> client: rumble |
| 10..25 | `controller0`..`controller15` | no | no | pad state, one channel per host slot |
| 26 | `rtt` | | | server pings, client echoes (5.4) |

(Reliability per `ref/streamer/src/transport/webrtc/mod.rs:183-224`; `rtt`
exists in the deployed build's channel list, `static/api_bindings.js:2`.)

A message sent before its channel is open is queued and flushed on `open`
(`webrtc.js:819-835`).

### 5.1 Binary encoding

`ByteBuffer` is **big-endian** by default (`static/stream/buffer.js:5-8`).
Values are written with `DataView`, so floats passed to integer setters are
truncated toward zero and wrapped modulo 2^n (ECMAScript ToInt16/ToUint8...),
e.g. `putI16(3.9) = 3`, `putI16(-2.9) = -2`, `putI16(40000) = -25536`,
`putU8(127.5) = 127`. `putF32` is IEEE-754 single, big-endian.

**Keyboard** (`keyboard` channel, `static/stream/input.js:264-278`)

| Message | Bytes |
|---|---|
| key | `u8 0`, `u8 isDown(0/1)`, `u8 modifiers`, `u16 key` |
| text | `u8 1`, `u8 text.length` (UTF-16 length!), UTF-8 bytes |

* `key` = Windows virtual-key code (`StreamKeys`, `static/api_bindings.js:4`),
  mapped from `KeyboardEvent.code` (fallback `.key`) by `VK_MAPPINGS`
  (`static/stream/keyboard.js:19-596`). Left/right modifiers map to
  `VK_LSHIFT`/`VK_RSHIFT`/`VK_LCONTROL`/... (e.g. `ShiftLeft -> 160`).
* `modifiers` = `SHIFT 1 | CTRL 2 | ALT 4 | META 8` (`api_bindings.js:6`,
  `keyboard.js:2-17`), the state *including* the key itself on key down.
* Repeats are dropped: a key already down is not sent again; an up for a key
  not down is not sent (`input.js:239-250`).
* The Windows keys are blocked by default and META is cleared from the
  modifiers (`input.js:49-67,236-254`).
* On window blur / tab hidden every pressed key is released with modifiers 0
  (`input.js:257-262`, `static/stream.js:541-550`).

**Mouse** (`static/stream/input.js:330-453`)

| Message | Channel | Bytes |
|---|---|---|
| move (relative) | `mouse_relative` | `u8 0`, `i16 dx`, `i16 dy` |
| position | `mouse_absolute` (or `mouse_reliable` when reliable) | `u8 1`, `i16 x`, `i16 y`, `i16 refWidth`, `i16 refHeight` |
| button | `mouse_reliable` | `u8 2`, `u8 isDown`, `u8 button` |
| wheel, high-res | `mouse_relative` | `u8 3`, `i16 dx`, `i16 dy` |
| wheel, normal | `mouse_relative` | `u8 4`, `i8 dx`, `i8 dy` |

* Relative deltas are scaled from page pixels to stream pixels:
  `dx * streamWidth / rectWidth` (`input.js:337-341`).
* Absolute position (follow mode) is normalized to the video rect and sent
  as `x*4096, y*4096` with reference `4096 x 4096` (`input.js:356-365,851-859`).
* Buttons: `LEFT 1, MIDDLE 2, RIGHT 3, X1 4, X2 5` (`api_bindings.js:5`,
  `static/stream/mouse.js`).
* Wheel: `(deltaX, -deltaY)` is accumulated, the integer part sent, the
  fraction kept (`input.js:327-329,437-453`). Default mode is high-res.
* Pointer lock (captured mouse) switches the browser to relative mode.

**Touch** (`touch` channel, `input.js:860-876`): `u8 type`, `u32 id`,
`f32 x`, `f32 y` (normalized 0..1), `f32 force`, `f32 radiusX`,
`f32 radiusY`, `u16 rotationAngle`. Server -> client: `u8 touchSupported`
(`input.js:454-457`).

**Controllers**

| Message | Channel | Bytes |
|---|---|---|
| add | `controllers` | `u8 0`, `u8 hostSlot`, `u32 supportedButtons`, `u16 capabilities` (`input.js:1281-1294`) |
| remove | `controllers` | `u8 1`, `u8 hostSlot` (`input.js:1295-1300`) |
| state | `controller<hostSlot>` | `u8 0`, `u32 buttonFlags`, `u8 LT*255`, `u8 RT*255`, `i16 LX*32767`, `i16 -LY*32767`, `i16 RX*32767`, `i16 -RY*32767` (`input.js:1304-1318`) |
| rumble (server -> client) | `controllers` | `u8 0`, `u8 hostSlot`, `u16 low`, `u16 high` |
| trigger rumble (server -> client) | `controllers` | `u8 1`, `u8 hostSlot`, `u16 left`, `u16 right` (`input.js:1161-1190`) |

* Triggers are clamped to 0..1 and sticks to -1..1 before scaling; Y axes
  are negated (browser +Y is down, XInput +Y is up).
* `buttonFlags` / `supportedButtons` use `StreamControllerButton`
  (`api_bindings.js:8`); the standard-mapping table and
  `SUPPORTED_BUTTONS = 0xF7FF` (A B X Y, d-pad, LB RB, Start Back, stick
  clicks, Guide) are in `static/stream/gamepad.js:5-25`.
* `capabilities`: `RUMBLE 2`, `TRIGGER_RUMBLE 4` (`api_bindings.js:7`).
* Host slot = `(localId + slotOffset) % 16` (`input.js:27,1073-1079`).
  Normal players use offset 0; a co-op guest uses 8 and starts blocked until
  Luma says it is player 2 (`static/stream.js:512-520,1789-1806`).
* Pads join only after a button press (`input.js:902-924`), and Luma limits
  pads per browser (`setControllerLimit`, `input.js:1043-1066`).
* State is only re-sent when it changed (rounded to 1/100,
  `gamepad.js` `areGamepadStatesEqual`); polled every animation frame.

### 5.2 GENERAL channel

Framing both ways: `u16 byteLength`, then UTF-8 JSON
(`static/stream/index.js:435-456,485-499`). (The browser writes
`text.length`, the UTF-16 length, as the prefix; identical for the ASCII
messages it sends.)

* Client -> server: `"Stop"` (the JSON string, with quotes). Ends this
  stream's session on the host, never the game
  (`index.js:323-343,876-885`). The browser waits 80-100 ms before closing.
* Server -> client: `{"HdrModeUpdate":{"enabled":bool}}`,
  `{"ConnectionStatusUpdate":{"status":"Ok"|"Poor"}}` (`index.js:457-476`).

### 5.3 STATS channel (server -> client)

Same `u16 length + JSON` framing (`static/stream/stats.js:178-208`):
`{"Rtt":{"rtt_ms":n,"rtt_variance_ms":n}}`,
`{"Video":{"host_processing_latency":{min,max,avg}|null,"min_streamer_processing_time_ms":n,...}}`,
`{"BrowserRtt":{"rtt_ms":n}}`.

### 5.4 RTT channel

The server sends a packet whose first byte is `0`; the client sends the
**same bytes back** unchanged (`static/stream/index.js:407-418`).

## 6. What keeps Luma happy

1. Text `Init` first, on a socket carrying the `mlSession` cookie.
2. Keep reading the control socket for the whole stream (pong within 75 s).
3. Keep the control socket open while streaming: closing it ends the stream
   in Luma's books (`luma/web/appAccess.ts:233-251`) and frees the PC.
4. `POST /stream/luma-api/sessions/activity` every 30 s with a truthful
   `idleMs`, or the player is AFK-kicked after 20 min.
5. Treat any 4xxx close as final: show the reason, don't reconnect.
6. On exit: `"Stop"` on GENERAL, wait ~100 ms, close the peer and socket.

## 7. Native host mode (desktop app <-> the stream page)

The desktop app lays the server's own stream page over its video window as a
transparent WebView2, so the quick controls, stats overlay, notifications
and dialogs are the web client's. The page is
`{server}/stream/stream.html?hostId=H&appId=A&native=1`; it runs in this mode
only with that parameter, a user agent containing `LumaArcadeDesktop/` and
`window.chrome.webview` present (`static/stream/native_host.js`). It then
opens no WebSocket or WebRTC of its own. The app loads it only when
`stream.html` carries `<meta name="luma-native-host" content="1">`; an older
server's page would start a second stream.

Page -> app: `chrome.webview.postMessage(JSON string)`.

| type | fields | the app |
|---|---|---|
| `ready` | `version` (1; 2 from app 0.3.0's features on) | sends `state`, then `stats` every second |
| `layout` | `web`, `rects` [[x,y,w,h] CSS px], `cover` (with `web`: the boxes that are drawn; the Linux app cuts the page to them, as X11 can't show the video through it), `dpr` | `web`: the page gets all mouse and keyboard input (panel or a dialog open); otherwise the web view's window region is cut to `rects` and the game gets the rest |
| `exit`, `handedOver` | | ends the stream, back to the games list |
| `tookOver` | | ends the stream; the main window's stream page starts it again as the player |
| `quality` | `bitrate` kbps, `fps`, `width`, `height`, `codec`, `preset`, `id`, `buffer` (frames) | a second session with these takes over with its first picture; `id` is answered with `qualityResult`. For a guest only the bitrate counts |
| `volume` | `level` 0-100 | the stream's volume (mute is 0), remembered by the app too |
| `windowsKey` | `locked` | `locked`: the Windows key never goes to the PC |
| `seat` | `role` (`player2`, `spectator`, null for the player), `slotBase`, `padLimit` | which controller numbers to use and how many; a guest's controllers stay off unless `player2` |
| `fullscreen` | `on` | |
| `keyboard` | | (web clients before app 0.3.0) a hint: the physical keyboard already reaches the PC |
| `key` | `down`, `key` (VK), `modifiers` (1 shift, 2 ctrl, 4 alt, 8 meta) | sends the key |
| `releaseKeys` | | lets go of every key the PC holds |
| `focusGame` | | keyboard focus back to the video |

App -> page: `PostWebMessageAsJson`, the page's `message` event gets an object.

| type | fields |
|---|---|
| `stats` | `stats`: the shape of `StreamStats.getCurrentStats()` (`static/stream/stats.js`) with the `webrtc*` transport keys |
| `state` | `live`, `fullscreen`, `width`, `height`, `fps`, `bitrate`, `codec`, `pads` (controllers in the game) |
| `qualityResult` | `id`, `ok`, `width`, `height`, `fps`, `bitrate`: `ok` false when the stream kept, or went back to, what it had |
| `togglePanel` | Ctrl+Alt+Shift+M pressed in the video window |
| `notify` | `message`, `level` |
| `closed` | `code`, `reason` |

No `ready` within 3 s of the page loading (15 s at most): the app hides the
layer and uses its own menu (Ctrl+Alt+Shift+M, or Esc held for 1 s: stats in
the title bar, fullscreen, exit).

Page and app version independently. The page knows the app's version from the
user agent (`nativeFeatures` in `native_host.js`) and hides what an older app
can't do; both sides ignore messages they don't know.

### 7.1 Starting a stream

A guest's page is opened with `&coop=1`.

With `<meta name="luma-native-launch" content="1">` in `stream.html`, the app
(0.3.0 on) opens the stream page in its main window like a browser would. The
page asks what it always asks (someone else's turn, joining or watching,
waiting in line, taking over, a new session, moving saves, the first-stream
setup, automatic quality's speed test) and, instead of connecting, posts

`{type: "startStream", hostId, appId, guest, bitrate, fps, width, height, buffer, audioBuffer, playAudioLocal, fullscreen}`

The app then plays that. When the stream is over it posts
`{type: "streamEnded", message, tookOver}` to the same page (`message`: why,
or null), which shows it and goes back to the games, or starts again when the
PC is now this person's. `Init` carries nothing about co-op: Luma's proxy
knows who the socket belongs to and refuses or admits it as player or guest.
