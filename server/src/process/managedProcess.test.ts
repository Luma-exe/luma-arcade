import { afterEach, describe, it, mock } from "node:test";
import assert from "node:assert/strict";
// (Loaded first: managedProcess and diagnostics import each other through moonlightWebStream.)
import "../web/diagnostics.js";
import { ManagedProcess } from "./managedProcess.js";

describe("ManagedProcess backoff", () => {
  afterEach(() => mock.timers.reset());

  it("resets the crash count after the process has stayed up for 60 s, not before", () => {
    mock.timers.enable({ apis: ["setTimeout"] });
    const p = new ManagedProcess(process.execPath, "test");
    (p as unknown as { crashCount: number }).crashCount = 3;
    p.start(["-e", "setTimeout(() => {}, 100000)"]);
    try {
      mock.timers.tick(59_000);
      assert.equal((p as unknown as { crashCount: number }).crashCount, 3);
      mock.timers.tick(1_000);
      assert.equal((p as unknown as { crashCount: number }).crashCount, 0);
    } finally {
      p.stop();
    }
  });
});
