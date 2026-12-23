import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { checksFor, consoleTilesCheck, screenSizeCheck } from "./routes/health.js";

describe("game screen size check", () => {
  it("is fine with no stream, or when the screen matches it", () => {
    assert.equal(screenSizeCheck(null, "3840x2160", null).status, "ok");
    assert.equal(screenSizeCheck("1920x1080", "1920x1080", null).status, "ok");
  });

  it("names the game that switched the screen to another size", () => {
    const c = screenSizeCheck("1920x1080", "3840x2160", "FIFA23");
    assert.equal(c.status, "warn");
    assert.match(c.detail, /^FIFA23 switched the PC's screen to 3840x2160 under a 1920x1080 stream/);
  });
});

describe("Xbox and PlayStation check", () => {
  const apps = "-File C:\\x\\console-play.ps1 -Console xbox -Port 1 -File C:\\x\\console-play.ps1 -Console playstation -Port 1";
  const good = { apps, script: true, edge: true, chiaki: true, log: "" };

  it("is fine without the tiles, and with everything there", () => {
    assert.match(consoleTilesCheck({ ...good, apps: "" }).detail, /^Off/);
    assert.equal(consoleTilesCheck(good).status, "ok");
  });

  it("names what's missing", () => {
    const c = consoleTilesCheck({ ...good, chiaki: false });
    assert.equal(c.status, "error");
    assert.match(c.detail, /chiaki-ng/);
  });

  it("only minds problems from the last time one was opened", () => {
    const bad = "2026-12-24T10:00:00 [xbox] opening for user-1\n2026-12-24T10:00:01 [xbox] couldn't start it";
    assert.equal(consoleTilesCheck({ ...good, log: bad }).status, "warn");
    assert.equal(consoleTilesCheck({ ...good, log: `${bad}\n2026-12-24T11:00:00 [xbox] opening for user-1\n2026-12-24T11:00:09 [xbox] ended` }).status, "ok");
  });
});

describe("Host health for players who aren't admins", () => {
  const checks = [
    { id: "sunshine", label: "Sunshine", status: "error" as const, detail: "Not answering on 192.168.0.12 for Slurpy", action: { id: "restart-sunshine", label: "Restart Sunshine" } },
  ];

  it("shows admins everything", () => {
    assert.deepEqual(checksFor(checks, true, ["Slurpy"]), checks);
  });

  it("takes out names and addresses, and keeps the fix to show it greyed out", () => {
    const [c] = checksFor(checks, false, ["Slurpy"]);
    assert.equal(c.detail, "Not answering on <ip> for <name>");
    assert.equal(c.action?.id, "restart-sunshine");
  });
});
