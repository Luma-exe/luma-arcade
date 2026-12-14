import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import path from "node:path";
import { LineFilter } from "./logFilter.js";
import { looksLikeError, recordProblem } from "../web/diagnostics.js";

/** A run that lasts this long counts as healthy: the crash count resets. */
const STABLE_MS = 60_000;

/** Generic spawn/log/stop wrapper reused for every long-lived child process
 * this app manages (currently just moonlight-web-stream). */
export class ManagedProcess {
  private child: ChildProcessWithoutNullStreams | undefined;
  private stopping = false;
  private restartTimer: NodeJS.Timeout | undefined;
  private crashCount = 0;
  /** Resets crashCount once this run has stayed up long enough. */
  private stableTimer: NodeJS.Timeout | undefined;
  private lastArgs: string[] = [];
  private lastError: string | undefined;

  /** `binary` may be a fixed command name (resolved via PATH at spawn time,
   * same as before) or a function returning one — useful when the real
   * install location needs to be probed at spawn time rather than baked in
   * at construction, e.g. because PATH changes made by an installer don't
   * reliably propagate to already-running processes on Windows. */
  constructor(
    private readonly binary: string | (() => string),
    private readonly logTag: string,
    /** Lines of its output to leave out of the log (logFilter.ts). */
    private readonly logRules: ConstructorParameters<typeof LineFilter>[0] = { drop: [] }
  ) {}

  isRunning(): boolean {
    return !!this.child && this.child.exitCode === null;
  }

  /** Surfaced by status endpoints so the UI can explain *why* a process
   * isn't running instead of just showing a blank "not running" state. */
  getLastError(): string | undefined {
    return this.lastError;
  }

  start(args: string[]): void {
    if (this.isRunning()) return;
    this.stopping = false;
    this.lastArgs = args;
    clearTimeout(this.restartTimer);

    const resolvedBinary = typeof this.binary === "function" ? this.binary() : this.binary;
    // moonlight-web-stream resolves its config's relative paths (`static`,
    // `server/data.json`, `./streamer`) against its own working directory,
    // not against wherever LumaArcade happens to be running from — without
    // this it starts but every relative path lookup fails.
    this.child = spawn(resolvedBinary, args, {
      windowsHide: true,
      cwd: path.dirname(resolvedBinary),
    });

    // Up for a full minute: whatever crashed it before is behind it, so the
    // backoff starts over (a process that dies after 5 minutes shouldn't
    // inherit the delay of its crash-loop from yesterday).
    clearTimeout(this.stableTimer);
    this.stableTimer = setTimeout(() => {
      this.crashCount = 0;
    }, STABLE_MS);
    this.stableTimer.unref();

    const tagged = (text: string) => text.replace(/^(?=.)/gm, `[${this.logTag}] `);
    const out = new LineFilter(this.logRules);
    const err = new LineFilter(this.logRules);
    this.child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
      const kept = out.push(chunk);
      if (kept) process.stdout.write(tagged(kept));
    });
    this.child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
      const kept = err.push(chunk);
      if (kept) {
        process.stderr.write(tagged(kept));
        for (const line of kept.split(/\r?\n/)) if (looksLikeError(line)) recordProblem(this.logTag, line);
      }
    });

    // An unhandled 'error' event on a ChildProcess (e.g. ENOENT — the binary
    // isn't installed/on PATH) crashes the entire Node process, taking the
    // whole app down with it. This is the expected case until
    // moonlight-web-stream is actually configured, so it must degrade to a
    // logged failure, not a server crash.
    this.child.on("error", (err) => {
      console.error(`[${this.logTag}] failed to start:`, err.message);
      recordProblem(this.logTag, `failed to start: ${err.message}`);
      this.lastError = err.message;
      this.child = undefined;
      clearTimeout(this.stableTimer);
    });

    this.child.on("exit", (code, signal) => {
      console.log(`[${this.logTag}] exited (code=${code}, signal=${signal})`);
      this.child = undefined;
      clearTimeout(this.stableTimer);
      if (!this.stopping && code !== 0) {
        this.lastError = `exited with code ${code}`;
        this.scheduleRestart();
      } else if (!this.stopping) {
        // Clean exit (code 0) while we didn't ask for it — still worth a
        // restart, since these processes are meant to be long-lived.
        this.scheduleRestart();
      }
    });
  }

  /** Capped exponential backoff (5s, 10s, 20s ... up to 2min) instead of the
   * previous behavior of just giving up after one crash — a transient issue
   * (host not logged in yet, port briefly held by the previous instance
   * during a restart) used to mean the process stayed down until someone
   * noticed and restarted LumaArcade itself. Resets the backoff once a
   * restart has stayed up for a while, so a process that crash-loops
   * forever doesn't retry instantly forever either. */
  private scheduleRestart(): void {
    this.crashCount++;
    const delayMs = Math.min(5000 * 2 ** (this.crashCount - 1), 120_000);
    console.error(
      `[${this.logTag}] crashed (attempt ${this.crashCount}) — retrying in ${delayMs / 1000}s`
    );
    this.restartTimer = setTimeout(() => {
      if (!this.stopping) this.start(this.lastArgs);
    }, delayMs);
  }

  stop(): void {
    this.stopping = true;
    clearTimeout(this.restartTimer);
    if (!this.child) return;
    // Windows has no real POSIX signals — Node maps any kill() signal to
    // TerminateProcess. Fine for these processes; none write files that need
    // a graceful flush on shutdown.
    this.child.kill();
  }

  stopAndWait(): Promise<void> {
    if (!this.child) {
      this.stopping = true;
      clearTimeout(this.restartTimer);
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      this.child!.once("exit", () => resolve());
      this.stop();
    });
  }
}
