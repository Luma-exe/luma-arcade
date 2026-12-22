//! Input packets, byte for byte as the browser client encodes them
//! (static/stream/input.js, PROTOCOL.md section 5.1), and a small state
//! machine ([`InputState`]) that mirrors `StreamInput`'s rules: repeated
//! keys dropped, Windows key blocked, scroll remainders kept, controller
//! slots and "send only on change".
//!
//! The browser writes JS numbers into a big-endian `DataView`, so floats
//! are truncated toward zero and wrapped (ECMAScript ToInt16 / ToUint8 ...).
//! The `js_*` helpers reproduce that exactly.

use std::collections::BTreeSet;

/// `TransportChannelId` (static/api_bindings.js:2).
pub mod channel {
    pub const GENERAL: u8 = 0;
    pub const STATS: u8 = 1;
    pub const HOST_VIDEO: u8 = 2;
    pub const HOST_AUDIO: u8 = 3;
    pub const MOUSE_RELIABLE: u8 = 4;
    pub const MOUSE_ABSOLUTE: u8 = 5;
    pub const MOUSE_RELATIVE: u8 = 6;
    pub const KEYBOARD: u8 = 7;
    pub const TOUCH: u8 = 8;
    pub const CONTROLLERS: u8 = 9;
    pub const CONTROLLER0: u8 = 10;
    pub const RTT: u8 = 26;
    pub const COUNT: usize = 27;

    /// A data channel's label (as the server names it) to its id.
    pub fn from_label(label: &str) -> Option<u8> {
        let upper = label.to_ascii_uppercase();
        Some(match upper.as_str() {
            "GENERAL" => GENERAL,
            "STATS" => STATS,
            "HOST_VIDEO" => HOST_VIDEO,
            "HOST_AUDIO" => HOST_AUDIO,
            "MOUSE_RELIABLE" => MOUSE_RELIABLE,
            "MOUSE_ABSOLUTE" => MOUSE_ABSOLUTE,
            "MOUSE_RELATIVE" => MOUSE_RELATIVE,
            "KEYBOARD" => KEYBOARD,
            "TOUCH" => TOUCH,
            "CONTROLLERS" => CONTROLLERS,
            "RTT" => RTT,
            other => {
                let n: u8 = other.strip_prefix("CONTROLLER")?.parse().ok()?;
                if n < 16 {
                    CONTROLLER0 + n
                } else {
                    return None;
                }
            }
        })
    }

    pub fn controller(host_slot: u8) -> u8 {
        CONTROLLER0 + (host_slot % 16)
    }
}

/// `StreamKeyModifiers`.
pub mod modifiers {
    pub const SHIFT: u8 = 1;
    pub const CTRL: u8 = 2;
    pub const ALT: u8 = 4;
    pub const META: u8 = 8;
}

/// `StreamMouseButton`.
pub mod mouse_button {
    pub const LEFT: u8 = 1;
    pub const MIDDLE: u8 = 2;
    pub const RIGHT: u8 = 3;
    pub const X1: u8 = 4;
    pub const X2: u8 = 5;
}

/// `StreamControllerButton`.
pub mod pad_button {
    pub const UP: u32 = 0x0001;
    pub const DOWN: u32 = 0x0002;
    pub const LEFT: u32 = 0x0004;
    pub const RIGHT: u32 = 0x0008;
    pub const PLAY: u32 = 0x0010;
    pub const BACK: u32 = 0x0020;
    pub const LS_CLK: u32 = 0x0040;
    pub const RS_CLK: u32 = 0x0080;
    pub const LB: u32 = 0x0100;
    pub const RB: u32 = 0x0200;
    pub const SPECIAL: u32 = 0x0400;
    pub const A: u32 = 0x1000;
    pub const B: u32 = 0x2000;
    pub const X: u32 = 0x4000;
    pub const Y: u32 = 0x8000;
    pub const PADDLE1: u32 = 0x10000;
    pub const PADDLE2: u32 = 0x20000;
    pub const PADDLE3: u32 = 0x40000;
    pub const PADDLE4: u32 = 0x80000;
    pub const TOUCHPAD: u32 = 0x100000;
    pub const MISC: u32 = 0x200000;

    /// `SUPPORTED_BUTTONS` (static/stream/gamepad.js:25).
    pub const SUPPORTED: u32 = A | B | X | Y | UP | DOWN | LEFT | RIGHT | LB | RB | PLAY | BACK | LS_CLK | RS_CLK | SPECIAL;
}

/// `StreamControllerCapabilities`.
pub mod pad_capability {
    pub const RUMBLE: u16 = 2;
    pub const TRIGGER_RUMBLE: u16 = 4;
}

pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
/// Host controller numbers (input.js:27).
pub const CONTROLLER_SLOTS: u8 = 16;

// -- ECMAScript number conversions (what DataView setters do)

fn js_to_int(v: f64, modulo: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let t = v.trunc() % modulo;
    if t < 0.0 {
        t + modulo
    } else {
        t
    }
}

pub fn js_u8(v: f64) -> u8 {
    js_to_int(v, 256.0) as u8
}
pub fn js_i8(v: f64) -> i8 {
    js_to_int(v, 256.0) as u8 as i8
}
pub fn js_u16(v: f64) -> u16 {
    js_to_int(v, 65536.0) as u16
}
pub fn js_i16(v: f64) -> i16 {
    js_to_int(v, 65536.0) as u16 as i16
}
pub fn js_u32(v: f64) -> u32 {
    js_to_int(v, 4294967296.0) as u32
}

/// Encoders for every client -> server input packet.
pub mod encode {
    use super::*;

    /// keyboard: `u8 0, u8 down, u8 modifiers, u16 key` (input.js:264-271).
    pub fn key(down: bool, key: u16, modifiers: u8) -> Vec<u8> {
        let k = key.to_be_bytes();
        vec![0, down as u8, modifiers, k[0], k[1]]
    }

    /// keyboard: `u8 1, u8 text.length (UTF-16 units, wrapped), UTF-8` (input.js:272-278).
    pub fn text(text: &str) -> Vec<u8> {
        let mut out = vec![1, js_u8(text.encode_utf16().count() as f64)];
        out.extend_from_slice(text.as_bytes());
        out
    }

    /// mouse_relative: `u8 0, i16 dx, i16 dy` (input.js:330-336).
    pub fn mouse_move(dx: f64, dy: f64) -> Vec<u8> {
        let mut out = vec![0];
        out.extend_from_slice(&js_i16(dx).to_be_bytes());
        out.extend_from_slice(&js_i16(dy).to_be_bytes());
        out
    }

    /// mouse_absolute / mouse_reliable: `u8 1, i16 x, i16 y, i16 w, i16 h` (input.js:342-355).
    pub fn mouse_position(x: f64, y: f64, ref_width: f64, ref_height: f64) -> Vec<u8> {
        let mut out = vec![1];
        for v in [x, y, ref_width, ref_height] {
            out.extend_from_slice(&js_i16(v).to_be_bytes());
        }
        out
    }

    /// mouse_reliable: `u8 2, u8 down, u8 button` (input.js:412-418).
    pub fn mouse_button(down: bool, button: u8) -> Vec<u8> {
        vec![2, down as u8, button]
    }

    /// mouse_relative: `u8 3, i16 dx, i16 dy` (input.js:419-425).
    pub fn wheel_high_res(dx: f64, dy: f64) -> Vec<u8> {
        let mut out = vec![3];
        out.extend_from_slice(&js_i16(dx).to_be_bytes());
        out.extend_from_slice(&js_i16(dy).to_be_bytes());
        out
    }

    /// mouse_relative: `u8 4, i8 dx, i8 dy` (input.js:426-432).
    pub fn wheel(dx: f64, dy: f64) -> Vec<u8> {
        vec![4, js_i8(dx) as u8, js_i8(dy) as u8]
    }

    /// touch: `u8 type, u32 id, f32 x, f32 y, f32 force, f32 rx, f32 ry, u16 rotation` (input.js:860-876).
    #[allow(clippy::too_many_arguments)]
    pub fn touch(ty: u8, id: f64, x: f64, y: f64, force: f64, radius_x: f64, radius_y: f64, rotation: f64) -> Vec<u8> {
        let mut out = vec![ty];
        out.extend_from_slice(&js_u32(id).to_be_bytes());
        for v in [x, y, force, radius_x, radius_y] {
            out.extend_from_slice(&(v as f32).to_be_bytes());
        }
        out.extend_from_slice(&js_u16(rotation).to_be_bytes());
        out
    }

    /// controllers: `u8 0, u8 slot, u32 buttons, u16 capabilities` (input.js:1281-1294).
    pub fn controller_add(host_slot: u8, supported_buttons: u32, capabilities: u16) -> Vec<u8> {
        let mut out = vec![0, host_slot];
        out.extend_from_slice(&supported_buttons.to_be_bytes());
        out.extend_from_slice(&capabilities.to_be_bytes());
        out
    }

    /// controllers: `u8 1, u8 slot` (input.js:1295-1300).
    pub fn controller_remove(host_slot: u8) -> Vec<u8> {
        vec![1, host_slot]
    }

    /// controller<slot>: `u8 0, u32 buttons, u8 LT, u8 RT, i16 LX, i16 -LY, i16 RX, i16 -RY`
    /// (input.js:1304-1318). Axes use the browser's convention (+Y down).
    pub fn controller_state(state: &GamepadState) -> Vec<u8> {
        let clamp01 = |v: f64| v.clamp(0.0, 1.0);
        let clamp11 = |v: f64| v.clamp(-1.0, 1.0);
        let mut out = vec![0];
        out.extend_from_slice(&state.button_flags.to_be_bytes());
        out.push(js_u8(clamp01(state.left_trigger) * 255.0));
        out.push(js_u8(clamp01(state.right_trigger) * 255.0));
        for v in [
            clamp11(state.left_stick_x),
            clamp11(-state.left_stick_y),
            clamp11(state.right_stick_x),
            clamp11(-state.right_stick_y),
        ] {
            out.extend_from_slice(&js_i16(v * 32767.0).to_be_bytes());
        }
        out
    }
}

/// A pad's state in the browser Gamepad API's terms: triggers 0..1, sticks
/// -1..1 with +Y pointing **down** (gamepad.js `extractGamepadState`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GamepadState {
    pub button_flags: u32,
    pub left_trigger: f64,
    pub right_trigger: f64,
    pub left_stick_x: f64,
    pub left_stick_y: f64,
    pub right_stick_x: f64,
    pub right_stick_y: f64,
}

impl GamepadState {
    /// gamepad.js `areGamepadStatesEqual`: same at 1/100 resolution.
    pub fn roughly_equal(&self, other: &GamepadState) -> bool {
        let r = |v: f64| (v * 100.0).round();
        self.button_flags == other.button_flags
            && r(self.left_trigger) == r(other.left_trigger)
            && r(self.right_trigger) == r(other.right_trigger)
            && r(self.left_stick_x) == r(other.left_stick_x)
            && r(self.left_stick_y) == r(other.left_stick_y)
            && r(self.right_stick_x) == r(other.right_stick_x)
            && r(self.right_stick_y) == r(other.right_stick_y)
    }

    /// gamepad.js `isGamepadActive`: a button, or a trigger / stick pushed past 0.5.
    pub fn is_active(&self) -> bool {
        self.button_flags != 0
            || self.left_trigger > 0.5
            || self.right_trigger > 0.5
            || self.left_stick_x.abs() > 0.5
            || self.left_stick_y.abs() > 0.5
            || self.right_stick_x.abs() > 0.5
            || self.right_stick_y.abs() > 0.5
    }
}

/// Server -> client packets on input channels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputFeedback {
    /// controllers ty 0: motors 0..1, for a *host* slot.
    Rumble { host_slot: u8, low: f32, high: f32 },
    /// controllers ty 1.
    TriggerRumble { host_slot: u8, left: f32, right: f32 },
    /// touch: whether the host takes touch input.
    TouchSupported(bool),
}

pub fn parse_controllers_feedback(data: &[u8]) -> Option<InputFeedback> {
    if data.len() < 6 {
        return None;
    }
    let a = u16::from_be_bytes([data[2], data[3]]) as f32 / 65535.0;
    let b = u16::from_be_bytes([data[4], data[5]]) as f32 / 65535.0;
    match data[0] {
        0 => Some(InputFeedback::Rumble { host_slot: data[1], low: a, high: b }),
        1 => Some(InputFeedback::TriggerRumble { host_slot: data[1], left: a, right: b }),
        _ => None,
    }
}

pub fn parse_touch_feedback(data: &[u8]) -> Option<InputFeedback> {
    data.first().map(|b| InputFeedback::TouchSupported(*b != 0))
}

/// The answer to an RTT probe: the probe itself, if it is one (index.js:407-418).
pub fn rtt_reply(data: &[u8]) -> Option<Vec<u8>> {
    (data.first() == Some(&0)).then(|| data.to_vec())
}

/// One packet for one data channel.
pub type Packet = (u8, Vec<u8>);

/// How the pointer maps to the host (input.js `mouseMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    /// Absolute position, 4096x4096 reference (the browser's default).
    Follow,
    /// Relative movement (pointer captured).
    Relative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollMode {
    HighRes,
    Normal,
}

/// A rectangle in window pixels where the video is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy)]
struct Pad {
    local_index: usize,
    old_state: GamepadState,
    capabilities: u16,
}

/// `StreamInput` without the DOM: turns input events into packets.
#[derive(Debug)]
pub struct InputState {
    pub mouse_mode: MouseMode,
    pub scroll_mode: ScrollMode,
    pub block_windows_key: bool,
    streamer_size: (f64, f64),
    pressed_keys: BTreeSet<u16>,
    scroll_remainder: (f64, f64),
    /// Host-slot-relative ids -> joined pads.
    pads: Vec<Option<Pad>>,
    controller_slot_offset: u8,
    controllers_blocked: bool,
    controller_limit: usize,
    controllers_only: bool,
}

impl Default for InputState {
    fn default() -> Self {
        Self::new()
    }
}

impl InputState {
    pub fn new() -> Self {
        Self {
            mouse_mode: MouseMode::Follow,
            scroll_mode: ScrollMode::HighRes,
            block_windows_key: true,
            streamer_size: (0.0, 0.0),
            pressed_keys: BTreeSet::new(),
            scroll_remainder: (0.0, 0.0),
            pads: Vec::new(),
            controller_slot_offset: 0,
            controllers_blocked: false,
            controller_limit: usize::MAX,
            controllers_only: false,
        }
    }

    /// `onStreamStart`: the host's stream size, for scaling mouse movement.
    pub fn set_streamer_size(&mut self, width: u32, height: u32) {
        self.streamer_size = (width as f64, height as f64);
    }

    pub fn streamer_size(&self) -> (f64, f64) {
        self.streamer_size
    }

    /// A co-op guest: no keyboard or mouse, which would fight the player's
    /// (stream.js: a guest's page adds no such listeners).
    pub fn set_controllers_only(&mut self, on: bool) {
        self.controllers_only = on;
    }

    // -- keyboard

    /// `sendKeyEvent`. `modifiers` = the modifier state including this key
    /// (as `KeyboardEvent.shiftKey` etc. report it).
    pub fn key(&mut self, down: bool, key: u16, modifiers: u8) -> Option<Packet> {
        if self.controllers_only {
            return None;
        }
        if self.block_windows_key && (key == VK_LWIN || key == VK_RWIN) {
            return None;
        }
        if down {
            if !self.pressed_keys.insert(key) {
                return None;
            }
        } else if !self.pressed_keys.remove(&key) {
            return None;
        }
        let mut mods = modifiers;
        if self.block_windows_key {
            mods &= !modifiers::META;
        }
        Some((channel::KEYBOARD, encode::key(down, key, mods)))
    }

    /// `raiseAllKeys`: on focus loss.
    pub fn raise_all_keys(&mut self) -> Vec<Packet> {
        let keys = std::mem::take(&mut self.pressed_keys);
        keys.into_iter().map(|k| (channel::KEYBOARD, encode::key(false, k, 0))).collect()
    }

    pub fn text(&mut self, text: &str) -> Vec<Packet> {
        if self.controllers_only {
            return Vec::new();
        }
        let mut out = self.raise_all_keys();
        out.push((channel::KEYBOARD, encode::text(text)));
        out
    }

    // -- mouse

    fn normalized(x: f64, y: f64, rect: &Rect) -> Option<(f64, f64)> {
        let nx = (x - rect.left) / rect.width;
        let ny = (y - rect.top) / rect.height;
        if !(0.0..=1.0).contains(&nx) || !(0.0..=1.0).contains(&ny) {
            return None;
        }
        Some((nx, ny))
    }

    /// Pointer moved to (x, y) in window pixels (follow mode), or by (dx, dy)
    /// raw device units (relative mode).
    pub fn mouse_position(&mut self, x: f64, y: f64, rect: &Rect) -> Option<Packet> {
        if self.controllers_only {
            return None;
        }
        let (nx, ny) = Self::normalized(x, y, rect)?;
        Some((channel::MOUSE_ABSOLUTE, encode::mouse_position(nx * 4096.0, ny * 4096.0, 4096.0, 4096.0)))
    }

    /// `sendMouseMoveClientCoordinates`: page-pixel deltas scaled to stream pixels.
    pub fn mouse_move(&mut self, dx: f64, dy: f64, rect: &Rect) -> Option<Packet> {
        if self.controllers_only || rect.width <= 0.0 || rect.height <= 0.0 {
            return None;
        }
        let sx = dx / rect.width * self.streamer_size.0;
        let sy = dy / rect.height * self.streamer_size.1;
        Some((channel::MOUSE_RELATIVE, encode::mouse_move(sx, sy)))
    }

    pub fn mouse_button(&mut self, down: bool, button: u8) -> Option<Packet> {
        (!self.controllers_only).then(|| (channel::MOUSE_RELIABLE, encode::mouse_button(down, button)))
    }

    /// `onMouseWheel`: browser wheel deltas (+Y = scroll content down, pixels).
    pub fn wheel(&mut self, delta_x: f64, delta_y: f64) -> Option<Packet> {
        if self.controllers_only {
            return None;
        }
        self.scroll_remainder.0 += delta_x;
        self.scroll_remainder.1 += -delta_y;
        let ix = self.scroll_remainder.0.trunc();
        let iy = self.scroll_remainder.1.trunc();
        if ix == 0.0 && iy == 0.0 {
            return None;
        }
        self.scroll_remainder.0 -= ix;
        self.scroll_remainder.1 -= iy;
        Some(match self.scroll_mode {
            ScrollMode::HighRes => (channel::MOUSE_RELATIVE, encode::wheel_high_res(ix, iy)),
            ScrollMode::Normal => (channel::MOUSE_RELATIVE, encode::wheel(ix, iy)),
        })
    }

    // -- controllers

    pub fn host_slot(&self, id: usize) -> u8 {
        ((id + self.controller_slot_offset as usize) % CONTROLLER_SLOTS as usize) as u8
    }

    fn local_id(&self, host_slot: u8) -> usize {
        ((host_slot as usize + CONTROLLER_SLOTS as usize - self.controller_slot_offset as usize) % CONTROLLER_SLOTS as usize) as usize
    }

    /// Co-op guests use 8 (stream.js:519).
    pub fn set_controller_slot_offset(&mut self, offset: u8) -> Vec<Packet> {
        if offset == self.controller_slot_offset {
            return Vec::new();
        }
        let was_blocked = self.controllers_blocked;
        let out = self.set_controllers_blocked(true);
        self.controller_slot_offset = offset;
        self.controllers_blocked = was_blocked;
        out
    }

    pub fn set_controller_limit(&mut self, limit: Option<usize>) {
        self.controller_limit = limit.unwrap_or(usize::MAX);
    }

    /// Watching only: remove every pad from the host and send nothing more.
    pub fn set_controllers_blocked(&mut self, blocked: bool) -> Vec<Packet> {
        let mut out = Vec::new();
        if self.controllers_blocked == blocked {
            return out;
        }
        self.controllers_blocked = blocked;
        if blocked {
            for id in 0..self.pads.len() {
                if self.pads[id].take().is_some() {
                    out.push((channel::CONTROLLERS, encode::controller_remove(self.host_slot(id))));
                }
            }
        }
        out
    }

    /// `reannounceControllers`: a new session on the host learns of the pads
    /// that already joined; each sends its whole state on its next poll.
    pub fn reannounce_controllers(&mut self) -> Vec<Packet> {
        let slots: Vec<u8> = (0..self.pads.len()).map(|id| self.host_slot(id)).collect();
        let mut out = Vec::new();
        for (pad, slot) in self.pads.iter_mut().zip(slots) {
            if let Some(pad) = pad {
                pad.old_state = GamepadState::default();
                out.push((channel::CONTROLLERS, encode::controller_add(slot, pad_button::SUPPORTED, pad.capabilities)));
            }
        }
        out
    }

    /// `controllerCount`: pads of this player in the game.
    pub fn controller_count(&self) -> usize {
        self.pads.iter().flatten().count()
    }

    fn pad_id(&self, local_index: usize) -> Option<usize> {
        self.pads.iter().position(|p| p.map(|p| p.local_index) == Some(local_index))
    }

    /// One poll of a local pad (`onGamepadUpdate`). A pad joins on its first
    /// deliberate input (button or stick past 0.5), then sends its state
    /// whenever it changes.
    pub fn gamepad_update(&mut self, local_index: usize, state: GamepadState, capabilities: u16) -> Vec<Packet> {
        let mut out = Vec::new();
        if self.controllers_blocked {
            return out;
        }
        match self.pad_id(local_index) {
            Some(id) => {
                let pad = self.pads[id].as_mut().expect("present");
                if !pad.old_state.roughly_equal(&state) {
                    pad.old_state = state;
                    out.push((channel::controller(self.host_slot(id)), encode::controller_state(&state)));
                }
            }
            None => {
                if !state.is_active() || self.pads.iter().flatten().count() >= self.controller_limit {
                    return out;
                }
                let id = match self.pads.iter().position(|p| p.is_none()) {
                    Some(free) => free,
                    None => {
                        self.pads.push(None);
                        self.pads.len() - 1
                    }
                };
                self.pads[id] = Some(Pad { local_index, old_state: state, capabilities });
                let slot = self.host_slot(id);
                out.push((channel::CONTROLLERS, encode::controller_add(slot, pad_button::SUPPORTED, capabilities)));
                out.push((channel::controller(slot), encode::controller_state(&state)));
            }
        }
        out
    }

    /// A local pad went away (`onGamepadDisconnect`).
    pub fn gamepad_disconnected(&mut self, local_index: usize) -> Option<Packet> {
        let id = self.pad_id(local_index)?;
        self.pads[id] = None;
        Some((channel::CONTROLLERS, encode::controller_remove(self.host_slot(id))))
    }

    /// The local pad index a host slot's rumble is for.
    pub fn local_pad_for_host_slot(&self, host_slot: u8) -> Option<usize> {
        let id = self.local_id(host_slot);
        self.pads.get(id).copied().flatten().map(|p| p.local_index)
    }

    pub fn pad_capabilities(&self, local_index: usize) -> Option<u16> {
        self.pad_id(local_index).and_then(|id| self.pads[id].map(|p| p.capabilities))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pressed() -> GamepadState {
        GamepadState { button_flags: pad_button::A, ..Default::default() }
    }

    const RECT: Rect = Rect { left: 0.0, top: 0.0, width: 100.0, height: 100.0 };

    #[test]
    fn a_guest_sends_controllers_only_and_a_spectator_nothing() {
        let mut i = InputState::new();
        i.set_streamer_size(1920, 1080);
        i.set_controllers_only(true);
        i.set_controllers_blocked(true);
        assert!(i.key(true, 0x41, 0).is_none() && i.text("hi").is_empty());
        assert!(i.mouse_position(5.0, 5.0, &RECT).is_none() && i.mouse_move(5.0, 5.0, &RECT).is_none());
        assert!(i.mouse_button(true, mouse_button::LEFT).is_none() && i.wheel(0.0, 120.0).is_none());
        // Watching: no pad joins, however hard it's pressed.
        assert!(i.gamepad_update(0, pressed(), 0).is_empty());
        assert_eq!(i.controller_count(), 0);
        // Let in to play, on the seat's numbers.
        assert!(i.set_controller_slot_offset(4).is_empty());
        i.set_controllers_blocked(false);
        assert_eq!(i.gamepad_update(0, pressed(), 0)[0], (channel::CONTROLLERS, encode::controller_add(4, pad_button::SUPPORTED, 0)));
        assert!(i.key(true, 0x41, 0).is_none());
        // Made a spectator again: the pad leaves the game.
        assert_eq!(i.set_controllers_blocked(true), vec![(channel::CONTROLLERS, encode::controller_remove(4))]);
        assert!(i.gamepad_update(0, GamepadState::default(), 0).is_empty());
    }

    #[test]
    fn the_games_controller_limit_holds() {
        let mut i = InputState::new();
        i.set_controller_limit(Some(1));
        assert_eq!(i.gamepad_update(0, pressed(), 0).len(), 2);
        assert!(i.gamepad_update(1, pressed(), 0).is_empty());
        assert_eq!(i.controller_count(), 1);
        i.set_controller_limit(None);
        assert_eq!(i.gamepad_update(1, pressed(), 0).len(), 2);
    }

    #[test]
    fn a_new_session_learns_of_the_pads_in_the_game() {
        let mut i = InputState::new();
        i.gamepad_update(3, pressed(), pad_capability::RUMBLE);
        assert_eq!(i.reannounce_controllers(), vec![(channel::CONTROLLERS, encode::controller_add(0, pad_button::SUPPORTED, pad_capability::RUMBLE))]);
        // ...and of what they hold down, without a change.
        assert_eq!(i.gamepad_update(3, pressed(), 0), vec![(channel::controller(0), encode::controller_state(&pressed()))]);
        assert!(i.gamepad_update(3, pressed(), 0).is_empty());
    }
}
