// Runs the browser client's own input encoders (static/stream/input.js and
// friends) under node and writes what they put on the wire to
// crates/luma-stream/tests/fixtures/, so the Rust encoders can be checked
// byte for byte without a browser or a server.
//
//   node tools/gen_input_fixtures.mjs [path/to/mlws-xp/package/static]
//
// The JS files are copied to a temp folder with a stub for the one module
// that needs a DOM (component/notification.js); nothing is changed in place.

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.resolve(here, "..");
const staticDir = path.resolve(process.argv[2] ?? path.join(repo, "..", "mlws-xp", "package", "static"));
const outDir = path.join(repo, "crates", "luma-stream", "tests", "fixtures");

const work = fs.mkdtempSync(path.join(os.tmpdir(), "luma-input-"));
for (const file of ["api_bindings.js", "stream/buffer.js", "stream/input.js", "stream/gamepad.js", "stream/keyboard.js", "stream/mouse.js"]) {
    fs.mkdirSync(path.dirname(path.join(work, file)), { recursive: true });
    fs.copyFileSync(path.join(staticDir, file), path.join(work, file));
}
fs.mkdirSync(path.join(work, "component"), { recursive: true });
fs.writeFileSync(path.join(work, "component", "notification.js"), "export function showNotification() {}\n");
fs.writeFileSync(path.join(work, "package.json"), JSON.stringify({ type: "module" }));

// The encoders only ask the browser for gamepads; there are none here.
navigator.getGamepads = () => [];

const imp = (file) => import(pathToFileURL(path.join(work, file)).href);
const bindings = await imp("api_bindings.js");
const { ByteBuffer } = await imp("stream/buffer.js");
const { StreamInput } = await imp("stream/input.js");
const { convertToKey, convertToModifiers } = await imp("stream/keyboard.js");
const { SUPPORTED_BUTTONS } = await imp("stream/gamepad.js");

const { TransportChannelId } = bindings;
const channelName = Object.fromEntries(Object.entries(TransportChannelId).map(([k, v]) => [v, k]));

// A transport whose data channels record what is sent on them.
let sent = [];
const transport = {
    getChannel(id) {
        return {
            type: "data",
            send(buffer) {
                sent.push({ channel: id, label: channelName[id], hex: Buffer.from(new Uint8Array(buffer)).toString("hex") });
            },
            addReceiveListener() {},
            removeReceiveListener() {},
        };
    },
};

function newInput() {
    const input = new StreamInput();
    input.setTransport(transport);
    input.onStreamStart({ touch: true }, [1920, 1080]);
    return input;
}

const cases = [];
function record(name, args, fn) {
    sent = [];
    fn();
    cases.push({ name, args, sent });
}

const input = newInput();
const rect = { left: 10, top: 20, width: 1280, height: 720 };

// -- keyboard
for (const [down, key, mods] of [[true, 65, 0], [false, 65, 0], [true, 160, 1], [true, 91, 8], [true, 0xfe, 15], [false, 300, 2]]) {
    record("key", { down, key, modifiers: mods }, () => input.sendKey(down, key, mods));
}
for (const text of ["hi", "héllo", "a".repeat(300), "日本"]) {
    record("text", { text }, () => input.sendText(text));
}
// Full keyboard path: repeats dropped, Windows key blocked, META cleared.
{
    const kb = newInput();
    const events = [
        ["down", { code: "ShiftLeft", key: "Shift", shiftKey: true }],
        ["down", { code: "KeyA", key: "A", shiftKey: true }],
        ["down", { code: "KeyA", key: "A", shiftKey: true }],
        ["up", { code: "KeyA", key: "A", shiftKey: true }],
        ["up", { code: "ShiftLeft", key: "Shift", shiftKey: false }],
        ["down", { code: "MetaLeft", key: "Meta", metaKey: true }],
        ["down", { code: "KeyC", key: "c", ctrlKey: true, altKey: true, metaKey: true }],
        ["up", { code: "KeyX", key: "x" }],
        ["down", { code: "Unidentified", key: "Unidentified" }],
    ];
    sent = [];
    for (const [dir, ev] of events) {
        if (dir == "down") kb.onKeyDown(ev); else kb.onKeyUp(ev);
    }
    cases.push({ name: "key_events", args: { events }, sent });
}

// -- mouse
for (const [dx, dy] of [[3, -4], [3.7, -2.9], [40000, -40000], [-0.5, 0.5], [32767, -32768]]) {
    record("mouse_move", { dx, dy }, () => input.sendMouseMove(dx, dy));
}
for (const [mx, my] of [[1, 1], [5, -3], [0.5, 0.25]]) {
    record("mouse_move_client", { dx: mx, dy: my, rect }, () => input.sendMouseMoveClientCoordinates(mx, my, rect));
}
for (const [x, y, w, h, reliable] of [[100, 200, 4096, 4096, false], [100.9, 4095.5, 4096, 4096, true], [1920, 1080, 1920, 1080, false]]) {
    record("mouse_position", { x, y, ref_width: w, ref_height: h, reliable }, () => input.sendMousePosition(x, y, w, h, reliable));
}
for (const [cx, cy] of [[10, 20], [650, 380], [1290, 740], [333.3, 444.4], [5, 5]]) {
    record("mouse_position_client", { x: cx, y: cy, rect }, () => input.sendMousePositionClientCoordinates(cx, cy, rect, false));
}
for (const [down, button] of [[true, 1], [false, 1], [true, 3], [false, 5]]) {
    record("mouse_button", { down, button }, () => input.sendMouseButton(down, button));
}
for (const [dx, dy] of [[120, -240], [0, 1], [-33000, 33000]]) {
    record("wheel_high_res", { dx, dy }, () => input.sendMouseWheelHighRes(dx, dy));
}
for (const [dx, dy] of [[1, -1], [200, -200], [127, -128]]) {
    record("wheel", { dx, dy }, () => input.sendMouseWheel(dx, dy));
}
{
    const wheel = newInput();
    const deltas = [[0.4, -0.4], [0.7, 1.5], [0, 120], [-0.3, -0.3], [-2.9, 0]];
    sent = [];
    for (const [x, y] of deltas) wheel.onMouseWheel({ deltaX: x, deltaY: y });
    cases.push({ name: "wheel_accumulated", args: { deltas }, sent });
}

// -- touch
for (const [type, touch] of [
    [0, { identifier: 7, clientX: 650, clientY: 380, force: 0.5, radiusX: 1.5, radiusY: 2.5, rotationAngle: 30.7 }],
    [1, { identifier: 4294967295, clientX: 10, clientY: 740, force: 1, radiusX: 0, radiusY: 0, rotationAngle: 0 }],
]) {
    record("touch", { type, touch, rect }, () => input.sendTouch(type, touch, rect));
}

// -- controllers
record("controller_add", { id: 0, offset: 0, buttons: SUPPORTED_BUTTONS, capabilities: 2 }, () => input.sendControllerAdd(0, SUPPORTED_BUTTONS, 2));
record("controller_add", { id: 3, offset: 0, buttons: SUPPORTED_BUTTONS, capabilities: 6 }, () => input.sendControllerAdd(3, SUPPORTED_BUTTONS, 6));
record("controller_remove", { id: 2, offset: 0 }, () => input.sendControllerRemove(2));
{
    const guest = newInput();
    guest.setControllerSlotOffset(8);
    record("controller_add", { id: 0, offset: 8, buttons: SUPPORTED_BUTTONS, capabilities: 0 }, () => guest.sendControllerAdd(0, SUPPORTED_BUTTONS, 0));
    record("controller_add", { id: 9, offset: 8, buttons: 0x1000, capabilities: 0 }, () => guest.sendControllerAdd(9, 0x1000, 0));
    record("controller_remove", { id: 9, offset: 8 }, () => guest.sendControllerRemove(9));
    const state = { buttonFlags: 0x1001, leftTrigger: 0.5, rightTrigger: 1, leftStickX: 0.25, leftStickY: -1, rightStickX: -0.75, rightStickY: 0.1 };
    record("controller_state", { id: 1, offset: 8, state }, () => guest.sendController(1, state));
}
for (const state of [
    { buttonFlags: 0, leftTrigger: 0, rightTrigger: 0, leftStickX: 0, leftStickY: 0, rightStickX: 0, rightStickY: 0 },
    { buttonFlags: 0x1001, leftTrigger: 0.5, rightTrigger: 1, leftStickX: 0.25, leftStickY: -1, rightStickX: -0.75, rightStickY: 0.1 },
    { buttonFlags: 0xf7ff, leftTrigger: 1.5, rightTrigger: -0.2, leftStickX: 2, leftStickY: -2, rightStickX: -1.0000001, rightStickY: 0.33333 },
    { buttonFlags: 0x200000, leftTrigger: 0.999, rightTrigger: 0.001, leftStickX: -0.00001, leftStickY: 0.00001, rightStickX: 1, rightStickY: -1 },
]) {
    record("controller_state", { id: 0, offset: 0, state }, () => input.sendController(0, state));
}

// -- GENERAL channel framing (stream/index.js sendGeneralMessage)
const general = [];
for (const message of ["Stop", { HdrModeUpdate: { enabled: true } }]) {
    const text = JSON.stringify(message);
    const buffer = new ByteBuffer(1000);
    buffer.putU16(text.length);
    buffer.putUtf8Raw(text);
    buffer.flip();
    general.push({ message, hex: Buffer.from(buffer.getRemainingBuffer()).toString("hex") });
}

// -- keyboard map: every KeyboardEvent.code the browser maps
const keyboardSource = fs.readFileSync(path.join(staticDir, "stream/keyboard.js"), "utf8");
const mapBody = keyboardSource.slice(keyboardSource.indexOf("const VK_MAPPINGS"), keyboardSource.indexOf("export function convertToKey"));
const codes = [...new Set([...mapBody.matchAll(/^\s+([A-Za-z0-9]+):/gm)].map(m => m[1]))];
const keymap = {};
for (const code of codes) {
    keymap[code] = convertToKey({ code, key: "" });
}
const modifiers = [];
for (const ev of [{}, { shiftKey: true }, { ctrlKey: true }, { altKey: true }, { metaKey: true }, { shiftKey: true, ctrlKey: true, altKey: true, metaKey: true }]) {
    modifiers.push({ event: ev, modifiers: convertToModifiers(ev) });
}

fs.mkdirSync(outDir, { recursive: true });
const header = "Generated by tools/gen_input_fixtures.mjs from the browser client's JS. Do not edit.";
fs.writeFileSync(path.join(outDir, "input_js.json"), JSON.stringify({ _comment: header, supported_buttons: SUPPORTED_BUTTONS, cases, general }, null, 1) + "\n");
fs.writeFileSync(path.join(outDir, "keymap_js.json"), JSON.stringify({ _comment: header, keymap, modifiers }, null, 1) + "\n");
fs.rmSync(work, { recursive: true, force: true });
console.log(`wrote ${cases.length} input cases, ${general.length} general messages, ${codes.length} key codes to ${outDir}`);
