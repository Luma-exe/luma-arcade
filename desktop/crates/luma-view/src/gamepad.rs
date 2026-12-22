//! Controllers through gilrs, sent the way the browser does it: polled every
//! 4 ms (stream.js:1438), mapped like the Gamepad API's "standard" layout
//! (gamepad.js `extractGamepadState`), joined on first deliberate input.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gilrs::ff::{BaseEffect, BaseEffectType, EffectBuilder, Replay, Ticks};
use gilrs::{Axis, Button, EventType, Gamepad, GamepadId, Gilrs};
use luma_stream::input::{pad_button, pad_capability, GamepadState, InputState};
use luma_stream::InputSender;

const POLL: Duration = Duration::from_millis(4);

/// Commands from the window to the controller thread.
pub enum PadCommand {
    /// Rumble for a host slot (motors 0..1).
    Rumble { host_slot: u8, low: f32, high: f32 },
    /// The stream was replaced: pads go to the new one from here on.
    Sender(InputSender),
    Stop,
}

/// Reads one pad in browser terms (+Y down, triggers 0..1).
pub fn read_state(pad: &Gamepad<'_>) -> GamepadState {
    let mut flags = 0u32;
    let map = [
        (Button::South, pad_button::A),
        (Button::East, pad_button::B),
        (Button::West, pad_button::X),
        (Button::North, pad_button::Y),
        (Button::LeftTrigger, pad_button::LB),
        (Button::RightTrigger, pad_button::RB),
        (Button::Select, pad_button::BACK),
        (Button::Start, pad_button::PLAY),
        (Button::LeftThumb, pad_button::LS_CLK),
        (Button::RightThumb, pad_button::RS_CLK),
        (Button::DPadUp, pad_button::UP),
        (Button::DPadDown, pad_button::DOWN),
        (Button::DPadLeft, pad_button::LEFT),
        (Button::DPadRight, pad_button::RIGHT),
        (Button::Mode, pad_button::SPECIAL),
    ];
    for (button, flag) in map {
        if pad.is_pressed(button) {
            flags |= flag;
        }
    }
    let trigger = |b: Button| pad.button_data(b).map(|d| d.value() as f64).unwrap_or(0.0).clamp(0.0, 1.0);
    GamepadState {
        button_flags: flags,
        left_trigger: trigger(Button::LeftTrigger2),
        right_trigger: trigger(Button::RightTrigger2),
        left_stick_x: pad.value(Axis::LeftStickX) as f64,
        // gilrs: +Y up; the Gamepad API: +Y down.
        left_stick_y: -pad.value(Axis::LeftStickY) as f64,
        right_stick_x: pad.value(Axis::RightStickX) as f64,
        right_stick_y: -pad.value(Axis::RightStickY) as f64,
    }
}

/// What counts as the player touching the pad for Luma's idle timer
/// (activity.js: buttons, or a stick / trigger past 0.25 — drift doesn't count).
fn touch_pattern(s: &GamepadState) -> u64 {
    let mut p = s.button_flags as u64;
    let axes = [s.left_trigger, s.right_trigger, s.left_stick_x, s.left_stick_y, s.right_stick_x, s.right_stick_y];
    for (i, a) in axes.iter().enumerate() {
        if a.abs() > 0.25 {
            p |= 1 << (32 + i * 2 + usize::from(*a < 0.0));
        }
    }
    p
}

/// Runs until `Stop` (or the window drops the sender).
pub fn run(input: Arc<Mutex<InputState>>, mut sender: InputSender, commands: Receiver<PadCommand>) {
    let mut gilrs = match Gilrs::new() {
        Ok(g) => g,
        Err(e) => {
            log::warn!("controllers unavailable: {e}");
            return;
        }
    };
    // gilrs ids are stable per pad; the browser's index is its slot in
    // navigator.getGamepads(), which is the same idea.
    let mut patterns: HashMap<usize, u64> = HashMap::new();
    let mut effects: HashMap<usize, gilrs::ff::Effect> = HashMap::new();
    for (id, pad) in gilrs.gamepads() {
        log::info!("controller {}: {}", usize::from(id), pad.name());
    }
    loop {
        // Commands.
        loop {
            match commands.try_recv() {
                Ok(PadCommand::Stop) | Err(TryRecvError::Disconnected) => return,
                Ok(PadCommand::Rumble { host_slot, low, high }) => {
                    let local = input.lock().ok().and_then(|i| i.local_pad_for_host_slot(host_slot));
                    if let Some(local) = local {
                        rumble(&mut gilrs, &mut effects, local, low, high);
                    }
                }
                Ok(PadCommand::Sender(new)) => sender = new,
                Err(TryRecvError::Empty) => break,
            }
        }
        // Connection changes.
        while let Some(event) = gilrs.next_event() {
            let local = usize::from(event.id);
            match event.event {
                EventType::Connected => {
                    let name = gilrs.gamepad(event.id).name().to_string();
                    log::info!("controller {local} connected: {name}");
                }
                EventType::Disconnected => {
                    log::info!("controller {local} disconnected");
                    patterns.remove(&local);
                    effects.remove(&local);
                    let packet = input.lock().ok().and_then(|mut i| i.gamepad_disconnected(local));
                    if let Some(p) = packet {
                        sender.send_untracked(p);
                    }
                }
                _ => {}
            }
        }
        // Poll every connected pad, like onGamepadUpdate.
        let pads: Vec<(GamepadId, GamepadState, bool)> =
            gilrs.gamepads().map(|(id, pad)| (id, read_state(&pad), pad.is_ff_supported())).collect();
        for (id, state, ff) in pads {
            let local = usize::from(id);
            let caps = if ff { pad_capability::RUMBLE } else { 0 };
            let packets = match input.lock() {
                Ok(mut i) => i.gamepad_update(local, state, caps),
                Err(_) => return,
            };
            let pattern = touch_pattern(&state);
            let changed = patterns.insert(local, pattern).is_some_and(|old| old != pattern);
            if changed && pattern != 0 {
                sender.touch();
            }
            for p in packets {
                sender.send_untracked(p);
            }
        }
        std::thread::sleep(POLL);
    }
}

fn rumble(gilrs: &mut Gilrs, effects: &mut HashMap<usize, gilrs::ff::Effect>, local: usize, low: f32, high: f32) {
    effects.remove(&local);
    if low <= 0.0 && high <= 0.0 {
        return;
    }
    let Some(id) = gilrs.gamepads().map(|(id, _)| id).find(|id| usize::from(*id) == local) else { return };
    // The host repeats rumble while it lasts and sends 0 to stop; the long
    // play time is only a safety net if the stop never arrives.
    let scheduling = Replay { play_for: Ticks::from_ms(5_000), ..Default::default() };
    let built = EffectBuilder::new()
        .add_effect(BaseEffect {
            kind: BaseEffectType::Strong { magnitude: (low.clamp(0.0, 1.0) * 65535.0) as u16 },
            scheduling,
            ..Default::default()
        })
        .add_effect(BaseEffect {
            kind: BaseEffectType::Weak { magnitude: (high.clamp(0.0, 1.0) * 65535.0) as u16 },
            scheduling,
            ..Default::default()
        })
        .gamepads(&[id])
        .finish(gilrs);
    match built {
        Ok(effect) => {
            if effect.play().is_ok() {
                effects.insert(local, effect);
            }
        }
        Err(e) => log::debug!("rumble on controller {local}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drift_is_not_input() {
        let mut s = GamepadState::default();
        s.left_stick_x = 0.1;
        assert_eq!(touch_pattern(&s), 0);
        s.left_stick_x = -0.6;
        assert_ne!(touch_pattern(&s), 0);
    }
}
