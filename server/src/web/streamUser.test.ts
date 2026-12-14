import { after, before, beforeEach, describe, it } from "node:test";
import assert from "node:assert/strict";
import { initDb } from "../db/index.js";
import { clearStreamUserCache, streamUserFromCookie } from "./streamUser.js";

const realFetch = globalThis.fetch;
let calls = 0;
let mode: "ok" | "down" | "unauthorized" = "ok";

before(() => {
  initDb(":memory:");
  globalThis.fetch = (async () => {
    calls++;
    await new Promise((r) => setTimeout(r, 20));
    if (mode === "down") throw new Error("connection refused");
    if (mode === "unauthorized") return new Response("", { status: 401 });
    return new Response(JSON.stringify({ id: 3, name: "ann", role: "User", role_id: 2 }), { status: 200 });
  }) as typeof fetch;
});
after(() => {
  globalThis.fetch = realFetch;
});
beforeEach(() => {
  clearStreamUserCache();
  calls = 0;
  mode = "ok";
});

describe("streamUserFromCookie", () => {
  it("asks once when many requests arrive on a cold cache", async () => {
    const all = await Promise.all(Array.from({ length: 8 }, () => streamUserFromCookie("mlSession=abc")));
    assert.equal(calls, 1);
    for (const u of all) assert.equal(u?.name, "ann");
    await streamUserFromCookie("mlSession=abc");
    assert.equal(calls, 1);
  });

  it("doesn't retry a failed lookup straight away", async () => {
    mode = "down";
    assert.equal(await streamUserFromCookie("mlSession=down"), null);
    assert.equal(await streamUserFromCookie("mlSession=down"), null);
    assert.equal(calls, 1);
  });

  it("remembers a 401 as signed out like before", async () => {
    mode = "unauthorized";
    assert.equal(await streamUserFromCookie("mlSession=out"), null);
    assert.equal(await streamUserFromCookie("mlSession=out"), null);
    assert.equal(calls, 1);
  });
});
