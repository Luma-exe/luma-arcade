//! Input encoding must match the browser byte for byte. The fixtures are
//! recorded by running the browser client's own JS (tools/gen_input_fixtures.mjs).

use luma_stream::input::{self, channel, encode, pad_button, GamepadState, InputState, Packet, Rect};
use luma_stream::keymap::vk_for_code;
use luma_stream::protocol::{encode_general, GeneralClientMessage, GeneralServerMessage};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn f(v: &Value, key: &str) -> f64 {
    v[key].as_f64().unwrap_or_else(|| panic!("missing {key} in {v}"))
}

fn rect(v: &Value) -> Rect {
    Rect { left: f(v, "left"), top: f(v, "top"), width: f(v, "width"), height: f(v, "height") }
}

fn pad_state(v: &Value) -> GamepadState {
    GamepadState {
        button_flags: v["buttonFlags"].as_u64().unwrap() as u32,
        left_trigger: f(v, "leftTrigger"),
        right_trigger: f(v, "rightTrigger"),
        left_stick_x: f(v, "leftStickX"),
        left_stick_y: f(v, "leftStickY"),
        right_stick_x: f(v, "rightStickX"),
        right_stick_y: f(v, "rightStickY"),
    }
}

/// A state like the fixture generator's: streamer 1920x1080 (onStreamStart).
fn input_with_offset(offset: u8) -> InputState {
    let mut i = InputState::new();
    i.set_streamer_size(1920, 1080);
    i.set_controller_slot_offset(offset);
    i
}

fn event_modifiers(e: &Value) -> u8 {
    let flag = |k: &str| e.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let mut m = 0;
    if flag("shiftKey") {
        m |= input::modifiers::SHIFT;
    }
    if flag("ctrlKey") {
        m |= input::modifiers::CTRL;
    }
    if flag("altKey") {
        m |= input::modifiers::ALT;
    }
    if flag("metaKey") {
        m |= input::modifiers::META;
    }
    m
}

/// What our encoders send for one fixture case.
fn run_case(name: &str, a: &Value) -> Vec<Packet> {
    match name {
        "key" => vec![(channel::KEYBOARD, encode::key(a["down"].as_bool().unwrap(), f(a, "key") as u16, f(a, "modifiers") as u8))],
        "text" => vec![(channel::KEYBOARD, encode::text(a["text"].as_str().unwrap()))],
        "key_events" => {
            let mut i = InputState::new();
            let mut out = Vec::new();
            for ev in a["events"].as_array().unwrap() {
                let down = ev[0].as_str().unwrap() == "down";
                let e = &ev[1];
                let Some(vk) = vk_for_code(e["code"].as_str().unwrap()) else { continue };
                out.extend(i.key(down, vk, event_modifiers(e)));
            }
            out
        }
        "mouse_move" => vec![(channel::MOUSE_RELATIVE, encode::mouse_move(f(a, "dx"), f(a, "dy")))],
        "mouse_move_client" => input_with_offset(0).mouse_move(f(a, "dx"), f(a, "dy"), &rect(&a["rect"])).into_iter().collect(),
        "mouse_position" => {
            let ch = if a["reliable"].as_bool().unwrap() { channel::MOUSE_RELIABLE } else { channel::MOUSE_ABSOLUTE };
            vec![(ch, encode::mouse_position(f(a, "x"), f(a, "y"), f(a, "ref_width"), f(a, "ref_height")))]
        }
        "mouse_position_client" => input_with_offset(0).mouse_position(f(a, "x"), f(a, "y"), &rect(&a["rect"])).into_iter().collect(),
        "mouse_button" => vec![(channel::MOUSE_RELIABLE, encode::mouse_button(a["down"].as_bool().unwrap(), f(a, "button") as u8))],
        "wheel_high_res" => vec![(channel::MOUSE_RELATIVE, encode::wheel_high_res(f(a, "dx"), f(a, "dy")))],
        "wheel" => vec![(channel::MOUSE_RELATIVE, encode::wheel(f(a, "dx"), f(a, "dy")))],
        "wheel_accumulated" => {
            let mut i = InputState::new();
            a["deltas"].as_array().unwrap().iter().filter_map(|d| i.wheel(d[0].as_f64().unwrap(), d[1].as_f64().unwrap())).collect()
        }
        "touch" => {
            let t = &a["touch"];
            let r = rect(&a["rect"]);
            let x = (f(t, "clientX") - r.left) / r.width;
            let y = (f(t, "clientY") - r.top) / r.height;
            let bytes = encode::touch(
                f(a, "type") as u8,
                f(t, "identifier"),
                x,
                y,
                f(t, "force"),
                f(t, "radiusX"),
                f(t, "radiusY"),
                f(t, "rotationAngle"),
            );
            vec![(channel::TOUCH, bytes)]
        }
        "controller_add" => {
            let i = input_with_offset(f(a, "offset") as u8);
            let slot = i.host_slot(f(a, "id") as usize);
            vec![(channel::CONTROLLERS, encode::controller_add(slot, f(a, "buttons") as u32, f(a, "capabilities") as u16))]
        }
        "controller_remove" => {
            let i = input_with_offset(f(a, "offset") as u8);
            vec![(channel::CONTROLLERS, encode::controller_remove(i.host_slot(f(a, "id") as usize)))]
        }
        "controller_state" => {
            let i = input_with_offset(f(a, "offset") as u8);
            let slot = i.host_slot(f(a, "id") as usize);
            vec![(channel::controller(slot), encode::controller_state(&pad_state(&a["state"])))]
        }
        other => panic!("no runner for fixture case {other}"),
    }
}

#[test]
fn every_input_case_matches_the_browser() {
    let fx = fixture("input_js.json");
    let cases = fx["cases"].as_array().unwrap();
    assert!(cases.len() >= 40, "fixture looks truncated");
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let ours: Vec<(u8, String)> = run_case(name, &case["args"]).into_iter().map(|(c, b)| (c, hex(&b))).collect();
        let theirs: Vec<(u8, String)> = case["sent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["channel"].as_u64().unwrap() as u8, s["hex"].as_str().unwrap().to_string()))
            .collect();
        for s in case["sent"].as_array().unwrap() {
            let label = s["label"].as_str().unwrap();
            assert_eq!(channel::from_label(label), Some(s["channel"].as_u64().unwrap() as u8), "label {label}");
        }
        if ours != theirs {
            failures.push(format!("{name} {}:\n  ours   {ours:?}\n  theirs {theirs:?}", case["args"]));
        }
    }
    assert!(failures.is_empty(), "{} case(s) differ:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn supported_buttons_match() {
    let fx = fixture("input_js.json");
    assert_eq!(fx["supported_buttons"].as_u64().unwrap() as u32, pad_button::SUPPORTED);
}

#[test]
fn general_channel_frames_match() {
    let fx = fixture("input_js.json");
    for g in fx["general"].as_array().unwrap() {
        let want = g["hex"].as_str().unwrap();
        match &g["message"] {
            Value::String(s) if s == "Stop" => assert_eq!(hex(&encode_general(&GeneralClientMessage::Stop)), want),
            other => {
                // A server message: check we parse what the server would send.
                let bytes: Vec<u8> = (0..want.len()).step_by(2).map(|i| u8::from_str_radix(&want[i..i + 2], 16).unwrap()).collect();
                let json = luma_stream::protocol::decode_json_frame(&bytes).expect("frame");
                let parsed: GeneralServerMessage = serde_json::from_str(json).expect("parse");
                let back: GeneralServerMessage = serde_json::from_value(other.clone()).unwrap();
                assert_eq!(format!("{parsed:?}"), format!("{back:?}"));
            }
        }
    }
}

#[test]
fn keymap_matches_the_browser() {
    let fx = fixture("keymap_js.json");
    let map = fx["keymap"].as_object().unwrap();
    assert!(map.len() > 100);
    for (code, vk) in map {
        assert_eq!(vk_for_code(code), vk.as_u64().map(|v| v as u16), "code {code}");
    }
    for m in fx["modifiers"].as_array().unwrap() {
        assert_eq!(event_modifiers(&m["event"]), m["modifiers"].as_u64().unwrap() as u8);
    }
}

#[test]
fn winit_key_names_reach_the_keymap() {
    // The window maps winit KeyCode names; these are the ones whose names
    // differ from the DOM's or matter most.
    for (code, vk) in [("SuperLeft", 0x5B), ("SuperRight", 0x5C), ("KeyA", 0x41), ("Enter", 0x0D), ("ShiftLeft", 0xA0)] {
        assert_eq!(vk_for_code(code), Some(vk), "{code}");
    }
}

#[test]
fn gamepad_joins_on_input_and_sends_changes() {
    let mut i = InputState::new();
    let idle = GamepadState::default();
    assert!(i.gamepad_update(3, idle, 0).is_empty(), "an idle pad doesn't join");
    let pressed = GamepadState { button_flags: pad_button::A, ..idle };
    let out = i.gamepad_update(3, pressed, input::pad_capability::RUMBLE);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0], (channel::CONTROLLERS, encode::controller_add(0, pad_button::SUPPORTED, 2)));
    assert_eq!(out[1].0, channel::controller(0));
    assert!(i.gamepad_update(3, pressed, 2).is_empty(), "no change, nothing sent");
    let nudged = GamepadState { left_stick_x: 0.004, ..pressed };
    assert!(i.gamepad_update(3, nudged, 2).is_empty(), "below 1/100 isn't a change");
    assert_eq!(i.gamepad_update(3, idle, 2).len(), 1);
    assert_eq!(i.local_pad_for_host_slot(0), Some(3));
    assert_eq!(i.gamepad_disconnected(3), Some((channel::CONTROLLERS, encode::controller_remove(0))));
}

#[test]
fn feedback_and_rtt() {
    let rumble = [0u8, 2, 0xff, 0xff, 0x00, 0x00];
    match input::parse_controllers_feedback(&rumble) {
        Some(input::InputFeedback::Rumble { host_slot, low, high }) => {
            assert_eq!(host_slot, 2);
            assert_eq!(low, 1.0);
            assert_eq!(high, 0.0);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(input::rtt_reply(&[0, 1, 2, 3]), Some(vec![0, 1, 2, 3]));
    assert_eq!(input::rtt_reply(&[1, 1, 2, 3]), None);
}
