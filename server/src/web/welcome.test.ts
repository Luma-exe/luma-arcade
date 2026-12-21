import { after, before, beforeEach, describe, it } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import Fastify, { type FastifyInstance } from "fastify";
import { getDb, initDb } from "../db/index.js";
import { setSetting } from "../config/settings.js";
import { resetNotify } from "./notify.js";
import { forDiscord, oneLine, registerWelcomeRoutes } from "./routes/welcome.js";

const realFetch = globalThis.fetch;
let posts: { content: string; allowed_mentions: { parse: string[]; users: string[] } }[] = [];
let app: FastifyInstance;
const ADMIN_DISCORD_ID = "851332798231871508";

before(async () => {
  initDb(":memory:");
  globalThis.fetch = (async (url: string, init?: RequestInit) => {
    // moonlight-web-stream's "who is this" (the admin endpoints)
    if (String(url).endsWith("/api/user")) {
      const cookie = (init?.headers as Record<string, string> | undefined)?.cookie ?? "";
      return cookie.includes("mlSession=admin")
        ? Response.json({ id: 1, name: "Luma", role: "Admin", role_id: 9 })
        : new Response("", { status: 401 });
    }
    posts.push(JSON.parse(String(init?.body)));
    return new Response(null, { status: 204 });
  }) as typeof fetch;
  app = Fastify();
  await registerWelcomeRoutes(app);
});
after(async () => {
  globalThis.fetch = realFetch;
  setSetting("discordWebhookUrl", "");
  await app.close();
});
beforeEach(() => {
  posts = [];
  resetNotify();
  getDb().exec("DELETE FROM account_requests; DELETE FROM password_resets;");
  setSetting("discordWebhookUrl", "https://discord.com/api/webhooks/1/abc");
  setSetting("privateServer", false);
  setSetting("adminDiscordId", ADMIN_DISCORD_ID);
});

/** A visitor from the internet (through the tunnel) at `ip`. */
const ask = (ip: string, payload: object) =>
  app.inject({ method: "POST", url: "/api/account-request", headers: { "cf-connecting-ip": ip }, payload });

describe("how it works page", () => {
  it("is public at /howitworks/, and /howitworks goes there", async () => {
    const page = await app.inject({ method: "GET", url: "/howitworks/" });
    assert.equal(page.statusCode, 200);
    assert.match(String(page.headers["content-type"]), /text\/html/);
    assert.match(page.body, /How Luma Arcade works/);
    const bare = await app.inject({ method: "GET", url: "/howitworks" });
    assert.equal(bare.statusCode, 302);
    assert.equal(bare.headers.location, "/howitworks/");
  });

  it("links back to the welcome page, which links to it", async () => {
    const how = await app.inject({ method: "GET", url: "/howitworks/" });
    assert.match(how.body, /<a class="[^"]*\bback\b[^"]*" href="\/#home">/);
    const welcome = await app.inject({ method: "GET", url: "/" });
    assert.match(welcome.body, /href="\/howitworks\/"/);
  });
});

describe("setup guide", () => {
  it("is public at /docs/, and /docs and /setup go there", async () => {
    const page = await app.inject({ method: "GET", url: "/docs/" });
    assert.equal(page.statusCode, 200);
    assert.match(page.body, /Set up Luma Arcade/);
    for (const url of ["/docs", "/setup", "/setup/"]) {
      const r = await app.inject({ method: "GET", url });
      assert.equal(r.statusCode, 302);
      assert.equal(r.headers.location, "/docs/");
    }
  });

  it("serves its own pictures, and nothing outside docs-img", async () => {
    const img = await app.inject({ method: "GET", url: "/docs/img/setup-01-welcome.png" });
    assert.equal(img.statusCode, 200);
    assert.equal(img.headers["content-type"], "image/png");
    for (const url of ["/docs/img/nope.png", "/docs/img/..%2Fdocs.html", "/docs/img/docs.html"]) {
      assert.equal((await app.inject({ method: "GET", url })).statusCode, 404, url);
    }
  });

  it("every picture the guide uses exists", async () => {
    const page = await app.inject({ method: "GET", url: "/docs/" });
    const srcs = [...page.body.matchAll(/src="(\/docs\/img\/[^"]+)"/g)].map((m) => m[1]);
    assert.ok(srcs.length > 10);
    for (const src of srcs) assert.equal((await app.inject({ method: "GET", url: src })).statusCode, 200, src);
  });

  it("is linked from the other pages", async () => {
    for (const url of ["/", "/howitworks/"]) {
      assert.match((await app.inject({ method: "GET", url })).body, /href="\/docs\/"/, url);
    }
  });
});

describe("welcome page", () => {
  it("is what / shows, and a / link with a query still goes to the arcade", async () => {
    const page = await app.inject({ method: "GET", url: "/" });
    assert.equal(page.statusCode, 200);
    assert.match(page.body, /Request an account/);
    assert.match(page.body, /luma_exe/);
    const settings = await app.inject({ method: "GET", url: "/?view=settings" });
    assert.equal(settings.statusCode, 302);
    assert.equal(settings.headers.location, "/stream/?view=settings");
  });
});

describe("account requests", () => {
  it("pings the admin on Discord with the name, Discord and message", async () => {
    const res = await ask("203.0.113.5", { name: "Sam", contact: "sam_1", message: "Hi!\nIt's Ben's brother." });
    assert.equal(res.statusCode, 200);
    assert.equal(posts.length, 1);
    assert.match(posts[0].content, new RegExp(`^<@${ADMIN_DISCORD_ID}> 📝 \\*\\*Sam\\*\\* is asking for an arcade account`));
    // (escaped, so Discord shows the underscore instead of starting italics)
    assert.match(posts[0].content, /Discord: sam\\_1/);
    assert.match(posts[0].content, /> Hi!\n> It's Ben's brother\./);
    assert.deepEqual(posts[0].allowed_mentions, { parse: [], users: [ADMIN_DISCORD_ID] });
  });

  it("mentions nobody when no admin Discord id is set", async () => {
    setSetting("adminDiscordId", "");
    assert.equal((await ask("203.0.113.30", { name: "Sam" })).statusCode, 200);
    assert.ok(posts[0].content.startsWith("📝 **Sam**"), posts[0].content);
    assert.deepEqual(posts[0].allowed_mentions, { parse: [], users: [] });
  });

  it("only once per visitor", async () => {
    assert.equal((await ask("203.0.113.6", { name: "Sam" })).statusCode, 200);
    const again = await ask("203.0.113.6", { name: "Sam again" });
    assert.equal(again.statusCode, 409);
    assert.equal(posts.length, 1);
    const status = await app.inject({ method: "GET", url: "/api/account-request", headers: { "cf-connecting-ip": "203.0.113.6" } });
    assert.deepEqual(status.json(), { requested: true, name: "Sam" });
  });

  it("needs a name", async () => {
    assert.equal((await ask("203.0.113.7", { name: "  " })).statusCode, 400);
    assert.equal(posts.length, 0);
  });

  it("caps everyone together so it can't be used to spam", async () => {
    for (let i = 0; i < 10; i++) assert.equal((await ask(`198.51.100.${i}`, { name: `P${i}` })).statusCode, 200);
    assert.equal((await ask("198.51.100.99", { name: "One too many" })).statusCode, 429);
  });

  it("keeps text from pinging anyone or breaking the message", () => {
    assert.equal(oneLine("  Sam\nSmith  ", 40), "Sam Smith");
    assert.equal(forDiscord("**Sam** @everyone luma_exe"), "\\*\\*Sam\\*\\* @​everyone luma\\_exe");
  });

  it("still records a request when no Discord webhook is set", async () => {
    setSetting("discordWebhookUrl", "");
    assert.equal((await ask("203.0.113.8", { name: "Sam" })).statusCode, 200);
    const row = getDb().prepare("SELECT delivered FROM account_requests").get() as { delivered: number };
    assert.equal(row.delivered, 0);
  });
});

describe("forgotten passwords", () => {
  const reset = (ip: string, payload: object) =>
    app.inject({ method: "POST", url: "/api/password-reset", headers: { "cf-connecting-ip": ip }, payload });

  it("pings the admin with the account name, Discord and message", async () => {
    const res = await reset("203.0.113.20", { name: "Ben", contact: "ben_2", message: "New phone, lost it" });
    assert.equal(res.statusCode, 200);
    assert.ok(posts[0].content.startsWith(`<@${ADMIN_DISCORD_ID}> 🔑 **Ben** forgot their arcade password`), posts[0].content);
    assert.match(posts[0].content, /Discord: ben\\_2/);
    assert.match(posts[0].content, /> New phone, lost it/);
    assert.deepEqual(posts[0].allowed_mentions.users, [ADMIN_DISCORD_ID]);
  });

  it("once a day per visitor", async () => {
    assert.equal((await reset("203.0.113.21", { name: "Ben" })).statusCode, 200);
    assert.equal((await reset("203.0.113.21", { name: "Ben" })).statusCode, 409);
    const status = await app.inject({ method: "GET", url: "/api/password-reset", headers: { "cf-connecting-ip": "203.0.113.21" } });
    assert.ok(status.json().requestedAt);
    // a day later they may ask again
    getDb().prepare("UPDATE password_resets SET created_at = created_at - 25 * 3600000").run();
    assert.equal((await reset("203.0.113.21", { name: "Ben" })).statusCode, 200);
  });

  it("needs the account name", async () => {
    assert.equal((await reset("203.0.113.22", { name: "" })).statusCode, 400);
  });
});

describe("a private arcade", () => {
  after(() => setSetting("privateServer", false));

  it("shows the sign-up forms when turned off", async () => {
    const page = await app.inject({ method: "GET", url: "/" });
    assert.match(page.body, /<body>/);
    assert.doesNotMatch(page.body, /\{\{VERSION\}\}/);
    assert.match(page.body, /v\d+\.\d+\.\d+ &middot;/);
  });

  it("marks the page private and turns both forms away", async () => {
    setSetting("privateServer", true);
    const page = await app.inject({ method: "GET", url: "/" });
    assert.match(page.body, /<body class="private-server">/);
    assert.match(page.body, /Set up your own Luma Arcade/);
    const account = await ask("203.0.113.40", { name: "Sam" });
    assert.equal(account.statusCode, 403);
    assert.match(account.json().error, /private/);
    const reset = await app.inject({ method: "POST", url: "/api/password-reset", headers: { "cf-connecting-ip": "203.0.113.41" }, payload: { name: "Ben" } });
    assert.equal(reset.statusCode, 403);
    assert.equal(posts.length, 0);
    const rows = getDb().prepare("SELECT (SELECT COUNT(*) FROM account_requests) + (SELECT COUNT(*) FROM password_resets) AS n").get() as { n: number };
    assert.equal(rows.n, 0);
  });
});

describe("the admin's Requests tab", () => {
  const admin = { cookie: "mlSession=admin" };

  it("lists account and password requests, newest first, and marks them done", async () => {
    await ask("203.0.113.30", { name: "Sam", contact: "sam_1", message: "hi" });
    await app.inject({ method: "POST", url: "/api/password-reset", headers: { "cf-connecting-ip": "203.0.113.31" }, payload: { name: "Ben" } });
    const list = await app.inject({ method: "GET", url: "/api/admin/requests", headers: admin });
    assert.equal(list.statusCode, 200);
    const body = list.json();
    assert.equal(body.accounts[0].name, "Sam");
    assert.equal(body.accounts[0].contact, "sam_1");
    assert.equal(body.accounts[0].handledAt, null);
    assert.equal(body.resets[0].name, "Ben");
    const done = await app.inject({ method: "POST", url: `/api/admin/requests/account/${body.accounts[0].id}`, headers: admin, payload: { handled: true } });
    assert.equal(done.statusCode, 200);
    const after = (await app.inject({ method: "GET", url: "/api/admin/requests", headers: admin })).json();
    assert.ok(after.accounts[0].handledAt);
    assert.equal(after.accounts[0].handledBy, "Luma");
  });

  it("is admins only", async () => {
    assert.equal((await app.inject({ method: "GET", url: "/api/admin/requests" })).statusCode, 401);
  });
});

describe("landing media", () => {
  const prevDir = process.env.LUMA_DATA_DIR;
  let tmp: string;
  const clip = Buffer.from("0123456789abcdefghij"); // 20 bytes
  before(() => {
    tmp = mkdtempSync(path.join(os.tmpdir(), "luma-landing-"));
    mkdirSync(path.join(tmp, "landing-media", "clips"), { recursive: true });
    mkdirSync(path.join(tmp, "landing-media", "covers"), { recursive: true });
    writeFileSync(path.join(tmp, "landing-media", "clips", "smb.mp4"), clip);
    writeFileSync(path.join(tmp, "landing-media", "covers", "smb.png"), "png");
    writeFileSync(path.join(tmp, "secret.png"), "nope");
    process.env.LUMA_DATA_DIR = tmp;
  });
  after(() => {
    if (prevDir === undefined) delete process.env.LUMA_DATA_DIR;
    else process.env.LUMA_DATA_DIR = prevDir;
    rmSync(tmp, { recursive: true, force: true });
  });
  const get = (url: string, headers: Record<string, string> = {}) => app.inject({ method: "GET", url, headers });

  it("serves a file with its type and cache headers", async () => {
    const res = await get("/landing-media/covers/smb.png");
    assert.equal(res.statusCode, 200);
    assert.equal(res.headers["content-type"], "image/png");
    assert.equal(res.headers["cache-control"], "public, max-age=86400");
    const video = await get("/landing-media/clips/smb.mp4");
    assert.equal(video.statusCode, 200);
    assert.equal(video.headers["content-type"], "video/mp4");
    assert.equal(video.headers["accept-ranges"], "bytes");
    assert.equal(video.rawPayload.length, 20);
  });

  it("answers a range request with 206 and the right Content-Range", async () => {
    const res = await get("/landing-media/clips/smb.mp4", { range: "bytes=5-9" });
    assert.equal(res.statusCode, 206);
    assert.equal(res.headers["content-range"], "bytes 5-9/20");
    assert.equal(res.body, "56789");
    const open = await get("/landing-media/clips/smb.mp4", { range: "bytes=15-" });
    assert.equal(open.statusCode, 206);
    assert.equal(open.headers["content-range"], "bytes 15-19/20");
    const tail = await get("/landing-media/clips/smb.mp4", { range: "bytes=-4" });
    assert.equal(tail.headers["content-range"], "bytes 16-19/20");
    assert.equal(tail.body, "ghij");
  });

  it("refuses a range past the end with 416", async () => {
    const res = await get("/landing-media/clips/smb.mp4", { range: "bytes=50-60" });
    assert.equal(res.statusCode, 416);
    assert.equal(res.headers["content-range"], "bytes */20");
    assert.equal((await get("/landing-media/clips/smb.mp4", { range: "bytes=x-y" })).statusCode, 416);
  });

  it("404s traversal, unknown folders, bad names and missing files", async () => {
    assert.equal((await get("/landing-media/clips/..%2F..%2Fsecret.png")).statusCode, 404);
    assert.equal((await get("/landing-media/..%2F/secret.png")).statusCode, 404);
    assert.equal((await get("/landing-media/clips/../secret.png")).statusCode, 404);
    assert.equal((await get("/landing-media/other/smb.png")).statusCode, 404);
    assert.equal((await get("/landing-media/clips/smb.exe")).statusCode, 404);
    assert.equal((await get("/landing-media/clips/SMB.mp4")).statusCode, 404);
    assert.equal((await get("/landing-media/clips/nothing.mp4")).statusCode, 404);
  });
});
