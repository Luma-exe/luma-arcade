// Builds everything a GitHub release carries, into installer/output:
//   LumaArcadeSetup.exe       hosting: the Windows installer (build.mjs)
//   LumaArcade-linux.tar.gz   hosting: the Linux bundle (linux/build.mjs)
//   install.sh                hosting: the Linux installer
//   LumaArcadePlayer.exe      playing: the Windows player app (desktop/)
//   THIRD-PARTY-NOTICES.md    licences for all of them
//   SHA256SUMS.txt            checksums of the files above
//
// The names are fixed: the README, the site and install.sh link to
// releases/latest/download/<name>, so every release needs every file.
import { execSync } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { signFiles } from "./sign.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.join(here, "..");
const out = path.join(here, "output");
const desktop = path.join(repoRoot, "desktop");
const run = (cmd, cwd) => execSync(cmd, { cwd, stdio: "inherit", shell: true });

// The player app offers itself as an update by comparing its own version with
// the release's, so the two must match.
const { version } = JSON.parse(readFileSync(path.join(repoRoot, "package.json"), "utf-8"));
if (!readFileSync(path.join(desktop, "Cargo.toml"), "utf-8").includes(`\nversion = "${version}"`)) {
  throw new Error(`desktop/Cargo.toml's version isn't ${version}, package.json's: change both (and run cargo build for Cargo.lock)`);
}

run("npm run notices:check", repoRoot);
run("npm run package", repoRoot);
run("npm run package:linux", repoRoot);
cpSync(path.join(here, "linux", "install.sh"), path.join(out, "install.sh"));

run("cargo build --release --locked -p luma-arcade", desktop);
const target = process.env.CARGO_TARGET_DIR || path.join(desktop, "target");
const player = path.join(out, "LumaArcadePlayer.exe");
cpSync(path.join(target, "release", "luma-arcade.exe"), player);
signFiles([player]);

const notices = [path.join(repoRoot, "THIRD-PARTY-NOTICES.md"), path.join(desktop, "THIRD-PARTY.md")];
writeFileSync(
  path.join(out, "THIRD-PARTY-NOTICES.md"),
  notices.map((f) => readFileSync(f, "utf-8").trimEnd()).join("\n\n---\n\n# Windows player app (LumaArcadePlayer.exe)\n\n") + "\n",
);

const files = ["LumaArcadeSetup.exe", "LumaArcade-linux.tar.gz", "install.sh", "LumaArcadePlayer.exe", "THIRD-PARTY-NOTICES.md"];
const sums = files.map((f) => {
  const full = path.join(out, f);
  if (!existsSync(full)) throw new Error(`${f} wasn't built`);
  return `${createHash("sha256").update(readFileSync(full)).digest("hex")} *${f}`;
});
writeFileSync(path.join(out, "SHA256SUMS.txt"), sums.join("\n") + "\n");
console.log(sums.join("\n"));
