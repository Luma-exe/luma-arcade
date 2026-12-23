import Fastify, { type FastifyInstance, type FastifyReply, type FastifyRequest } from "fastify";
import { requireAuth } from "./session.js";
import { registerSettingsRoutes } from "./routes/settings.js";
import { registerUpdateRoutes } from "./routes/update.js";
import { registerUpdatesRoutes } from "./routes/updates.js";
import { registerMoonlightRoutes } from "./routes/moonlight.js";
import { registerHealthRoutes } from "./routes/health.js";
import { registerSpeedtestRoutes } from "./routes/speedtest.js";
import { registerHomeRoutes } from "./routes/home.js";
import { registerInputRoutes } from "./routes/input.js";
import { registerAdminRoutes } from "./routes/admin.js";
import { registerSeatRoutes } from "./routes/seats.js";
import { registerHandoverRoutes } from "./routes/handover.js";
import { registerProfileRoutes } from "./routes/profiles.js";
import { registerCoopRoutes } from "./routes/coop.js";
import { registerConsoleRoutes } from "./routes/consoles.js";
import { registerSavesRoutes } from "./routes/saves.js";
import { registerGuestLinkRoutes } from "./routes/guestLinks.js";
import { registerPollRoutes } from "./routes/poll.js";
import { registerGameRoutes } from "./routes/games.js";
import { registerWelcomeRoutes } from "./routes/welcome.js";
import { registerStreamSetupRoutes } from "./routes/streamSetup.js";
import { MOONLIGHT_PATH_PREFIX } from "../remote/moonlightWebStream.js";
import { TRUSTED_PROXIES, httpsUpgradeUrl, isViaTunnel } from "./requestOrigin.js";
import { registerHttpsRoutes, startHttps } from "./https.js";
import { problemLogHook } from "./diagnostics.js";
import { chooseEncoding, compressAsync, withVaryEncoding } from "./encoding.js";
import { createServerLogStream } from "../process/logFile.js";

function securityHeaders(request: FastifyRequest, reply: FastifyReply): void {
  reply.header("X-Content-Type-Options", "nosniff");
  reply.header("Referrer-Policy", "same-origin");
  reply.header("X-Frame-Options", "SAMEORIGIN");
  reply.header("Content-Security-Policy", "frame-ancestors 'self'");
  // Only for the public name over the tunnel: HSTS covers every port of a
  // host, and the LAN still uses plain http on :4500.
  if (isViaTunnel(request) && !httpsUpgradeUrl(request)) reply.header("Strict-Transport-Security", "max-age=15552000");
}

function isLoopbackHost(host: string): boolean {
  const name = host.replace(/:\d+$/, "").replace(/^\[|\]$/g, "").toLowerCase();
  return name === "localhost" || name === "::1" || /^127\./.test(name);
}

/** A write (or WebSocket upgrade) a page on another site made with the
 * visitor's cookies. No Origin at all is fine: LAN seat scripts and curl
 * don't send one. */
export function isCrossSiteWrite(request: FastifyRequest): boolean {
  const upgrade = request.headers.upgrade?.toLowerCase() === "websocket";
  if (!upgrade && ["GET", "HEAD", "OPTIONS"].includes(request.method)) return false;
  if (request.headers["sec-fetch-site"] === "cross-site") return true;
  const origin = request.headers.origin;
  if (!origin) return false;
  const host = String(request.headers.host ?? "").toLowerCase();
  let originHost: string;
  try {
    originHost = new URL(origin).host.toLowerCase();
  } catch {
    return true; // "null" and other unusable origins
  }
  if (originHost === host) return false;
  return !(isLoopbackHost(originHost) && isLoopbackHost(host));
}

/** Smaller JSON answers aren't worth the work. */
const MIN_JSON_COMPRESS = 1024;

/** A big JSON answer (a string or buffer, not a stream) compressed for a
 * browser that takes it. Anything already encoded, not a plain 200, or the
 * speed test (which measures raw bytes) is left alone. */
export function compressJson(request: FastifyRequest, reply: FastifyReply, payload: unknown): unknown | Promise<unknown> {
  if (typeof payload !== "string" && !Buffer.isBuffer(payload)) return payload;
  if (reply.statusCode !== 200 || payload.length < MIN_JSON_COMPRESS) return payload;
  if (reply.getHeader("content-encoding") || reply.getHeader("etag")) return payload;
  if (!String(reply.getHeader("content-type") ?? "").toLowerCase().startsWith("application/json")) return payload;
  if (request.url.split("?")[0].startsWith("/api/speedtest")) return payload;
  const encoding = chooseEncoding(request.headers["accept-encoding"]);
  if (!encoding) {
    reply.header("vary", withVaryEncoding(reply.getHeader("vary")));
    return payload;
  }
  return compressAsync(encoding, payload).then((body) => {
    reply.header("content-encoding", encoding).header("vary", withVaryEncoding(reply.getHeader("vary"))).header("content-length", body.length);
    return body;
  });
}

/** Hooks every request goes through. */
export function registerRequestHooks(app: FastifyInstance): void {
  // From the internet it's https only (requestOrigin.ts: Safari on http://
  // couldn't stay signed in). 308 keeps a POST a POST. The same hook sets
  // the browser-hardening headers and refuses cross-site writes.
  app.addHook("onRequest", async (request, reply) => {
    securityHeaders(request, reply);
    if (isCrossSiteWrite(request)) return reply.code(403).send({ error: "Cross-site request refused." });
    const to = httpsUpgradeUrl(request);
    if (to) return reply.redirect(to, request.method === "GET" || request.method === "HEAD" ? 301 : 308);
  });

  // The proxied /stream replies carry moonlight-web-stream's own headers,
  // which are copied over the ones set above: set ours again on the way out.
  // (A callback hook, not an async one: for every reply that isn't big JSON
  // this adds no waiting at all, so a hook that answered early, like the
  // proxy's path gate, is never overtaken by its own handler.)
  app.addHook("onSend", (request, reply, payload, done) => {
    securityHeaders(request, reply);
    try {
      const result = compressJson(request, reply, payload);
      if (result instanceof Promise) result.then((p) => done(null, p as string), (err) => done(err));
      else done(null, result as string);
    } catch (err) {
      done(err as Error);
    }
  });
}

/** serverDir: the server folder (luma-arcade.db, https.json). */
export async function createServer(opts: { port: number; serverDir: string }) {
  const app = Fastify({
    // Warnings and errors are also kept for Host health's "Copy diagnostics".
    // Also written to logs/server.log (rotated), since a hidden install has no console.
    logger: { level: process.env.LUMA_LOG_LEVEL || "info", hooks: { logMethod: problemLogHook }, stream: createServerLogStream() },
    // cloudflared (and the Vite dev proxy) connect from loopback; trusting
    // them makes request.ip/request.protocol reflect the real visitor.
    trustProxy: TRUSTED_PROXIES,
    // Pages under /stream call LumaArcade at /stream/luma-api/... instead of
    // /api/...: moonlight-web-stream scopes its session cookie to /stream,
    // so only there does the browser send it, and only with it can
    // LumaArcade tell who is asking (web/streamUser.ts).
    rewriteUrl: (req) =>
      req.url?.startsWith(`${MOONLIGHT_PATH_PREFIX}/luma-api/`)
        ? `/api/${req.url.slice(MOONLIGHT_PATH_PREFIX.length + "/luma-api/".length)}`
        : req.url ?? "/",
  });

  registerRequestHooks(app);

  // The arcade is moonlight-web-stream under /stream, and its sign-in is the
  // only login. "/" is the welcome page (routes/welcome.ts); the tray's
  // Settings item links to /?view=settings, which still goes to the arcade.
  app.get("/api/me", { preHandler: requireAuth }, async () => ({ ok: true }));

  await registerSettingsRoutes(app);
  await registerUpdateRoutes(app);
  await registerUpdatesRoutes(app);
  await registerMoonlightRoutes(app);
  await registerHealthRoutes(app);
  await registerSpeedtestRoutes(app);
  await registerHomeRoutes(app);
  await registerInputRoutes(app);
  await registerAdminRoutes(app);
  await registerSeatRoutes(app);
  await registerHandoverRoutes(app);
  await registerProfileRoutes(app);
  await registerCoopRoutes(app);
  await registerSavesRoutes(app);
  await registerConsoleRoutes(app);
  await registerGuestLinkRoutes(app);
  await registerPollRoutes(app);
  await registerGameRoutes(app);
  await registerWelcomeRoutes(app);
  await registerStreamSetupRoutes(app);
  await registerHttpsRoutes(app, opts.serverDir);

  await app.listen({ port: opts.port, host: "0.0.0.0" });
  const httpsPort = await startHttps(app, opts.serverDir).catch((err) => {
    // The site still works over plain HTTP.
    app.log.error({ err }, "couldn't start HTTPS for the home network");
    return null;
  });

  return { app, httpsPort };
}
