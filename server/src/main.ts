import path from "node:path";
import { exec } from "node:child_process";
import { fileURLToPath } from "node:url";
import { initDb } from "./db/index.js";
import { getAllSettings } from "./config/settings.js";
import { createServer } from "./web/server.js";
import { startTray } from "./tray/index.js";
import { onUpdateCount, startDailyUpdateChecks, updatesKey } from "./updates/index.js";
import { killLeftoverMoonlight, moonlightProcess, syncMoonlightWithSettings } from "./remote/moonlightWebStream.js";
import { initPlayLog, nameUnnamedApps } from "./web/playLog.js";
import { explainPortInUse } from "./portCheck.js";
import { restoreOwner } from "./web/sessions.js";
import { restoreSeats } from "./web/seats.js";
import { sunshineAppName } from "./web/sunshine.js";
import { startGameTracking } from "./web/games.js";
import { startWatchdog } from "./web/watchdog.js";
import { startLockdown } from "./web/lockdown.js";
import { startIdleChecks } from "./web/idle.js";
import { startSeatAdmin } from "./web/seatAdmin.js";
import { runHome } from "./web/routes/home.js";
import { timestampStderr } from "./process/stderrTimestamps.js";
import { useBundledMoonlight } from "./config/bundled.js";
import { IS_WINDOWS, openCommand } from "./platform.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

async function main() {
  timestampStderr();
  const serverDir = path.join(__dirname, "..");
  const dbPath = path.join(serverDir, "luma-arcade.db");
  initDb(dbPath);
  // Installed by an installer: server/dist/main.js -> the install folder.
  const bundled = useBundledMoonlight(path.join(__dirname, "..", ".."));
  if (bundled) console.log(`Using the bundled moonlight-web-stream at ${bundled}`);
  if (!IS_WINDOWS) {
    console.log(
      "Linux support is an early beta: streaming, accounts, turns and guest links should work but are barely tested; " +
        "the PC-side helpers (Home button, lockdown, per-player saves, game tracking) are Windows-only for now."
    );
  }
  const owner = restoreOwner();
  if (owner) console.log(`Game on the PC still belongs to ${owner.name}`);

  const seatsBack = restoreSeats();
  if (seatsBack) console.log(`Restored ${seatsBack} seat holder(s)`);

  initPlayLog();
  // Sunshine's app list, for naming streams (and old unnamed rows).
  void sunshineAppName(0)
    .then(() => nameUnnamedApps(sunshineAppName))
    .catch(() => {});
  const { port } = getAllSettings();

  let httpsPort: number | null = null;
  try {
    const server = await createServer({ port, serverDir });
    httpsPort = server.httpsPort;
    startWatchdog(server.app.log);
    // Lockdown runs a helper on the games desktop (Windows only so far).
    if (IS_WINDOWS) startLockdown(server.app.log);
    startIdleChecks(server.app.log);
    startSeatAdmin(server.app.log);
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "EADDRINUSE") {
      console.error(await explainPortInUse(port));
    }
    throw err;
  }

  listening = true;
  const portalUrl = `http://localhost:${port}`;
  console.log(`LumaArcade listening at ${portalUrl}`);
  if (httpsPort) console.log(`HTTPS for the home network at https://localhost:${httpsPort}`);

  await killLeftoverMoonlight();
  syncMoonlightWithSettings();

  // What's played inside ES-DE; closes a game nobody came back to by
  // closing its window (emulators save on a normal exit) and going back to
  // ES-DE, like the stream page's Home button. (Windows only so far: ES-DE's
  // event scripts and the Home helper are PowerShell.)
  if (IS_WINDOWS) {
    startGameTracking((pid) => runHome({ action: "go", launcher: "es-de", close: true, pid, hwnd: null }, 75_000));
  }

  // Double-clicking the Start Menu shortcut only starts this background
  // server with no window — open the portal automatically so it doesn't
  // look like nothing happened. Skipped during `npm run dev:server` (set
  // via that script) since restarting on every file change would otherwise
  // spam browser tabs. Started at sign-in (--background, the installer's
  // autostart), nobody asked for it: on a streamed desktop it would pop up
  // in front of the game.
  if (process.env.LUMA_DEV !== "1" && !process.argv.includes("--background")) {
    exec(openCommand(portalUrl), () => {});
  }

  // The tray icon is Windows-only; a Linux install runs as a service.
  if (IS_WINDOWS) {
    const tray = startTray({
      portalUrl,
      updatesUrl: `${portalUrl}/updates/#k=${updatesKey}`,
      onQuit: () => {
        moonlightProcess.stop();
        process.exit(0);
      },
    });
    // Once a day the Updates window's check runs by itself; the tray icon
    // gets a dot when something's ready.
    onUpdateCount((count) => tray.setUpdateCount(count));
    startDailyUpdateChecks();
  }
}

// Ctrl+C, and systemd stopping the Linux service.
for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.on(signal, () => {
    moonlightProcess.stop();
    process.exit(0);
  });
}

// A stray error in some background task shouldn't take the whole arcade
// down (and everyone's stream with it): log it and keep running. Only the
// port being taken at startup is fatal, as before.
let listening = false;
function survive(kind: string, err: unknown): void {
  console.error(`[${kind}]`, err);
  if (!listening && (err as NodeJS.ErrnoException)?.code === "EADDRINUSE") process.exit(1);
}
process.on("uncaughtException", (err) => survive("uncaughtException", err));
process.on("unhandledRejection", (err) => survive("unhandledRejection", err));

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
