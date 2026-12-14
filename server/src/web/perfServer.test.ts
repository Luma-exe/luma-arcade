import { after, before, describe, it } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, utimesSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { brotliDecompressSync, gunzipSync } from "node:zlib";
import Fastify, { type FastifyInstance } from "fastify";
import { getDb, initDb } from "../db/index.js";
import { clearSettingsCache, getSetting, setSetting } from "../config/settings.js";
import { chooseEncoding, withVaryEncoding } from "./encoding.js";
import { etagMatches } from "./fileEtag.js";
import { pageOf, sendPage } from "./htmlEtag.js";
import { appImageCacheable } from "./routes/moonlight.js";
import { registerRequestHooks } from "./server.js";
import { registerWelcomeRoutes } from "./routes/welcome.js";
import { invalidateGuestIds, guestUserIds, linkForUser } from "./guestLinks.js";
import { usage } from "./playLog.js";

describe("cover art caching on the /stream proxy", () => {
  const image = "/stream/api/app/image";
  it("is cached for an hour unless a refresh is forced", () => {
    assert.equal(appImageCacheable("GET", image, `${image}?host_id=1&app_id=2`, 200), true);
    assert.equal(appImageCacheable("GET", image, `${image}?host_id=1&app_id=2&force_refresh=false`, 200), true);
    assert.equal(appImageCacheable("GET", image, `${image}?host_id=1&force_refresh=true`, 200), false);
    assert.equal(appImageCacheable("GET", image, `${image}?force_refresh=TRUE&host_id=1`, 200), false);
  });
  it("is only for a successful GET of that one path", () => {
    assert.equal(appImageCacheable("GET", image, image, 404), false);
    assert.equal(appImageCacheable("GET", image, image, 304), false);
    assert.equal(appImageCacheable("POST", image, image, 200), false);
    assert.equal(appImageCacheable("GET", "/stream/api/apps", "/stream/api/apps", 200), false);
    assert.equal(appImageCacheable("GET", null, image, 200), false);
  });
});

describe("encoding negotiation", () => {
  it("prefers brotli, then gzip, and respects q=0", () => {
    assert.equal(chooseEncoding("gzip, deflate, br"), "br");
    assert.equal(chooseEncoding("gzip"), "gzip");
    assert.equal(chooseEncoding("gzip, br;q=0"), "gzip");
    assert.equal(chooseEncoding("identity"), null);
    assert.equal(chooseEncoding(undefined), null);
    assert.equal(chooseEncoding("*"), "br");
    assert.equal(chooseEncoding("deflate"), null);
  });
  it("adds Accept-Encoding to Vary once", () => {
    assert.equal(withVaryEncoding(undefined), "Accept-Encoding");
    assert.equal(withVaryEncoding("Origin"), "Origin, Accept-Encoding");
    assert.equal(withVaryEncoding("origin, accept-encoding"), "origin, accept-encoding");
  });
  it("matches ETags weakly", () => {
    assert.equal(etagMatches('W/"a"', '"a"'), true);
    assert.equal(etagMatches('"a"', 'W/"a"'), true);
    assert.equal(etagMatches("*", 'W/"a"'), true);
    assert.equal(etagMatches('"b"', 'W/"a"'), false);
    assert.equal(etagMatches(undefined, '"a"'), false);
  });
});

let app: FastifyInstance;
let dataDir: string;
const BIG_HTML = "<!doctype html><html><body>" + "<p>Luma Arcade streams a real gaming PC to your browser.</p>".repeat(100) + "</body></html>";
const bigRows = Array.from({ length: 200 }, (_, i) => ({ id: i, name: `row ${i}`, note: "x".repeat(20) }));
const prevDataDir = process.env.LUMA_DATA_DIR;

before(async () => {
  initDb(":memory:");
  dataDir = mkdtempSync(path.join(os.tmpdir(), "luma-perf-"));
  process.env.LUMA_DATA_DIR = dataDir;
  mkdirSync(path.join(dataDir, "landing-media", "covers"), { recursive: true });
  writeFileSync(path.join(dataDir, "landing-media", "covers", "a.png"), "png-bytes");
  app = Fastify();
  registerRequestHooks(app);
  const page = pageOf(BIG_HTML);
  const small = pageOf("<p>tiny</p>");
  app.get("/page", async (request, reply) => sendPage(request, reply, page, "no-cache"));
  app.get("/small", async (request, reply) => sendPage(request, reply, small, "no-cache"));
  app.get("/api/big", async () => bigRows);
  app.get("/api/small", async () => ({ ok: true }));
  app.get("/api/speedtest", async () => bigRows);
  app.get("/api/text", async (_request, reply) => reply.type("text/plain").send("y".repeat(5000)));
  app.get("/api/error", async (_request, reply) => reply.code(400).send(bigRows));
  app.get("/api/already", async (_request, reply) => reply.header("content-encoding", "identity").send(bigRows));
  await registerWelcomeRoutes(app);
});
after(async () => {
  if (prevDataDir === undefined) delete process.env.LUMA_DATA_DIR;
  else process.env.LUMA_DATA_DIR = prevDataDir;
  await app.close();
});

describe("pages are compressed once and still 304", () => {
  const get = (encoding: string | undefined, extra: Record<string, string> = {}) =>
    app.inject({ method: "GET", url: "/page", headers: { ...(encoding ? { "accept-encoding": encoding } : {}), ...extra } });

  it("sends brotli, gzip or plain, each with its own ETag", async () => {
    const br = await get("gzip, br");
    assert.equal(br.statusCode, 200);
    assert.equal(br.headers["content-encoding"], "br");
    assert.equal(br.headers.vary, "Accept-Encoding");
    assert.equal(brotliDecompressSync(br.rawPayload).toString(), BIG_HTML);
    assert.ok(br.rawPayload.length < BIG_HTML.length / 4);

    const gz = await get("gzip");
    assert.equal(gz.headers["content-encoding"], "gzip");
    assert.equal(gunzipSync(gz.rawPayload).toString(), BIG_HTML);

    const plain = await get(undefined);
    assert.equal(plain.headers["content-encoding"], undefined);
    assert.equal(plain.body, BIG_HTML);
    assert.equal(plain.headers.vary, "Accept-Encoding");

    const tags = new Set([br.headers.etag, gz.headers.etag, plain.headers.etag]);
    assert.equal(tags.size, 3);
  });

  it("answers 304 for the ETag of the encoding it would send", async () => {
    for (const encoding of ["br", "gzip", undefined]) {
      const first = await get(encoding);
      const again = await get(encoding, { "if-none-match": String(first.headers.etag) });
      assert.equal(again.statusCode, 304, String(encoding));
      assert.equal(again.body, "");
      assert.equal(again.headers.etag, first.headers.etag);
    }
    // another encoding's ETag is not a match
    const br = await get("br");
    const wrong = await get("gzip", { "if-none-match": String(br.headers.etag) });
    assert.equal(wrong.statusCode, 200);
  });

  it("leaves tiny pages alone", async () => {
    const res = await app.inject({ method: "GET", url: "/small", headers: { "accept-encoding": "br" } });
    assert.equal(res.headers["content-encoding"], undefined);
    assert.equal(res.body, "<p>tiny</p>");
  });
});

describe("big JSON answers", () => {
  const json = (url: string, encoding?: string) => app.inject({ method: "GET", url, headers: encoding ? { "accept-encoding": encoding } : {} });

  it("are compressed with a matching content-length", async () => {
    const res = await json("/api/big", "br, gzip");
    assert.equal(res.headers["content-encoding"], "br");
    assert.equal(Number(res.headers["content-length"]), res.rawPayload.length);
    assert.match(String(res.headers["content-type"]), /application\/json/);
    assert.deepEqual(JSON.parse(brotliDecompressSync(res.rawPayload).toString()), bigRows);
    const gz = await json("/api/big", "gzip");
    assert.equal(gz.headers["content-encoding"], "gzip");
    assert.equal(Number(gz.headers["content-length"]), gz.rawPayload.length);
    assert.deepEqual(JSON.parse(gunzipSync(gz.rawPayload).toString()), bigRows);
  });
  it("stay plain without Accept-Encoding", async () => {
    const res = await json("/api/big");
    assert.equal(res.headers["content-encoding"], undefined);
    assert.deepEqual(res.json(), bigRows);
    assert.equal(res.headers.vary, "Accept-Encoding");
  });
  it("skips small answers, other types, errors, the speed test and already-encoded replies", async () => {
    for (const url of ["/api/small", "/api/text", "/api/error", "/api/speedtest", "/api/already"]) {
      const res = await json(url, "br, gzip");
      assert.notEqual(res.headers["content-encoding"], "br", url);
      assert.notEqual(res.headers["content-encoding"], "gzip", url);
    }
  });
});

describe("files from disk have ETags", () => {
  it("answers 304 when the browser has the cover, and a new ETag when it changes", async () => {
    const url = "/landing-media/covers/a.png";
    const first = await app.inject({ method: "GET", url });
    assert.equal(first.statusCode, 200);
    assert.equal(first.body, "png-bytes");
    assert.match(String(first.headers.etag), /^W\/"[0-9a-f]+-[0-9a-f]+"$/);
    const hit = await app.inject({ method: "GET", url, headers: { "if-none-match": String(first.headers.etag) } });
    assert.equal(hit.statusCode, 304);
    const file = path.join(dataDir, "landing-media", "covers", "a.png");
    utimesSync(file, new Date(), new Date(Date.now() + 60_000));
    const changed = await app.inject({ method: "GET", url, headers: { "if-none-match": String(first.headers.etag) } });
    assert.equal(changed.statusCode, 200);
    assert.notEqual(changed.headers.etag, first.headers.etag);
    assert.equal((await app.inject({ method: "GET", url: "/landing-media/covers/nope.png" })).statusCode, 404);
  });
  it("docs pictures answer 304 too", async () => {
    const first = await app.inject({ method: "GET", url: "/docs/img/setup-01-welcome.png" });
    assert.equal(first.statusCode, 200);
    const hit = await app.inject({ method: "GET", url: "/docs/img/setup-01-welcome.png", headers: { "if-none-match": String(first.headers.etag) } });
    assert.equal(hit.statusCode, 304);
  });
});

describe("usage()", () => {
  it("counts finished and still-open sessions in the week", () => {
    const db = getDb();
    const now = new Date(2026, 8, 30, 12, 0, 0).getTime();
    const hour = 3_600_000;
    const insert = db.prepare("INSERT INTO play_sessions (user_id, user_name, app, started_at, last_seen_at, ended_at) VALUES (?, 'x', 'a', ?, ?, ?)");
    insert.run(77, now - hour, now, now - hour / 2); // today, half an hour
    insert.run(77, now - 20 * 24 * hour, now, now - 20 * 24 * hour + hour); // long ago: out
    insert.run(77, now - hour / 4, now, null); // open, 15 minutes
    insert.run(78, now - hour, now, null); // someone else
    const u = usage(77, now);
    assert.equal(u.todayMs, hour / 2 + hour / 4);
    assert.equal(u.weekMs, hour / 2 + hour / 4);
    assert.equal(usage(79, now).todayMs, 0);
  });
});

describe("migration 019", () => {
  it("creates the indexes and the planner uses the session one", () => {
    const names = (getDb().prepare("SELECT name FROM sqlite_master WHERE type = 'index'").all() as { name: string }[]).map((r) => r.name);
    for (const n of ["game_plays_open", "play_sessions_user_ended", "guest_links_user_live"]) assert.ok(names.includes(n), n);
    const plan = getDb()
      .prepare("EXPLAIN QUERY PLAN SELECT started_at, ended_at FROM play_sessions WHERE user_id = ? AND (ended_at > ? OR ended_at IS NULL)")
      .all(1, 0) as { detail: string }[];
    assert.ok(plan.some((p) => /USING (COVERING )?INDEX/.test(p.detail)), JSON.stringify(plan));
  });
});

describe("settings cache", () => {
  it("serves repeats from memory, follows setSetting, and starts over for another database", () => {
    setSetting("adminDiscordId", "123");
    assert.equal(getSetting("adminDiscordId"), "123");
    const db = getDb();
    // an edit behind its back isn't seen until the cache is cleared
    db.prepare("UPDATE settings SET value = ? WHERE key = 'adminDiscordId'").run(JSON.stringify("999"));
    assert.equal(getSetting("adminDiscordId"), "123");
    clearSettingsCache();
    assert.equal(getSetting("adminDiscordId"), "999");
    setSetting("adminDiscordId", "5");
    assert.equal(getSetting("adminDiscordId"), "5");
    assert.equal(getSetting("moonlightWebStreamPort"), 8080);
    initDb(":memory:");
    assert.equal(getSetting("adminDiscordId"), "");
  });
});

describe("guest id cache", () => {
  it("knows guests without asking again, and follows changes", () => {
    const db = getDb();
    db.exec("DELETE FROM guest_links");
    invalidateGuestIds();
    assert.equal(guestUserIds().size, 0);
    assert.equal(linkForUser(50), null);
    db.prepare(
      `INSERT INTO guest_links (token, name, mode, user_id, user_name, password, minutes, expires_at, created_by_id, created_by, created_at)
       VALUES ('t1', 'Sam', 'play', 50, 'Sam (guest)', 'x', NULL, 1, 1, 'L', 0)`
    ).run();
    assert.equal(linkForUser(50), null, "not seen until invalidated");
    invalidateGuestIds();
    assert.ok(guestUserIds().has(50));
    assert.equal(linkForUser(50)?.token, "t1");
    db.exec("UPDATE guest_links SET account_deleted_at = 5");
    invalidateGuestIds();
    assert.ok(guestUserIds().has(50), "deleted accounts still stay off people lists");
    assert.equal(linkForUser(50), null);
    assert.equal(linkForUser(7), null);
  });
});
