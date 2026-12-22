//! Test client for the Luma Arcade streaming engine.
//!
//! Headless: connects through Luma's /stream proxy exactly like the browser,
//! negotiates WebRTC, decodes for N seconds and prints frame timings.
//! With --window: shows the stream, plays audio and sends keyboard, mouse
//! and controllers.

mod probe;
mod window;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use luma_stream::http::{self, ServerUrls};
use luma_stream::{NullSink, Session, StreamOptions};
use luma_view::{handle_event, outcome_code, print_report, Outcome, START_TIMEOUT};

#[derive(Parser, Debug, Clone)]
#[command(name = "luma-stream-cli", version, about = "Luma Arcade native streaming test client")]
pub struct Args {
    /// Luma Arcade server, e.g. https://arcade.lumaplayground.com
    #[arg(long)]
    server: Option<String>,
    /// The `mlSession` cookie value (or `mlSession=...`).
    #[arg(long, conflicts_with = "user")]
    cookie: Option<String>,
    /// Sign in with this name (password from --password-env).
    #[arg(long, requires = "password_env")]
    user: Option<String>,
    /// Environment variable that holds the password.
    #[arg(long)]
    password_env: Option<String>,
    /// Host (PC) id, as in the browser's stream.html?hostId=...
    #[arg(long)]
    host: Option<u32>,
    /// App id, as in stream.html?appId=...
    #[arg(long)]
    app: Option<u32>,
    /// Stream this many seconds after the stream is up, then stop.
    /// Headless default 10; with --window, until the window closes.
    #[arg(long)]
    seconds: Option<u64>,
    /// Show the stream in a window, with audio and input.
    #[arg(long)]
    window: bool,
    /// List hosts and their apps, then exit.
    #[arg(long)]
    list: bool,
    #[arg(long, default_value_t = 1920)]
    width: u32,
    #[arg(long, default_value_t = 1080)]
    height: u32,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Video bitrate in kbps.
    #[arg(long, default_value_t = 20000)]
    bitrate: u32,
    /// Don't play (or decode) audio.
    #[arg(long)]
    no_audio: bool,
    /// Don't send Luma's 30 s activity reports (you'll be AFK-kicked after 20 min).
    #[arg(long)]
    no_activity: bool,
    /// How long relay (TURN) candidates are held back, ms.
    #[arg(long, default_value_t = 2500)]
    relay_hold_ms: u64,
    /// The streaming server's path prefix behind Luma.
    #[arg(long, default_value = "/stream")]
    prefix: String,
    /// More logging (-v debug, -vv trace).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Check the window/GPU path without a server: draw colour bars.
    #[arg(long, hide = true)]
    renderer_self_test: bool,
    /// Headless: move the host's mouse pointer (no clicks or keys) and check
    /// the move shows up in the video, to prove input arrives.
    #[arg(long)]
    probe_input: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let level = match args.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(format!("warn,{},luma_stream={level},luma_view={level},luma_stream_cli={level}", luma_stream::QUIET_LOGS)))
        .format_timestamp_millis()
        .init();
    match run(args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn run(args: Args) -> Result<u8> {
    if args.renderer_self_test {
        return window::self_test(Duration::from_secs(args.seconds.unwrap_or(3)));
    }
    let server = args.server.clone().context("--server is required")?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build()?;
    let urls = ServerUrls::new(&server, &args.prefix)?;
    let session = rt.block_on(resolve_session(&args, &urls))?;

    if args.list {
        rt.block_on(list(&urls, &session))?;
        return Ok(0);
    }
    let (Some(host), Some(app)) = (args.host, args.app) else {
        bail!("--host and --app are required (use --list to see them)");
    };

    let mut opts = StreamOptions::new(urls, session, host, app);
    opts.width = args.width;
    opts.height = args.height;
    opts.fps = args.fps;
    opts.bitrate_kbps = args.bitrate;
    opts.audio = !args.no_audio;
    opts.activity_reports = !args.no_activity;
    opts.relay_hold = Duration::from_millis(args.relay_hold_ms);

    if args.window {
        window::run(rt, opts, args.seconds.map(Duration::from_secs))
    } else {
        rt.block_on(headless(opts, Duration::from_secs(args.seconds.unwrap_or(10)), args.probe_input))
    }
}

async fn resolve_session(args: &Args, urls: &ServerUrls) -> Result<String> {
    let http = http::client()?;
    let session = if let Some(cookie) = &args.cookie {
        http::normalize_cookie(cookie)
    } else if let Some(user) = &args.user {
        let var = args.password_env.as_deref().context("--password-env is required with --user")?;
        let password = std::env::var(var).with_context(|| format!("environment variable {var} isn't set"))?;
        let session = http::login(&http, urls, user, &password).await?;
        log::info!("signed in as {user}");
        session
    } else {
        bail!("give --cookie <mlSession> or --user <name> --password-env <VAR>");
    };
    match http::whoami(&http, urls, &session).await {
        Ok(me) => log::info!("session belongs to {}", me.get("name").and_then(|n| n.as_str()).unwrap_or("?")),
        Err(e) => bail!("{e:#}"),
    }
    Ok(session)
}

async fn list(urls: &ServerUrls, session: &str) -> Result<()> {
    let http = http::client()?;
    let hosts = http::hosts(&http, urls, session).await?;
    let list = hosts.get("hosts").and_then(|h| h.as_array()).cloned().unwrap_or_default();
    if list.is_empty() {
        println!("{}", serde_json_pretty(&hosts));
    }
    for host in list {
        let id = host.get("host_id").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let name = host.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        println!("host {id}: {name}");
        match http::apps(&http, urls, session, id).await {
            Ok(apps) => {
                for app in apps.get("apps").and_then(|a| a.as_array()).cloned().unwrap_or_default() {
                    let app_id = app.get("app_id").and_then(|v| v.as_u64()).unwrap_or(0);
                    let title = app.get("title").and_then(|v| v.as_str()).unwrap_or("?");
                    println!("    app {app_id}: {title}");
                }
            }
            Err(e) => println!("    (apps: {e:#})"),
        }
    }
    Ok(())
}

fn serde_json_pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

async fn headless(opts: StreamOptions, seconds: Duration, probe_input: bool) -> Result<u8> {
    let started = Instant::now();
    let probe_sink = Arc::new(probe::ProbeSink::default());
    let sink: Arc<dyn luma_stream::FrameSink> = if probe_input { probe_sink.clone() } else { Arc::new(NullSink) };
    let mut session = Session::start(opts, sink).await?;
    let mut up_at: Option<Instant> = None;
    let mut probe: Option<tokio::task::JoinHandle<String>> = None;
    let outcome = loop {
        let deadline = match up_at {
            Some(t) => t + seconds,
            None => started + START_TIMEOUT,
        };
        tokio::select! {
            event = session.events.recv() => {
                let Some(event) = event else { break Outcome::Failed("session ended".into()) };
                if let Some(outcome) = handle_event(&event, &mut up_at) {
                    break outcome;
                }
                if probe_input && probe.is_none() && up_at.is_some() {
                    if let Some(cc) = session.connection() {
                        let (sink, input) = (probe_sink.clone(), session.input());
                        probe = Some(tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            probe::run(sink, input, (cc.width, cc.height)).await
                        }));
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline.into()) => {
                if up_at.is_some() {
                    break Outcome::Done;
                }
                break Outcome::Failed(format!("the stream didn't start within {} s", START_TIMEOUT.as_secs()));
            }
        }
    };
    let probe_result = match probe {
        Some(p) if p.is_finished() => p.await.ok(),
        Some(p) => {
            p.abort();
            Some("input probe: didn't finish (stream too short?)".to_string())
        }
        None => None,
    };
    let delivery = if probe_input && up_at.is_some() { Some(probe::delivery(&session).await) } else { None };
    session.stop().await;
    let report = session.stats().report();
    print_report(&report, up_at.map(|t| t.elapsed()), false);
    if let Some(line) = delivery {
        println!("{line}");
    }
    if let Some(line) = probe_result {
        println!("{line}");
    }
    Ok(outcome_code(&outcome))
}
