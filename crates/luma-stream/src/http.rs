//! The HTTP side: sign-in (`/stream/api/login`), Luma's activity report
//! (`/stream/luma-api/sessions/activity`) and host / app lists. PROTOCOL.md
//! sections 0, 1 and 3.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

/// Where a Luma Arcade server is.
#[derive(Debug, Clone)]
pub struct ServerUrls {
    /// e.g. `https://arcade.lumaplayground.com`
    pub origin: Url,
    /// The streaming web server's path prefix, `/stream` on Luma.
    pub prefix: String,
}

impl ServerUrls {
    pub fn new(server: &str, prefix: &str) -> Result<Self> {
        let mut origin = Url::parse(server).with_context(|| format!("bad server URL {server:?}"))?;
        if !matches!(origin.scheme(), "http" | "https") {
            bail!("server URL must start with http:// or https://");
        }
        origin.set_path("");
        origin.set_query(None);
        origin.set_fragment(None);
        let prefix = format!("/{}", prefix.trim_matches('/'));
        let prefix = if prefix == "/" { String::new() } else { prefix };
        Ok(Self { origin, prefix })
    }

    fn join(&self, path: &str) -> Url {
        let mut url = self.origin.clone();
        url.set_path(&format!("{}{}", self.prefix, path));
        url
    }

    /// `{origin}/stream/api{path}`
    pub fn api(&self, path: &str) -> Url {
        self.join(&format!("/api{path}"))
    }

    /// `{origin}/stream/luma-api{path}` (Luma's `/api{path}`).
    pub fn luma_api(&self, path: &str) -> Url {
        self.join(&format!("/luma-api{path}"))
    }

    /// `ws(s)://{host}/stream/api/host/stream`
    pub fn stream_socket(&self) -> Url {
        let mut url = self.api("/host/stream");
        let scheme = if self.origin.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme).expect("ws scheme");
        url
    }

    /// The server's host name or IP.
    pub fn host(&self) -> Option<String> {
        self.origin.host_str().map(|h| h.trim_matches(|c| c == '[' || c == ']').to_string())
    }

    /// The `Origin` header a page on this server would send.
    pub fn origin_header(&self) -> String {
        self.origin.origin().ascii_serialization()
    }
}

pub const USER_AGENT: &str = concat!("LumaArcadeDesktop/", env!("CARGO_PKG_VERSION"));

pub fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().user_agent(USER_AGENT).timeout(std::time::Duration::from_secs(20)).build()?)
}

/// `mlSession` value from a `Set-Cookie` header.
pub fn session_from_set_cookie(header: &str) -> Option<String> {
    let first = header.split(';').next()?.trim();
    let (name, value) = first.split_once('=')?;
    (name.trim() == "mlSession" && !value.is_empty()).then(|| value.trim().to_string())
}

/// Accepts `abc`, `mlSession=abc` or a whole cookie header.
pub fn normalize_cookie(input: &str) -> String {
    let input = input.trim();
    for part in input.split(';') {
        if let Some(v) = part.trim().strip_prefix("mlSession=") {
            return v.to_string();
        }
    }
    input.to_string()
}

pub fn cookie_header(session: &str) -> String {
    format!("mlSession={session}")
}

#[derive(Serialize)]
struct LoginRequest<'a> {
    name: &'a str,
    password: &'a str,
}

/// `POST /stream/api/login`; returns the `mlSession` cookie value.
pub async fn login(http: &reqwest::Client, urls: &ServerUrls, name: &str, password: &str) -> Result<String> {
    let res = http
        .post(urls.api("/login"))
        .header("Origin", urls.origin_header())
        .json(&LoginRequest { name, password })
        .send()
        .await
        .context("sign-in request failed")?;
    let status = res.status();
    if status.as_u16() == 401 || status.as_u16() == 404 {
        bail!("wrong name or password");
    }
    if status.as_u16() == 429 {
        bail!("too many sign-in attempts; wait a minute");
    }
    if !status.is_success() {
        bail!("sign-in failed: HTTP {status}");
    }
    for value in res.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Some(session) = value.to_str().ok().and_then(session_from_set_cookie) {
            return Ok(session);
        }
    }
    Err(anyhow!("signed in, but the server sent no mlSession cookie"))
}

/// `GET /stream/api/user`: who the cookie belongs to.
pub async fn whoami(http: &reqwest::Client, urls: &ServerUrls, session: &str) -> Result<serde_json::Value> {
    let res = http.get(urls.api("/user")).header("Cookie", cookie_header(session)).send().await?;
    if matches!(res.status().as_u16(), 400 | 401 | 403) {
        bail!("the session cookie isn't valid or isn't signed in (HTTP {})", res.status());
    }
    if !res.status().is_success() {
        bail!("GET /api/user: HTTP {}", res.status());
    }
    Ok(res.json().await?)
}

/// `GET /stream/api/hosts` (newline-delimited JSON; the first line is the list).
pub async fn hosts(http: &reqwest::Client, urls: &ServerUrls, session: &str) -> Result<serde_json::Value> {
    let res = http.get(urls.api("/hosts")).header("Cookie", cookie_header(session)).send().await?;
    if !res.status().is_success() {
        bail!("GET /api/hosts: HTTP {}", res.status());
    }
    let text = res.text().await?;
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("null");
    Ok(serde_json::from_str(first)?)
}

/// `GET /stream/api/apps?host_id=N`
pub async fn apps(http: &reqwest::Client, urls: &ServerUrls, session: &str, host_id: u32) -> Result<serde_json::Value> {
    let mut url = urls.api("/apps");
    url.query_pairs_mut().append_pair("host_id", &host_id.to_string());
    let res = http.get(url).header("Cookie", cookie_header(session)).send().await?;
    if !res.status().is_success() {
        bail!("GET /api/apps: HTTP {}", res.status());
    }
    Ok(res.json().await?)
}

/// `POST /stream/luma-api/seats/claim`: a free extra seat for "Start a new
/// session" (stream.js:135-150). Answers `{hostId, name, ...}`.
pub async fn claim_seat(http: &reqwest::Client, urls: &ServerUrls, session: &str) -> Result<serde_json::Value> {
    let res = http
        .post(urls.luma_api("/seats/claim"))
        .header("Cookie", cookie_header(session))
        .header("Origin", urls.origin_header())
        .send()
        .await?;
    let status = res.status();
    let body: serde_json::Value = res.json().await.unwrap_or_default();
    if !status.is_success() {
        let why = body.get("error").and_then(|e| e.as_str()).map(str::to_string).unwrap_or_else(|| format!("HTTP {status}"));
        bail!("{why}");
    }
    Ok(body)
}

/// The activity report body (static/component/activity.js:178-185).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActivityReport {
    pub idle_ms: u64,
    pub quality: Option<QualitySample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<CoopStream>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QualitySample {
    pub kbps: u64,
    pub fps: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    pub frames: u64,
    pub dropped: u64,
    pub packets: u64,
    pub lost: u64,
    pub width: u32,
    pub height: u32,
    pub relay: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_fps: Option<u32>,
}

/// What a player-2 guest link joins with (`ViewerApp.coopStream`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CoopStream {
    pub host_id: u32,
    pub app_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ActivityAnswer {
    pub remaining_ms: Option<f64>,
    pub away_kick_in_ms: Option<f64>,
    #[serde(default)]
    pub announcements: Vec<serde_json::Value>,
}

/// `POST /stream/luma-api/sessions/activity`.
pub async fn report_activity(http: &reqwest::Client, urls: &ServerUrls, session: &str, report: &ActivityReport) -> Result<ActivityAnswer> {
    let res = http
        .post(urls.luma_api("/sessions/activity"))
        .header("Cookie", cookie_header(session))
        .header("Origin", urls.origin_header())
        .json(report)
        .send()
        .await?;
    if !res.status().is_success() {
        bail!("activity report: HTTP {}", res.status());
    }
    Ok(res.json().await.unwrap_or_default())
}
