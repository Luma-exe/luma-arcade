//! Keeping the app up to date. The latest Luma Arcade release on GitHub
//! carries this system's player ([`EXE`]) and `SHA256SUMS.txt`; when it is
//! newer than this build the web view shows a small dialog, and "Update now"
//! downloads it, checks it against its checksum, puts it in this one's place
//! and starts it. Windows lets a running exe be renamed but not overwritten,
//! so the old one steps aside as `<name>.old` and the new one removes that at
//! its start. The same goes for the AppImage on Linux and for the whole
//! `Luma Arcade.app` on a Mac, whose download is a zip of it.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::VERSION;

const FEED: &str = "https://api.github.com/repos/Luma-exe/luma-arcade/releases/latest";
/// Files are only ever taken from here.
const FILES: &str = "https://github.com/Luma-exe/luma-arcade/releases/download/";
/// Where someone gets the app by hand.
pub const PAGE: &str = "https://github.com/Luma-exe/luma-arcade/releases/latest";
const EXE: &str = if cfg!(target_os = "macos") {
    "LumaArcadePlayer-mac.zip"
} else if cfg!(target_os = "linux") {
    "LumaArcadePlayer-linux.AppImage"
} else {
    "LumaArcadePlayer.exe"
};
const SUMS: &str = "SHA256SUMS.txt";
/// The biggest (Linux, with its web engine) is about 100 MB; anything near this isn't it.
const MAX_BYTES: u64 = 400 * 1024 * 1024;

/// While the app stays open it looks again this often.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub version: String,
    exe: String,
    sums: String,
}

/// The feed and where its files must be: another one on this PC for testing
/// (LUMA_ARCADE_UPDATE_FEED=http://127.0.0.1:port/latest).
fn source() -> (String, String) {
    if let Ok(feed) = std::env::var("LUMA_ARCADE_UPDATE_FEED") {
        if let Ok(url) = url::Url::parse(&feed) {
            if url.scheme() == "http" && url.host_str() == Some("127.0.0.1") {
                return (feed, format!("{}/", url.origin().ascii_serialization()));
            }
        }
    }
    (FEED.into(), FILES.into())
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(format!("LumaArcadePlayer/{VERSION}"))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()?)
}

fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().trim_start_matches('v').split('.').map(|p| p.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// The update in GitHub's answer, if it is newer than `current` and has the app.
fn pick(release: &Value, current: &str, files: &str) -> Option<Update> {
    let tag = release.get("tag_name")?.as_str()?;
    if parse_version(tag)? <= parse_version(current)? {
        return None;
    }
    let asset = |name: &str| {
        release.get("assets")?.as_array()?.iter().find(|a| a.get("name").and_then(Value::as_str) == Some(name)).and_then(|a| {
            let url = a.get("browser_download_url")?.as_str()?;
            url.starts_with(files).then(|| url.to_string())
        })
    };
    Some(Update { version: tag.trim_start_matches('v').to_string(), exe: asset(EXE)?, sums: asset(SUMS)? })
}

pub async fn check() -> Result<Option<Update>> {
    let (feed, files) = source();
    let res = client()?.get(feed).header("Accept", "application/vnd.github+json").send().await?.error_for_status()?;
    let release: Value = serde_json::from_str(&res.text().await?)?;
    Ok(pick(&release, VERSION, &files))
}

/// `<hash> *<file>` lines, as `sha256sum` writes them.
fn checksum(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        (name.trim_start().trim_start_matches('*') == file && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash.to_ascii_lowercase())
    })
}

fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(exe.file_name().unwrap_or_default());
    name.push(suffix);
    exe.with_file_name(name)
}

/// What an update replaces: the exe, the AppImage or the .app folder.
#[cfg(windows)]
fn installed() -> Result<PathBuf> {
    std::env::current_exe().context("finding this app's file")
}
#[cfg(target_os = "linux")]
fn installed() -> Result<PathBuf> {
    std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file()).context("this copy isn't the AppImage, so it can't update itself")
}
#[cfg(target_os = "macos")]
fn installed() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding this app's file")?;
    let app = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).context("this copy isn't in an app folder, so it can't update itself")?;
    // macOS runs a downloaded app from a read-only copy until it is moved.
    ensure!(!app.components().any(|c| c.as_os_str() == "AppTranslocation"), "move Luma Arcade to your Applications folder first, then open it from there");
    Ok(app.to_path_buf())
}

/// Makes the download ready to take the installed one's place.
#[cfg(windows)]
fn unpack(_new: &Path) -> Result<()> {
    Ok(())
}
#[cfg(target_os = "linux")]
fn unpack(new: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o755)).context("making the download runnable")
}
#[cfg(target_os = "macos")]
fn unpack(new: &Path) -> Result<()> {
    let dir = beside(new, ".unpacked");
    let _ = std::fs::remove_dir_all(&dir);
    let result = (|| {
        let done = std::process::Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(new).arg(&dir).status().context("unpacking the download")?;
        ensure!(done.success(), "unpacking the download didn't work");
        let app = std::fs::read_dir(&dir)?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "app")).context("there is no app in the download")?;
        std::fs::remove_file(new)?;
        std::fs::rename(app, new).context("unpacking the download")
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn remove(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Starts what [`install`] put in place.
pub fn start(installed: &Path) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        // (-n: this one is still closing.)
        let mut open = std::process::Command::new("/usr/bin/open");
        open.arg("-n").arg(installed);
        open
    } else {
        std::process::Command::new(installed)
    };
    command.spawn().map(|_| ())
}

/// Downloads the update next to this app and swaps it in. `progress` gets
/// 0-100. Returns what to [`start`].
pub async fn install(update: &Update, progress: impl Fn(u8)) -> Result<PathBuf> {
    let exe = installed()?;
    let new = beside(&exe, ".new");
    let result = download(update, &new, progress).await.and_then(|()| unpack(&new)).and_then(|()| swap(&exe, &new));
    if result.is_err() {
        let _ = remove(&new);
    }
    result.map(|()| exe)
}

async fn download(update: &Update, to: &Path, progress: impl Fn(u8)) -> Result<()> {
    let client = client()?;
    let sums = client.get(&update.sums).send().await?.error_for_status()?.text().await?;
    let expected = checksum(&sums, EXE).context("the release has no checksum for the app")?;
    let mut file = std::fs::File::create(to).context("the app's folder can't be written to")?;
    let mut res = client.get(&update.exe).send().await?.error_for_status()?;
    let total = res.content_length().unwrap_or(0);
    let (mut hash, mut got, mut shown) = (Sha256::new(), 0u64, None);
    while let Some(chunk) = res.chunk().await? {
        got += chunk.len() as u64;
        ensure!(got <= MAX_BYTES, "the download is far too big");
        hash.update(&chunk);
        file.write_all(&chunk).context("saving the download")?;
        let percent = if total > 0 { (got * 100 / total).min(100) as u8 } else { 0 };
        if shown != Some(percent) {
            shown = Some(percent);
            progress(percent);
        }
    }
    file.sync_all().context("saving the download")?;
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        bail!("the download was damaged (its checksum doesn't match)");
    }
    Ok(())
}

/// `new` takes `exe`'s place; on any trouble `exe` is back where it was.
fn swap(exe: &Path, new: &Path) -> Result<()> {
    let old = beside(exe, ".old");
    let _ = remove(&old);
    std::fs::rename(exe, &old).context("moving the old version aside")?;
    if let Err(e) = std::fs::rename(new, exe) {
        std::fs::rename(&old, exe).context("putting the old version back")?;
        return Err(e).context("putting the new version in place");
    }
    Ok(())
}

/// What an update left behind: the version before this one (which may still
/// be closing), or a download that never finished.
pub fn clean_up() {
    let Ok(exe) = installed() else { return };
    let old = beside(&exe, ".old");
    if !old.exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..40 {
            if remove(&old).is_ok() || !old.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// What the dialog in the web view shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Dialog {
    Ask,
    Downloading(u8),
    Failed(String),
}

/// Draws the dialog, or brings the one that is there up to date. Its buttons
/// post `{"update": "now" | "later" | "page"}`.
pub fn dialog_script(version: &str, dialog: &Dialog) -> String {
    let (text, percent, buttons) = match dialog {
        Dialog::Ask => (
            format!("Luma Arcade {version} is ready. You have {VERSION}.\n\nThe app downloads it and restarts by itself. You stay signed in."),
            None,
            vec![("now", "Update now"), ("later", "Later")],
        ),
        Dialog::Downloading(100) => ("Restarting...".to_string(), Some(100), vec![]),
        Dialog::Downloading(p) => (format!("Downloading Luma Arcade {version}... {p}%"), Some(*p), vec![]),
        Dialog::Failed(why) => (
            format!("The update didn't work: {why}.\n\nNothing was changed. You can try again, or download it yourself."),
            None,
            vec![("now", "Try again"), ("page", "Open download page"), ("later", "Later")],
        ),
    };
    let data = serde_json::json!({ "text": text, "percent": percent, "buttons": buttons });
    SCRIPT.replace("__DATA__", &data.to_string())
}

const SCRIPT: &str = r##"(() => {
  const data = __DATA__;
  const id = "luma-desktop-update";
  const make = (tag, style, text) => { const e = document.createElement(tag); Object.assign(e.style, style); if (text != null) e.textContent = text; return e; };
  let root = document.getElementById(id);
  const fresh = !root;
  if (fresh) {
    root = make("div", { position: "fixed", inset: "0", zIndex: 2147483647, display: "flex", alignItems: "center", justifyContent: "center", background: "rgba(0,0,0,.35)", font: "12px Tahoma, 'Segoe UI', sans-serif", color: "#000" });
    root.id = id;
    for (const type of ["keydown", "keyup", "click", "pointerdown"]) root.addEventListener(type, e => e.stopPropagation());
  }
  const win = make("div", { width: "380px", maxWidth: "calc(100vw - 24px)", border: "1px solid #0831d9", borderRadius: "8px 8px 0 0", background: "#ece9d8", boxShadow: "0 8px 24px rgba(0,0,0,.35)", overflow: "hidden" });
  win.setAttribute("role", "dialog");
  win.setAttribute("aria-modal", "true");
  win.setAttribute("aria-label", "Luma Arcade update");
  win.append(make("div", { height: "30px", lineHeight: "30px", padding: "0 10px", color: "#fff", fontWeight: "bold", fontSize: "13px", textShadow: "1px 1px #0f1089", background: "linear-gradient(180deg,#0997ff 0%,#0053ee 8%,#0050ee 40%,#06f 88%,#003dd7 100%)" }, "Luma Arcade update"));
  const body = make("div", { padding: "16px 16px 14px" });
  const text = make("div", { whiteSpace: "pre-wrap", lineHeight: "1.45" }, data.text);
  text.setAttribute("role", "status");
  body.append(text);
  if (data.percent != null) {
    const bar = make("div", { marginTop: "12px", height: "14px", border: "1px solid #7f9db9", background: "#fff", padding: "1px" });
    bar.append(make("div", { height: "100%", width: data.percent + "%", background: "repeating-linear-gradient(90deg,#3fbf3f 0 8px,#fff 8px 10px)" }));
    body.append(bar);
  }
  const row = make("div", { display: "flex", justifyContent: "flex-end", flexWrap: "wrap", gap: "6px", marginTop: "14px" });
  for (const [action, label] of data.buttons) {
    const b = make("button", { minWidth: "75px", minHeight: "24px", padding: "4px 12px", font: "inherit", color: "#000", border: "1px solid #003c74", borderRadius: "3px", background: "linear-gradient(180deg,#fff 0%,#ecebe6 86%,#d6d0c5 100%)", cursor: "pointer" }, label);
    b.type = "button";
    b.onclick = () => { if (action === "later") root.remove(); window.ipc.postMessage(JSON.stringify({ update: action })); };
    row.append(b);
  }
  if (data.buttons.length) body.append(row);
  win.append(body);
  root.replaceChildren(win);
  if (fresh) document.body.appendChild(root);
  if (data.buttons.length) row.firstChild.focus();
})()"##;

/// Opens the download page in the user's browser.
#[cfg(not(windows))]
pub fn open_page() {
    let open = if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" };
    if let Err(e) = std::process::Command::new(open).arg(PAGE).spawn() {
        log::warn!("couldn't open the browser: {e}");
    }
}

/// Opens the download page in the user's browser.
#[cfg(windows)]
pub fn open_page() {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (verb, page) = (wide("open"), wide(PAGE));
    // SAFETY: NUL-terminated strings that outlive the call.
    unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), page.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str, names: &[&str]) -> Value {
        let assets: Vec<Value> = names.iter().map(|n| json!({ "name": n, "browser_download_url": format!("{FILES}{tag}/{n}") })).collect();
        json!({ "tag_name": tag, "assets": assets })
    }

    #[test]
    fn only_a_newer_release_with_the_app() {
        let all = [EXE, SUMS, "LumaArcadeSetup.exe"];
        assert_eq!(pick(&release("v1.10.0", &all), "1.9.9", FILES).unwrap().version, "1.10.0");
        assert_eq!(pick(&release("v1.6.1", &all), "1.6.1", FILES), None);
        assert_eq!(pick(&release("v1.6.0", &all), "1.6.1", FILES), None);
        assert_eq!(pick(&release("desktop-v9.0.0", &all), "1.6.1", FILES), None);
        assert_eq!(pick(&release("v2.0.0", &["LumaArcadeSetup.exe", SUMS]), "1.6.1", FILES), None);
        assert_eq!(pick(&release("v2.0.0", &[EXE]), "1.6.1", FILES), None);
        assert_eq!(pick(&json!({}), "1.6.1", FILES), None);
    }

    #[test]
    fn never_from_somewhere_else() {
        let mut r = release("v2.0.0", &[EXE, SUMS]);
        r["assets"][0]["browser_download_url"] = json!("https://evil.example/LumaArcadePlayer.exe");
        assert_eq!(pick(&r, "1.0.0", FILES), None);
    }

    #[test]
    fn finds_its_own_checksum() {
        let (a, b) = ("a".repeat(64), "B".repeat(64));
        let sums = format!("{a} *LumaArcadeSetup.exe\r\n{b} *{EXE}\r\n");
        assert_eq!(checksum(&sums, EXE), Some("b".repeat(64)));
        assert_eq!(checksum("nonsense", EXE), None);
        assert_eq!(checksum(&format!("abc *{EXE}"), EXE), None);
    }

    #[test]
    fn swaps_and_puts_back() {
        let dir = std::env::temp_dir().join(format!("luma-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("My Player.exe");
        let new = beside(&exe, ".new");
        std::fs::write(&exe, "one").unwrap();
        // Nothing to put in place: the old one stays.
        assert!(swap(&exe, &new).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "one");
        std::fs::write(&new, "two").unwrap();
        swap(&exe, &new).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(dir.join("My Player.exe.old")).unwrap(), "one");
        assert!(!new.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dialog_text_is_quoted() {
        let s = dialog_script("1.7.0", &Dialog::Failed("\"</script>\n".into()));
        assert!(s.contains(r#"\"</script>\n"#) && !s.contains("__DATA__"));
    }
}
