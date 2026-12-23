import type { FastifyInstance } from "fastify";
import { execFile } from "node:child_process";
import { closeSync, existsSync, fstatSync, openSync, readSync, readdirSync, readFileSync, statfsSync } from "node:fs";
import path from "node:path";
import { promisify } from "node:util";
import { getSetting } from "../../config/settings.js";
import { moonlightProcess } from "../../remote/moonlightWebStream.js";
import { playerStream, status as sessionStatus } from "../sessions.js";
import { requireAdmin, streamUser } from "../streamUser.js";
import { requireAuth } from "../session.js";
import { HOME_SCRIPT, HOME_TASK } from "./home.js";
import { SUNSHINE_HTTPS_PORT, forgetAppListMisses, sunshineHttps } from "../sunshine.js";
import { getActiveInput } from "./input.js";
import { diagnosticsReport, redact } from "../diagnostics.js";
import { IMPORT_PC_GAMES, checkPcGames, importPcGames } from "../pcGames.js";
import { IS_WINDOWS, dataPath } from "../../platform.js";
import { consolesDir } from "../consoles.js";
import { clearAllMemos, memoAsync } from "../memoAsync.js";
import { LINUX_DISKS, LINUX_SUNSHINE_CONFIG_DIR, earlyTestingCheck, encoderCheckLinux, restartSunshineLinux, sunshineRunningLinux, uinputCheck } from "../linuxHost.js";

const run = promisify(execFile);

// Sunshine's default install location; its config and log live here.
const SUNSHINE_CONFIG_DIR = IS_WINDOWS ? "C:\\Program Files\\Sunshine\\config" : LINUX_SUNSHINE_CONFIG_DIR;
const SUNSHINE_HTTP_PORT = 47989;
// The Xbox 360 controller driver: xusb22.sys ships with Windows 10/11 client,
// xusb21.sys comes from Microsoft's standalone package (what Windows Server
// needs, since it ships neither).
const XUSB_DRIVERS = ["xusb22.sys", "xusb21.sys"].map((file) =>
  path.join(process.env.SystemRoot ?? "C:\\Windows", "System32", "drivers", file)
);

type Status = "ok" | "warn" | "error";
export interface HealthCheck {
  id: string;
  label: string;
  status: Status;
  detail: string;
  /** A fix the settings screen offers as a button (POST /api/health/action/:id). */
  action?: { id: string; label: string; confirm?: string };
}

const RESTART_SUNSHINE = {
  id: "restart-sunshine",
  label: "Restart Sunshine",
  confirm: "Restart Sunshine? It takes a few seconds, and anything open on the PC stays open.",
};

async function output(file: string, args: string[]): Promise<string> {
  try {
    const { stdout } = await run(file, args, { windowsHide: true, timeout: 5000 });
    return stdout;
  } catch (err) {
    // qwinsta exits non-zero in some sessions but still prints the table
    return (err as { stdout?: string }).stdout ?? "";
  }
}

// Sunshine starts a new log each day (~100 KB), so this normally reads all of
// it (its startup lines list the encoders); it only caps a runaway log.
const LOG_TAIL_BYTES = 4 * 1024 * 1024;

/** The last ~256 KB of a text file (sunshine.log grows for weeks, and every
 * check only wants its newest lines). Throws if it can't be opened, like readFileSync. */
export function tailFile(file: string, maxBytes = LOG_TAIL_BYTES): string {
  const fd = openSync(file, "r");
  try {
    const size = fstatSync(fd).size;
    const start = Math.max(0, size - maxBytes);
    const buf = Buffer.alloc(size - start);
    let got = 0;
    while (got < buf.length) {
      const n = readSync(fd, buf, got, buf.length - got, start + got);
      if (n === 0) break;
      got += n;
    }
    return buf.toString("utf8", 0, got);
  } finally {
    closeSync(fd);
  }
}

const sunshineLog = () => tailFile(path.join(SUNSHINE_CONFIG_DIR, "sunshine.log"));

function readSunshineConf(): Record<string, string> {
  try {
    const text = readFileSync(path.join(SUNSHINE_CONFIG_DIR, "sunshine.conf"), "utf8");
    const conf: Record<string, string> = {};
    for (const line of text.split(/\r?\n/)) {
      const m = /^\s*([\w]+)\s*=\s*(.*?)\s*$/.exec(line);
      if (m) conf[m[1]] = m[2];
    }
    return conf;
  } catch {
    return {};
  }
}

/** Does Sunshine answer plain HTTP? */
async function sunshineReachable(): Promise<boolean> {
  try {
    const res = await fetch(`http://127.0.0.1:${SUNSHINE_HTTP_PORT}/serverinfo`, {
      signal: AbortSignal.timeout(2000),
    });
    return res.status < 500;
  } catch {
    return false;
  }
}

/** Just the "secure port hung" test (what the watchdog acts on), without
 * checkSunshine's service query and log read. */
export async function sunshineHung(): Promise<boolean> {
  if (!(await sunshineReachable()) || (await sunshineHttps()) !== "hung") return false;
  // Only now (rarely) ask the service manager: a Sunshine that answers while
  // its service is stopped or mid-restart isn't the service hanging.
  return IS_WINDOWS
    ? /STATE\s*:\s*\d+\s+RUNNING/.test(await output("sc.exe", ["query", "SunshineService"]))
    : await sunshineRunningLinux();
}

/** Sunshine's plain HTTP port doesn't answer: its service is stopped, or it
 * is stuck or still starting (the watchdog only acts after 3 checks in a
 * row, which rules out the starting). */
export async function sunshineDown(): Promise<boolean> {
  return !(await sunshineReachable());
}

export async function checkSunshine(): Promise<HealthCheck[]> {
  const running = IS_WINDOWS
    ? /STATE\s*:\s*\d+\s+RUNNING/.test(await output("sc.exe", ["query", "SunshineService"]))
    : await sunshineRunningLinux();

  const reachable = await sunshineReachable();

  // Sunshine's HTTPS side can hang on its own (TLS handshakes never finish)
  // while plain HTTP still answers: Moonlight then shows the PC as offline.
  const https = running && reachable ? await sunshineHttps() : null;
  const checks: HealthCheck[] = [
    {
      id: "sunshine",
      label: "Sunshine",
      status: running && reachable && https !== "hung" ? "ok" : "error",
      detail: !running
        ? IS_WINDOWS ? "SunshineService isn't running" : "Sunshine isn't running (systemctl --user start sunshine, or start it from your desktop)"
        : !reachable
          ? `Service running but not answering on port ${SUNSHINE_HTTP_PORT}`
          : https === "hung"
            ? `Stuck: its secure port ${SUNSHINE_HTTPS_PORT} doesn't answer, so the PC shows as offline in the arcade. Restart Sunshine (when nobody is playing) to fix it.`
            : https === "unpaired"
              ? "Service running and answering (no paired client to test its secure port with)"
              : "Service running and answering",
      action: running ? RESTART_SUNSHINE : undefined,
    },
  ];

  // Sunshine logs which hardware encoders it found at startup.
  try {
    const log = sunshineLog();
    // Sunshine re-probes (and re-logs) its encoders on some reconnects
    const found = [...new Set([...log.matchAll(/Found (\S+) encoder: (\S+)/g)].map((m) => `${m[1]} (${m[2]})`))];
    checks.push({
      id: "encoder",
      label: "Video encoder",
      status: found.length > 0 ? "ok" : "warn",
      detail: found.length > 0 ? found.join(", ") : "No encoder listed in Sunshine's current log yet",
    });
  } catch {}

  return checks;
}

/** A paired client's certificate and key from moonlight-web-stream, which
 * Sunshine wants before it answers on HTTPS. */
/** A freshly installed driver sits in the driver store until the first
 * matching device appears; only then is its .sys copied into drivers\. */
function xusbInDriverStore(): boolean {
  const store = path.join(process.env.SystemRoot ?? "C:\\Windows", "System32", "DriverStore", "FileRepository");
  try {
    return readdirSync(store).some((dir) => /^xusb2[12]\.inf_amd64_/i.test(dir));
  } catch {
    return false;
  }
}

function checkControllers(): HealthCheck {
  const gamepad = (readSunshineConf().gamepad ?? "auto").toLowerCase();
  const hasXusb = XUSB_DRIVERS.some((file) => existsSync(file)) || xusbInDriverStore();
  const needsXusb = gamepad === "auto" || gamepad === "x360";

  if (needsXusb && !hasXusb) {
    return {
      id: "controllers",
      label: "Virtual controllers",
      status: "error",
      detail: `Sunshine emulates Xbox 360 pads (gamepad = ${gamepad}) but the Xbox 360 driver (xusb21/xusb22.sys) isn't installed, so games won't see them. Install it, or set gamepad = ds4.`,
    };
  }
  return {
    id: "controllers",
    label: "Virtual controllers",
    status: gamepad === "ds4" && !hasXusb ? "warn" : "ok",
    detail:
      gamepad === "ds4" && !hasXusb
        ? "Emulating PS4 controllers (works in ES-DE/RetroArch). Xbox-only PC games need the Xbox 360 driver."
        : `Emulating ${gamepad} controllers${hasXusb ? ", Xbox 360 driver installed" : ""}`,
  };
}

async function checkConsoleSession(): Promise<HealthCheck> {
  const table = await output("qwinsta.exe", []);
  // e.g. ">console           Arcade                    1  Active"
  const line = table.split(/\r?\n/).find((l) => /^\s*>?console\s/i.test(l));
  const m = line && /^\s*>?console\s+(\S+)?\s+(\d+)\s+(\w+)/i.exec(line);
  const user = m?.[1];
  const state = m?.[3] ?? "unknown";

  if (!user || /^\d+$/.test(user)) {
    return {
      id: "console",
      label: "Console login",
      status: "error",
      detail:
        "Nobody is logged into the PC's console, so Sunshine can't capture the screen or launch apps. Log in locally, or reconnect with mstsc /admin.",
    };
  }
  return {
    id: "console",
    label: "Console login",
    status: state.toLowerCase() === "active" ? "ok" : "warn",
    detail: `${user} is logged in (${state})`,
  };
}

async function checkEsDe(): Promise<HealthCheck> {
  const list = await output("tasklist.exe", ["/FI", "IMAGENAME eq ES-DE.exe", "/NH"]);
  const running = /ES-DE\.exe/i.test(list);
  return {
    id: "esde",
    label: "ES-DE",
    // Not running is normal: Sunshine launches it when a stream starts.
    status: "ok",
    detail: running ? "Running" : "Not running (Sunshine starts it when you connect)",
  };
}

// MttVDD reads its mode list from here; Sunshine switches that virtual display
// to whatever size the stream client asks for.
const VDD_SETTINGS = "C:\\VirtualDisplayDriver\\vdd_settings.xml";

/** Every "WxH@Hz" mode the driver offers: each <resolution> at its own
 * refresh rate, plus the <g_refresh_rate>s, which apply to every size. */
function parseDriverModes(xml: string): { modes: Set<string>; sizes: number } {
  const entries = [
    ...xml.matchAll(/<width>(\d+)<\/width>\s*<height>(\d+)<\/height>\s*<refresh_rate>(\d+)<\/refresh_rate>/g),
  ];
  const globalRates = [...xml.matchAll(/<g_refresh_rate>(\d+)<\/g_refresh_rate>/g)].map((m) => m[1]);
  const modes = new Set<string>();
  const sizes = new Set<string>();
  for (const [, w, h, hz] of entries) {
    sizes.add(`${w}x${h}`);
    for (const rate of [hz, ...globalRates]) modes.add(`${w}x${h}@${rate}`);
  }
  return { modes, sizes: sizes.size };
}

/** Every "WxH@Hz" the stream client can request: each STREAM_MODES size at
 * each HOST_FPS rate up to that size's own limit. */
function parseClientModes(source: string): string[] {
  const list = /const STREAM_MODES = \[([\s\S]*?)\];/.exec(source)?.[1] ?? "";
  const rates = (/const HOST_FPS = \[([^\]]*)\]/.exec(source)?.[1] ?? "60").split(",").map(Number);
  const modes: string[] = [];
  for (const [, w, h, max] of list.matchAll(/\[(\d+),\s*(\d+)(?:,\s*(\d+))?\]/g)) {
    for (const rate of rates) {
      if (rate <= Number(max ?? 60)) modes.push(`${w}x${h}@${rate}`);
    }
  }
  return modes;
}

// Get-PnpDevice is slow, so its answer is kept for a minute.
const vddStatus = memoAsync(60_000, () =>
  output("powershell.exe", [
    "-NoProfile",
    "-Command",
    "Get-PnpDevice -FriendlyName '*VDD by MTT*' -ErrorAction SilentlyContinue | ForEach-Object Status",
  ])
);

/** The virtual display Sunshine captures: its monitor has to be plugged in
 * (a bad vdd_settings.xml makes the driver drop it, leaving nothing to
 * stream), and it has to offer every size the stream client can ask for. */
async function checkVirtualDisplay(): Promise<HealthCheck> {
  const label = "Virtual display";
  const ps = await vddStatus();
  const statuses = ps.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
  if (statuses.length === 0) {
    return { id: "vdd", label, status: "error", detail: "Virtual Display Driver isn't installed" };
  }
  if (!statuses.includes("OK")) {
    return {
      id: "vdd",
      label,
      status: "error",
      detail: `Virtual monitor isn't plugged in (${statuses.join(", ")}) - check ${VDD_SETTINGS}, then restart the driver: pnputil /restart-device ROOT\\DISPLAY\\0000`,
    };
  }

  let driver: { modes: Set<string>; sizes: number };
  try {
    driver = parseDriverModes(readFileSync(VDD_SETTINGS, "utf8"));
  } catch {
    return { id: "vdd", label, status: "warn", detail: `Connected, but ${VDD_SETTINGS} is missing - only the driver's built-in 16:9 sizes are available` };
  }

  // The sizes/frame rates moonlight-web-stream's client can ask for.
  const exe = getSetting("moonlightWebStreamPath");
  let clientModes: string[] = [];
  try {
    clientModes = parseClientModes(readFileSync(path.join(path.dirname(exe), "static", "stream", "size.js"), "utf8"));
  } catch {}
  const missing = clientModes.filter((mode) => !driver.modes.has(mode));
  if (missing.length > 0) {
    return {
      id: "vdd",
      label,
      status: "warn",
      detail: `Connected, but missing modes the stream client may ask for: ${missing.join(", ")} - add them to ${VDD_SETTINGS}`,
    };
  }
  return {
    id: "vdd",
    label,
    status: "ok",
    detail: `Connected, ${driver.sizes} screen sizes, up to ${Math.max(...[...driver.modes].map((m) => Number(m.split("@")[1])))} Hz`,
  };
}

/** Runs moonlight-web-stream's ICE server script exactly as it does at
 * stream start, and reports whether it hands out a TURN relay (needed on
 * networks that block direct connections) or only STUN. */
// The relay rarely changes and the script is slow, so keep the answer for 5 minutes.
const checkTurn = memoAsync(300_000, checkTurnNow);

async function checkTurnNow(): Promise<HealthCheck> {
  const exe = getSetting("moonlightWebStreamPath");
  const script = exe && path.join(path.dirname(exe), "server", "turn_ice_script.bat");
  if (!script || !existsSync(script)) {
    return { id: "turn", label: "Remote play relay", status: "warn", detail: "No TURN script found next to moonlight-web-stream" };
  }

  let servers: { urls: string[] }[] = [];
  let failure = "";
  try {
    const { stdout, stderr } = await run("cmd.exe", ["/c", script], {
      cwd: path.dirname(exe),
      windowsHide: true,
      timeout: 15000,
    });
    servers = JSON.parse(stdout);
    failure = stderr.trim();
  } catch (err) {
    failure = (err as Error).message;
  }

  if (servers.some((s) => s.urls.some((u) => u.startsWith("turn")))) {
    return { id: "turn", label: "Remote play relay", status: "ok", detail: "Cloudflare TURN credentials issued" };
  }
  return {
    id: "turn",
    label: "Remote play relay",
    status: "warn",
    detail: failure
      ? `TURN unavailable (${failure}), streams will use direct connections only`
      : "No TURN key set in moonlight-web-stream's server/cloudflare_turn.json - streams may fail on mobile data or strict networks",
  };
}

async function checkMoonlight(): Promise<HealthCheck> {
  const port = getSetting("moonlightWebStreamPort");
  let reachable = false;
  try {
    const res = await fetch(`http://127.0.0.1:${port}/`, { signal: AbortSignal.timeout(1500) });
    reachable = res.status < 500;
  } catch {}
  const lastError = moonlightProcess.getLastError();
  return {
    id: "moonlight",
    label: "moonlight-web-stream",
    status: reachable ? "ok" : "error",
    detail: reachable
      ? "Answering"
      : `${moonlightProcess.isRunning() ? "Running but not answering" : "Not running"}${lastError ? ` - ${lastError}` : ""}`,
  };
}

/** Whether someone is streaming right now, from Sunshine's connect/disconnect
 * log lines (its own API needs its separate admin login). */
function checkStream(): HealthCheck {
  let last: RegExpMatchArray | undefined;
  try {
    const log = sunshineLog();
    // Quitting from the client ends the session without a CLIENT
    // DISCONNECTED line; Sunshine restoring the display marks the end then.
    last = [
      ...log.matchAll(
        /^\[[\d-]+ (\d{2}:\d{2}):[\d.]+\]: Info: (CLIENT CONNECTED|CLIENT DISCONNECTED|Trying to revert applied display device settings)/gm
      ),
    ].at(-1);
  } catch {}
  const detail = !last
    ? "No stream since Sunshine last started"
    : last[2] === "CLIENT CONNECTED"
      ? `Someone is streaming now (since ${last[1]})`
      : `No active stream (last one ended ${last[1]})`;
  return { id: "stream", label: "Stream", status: "ok", detail };
}

/** Sunshine sizes the virtual screen to the stream, but a game in exclusive
 * fullscreen can switch it to another size mid-stream (FIFA 23 went to 4K
 * under a 1080p stream, 2026-09-29): every frame is then rendered at the
 * game's size and scaled down by the encoder, which costs the GPU dearly. */
export function screenSizeCheck(streamSize: string | null, screenSize: string | null, game: string | null): HealthCheck {
  const label = "Game screen size";
  if (!streamSize) return { id: "screen-size", label, status: "ok", detail: "Nobody is streaming" };
  if (!screenSize || screenSize === streamSize) {
    return { id: "screen-size", label, status: "ok", detail: `The PC's screen matches the stream (${streamSize})` };
  }
  const who = game ?? "The game";
  return {
    id: "screen-size",
    label,
    status: "warn",
    detail: `${who} switched the PC's screen to ${screenSize} under a ${streamSize} stream - set it to borderless window (or ${streamSize}) in its settings`,
  };
}

async function checkScreenSize(): Promise<HealthCheck> {
  const stream = playerStream();
  const streamSize = stream ? `${stream.width}x${stream.height}` : null;
  let screenSize: string | null = null;
  let game: string | null = null;
  if (streamSize) {
    try {
      const log = sunshineLog();
      screenSize = [...log.matchAll(/Info: Desktop resolution \[(\d+x\d+)\]/g)].at(-1)?.[1] ?? null;
    } catch {}
    if (screenSize && screenSize !== streamSize) {
      const active = await getActiveInput().catch(() => null);
      game = active?.title ?? active?.process?.replace(/\.exe$/i, "") ?? null;
    }
  }
  return screenSizeCheck(streamSize, screenSize, game);
}

const GB = 1024 ** 3;
// The system drive, the drive with ES-DE's ROMs/emulators/BIOS, and the
// separate disk the nightly save backup (below) writes to.
const DISKS = [
  { root: "C:\\", use: "system" },
  { root: "G:\\", use: "games" },
  { root: "E:\\", use: "save backups" },
];

/** "C:" on Windows, the folder on Linux. */
const diskName = (root: string) => (IS_WINDOWS ? root.slice(0, 2) : root);

export function checkDiskSpace(disks = IS_WINDOWS ? DISKS : LINUX_DISKS): HealthCheck {
  const parts: string[] = [];
  let status: Status = "ok";
  for (const { root, use } of disks) {
    try {
      const s = statfsSync(root);
      const free = s.bavail * s.bsize;
      const pct = (free / (s.blocks * s.bsize)) * 100;
      // Emulators write shader caches and saves as they go; a full games
      // drive shows up as crashes, not as a clear "disk full" error.
      if (free < 5 * GB || pct < 3) status = "error";
      else if ((pct < 10 || free < 20 * GB) && status === "ok") status = "warn";
      parts.push(`${diskName(root)} (${use}) ${Math.round(free / GB)} GB free, ${Math.round(pct)}%`);
    } catch {
      parts.push(`${diskName(root)} (${use}) not found`);
      if (status === "ok") status = "warn";
    }
  }
  return { id: "disk", label: "Disk space", status, detail: parts.join(" · ") };
}

// ES-DE's emulators folder and the account ES-DE (and so every emulator)
// runs as; emulators that aren't in portable mode keep data in its profile.
const EMULATORS = "G:\\ES-DE\\Emulators";
const ARCADE_ROAMING = "C:\\Users\\Arcade\\AppData\\Roaming";

function iniValue(file: string, key: string): string | undefined {
  try {
    const m = new RegExp(`^\\s*${key}\\s*=\\s*(.+?)\\s*$`, "m").exec(readFileSync(file, "utf8"));
    return m?.[1].replace(/^'(.*)'$/, "$1");
  } catch {
    return undefined;
  }
}

function nonEmptyDir(dir: string): boolean {
  try {
    return readdirSync(dir).length > 0;
  } catch {
    return false;
  }
}

/** The BIOS/firmware/key files each console's emulator can't start games
 * without, checked where that emulator is actually configured to look. */
function checkBiosFiles(): HealthCheck {
  const pcsx2Ini = path.join(EMULATORS, "PCSX2-Qt", "inis", "PCSX2.ini");
  const pcsx2Dir = iniValue(pcsx2Ini, "Bios");
  const pcsx2File = iniValue(pcsx2Ini, "BIOS");
  const xemuToml = path.join(ARCADE_ROAMING, "xemu", "xemu", "xemu.toml");
  const xemuFiles = ["bootrom_path", "flashrom_path", "hdd_path"].map((k) => iniValue(xemuToml, k));

  const required: [string, boolean][] = [
    ["PS1 BIOS", nonEmptyDir(path.join(EMULATORS, "duckstation", "bios"))],
    ["PS2 BIOS", !!pcsx2Dir && !!pcsx2File && existsSync(path.join(pcsx2Dir, pcsx2File))],
    ["PS3 firmware", existsSync(path.join(EMULATORS, "RPCS3", "dev_flash", "vsh", "module", "vsh.self"))],
    ["Vita firmware", existsSync(path.join(EMULATORS, "Vita3K", "vs0", "vsh"))],
    ["Switch keys", existsSync(path.join(EMULATORS, "eden", "user", "keys", "prod.keys"))],
    ["Switch firmware", nonEmptyDir(path.join(EMULATORS, "eden", "user", "nand", "system", "Contents", "registered"))],
    ["Xbox BIOS", xemuFiles.every((f) => !!f && existsSync(f))],
    ["Wii U keys", existsSync(path.join(ARCADE_ROAMING, "Cemu", "keys.txt"))],
  ];
  const missing = required.filter(([, ok]) => !ok).map(([name]) => name);
  return {
    id: "bios",
    label: "BIOS & firmware",
    status: missing.length ? "warn" : "ok",
    detail: missing.length
      ? `Missing: ${missing.join(", ")} - games for those systems won't start`
      : `All present (${required.map(([name]) => name).join(", ")})`,
  };
}

// Written by E:\GameSaveBackups\backup-saves.ps1 ("Game Save Backup" task)
const BACKUP_STATUS = "E:\\GameSaveBackups\\last-run.json";

const BACKUP_TASK = "Game Save Backup";
/** schtasks' Last Result for a task that has never run (0x41303). */
const TASK_NEVER_RAN = 267011;

/** The scheduled task's own "Last Result" (0 = success). */
const backupTaskResult = memoAsync(60_000, backupTaskResultNow);

async function backupTaskResultNow(): Promise<{ exists: boolean; code: number | null }> {
  const out = await output("schtasks.exe", ["/query", "/tn", BACKUP_TASK, "/v", "/fo", "LIST"]);
  if (!/TaskName:/i.test(out)) return { exists: false, code: null };
  const m = /Last Result:\s*(-?\d+)/i.exec(out);
  return { exists: true, code: m ? Number(m[1]) : null };
}

export async function checkSaveBackup(): Promise<HealthCheck> {
  const [task, base] = [await backupTaskResult(), readBackupStatus()];
  if (!task.exists) {
    return { ...base, status: "warn", detail: `The scheduled task "${BACKUP_TASK}" is missing, so saves aren't being backed up. ${base.detail}` };
  }
  if (task.code !== null && task.code !== 0 && task.code !== TASK_NEVER_RAN) {
    return { ...base, status: "error", detail: `The last nightly run failed (exit code ${task.code}). ${base.detail}` };
  }
  return base;
}

/** What backup-saves.ps1 itself reported about its last run. */
function readBackupStatus(): HealthCheck {
  try {
    const run = JSON.parse(readFileSync(BACKUP_STATUS, "utf8").replace(/^\uFEFF/, "")) as {
      time: string;
      failed: string[] | string | null;
      sizeMB: number;
    };
    const hours = (Date.now() - new Date(run.time).getTime()) / 3_600_000;
    const failed = ([] as string[]).concat(run.failed ?? []);
    const age = hours < 1 ? "under an hour" : hours < 48 ? `${Math.round(hours)} hours` : `${Math.round(hours / 24)} days`;
    return {
      id: "backup",
      label: "Save backup",
      // nightly at 4am, so anything past a day and a half means runs are failing
      status: failed.length || hours > 36 ? "warn" : "ok",
      detail: failed.length
        ? `Last backup ${age} ago couldn't copy: ${failed.join(", ")}`
        : `Last backup ${age} ago (${run.sizeMB} MB)${hours > 36 ? " - the nightly task isn't running" : ""}`,
    };
  } catch {
    return {
      id: "backup",
      label: "Save backup",
      status: "warn",
      detail: "No save backup has run yet (scheduled task \"Game Save Backup\")",
    };
  }
}

// Per-player saves (host/profiles.ps1, a prep-cmd on Sunshine's ES-DE app).
const PROFILES_SCRIPT = dataPath("profiles.ps1");
const PROFILES_DIR = dataPath("profiles");

function checkPlayerSaves(): HealthCheck {
  const label = "Player saves";
  let apps = "";
  try {
    apps = readFileSync(path.join(SUNSHINE_CONFIG_DIR, "apps.json"), "utf8");
  } catch {}
  // Sunshine runs profiles.ps1 itself, or through stream-start.ps1 -Port
  // (which runs it first).
  if (!/profiles\.ps1|stream-start\.ps1[^"]*-Port/i.test(apps)) {
    return { id: "profiles", label, status: "ok", detail: "Off: everyone shares one set of saves (host/README.md explains how to give each player their own)" };
  }
  if (!existsSync(PROFILES_SCRIPT)) {
    return { id: "profiles", label, status: "error", detail: `Sunshine runs ${PROFILES_SCRIPT}, but it isn't there - ES-DE may not start` };
  }
  let current = "nobody yet";
  try {
    const state = JSON.parse(readFileSync(path.join(PROFILES_DIR, "state.json"), "utf8").replace(/^\uFEFF/, "")) as { name?: string };
    if (state.name) current = state.name;
  } catch {}
  // The last switch's log lines: anything that went wrong shows here.
  let problem = "";
  try {
    const lines = readFileSync(path.join(PROFILES_DIR, "profiles.log"), "utf8").trim().split(/\r?\n/);
    const lastSwitch = lines.map((l) => /Switching saves/.test(l)).lastIndexOf(true);
    problem = lines.slice(Math.max(0, lastSwitch)).find((l) => /Failed|couldn't|left alone|still running/i.test(l)) ?? "";
  } catch {}
  return {
    id: "profiles",
    label,
    status: problem ? "warn" : "ok",
    detail: problem
      ? `Last switch had a problem: ${problem.replace(/^\S+ \S+ /, "")}`
      : `On: each player has their own saves and ES-DE favorites. Loaded now: ${current}'s`,
  };
}

// The Xbox and PlayStation tiles (installer/scripts/install-consoles.ps1).
function checkConsoleTiles(): HealthCheck {
  let apps = "";
  try {
    apps = readFileSync(path.join(SUNSHINE_CONFIG_DIR, "apps.json"), "utf8");
  } catch {}
  let log = "";
  try {
    log = readFileSync(path.join(consolesDir(), "consoles.log"), "utf8");
  } catch {}
  const programs = process.env.ProgramFiles || "C:\\Program Files";
  const programs86 = process.env["ProgramFiles(x86)"] || "C:\\Program Files (x86)";
  return consoleTilesCheck({
    apps,
    script: existsSync(dataPath("console-play.ps1")),
    edge: [programs86, programs].some((dir) => existsSync(path.join(dir, "Microsoft", "Edge", "Application", "msedge.exe"))),
    chiaki: existsSync(path.join(programs, "chiaki-ng", "chiaki.exe")),
    log,
  });
}

export function consoleTilesCheck(on: { apps: string; script: boolean; edge: boolean; chiaki: boolean; log: string }): HealthCheck {
  const row = { id: "consoles", label: "Xbox and PlayStation" };
  const xbox = /console-play\.ps1 -Console xbox/i.test(on.apps);
  const playstation = /console-play\.ps1 -Console playstation/i.test(on.apps);
  if (!xbox && !playstation) return { ...row, status: "ok", detail: "Off: no Xbox or PlayStation tile on this PC. Run Setup again to add them" };
  const missing = [
    on.script ? null : "console-play.ps1",
    xbox && !on.edge ? "Microsoft Edge (Xbox opens in it)" : null,
    playstation && !on.chiaki ? "chiaki-ng (PlayStation opens in it)" : null,
  ].filter(Boolean);
  if (missing.length) return { ...row, status: "error", detail: `Missing ${missing.join(" and ")}. Run Setup again to put it back` };
  // The last time one was opened: anything that went wrong shows here.
  const lines = on.log.trim().split(/\r?\n/);
  const last = lines.map((l) => /\] opening for user-/.test(l)).lastIndexOf(true);
  const problem = lines.slice(Math.max(0, last)).find((l) => /couldn't|not installed|giving up|still in place|no Microsoft Edge/i.test(l));
  if (problem) return { ...row, status: "warn", detail: `Last time: ${problem.replace(/^\S+ /, "")}` };
  const names = [xbox && "Xbox", playstation && "PlayStation"].filter(Boolean).join(" and ");
  return { ...row, status: "ok", detail: `${names} ready. Each account signs in with its own` };
}

/** The stream page's Home button needs its scheduled task and script on the
 * host (see routes/home.ts). */
async function checkHomeHelper(): Promise<HealthCheck> {
  const task = await output("schtasks.exe", ["/query", "/tn", HOME_TASK, "/fo", "LIST"]);
  const hasTask = /TaskName:/i.test(task);
  const hasScript = existsSync(HOME_SCRIPT);
  const missing = [
    hasTask ? null : "scheduled task LumaArcade\\Home",
    hasScript ? null : HOME_SCRIPT,
  ].filter(Boolean);
  return {
    id: "home",
    label: "Home button",
    status: missing.length ? "warn" : "ok",
    detail: missing.length
      ? `Not set up, missing ${missing.join(" and ")} (see moonlight-web-stream host/README.md)`
      : "Ready to switch back to ES-DE / Steam Big Picture",
  };
}

/** One-shot diagnosis of everything outside LumaArcade that has to be right
 * for a stream to work - the checks that used to mean digging through
 * Sunshine/ES-DE logs and Device Manager by hand. In the order the settings
 * screen shows them (also in the diagnostics report, web/diagnostics.ts). */
export async function hostChecks(): Promise<HealthCheck[]> {
  if (!IS_WINDOWS) return linuxHostChecks();
  const results = await Promise.all([
    checkSunshine(),
    checkMoonlight(),
    checkConsoleSession(),
    checkEsDe(),
    checkTurn(),
    checkVirtualDisplay(),
    checkHomeHelper(),
    checkSaveBackup(),
    checkScreenSize(),
    checkPcGames(),
  ]);
  const [sunshine, moonlight, consoleSession, esde, turn, virtualDisplay, home, backup, screenSize, pcGames] = results;
  return [
    checkStream(),
    ...sunshine,
    moonlight,
    virtualDisplay,
    screenSize,
    checkControllers(),
    consoleSession,
    esde,
    pcGames,
    checkConsoleTiles(),
    home,
    turn,
    checkBiosFiles(),
    checkDiskSpace(),
    backup,
    checkPlayerSaves(),
  ];
}

/** Host health on Linux (early testing): what applies there so far. */
async function linuxHostChecks(): Promise<HealthCheck[]> {
  const [sunshine, moonlight, encoder] = await Promise.all([checkSunshine(), checkMoonlight(), encoderCheckLinux()]);
  return [earlyTestingCheck(), checkStream(), ...sunshine, moonlight, encoder, uinputCheck(), checkDiskSpace()];
}

// hostChecks spawns ~10 processes (and calls the Cloudflare TURN API), so
// requests share one run: a result is reused while it's fresh, and
// overlapping requests wait on the same run.
let hostCache: { at: number; value: HealthCheck[] } | null = null;
let hostInflight: Promise<HealthCheck[]> | null = null;
let hostCacheGen = 0;

/** hostChecks, reusing a result up to maxAgeMs old. The result is the
 * unredacted one; apply checksFor() per user afterwards. */
export function cachedHostChecks(maxAgeMs: number, compute = hostChecks, now = Date.now): Promise<HealthCheck[]> {
  if (hostCache && now() - hostCache.at < maxAgeMs) return Promise.resolve(hostCache.value);
  if (!hostInflight) {
    const gen = hostCacheGen;
    const run = compute()
      .then((value) => {
        // (not kept if a fix ran while it was working: it may predate the fix)
        if (gen === hostCacheGen) hostCache = { at: now(), value };
        return value;
      })
      .finally(() => {
        if (hostInflight === run) hostInflight = null;
      });
    hostInflight = run;
  }
  return hostInflight;
}

/** Forget the saved host checks (after something changed on the host),
 * and let Sunshine's app list be asked for again (new PC games, a restart). */
export function invalidateHostChecks(): void {
  hostCache = null;
  hostInflight = null;
  clearAllMemos();
  hostCacheGen++;
  forgetAppListMisses();
}

const PLAYER_CHECKS_MS = 30_000;
const ADMIN_CHECKS_MS = 12_000;

/** What a player sees on Host health: admins get it all, everyone else gets
 * the checks with names and addresses taken out (like Copy diagnostics). */
export function checksFor(checks: HealthCheck[], admin: boolean, names?: string[]): HealthCheck[] {
  if (admin) return checks;
  return checks.map((c) => ({ ...c, label: redact(c.label, names), detail: redact(c.detail, names) }));
}

export async function registerHealthRoutes(app: FastifyInstance) {
  // For uptime monitors (the glitch-dashboard checks every 15 s): cheap, no
  // sign-in, and kept out of the log - loading the whole arcade page for
  // that wrote ~20k log lines a day. 503 when the stream site is down.
  app.get("/api/health", { logLevel: "silent" }, async (_req, reply) => {
    const stream = moonlightProcess.isRunning();
    return reply.code(stream ? 200 : 503).send({ ok: stream });
  });

  // Everyone signed in can look (and copy diagnostics for a bug report);
  // only admins can press the fixes, and only admins see names and addresses.
  app.get("/api/health/host", { preHandler: requireAuth, logLevel: "warn" }, async (req) => {
    const admin = !!(await streamUser(req))?.admin;
    return { checks: checksFor(await cachedHostChecks(admin ? ADMIN_CHECKS_MS : PLAYER_CHECKS_MS), admin), canFix: admin };
  });

  /** Host health's "Copy diagnostics": text to paste into a GitHub issue. */
  app.get("/api/health/diagnostics", { preHandler: requireAuth, logLevel: "warn" }, async (req) => {
    const admin = !!(await streamUser(req))?.admin;
    return { text: await diagnosticsReport(() => cachedHostChecks(admin ? ADMIN_CHECKS_MS : PLAYER_CHECKS_MS)) };
  });

  // Fixes offered next to a check (HealthCheck.action).
  app.post<{ Params: { id: string } }>("/api/health/action/:id", { preHandler: requireAdmin }, async (req, reply) => {
    if (req.params.id === IMPORT_PC_GAMES.id) {
      try {
        await importPcGames();
        invalidateHostChecks();
        return { ok: true, message: "Importing PC games - Check again in a minute" };
      } catch (err) {
        return reply.code(500).send({ error: `Couldn't start the import: ${(err as Error).message}` });
      }
    }
    if (req.params.id !== RESTART_SUNSHINE.id) return reply.code(404).send({ error: "No such action" });
    if (sessionStatus(null).streaming) {
      return reply.code(409).send({ error: "Someone is streaming right now; restarting Sunshine would drop them. Try again when they're done." });
    }
    try {
      await restartSunshine();
      invalidateHostChecks();
      return { ok: true, message: "Sunshine restarted" };
    } catch (err) {
      return reply.code(500).send({ error: `Couldn't restart Sunshine: ${(err as Error).message}` });
    }
  });
}

/** Restarts SunshineService (anything open on the PC stays open). */
export async function restartSunshine(): Promise<void> {
  try {
    if (!IS_WINDOWS) return await restartSunshineLinux();
    await run("powershell.exe", ["-NoProfile", "-Command", "Restart-Service SunshineService -Force -ErrorAction Stop"], {
      windowsHide: true,
      timeout: 60_000,
    });
  } catch (err) {
    const e = err as { stderr?: string; message: string };
    throw new Error((e.stderr || e.message).trim().split(/\r?\n/)[0]);
  }
}
