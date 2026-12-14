import type { FastifyBaseLogger } from "fastify";
import { getDb } from "../db/index.js";
import { gamesByUser } from "./games.js";
import { notify } from "./notify.js";
import { nameUnnamedApps, playSummary } from "./playLog.js";
import { sunshineAppName } from "./sunshine.js";
import { checkDiskSpace, checkSaveBackup, restartSunshine, sunshineDown, sunshineHung } from "./routes/health.js";
import { moonlightAnswers, moonlightProcess, restartMoonlight } from "../remote/moonlightWebStream.js";
import { nobodyStreamingFor, status as sessionStatus } from "./sessions.js";

// Keeping the PC right without anyone watching:
//  - Sunshine's HTTPS side sometimes hangs (the PC then shows as offline in
//    the arcade); when it has for HUNG_CHECKS checks in a row and nobody is
//    streaming, restart Sunshine (what Host Health's button does);
//  - Sunshine stopped, or not answering at all, for HUNG_CHECKS checks in a
//    row is restarted at any time (nobody can be streaming through it);
//  - moonlight-web-stream running but its page not answering for
//    HUNG_CHECKS checks, with nobody streaming, is restarted;
//  - a failed nightly backup or a nearly full disk goes to Discord;
//  - Monday mornings, the week's play summary goes to Discord;
//  - play history rows named "App <id>" get the app's name.

const CHECK_MS = 60_000;
const HUNG_CHECKS = 3;
/** A Sunshine that's down and won't come back: try again no sooner than this. */
const RESTART_DOWN_EVERY_MS = 5 * 60_000;
/** Don't restart Sunshine more often than this (it isn't helping then). */
const RESTART_EVERY_MS = 30 * 60_000;
/** Backup and disk checks: every this many Sunshine checks (10 min). */
const SLOW_EVERY = 10;
const WEEKLY_SETTING = "weeklySummarySent";

let hungInARow = 0;
let downInARow = 0;
let lastRestart = 0;
let lastDownRestart = 0;
let silentInARow = 0;
let ticks = 0;
const lastStatus = new Map<string, string>();

/** One Sunshine check. Returns what it did, for the log/tests. */
export async function watchSunshine(
  check: () => Promise<{ hung: boolean; down?: boolean }>,
  restart: () => Promise<void>,
  now = Date.now()
): Promise<"ok" | "hung" | "restarted" | "waiting" | "down"> {
  const { hung, down } = await check();
  // Down (stopped, or not answering): restarting hurts nobody, so the
  // 30 minute limit and the streaming check below don't apply.
  if (down) {
    hungInARow = 0;
    downInARow++;
    if (downInARow < HUNG_CHECKS || now - lastDownRestart < RESTART_DOWN_EVERY_MS) return "down";
    lastDownRestart = now;
    downInARow = 0;
    await restart();
    return "restarted";
  }
  downInARow = 0;
  if (!hung) {
    hungInARow = 0;
    return "ok";
  }
  hungInARow++;
  if (hungInARow < HUNG_CHECKS || now - lastRestart < RESTART_EVERY_MS) return "hung";
  // Restarting drops whoever is streaming (their browser still shows video
  // over the part that works); leave it to Host Health's button then.
  if (sessionStatus(null).streaming || nobodyStreamingFor(now) === 0) return "waiting";
  lastRestart = now;
  hungInARow = 0;
  await restart();
  return "restarted";
}

/** One look at moonlight-web-stream's page: after HUNG_CHECKS silent checks in a
 * row while its process is "running" and nobody is streaming, restart it. */
export async function watchMoonlight(
  check: () => Promise<{ running: boolean; answers: boolean }>,
  restart: () => Promise<void>,
  now = Date.now()
): Promise<"ok" | "silent" | "restarted"> {
  const { running, answers } = await check();
  if (!running || answers) {
    silentInARow = 0;
    return "ok";
  }
  // Restarting drops anyone streaming: leave it until they're done.
  if (nobodyStreamingFor(now) === 0) return "silent";
  if (++silentInARow < HUNG_CHECKS) return "silent";
  silentInARow = 0;
  await restart();
  return "restarted";
}

/** Tests. */
export function resetWatchdog(): void {
  hungInARow = 0;
  downInARow = 0;
  lastDownRestart = 0;
  silentInARow = 0;
  lastRestart = 0;
  ticks = 0;
  lastStatus.clear();
}

/** Posts a check to Discord when it turns bad (not again until it's been fine). */
async function alertOnChange(check: { id: string; label: string; status: string; detail: string }): Promise<void> {
  const before = lastStatus.get(check.id);
  lastStatus.set(check.id, check.status);
  if (check.status === "error" && before !== "error") void notify(`⚠️ ${check.label}: ${check.detail}`);
}

// --- the weekly summary

function hours(ms: number): string {
  const h = ms / 3_600_000;
  return h >= 1 ? `${h.toFixed(h >= 10 ? 0 : 1)} h` : `${Math.max(1, Math.round(ms / 60_000))} min`;
}

/** The last 7 days of play as a Discord message (null if nobody played). */
export function weeklySummary(now = Date.now()): string | null {
  const summary = playSummary(7, 0, now);
  if (!summary.byUser.length) return null;
  const games = gamesByUser(summary.since, now);
  const total = summary.byUser.reduce((sum, u) => sum + u.ms, 0);
  const lines = [
    `📊 **This week on the arcade**: ${hours(total)} played by ${summary.byUser.length} ${summary.byUser.length === 1 ? "person" : "people"}`,
  ];
  for (const u of summary.byUser.slice(0, 10)) {
    const top = (games.get(u.userId) ?? []).slice(0, 3).map((g) => `${g.title} ${hours(g.ms)}`);
    lines.push(`• **${u.user}** ${hours(u.ms)}${top.length ? ` (${top.join(", ")})` : ""}`);
  }
  return lines.join("\n");
}

/** "2026-W40": which week a summary was sent for. */
export function isoWeek(d: Date): string {
  const t = new Date(Date.UTC(d.getFullYear(), d.getMonth(), d.getDate()));
  const day = t.getUTCDay() || 7;
  t.setUTCDate(t.getUTCDate() + 4 - day);
  const year = t.getUTCFullYear();
  const week = Math.ceil(((t.getTime() - Date.UTC(year, 0, 1)) / 86_400_000 + 1) / 7);
  return `${year}-W${String(week).padStart(2, "0")}`;
}

async function maybeSendWeekly(now = new Date()): Promise<void> {
  // Mondays from 9 am.
  if (now.getDay() !== 1 || now.getHours() < 9) return;
  const week = isoWeek(now);
  const db = getDb();
  const sent = db.prepare("SELECT value FROM settings WHERE key = ?").get(WEEKLY_SETTING) as { value: string } | undefined;
  if (sent?.value === week) return;
  db.prepare("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value").run(WEEKLY_SETTING, week);
  const text = weeklySummary(now.getTime());
  if (text) await notify(text);
}

// --- running it

let timer: NodeJS.Timeout | null = null;
/** A slow check (Sunshine hanging) must not pile up with the next tick. */
let checking = false;

export function startWatchdog(log: FastifyBaseLogger): void {
  if (timer) return;
  timer = setInterval(() => {
    if (checking) return;
    checking = true;
    void (async () => {
      const outcome = await watchSunshine(
        async () => {
          const down = await sunshineDown();
          return { down, hung: !down && (await sunshineHung()) };
        },
        restartSunshine
      );
      if (outcome === "restarted") {
        log.warn("Sunshine was stopped or stuck: restarted it");
        void notify("🔁 Sunshine was stuck or stopped (the PC showed as offline), so it was restarted");
      }
      const moonlight = await watchMoonlight(
        async () => ({ running: moonlightProcess.isRunning(), answers: await moonlightAnswers() }),
        restartMoonlight
      );
      if (moonlight === "restarted") {
        log.warn("moonlight-web-stream stopped answering with nobody streaming: restarted it");
        void notify("🔁 The stream server stopped answering, so it was restarted");
      }
      if (ticks++ % SLOW_EVERY === 0) {
        // Streams saved as "App <id>" (Sunshine was restarting when luma
        // asked for its app list) get their names once it answers.
        await nameUnnamedApps(sunshineAppName).catch(() => 0);
        await alertOnChange(await checkSaveBackup());
        await alertOnChange(checkDiskSpace());
        await maybeSendWeekly();
      }
    })()
      .catch((err: Error) => log.warn({ err }, "watchdog check failed"))
      .finally(() => {
        checking = false;
      });
  }, CHECK_MS);
  timer.unref();
}
