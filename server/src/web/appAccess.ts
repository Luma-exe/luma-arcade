import type { FastifyReply, FastifyRequest } from "fastify";
import type { Readable } from "node:stream";
import { getAccess, isAppAllowed, type UserAccess } from "./access.js";
import { CONSOLES, openConsole } from "./consoles.js";
import { timeLeft } from "./limits.js";
import { nameUnnamedApps, playEnded, playStarted } from "./playLog.js";
import { knownAppName, sunshineAppName } from "./sunshine.js";
import { isSeatHost, seatStreamEnded, seatStreamStarted } from "./seats.js";
import { decide, guestStream, streamEnded, streamStarted } from "./sessions.js";
import { streamUser, type StreamUser } from "./streamUser.js";
import { proxyPath } from "./proxyPath.js";

// Enforces "which apps may this person start" (admin screen) in the
// /stream proxy: their app list only shows allowed apps, and a stream for
// any other app is refused when its WebSocket says which app it wants.
// Streams are also refused past a play time limit (limits.ts), and ended
// when they run into one.

interface AppEntry {
  app_id: number;
  title?: string;
  name?: string;
}

/** host id + app id -> app title, learned from app lists passing through. */
const appTitles = new Map<string, string>();

/** Whoever opened each upgrade connection, and their app access (null =
 * every app), keyed by its socket. */
const socketAccess = new WeakMap<object, { user: StreamUser; access: UserAccess | null }>();

/** Open streams: who, and their play_sessions row (playLog.ts). */
const openStreams = new Map<WsLike, { user: StreamUser; row: number | null }>();

/** How often running streams are checked against time limits. */
const LIMIT_CHECK_MS = 30_000;

export function isAppListRequest(request: FastifyRequest, prefix: string): boolean {
  return request.method === "GET" && proxyPath(request)?.toLowerCase() === `${prefix}/api/apps`;
}

/** Proxy preHandler part: remember who is behind a WebSocket upgrade. */
export async function rememberSocketAccess(request: FastifyRequest): Promise<void> {
  if (request.headers.upgrade?.toLowerCase() !== "websocket") return;
  const user = await streamUser(request);
  if (user) socketAccess.set(request.raw.socket, { user, access: user.admin ? null : getAccess(user.id) });
}

/** reply-from onResponse for /api/apps: drop apps this person can't use. */
export async function filterAppList(
  request: FastifyRequest,
  reply: FastifyReply,
  upstream: { stream: Readable }
): Promise<void> {
  const chunks: Buffer[] = [];
  for await (const chunk of upstream.stream) chunks.push(Buffer.from(chunk));
  const raw = Buffer.concat(chunks);
  try {
    const body = JSON.parse(raw.toString("utf8")) as { apps?: AppEntry[] };
    if (!Array.isArray(body.apps)) return void reply.send(raw);
    const hostId = new URL(request.url, "http://x").searchParams.get("host_id") ?? "";
    for (const app of body.apps) appTitles.set(`${hostId}:${app.app_id}`, app.title ?? app.name ?? "");

    const user = await streamUser(request);
    const access = user && !user.admin ? getAccess(user.id) : null;
    if (access?.apps) {
      body.apps = body.apps.filter((app) => isAppAllowed(access, app.title ?? app.name));
    }
    reply.removeHeader("content-length");
    reply.send(JSON.stringify(body));
  } catch {
    reply.send(raw);
  }
}

interface WsLike {
  _socket?: object;
  close(code?: number, reason?: string): void;
  terminate?(): void;
}

/** wsHooks.onIncomingMessage: check the stream's Init message. */
export function checkStreamInit(source: WsLike, target: WsLike, data: unknown, binary: boolean): void {
  if (binary || !source._socket) return;
  const who = socketAccess.get(source._socket);
  if (!who) return;
  let message: { Init?: { host_id?: number; app_id?: number } };
  try {
    message = JSON.parse(String(data));
  } catch {
    return;
  }
  const init = message?.Init;
  if (!init) return;
  // Stop refused streams before moonlight-web-stream starts anything.
  const refuse = (code: number, reason: string) => {
    try {
      target.terminate?.();
    } catch {
      // already gone
    }
    source.close(code, reason.slice(0, 120));
  };
  // (A page that never loaded the app list - a co-op guest, a reconnect
  // after a restart - still gets the name, from Sunshine's own list.)
  const title = appTitles.get(`${init.host_id}:${init.app_id}`) ?? knownAppName(Number(init.app_id)) ?? undefined;
  if (who.access?.apps) {
    if (!isAppAllowed(who.access, title)) {
      return refuse(4003, title ? `You don't have access to ${title}` : "You don't have access to that app");
    }
  }
  // Out of play time (limits.ts).
  let left: ReturnType<typeof timeLeft> | null = null;
  try {
    left = timeLeft(who.user);
  } catch {
    // no database: no limits
  }
  if (left?.remainingMs === 0) return refuse(4012, left.reason ?? "You're out of play time");
  // An extra seat (seats.ts) is one person's, apart from the main PC's lock.
  if (isSeatHost(Number(init.host_id))) {
    const seat = seatStreamStarted(Number(init.host_id), who.user, source);
    if (!seat.allowed) return refuse(4009, seat.reason ?? "Someone else is using this seat");
    openStreams.set(source, { user: who.user, row: logPlay(who.user, title, init.app_id, false) });
    return;
  }
  // One PC, one screen: someone else's game isn't yours to join (sessions.ts).
  const decision = decide(who.user);
  if (!decision.allowed) return refuse(4009, decision.reason ?? "Someone else is using this PC");
  if (decision.guest) {
    // Co-op: only the game you were invited into.
    const coop = guestStream(who.user);
    if (coop && (coop.hostId !== init.host_id || coop.appId !== init.app_id)) {
      return refuse(4013, `Join ${decision.ownerName}'s game from their invite`);
    }
  }
  // Someone else's Xbox or PlayStation account is still open on the PC. (The
  // stream page has it closed first, savesReady.ts; this is for anything
  // that connects without asking.) A co-op guest was invited into it.
  const open = decision.guest ? null : openConsole();
  if (open && open.userId !== who.user.id) {
    const name = CONSOLES.find((c) => c.id === open.console)?.name;
    return refuse(4009, `Someone else's ${name} is still closing. Try again in a moment`);
  }
  const role = streamStarted(source, who.user);
  openStreams.set(source, { user: who.user, row: logPlay(who.user, title, init.app_id, role === "guest") });
}

/** The play_sessions row for a stream that got through (playLog.ts). */
function logPlay(user: StreamUser, title: string | undefined, appId: number | undefined, guest: boolean): number | null {
  try {
    const row = playStarted(user.id, user.name, title || `App ${appId ?? "?"}`, Date.now(), guest);
    if (!title) void nameUnnamedApps(sunshineAppName).catch(() => {});
    return row;
  } catch {
    // the play log is a nice-to-have; never let it stop a stream
    return null;
  }
}

/** End this person's streams now (an admin kicking a guest). */
export function closeStreamsOf(userId: number, reason: string): number {
  let closed = 0;
  for (const [socket, s] of openStreams) {
    if (s.user.id !== userId) continue;
    try {
      socket.close(4014, reason.slice(0, 120));
    } catch {
      // already gone
    }
    streamClosed(socket);
    closed++;
  }
  return closed;
}

/** End streams whose player has run out of play time. */
export function enforceTimeLimits(now = Date.now()): void {
  for (const [socket, s] of openStreams) {
    let left;
    try {
      left = timeLeft(s.user, now);
    } catch {
      return;
    }
    if (left.remainingMs !== 0) continue;
    try {
      socket.close(4012, (left.reason ?? "You're out of play time").slice(0, 120));
    } catch {
      // already gone
    }
    streamClosed(socket);
  }
}

if (process.env.NODE_ENV !== "test") setInterval(() => enforceTimeLimits(), LIMIT_CHECK_MS).unref();

/** Stream sockets carry nothing once WebRTC is up, and Cloudflare's tunnel
 * drops a WebSocket after ~100 s without traffic - while the video goes on.
 * That dropped the player from sessions.ts, so the next person walked
 * straight in. A ping every 25 s keeps it open (browsers answer by
 * themselves). One that answers none for DEAD_MS is a dead connection (a
 * phone that lost signal, a sleeping laptop): it's cut, so the player's
 * reconnect grace (sessions.ts) starts instead of the stream sitting there
 * as live until the OS gives up on the connection. */
const KEEPALIVE_MS = 25_000;
const DEAD_MS = 75_000;
const keepalives = new Map<object, ReturnType<typeof setInterval>>();
const lastPong = new Map<object, number>();

/** wsHooks.onConnect */
export function streamSocketOpened(source: WsLike & { ping?(): void; on?(event: string, fn: () => void): unknown }): void {
  if (!source.ping || keepalives.has(source)) return;
  lastPong.set(source, Date.now());
  source.on?.("pong", () => lastPong.set(source, Date.now()));
  const timer = setInterval(() => {
    if (Date.now() - (lastPong.get(source) ?? 0) >= DEAD_MS) {
      try {
        source.terminate?.();
      } catch {
        // already gone
      }
      // (A terminated socket may not report its close: end the stream here.)
      streamClosed(source);
      return;
    }
    try {
      source.ping!();
    } catch {
      // closing: onDisconnect clears it
    }
  }, KEEPALIVE_MS);
  timer.unref?.();
  keepalives.set(source, timer);
}

/** Whoever this stream belongs to, for the log. */
export function streamOwnerName(source: WsLike): string | null {
  return openStreams.get(source)?.user.name ?? null;
}

/** wsHooks.onDisconnect */
export function streamClosed(source: WsLike): void {
  const keepalive = keepalives.get(source);
  if (keepalive) {
    clearInterval(keepalive);
    keepalives.delete(source);
  }
  lastPong.delete(source);
  if (!seatStreamEnded(source)) streamEnded(source);
  const open = openStreams.get(source);
  if (!open) return;
  openStreams.delete(source);
  if (open.row === null) return;
  try {
    playEnded(open.row);
  } catch {
    // see above
  }
}
