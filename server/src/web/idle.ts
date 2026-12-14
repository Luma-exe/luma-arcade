import type { FastifyBaseLogger } from "fastify";
import { notify } from "./notify.js";
import { seatIdleTick } from "./seats.js";
import { awayCheck, disconnectEveryone, gameEnded, nobodyStreamingFor } from "./sessions.js";
import { sunshineGet } from "./sunshine.js";
import { runHome } from "./routes/home.js";
import { IS_WINDOWS } from "../platform.js";

// Nothing left running for nobody: every CHECK_MS, players away from their
// controls too long are disconnected, and a game nobody has streamed for a
// while is closed on the PC (sessions.ts awayCheck decides both). The extra
// seats' are closed when their player's hold on the seat runs out (seats.ts).

const CHECK_MS = 30_000;

/** Closes whatever Sunshine is running (Moonlight's "quit app"). */
export async function closeRunningGame(): Promise<boolean> {
  const answer = await sunshineGet("/cancel", 10_000);
  return answer.status === "ok" && answer.code === 200 && !/status_code="[45]\d\d"/.test(answer.body);
}

/** How long the Home helper may take to close the game (home.ts). */
const GRACEFUL_CLOSE_MS = 75_000;
let closing = false;

/** Closes the open game the way the stream page's Home button does (its
 * window is closed so emulators save, then back to ES-DE), and only then
 * ends it in Sunshine. Skips Sunshine's cancel if someone came back to
 * stream meanwhile. */
export async function closeIdleGame(
  home: () => Promise<unknown> = () =>
    runHome({ action: "go", launcher: "es-de", close: true, pid: null, hwnd: null }, GRACEFUL_CLOSE_MS),
  cancel: () => Promise<boolean> = closeRunningGame,
  stillIdle: () => boolean = () => nobodyStreamingFor() > 0
): Promise<boolean> {
  // The graceful close takes a while: don't start it again on the next check.
  if (closing) return false;
  closing = true;
  try {
    if (IS_WINDOWS) await home().catch(() => {});
    if (!stillIdle()) return false;
    return await cancel();
  } finally {
    closing = false;
  }
}

/** One check. Returns what it did, for the log and tests. */
export async function idleTick(
  close: () => Promise<boolean> = closeIdleGame,
  now = Date.now()
): Promise<{ kicked: string[]; closed: boolean }> {
  const { kicked, endGame } = awayCheck(now);
  let closed = false;
  if (endGame && (await close())) {
    gameEnded();
    closed = true;
  }
  return { kicked: kicked.map((u) => u.name), closed };
}

/** An admin's "Force stop": every stream ends and the game is closed. */
export async function forceStop(adminName: string, close: () => Promise<boolean> = closeRunningGame): Promise<{ disconnected: number; closed: boolean }> {
  const disconnected = disconnectEveryone(`${adminName} ended the session`);
  const closed = await close();
  if (closed) gameEnded();
  return { disconnected, closed };
}

let timer: NodeJS.Timeout | null = null;
let failedClose = false;

export function startIdleChecks(log: FastifyBaseLogger): void {
  if (timer) return;
  timer = setInterval(() => {
    void idleTick()
      .then(({ kicked, closed }) => {
        for (const name of kicked) {
          log.info({ player: name }, "disconnected for being away");
          void notify(`💤 ${name} was away from the controls, so their stream was ended`);
        }
        if (closed) {
          failedClose = false;
          log.info("closed the game nobody was streaming");
        }
      })
      .catch((err: Error) => {
        if (!failedClose) log.warn({ err }, "idle check failed");
        failedClose = true;
      });
    void seatIdleTick()
      .then((closed) => {
        for (const seat of closed) log.info({ seat }, "closed the game left open on a seat");
      })
      .catch((err: Error) => log.warn({ err }, "seat idle check failed"));
  }, CHECK_MS);
  timer.unref();
}
