import { existsSync, readFileSync, rmSync } from "node:fs";
import path from "node:path";
import { dataPath } from "../platform.js";

// The Xbox and PlayStation apps (host/console-play.ps1): each account has its
// own sign-in on the PC, in consoles\user-<id>\, and consoles\state.json says
// whose is open right now. The script opens them; this keeps everyone else
// out of an open one, and forgets a sign-in when its owner asks.

export const CONSOLES = [
  { id: "xbox", name: "Xbox", saved: "xbox" },
  { id: "playstation", name: "PlayStation", saved: "playstation.reg" },
] as const;
export type ConsoleId = (typeof CONSOLES)[number]["id"];

export const consolesDir = (): string => process.env.LUMA_CONSOLES_DIR || dataPath("consoles");

export interface OpenConsole {
  console: ConsoleId;
  userId: number;
}

function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    // (There, but not ours to signal.)
    return (err as NodeJS.ErrnoException).code === "EPERM";
  }
}

/** Whose Xbox or PlayStation is open on the PC, if one is. */
export function openConsole(dir = consolesDir(), running: (pid: number) => boolean = alive): OpenConsole | null {
  try {
    const state = JSON.parse(readFileSync(path.join(dir, "state.json"), "utf8").replace(/^﻿/, "")) as {
      console?: string;
      user?: string | number;
      pid?: number;
    };
    const known = CONSOLES.find((c) => c.id === state.console);
    const userId = Number(state.user);
    if (!known || !Number.isSafeInteger(userId) || !Number.isSafeInteger(state.pid) || !running(state.pid!)) return null;
    return { console: known.id, userId };
  } catch {
    return null;
  }
}

function userDir(userId: number, dir: string): string {
  if (!Number.isSafeInteger(userId) || userId < 0) throw new Error("No such account");
  return path.join(dir, `user-${userId}`);
}

/** Which consoles this account has something saved for on the PC. */
export function savedConsoles(userId: number, dir = consolesDir()): { id: ConsoleId; name: string; saved: boolean; open: boolean }[] {
  const open = openConsole(dir);
  return CONSOLES.map(({ id, name, saved }) => {
    const isOpen = open?.console === id && open.userId === userId;
    return { id, name, saved: isOpen || existsSync(path.join(userDir(userId, dir), saved)), open: isOpen };
  });
}

/** Forget this account's sign-in for one console (every one when left out). */
export function forgetConsole(userId: number, id?: ConsoleId, dir = consolesDir()): { ok: true } | { error: string } {
  const open = openConsole(dir);
  if (open?.userId === userId && (!id || open.console === id)) {
    return { error: "It's open right now. Stop the stream first, then sign out here." };
  }
  const options = { recursive: true, force: true, maxRetries: 5, retryDelay: 200 };
  if (!id) rmSync(userDir(userId, dir), options);
  else rmSync(path.join(userDir(userId, dir), CONSOLES.find((c) => c.id === id)!.saved), options);
  return { ok: true };
}
