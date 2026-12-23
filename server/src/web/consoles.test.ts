import { beforeEach, describe, it } from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { forgetConsole, openConsole, savedConsoles } from "./consoles.js";
import { prepareSaves, type ReadyDeps } from "./savesReady.js";
import { detect } from "./routes/input.js";
import { resetSessions } from "./sessions.js";

let dir: string;
const state = (value: object) => writeFileSync(path.join(dir, "state.json"), "\uFEFF" + JSON.stringify(value));
const signedIn = (id: number, what: string) => mkdirSync(path.join(dir, `user-${id}`, what), { recursive: true });

beforeEach(() => {
  dir = mkdtempSync(path.join(tmpdir(), "luma-consoles-"));
  resetSessions();
});

describe("whose Xbox or PlayStation is open", () => {
  it("reads the launcher's state while the launcher runs", () => {
    assert.equal(openConsole(dir), null);
    state({ console: "xbox", user: "7", pid: 123 });
    assert.deepEqual(openConsole(dir, () => true), { console: "xbox", userId: 7 });
    // The PC restarted, or the launcher died: nobody's.
    assert.equal(openConsole(dir, () => false), null);
    state({ console: "xbox", user: "7", pid: process.pid });
    assert.deepEqual(openConsole(dir), { console: "xbox", userId: 7 });
    state({ console: "fridge", user: "7", pid: process.pid });
    assert.equal(openConsole(dir), null);
  });
});

describe("linked accounts", () => {
  it("a new account has none, and someone else's never shows", () => {
    signedIn(1, "xbox");
    assert.deepEqual(savedConsoles(1, dir).map((c) => c.saved), [true, false]);
    assert.deepEqual(savedConsoles(2, dir).map((c) => c.saved), [false, false]);
  });

  it("removes only that person's, only that console", () => {
    signedIn(1, "xbox");
    signedIn(1, "playstation.reg");
    signedIn(2, "xbox");
    assert.deepEqual(forgetConsole(1, "xbox", dir), { ok: true });
    assert.equal(existsSync(path.join(dir, "user-1", "xbox")), false);
    assert.equal(existsSync(path.join(dir, "user-1", "playstation.reg")), true);
    assert.equal(existsSync(path.join(dir, "user-2", "xbox")), true);
    assert.deepEqual(forgetConsole(1, undefined, dir), { ok: true });
    assert.equal(existsSync(path.join(dir, "user-1")), false);
  });

  it("not while it's open", () => {
    signedIn(1, "xbox");
    state({ console: "xbox", user: "1", pid: process.pid });
    assert.ok("error" in forgetConsole(1, "xbox", dir));
    assert.equal(existsSync(path.join(dir, "user-1", "xbox")), true);
  });
});

describe("someone else's open account is closed before you connect", () => {
  const deps = (openFor: number | null) => {
    let busy = true;
    const d: ReadyDeps & { closed: number } = {
      closed: 0,
      running: async () => ({ busy, appId: 9 }),
      loadedFor: () => null,
      consoleOpenFor: () => openFor,
      appName: async () => "Xbox",
      close: async () => {
        d.closed++;
        busy = false;
        return true;
      },
      sleep: async () => {},
    };
    return d;
  };
  const bob = { id: 2, name: "Bob", roleId: 2, admin: false };

  it("another player's", async () => {
    const d = deps(1);
    assert.deepEqual(await prepareSaves(bob, d), { restarted: true });
    assert.equal(d.closed, 1);
  });

  it("not your own", async () => {
    const d = deps(2);
    assert.deepEqual(await prepareSaves(bob, d), { restarted: false });
    assert.equal(d.closed, 0);
  });
});

describe("touch controls follow the console", () => {
  const row = (Name: string, CommandLine: string, Created = 2) => ({ Name, ExecutablePath: null, CommandLine, Created });
  it("Xbox and PlayStation, but not any other Edge", () => {
    const esde = row("ES-DE.exe", "ES-DE.exe", 1);
    const xbox = row("msedge.exe", '"msedge.exe" --user-data-dir="C:\\ProgramData\\LumaArcade\\consoles\\user-3\\xbox" --kiosk');
    assert.equal(detect([esde, xbox]).system, "xbox");
    assert.equal(detect([esde, row("chiaki.exe", "chiaki.exe")]).system, "ps5");
    assert.equal(detect([esde, row("msedge.exe", '"msedge.exe" https://example.com')]).system, "menu");
  });
});
