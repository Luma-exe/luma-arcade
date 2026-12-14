import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { ManagedProcess } from "../process/managedProcess.js";
import { IS_WINDOWS } from "../platform.js";
import { getSetting } from "../config/settings.js";
import { MOONLIGHT_LOG_RULES } from "../process/logFilter.js";

/** Shared between here (the launch args) and web/routes/moonlight.ts (the
 * reverse-proxy prefix) so the two can't drift out of sync — they did once,
 * when this file passed a plain --port flag moonlight-web-stream doesn't
 * have and the prefix was hardcoded separately in the route file. */
export const MOONLIGHT_PATH_PREFIX = "/stream";

/** moonlight-web-stream (github.com/MrCreativ3001/moonlight-web-stream) is a
 * separately-built/installed Rust+web server that speaks the Moonlight
 * protocol to a Sunshine host and serves its own browser client. It isn't a
 * library we can import — LumaArcade manages it as a child process (same
 * pattern the old cloudflared/coturn integration used) and reverse-proxies
 * to it once it's up, see web/routes/moonlight.ts. */
export const moonlightProcess = new ManagedProcess(
  () => getSetting("moonlightWebStreamPath"),
  "moonlight-web-stream",
  MOONLIGHT_LOG_RULES
);

export function syncMoonlightWithSettings(): void {
  const enabled = getSetting("moonlightAutoStart");
  const path = getSetting("moonlightWebStreamPath");
  const port = getSetting("moonlightWebStreamPort");

  if (enabled && path) {
    if (!moonlightProcess.isRunning()) {
      // Confirmed against the real moonlight-web-stream CLI (`--help`):
      // there is no --port flag, only --bind-address (host:port) and
      // --path-prefix. The previous ["--port", ...] args were silently
      // wrong — the process either failed to start or ignored the flag
      // depending on build, which is why this had to be launched manually
      // outside LumaArcade on at least one real deployment.
      moonlightProcess.start([
        "--bind-address",
        `127.0.0.1:${port}`,
        "--path-prefix",
        MOONLIGHT_PATH_PREFIX,
      ]);
    }
  } else {
    moonlightProcess.stop();
  }
}

const run = promisify(execFile);

/** At startup, ends web-server.exe / streamer.exe left running from the last
 * time (a crash or a restart that didn't stop them): they hold moonlight's
 * port and the streamer's, so the new copy couldn't start. Only ones whose
 * file is inside the configured moonlight-web-stream folder. Windows only.
 * Returns the process ids it ended. */
export async function killLeftoverMoonlight(): Promise<number[]> {
  const exe = getSetting("moonlightWebStreamPath");
  if (!IS_WINDOWS || !exe || moonlightProcess.isRunning()) return [];
  const script =
    "$dir = [IO.Path]::GetDirectoryName($env:LUMA_MWS_EXE).TrimEnd('\\') + '\\'; " +
    "Get-CimInstance Win32_Process -Filter \"Name='web-server.exe' OR Name='streamer.exe'\" | " +
    "Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($dir, [StringComparison]::OrdinalIgnoreCase) } | " +
    "ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue; $_.ProcessId }";
  try {
    const { stdout } = await run("powershell.exe", ["-NoProfile", "-Command", script], {
      windowsHide: true,
      timeout: 15_000,
      env: { ...process.env, LUMA_MWS_EXE: exe },
    });
    const pids = stdout.split(/\s+/).map(Number).filter((n) => Number.isSafeInteger(n) && n > 0);
    if (pids.length) console.log(`[moonlight-web-stream] ended leftover processes from before: ${pids.join(", ")}`);
    return pids;
  } catch (err) {
    console.error("[moonlight-web-stream] couldn't look for leftover processes:", (err as Error).message);
    return [];
  }
}

/** Does moonlight-web-stream's page answer? (Any answer but a server error.) */
export async function moonlightAnswers(): Promise<boolean> {
  try {
    const res = await fetch(`http://127.0.0.1:${getSetting("moonlightWebStreamPort")}${MOONLIGHT_PATH_PREFIX}/`, {
      signal: AbortSignal.timeout(3000),
    });
    return res.status < 500;
  } catch {
    return false;
  }
}

/** Stops it and starts it again with the current settings. */
export async function restartMoonlight(): Promise<void> {
  await moonlightProcess.stopAndWait();
  syncMoonlightWithSettings();
}
