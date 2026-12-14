import { getDb } from "../db/index.js";

export interface AppSettings {
  port: number;
  autoStart: boolean;

  /** Path to the moonlight-web-stream executable/launcher on this machine.
   * LumaArcade spawns and manages it as a child process (same pattern the
   * old cloudflared/coturn integration used) when moonlightAutoStart is on. */
  moonlightWebStreamPath: string;
  moonlightWebStreamPort: number;
  moonlightAutoStart: boolean;

  /** Path to a git checkout of luma-arcade (e.g. the same source tree this
   * build was compiled from) — enables the Settings "Apply update" button to
   * self-update via `git pull` + rebuild. Left empty, updates are still
   * detected and surfaced but the app won't touch any files: there's no
   * generic safe way to auto-replace a running installed .exe, so a plain
   * install without a configured dev tree only gets a "there's an update,
   * here's the repo" prompt. */
  devTreePath: string;

  /** A Discord webhook (channel settings -> Integrations -> Webhooks) that
   * gets the arcade's news: who started playing, people waiting, games
   * closed for nobody, Sunshine restarts, failed backups, the weekly play
   * summary. Empty: none of that is sent. */
  discordWebhookUrl: string;

  /** A private arcade: the welcome page takes no account requests or
   * password resets and tells visitors to set up their own server instead.
   * On for new installs (a tunnelled arcade shouldn't show a public sign-up
   * form unless its owner turns that on); installs from before this default
   * changed were pinned to off by migration 017. */
  privateServer: boolean;

  /** Discord user id (digits) pinged when someone asks for an account or a
   * password reset. Empty: nobody is mentioned. */
  adminDiscordId: string;
}

const DEFAULTS: AppSettings = {
  port: 7777,
  autoStart: false,

  moonlightWebStreamPath: "",
  moonlightWebStreamPort: 8080,
  moonlightAutoStart: false,

  devTreePath: "",

  discordWebhookUrl: "",

  privateServer: true,

  adminDiscordId: "",
};

// Settings are read all the time (every request checks a few) and change
// only here, so each is read from the database once. The cache belongs to one
// database: a different one (a fresh in-memory one in tests) starts empty.
let cacheDb: object | null = null;
const cache = new Map<keyof AppSettings, unknown>();

function cacheFor(db: object): Map<keyof AppSettings, unknown> {
  if (cacheDb !== db) {
    cacheDb = db;
    cache.clear();
  }
  return cache;
}

/** Forget the cached settings (after editing the settings table directly). */
export function clearSettingsCache(): void {
  cache.clear();
}

export function getSetting<K extends keyof AppSettings>(key: K): AppSettings[K] {
  const db = getDb();
  const known = cacheFor(db);
  if (known.has(key)) return known.get(key) as AppSettings[K];
  const row = db.prepare("SELECT value FROM settings WHERE key = ?").get(key) as { value: string } | undefined;
  const value = row ? (JSON.parse(row.value) as AppSettings[K]) : DEFAULTS[key];
  known.set(key, value);
  return value;
}

export function setSetting<K extends keyof AppSettings>(key: K, value: AppSettings[K]): void {
  const db = getDb();
  db.prepare("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value").run(
    key,
    JSON.stringify(value)
  );
  cacheFor(db).delete(key);
}

export function getAllSettings(): AppSettings {
  const result = {} as AppSettings;
  for (const key of Object.keys(DEFAULTS) as (keyof AppSettings)[]) {
    (result as any)[key] = getSetting(key);
  }
  return result;
}

export function setSettings(partial: Partial<AppSettings>): void {
  for (const [key, value] of Object.entries(partial)) {
    setSetting(key as keyof AppSettings, value as any);
  }
}
