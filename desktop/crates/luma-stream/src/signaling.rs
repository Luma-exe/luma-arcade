//! The control WebSocket (`/stream/api/host/stream`). PROTOCOL.md section 2.
//!
//! Messages are JSON **text** frames (Luma's turn checks ignore binary
//! frames). The reader task keeps reading for the whole stream, which is
//! also what answers Luma's 25 s pings (tungstenite queues the pong when it
//! reads the ping and flushes it with the next read or write).

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;

use crate::http::{cookie_header, ServerUrls, USER_AGENT};
use crate::protocol::{ClientMessage, ServerMessage};

#[derive(Debug, Clone)]
pub enum SignalingEvent {
    Message(ServerMessage),
    /// The socket closed. `code` is the WebSocket close code (1006 when the
    /// connection just dropped).
    Closed { code: u16, reason: String },
}

/// Sends client messages; dropping every clone closes the socket.
#[derive(Clone)]
pub struct SignalingSender {
    tx: mpsc::UnboundedSender<Outgoing>,
}

enum Outgoing {
    Message(String),
    Close,
}

impl SignalingSender {
    pub fn send(&self, message: &ClientMessage) {
        let text = serde_json::to_string(message).expect("serializable");
        log::debug!("ws -> {}", truncate(&text, 300));
        let _ = self.tx.send(Outgoing::Message(text));
    }

    pub fn close(&self) {
        let _ = self.tx.send(Outgoing::Close);
    }
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Opens the control socket with the session cookie.
pub async fn connect(urls: &ServerUrls, session: &str) -> Result<(SignalingSender, mpsc::UnboundedReceiver<SignalingEvent>)> {
    let url = urls.stream_socket();
    let mut request = url.as_str().into_client_request()?;
    let headers = request.headers_mut();
    headers.insert("Cookie", HeaderValue::from_str(&cookie_header(session)).context("bad cookie value")?);
    headers.insert("Origin", HeaderValue::from_str(&urls.origin_header())?);
    headers.insert("User-Agent", HeaderValue::from_static(USER_AGENT));
    log::info!("connecting to {url}");
    let (ws, response) = tokio_tungstenite::connect_async(request).await.with_context(|| format!("WebSocket connect to {url} failed"))?;
    log::debug!("ws upgrade: HTTP {}", response.status());
    let (mut write, mut read) = ws.split();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Outgoing>();
    let (event_tx, event_rx) = mpsc::unbounded_channel::<SignalingEvent>();

    tokio::spawn(async move {
        while let Some(out) = out_rx.recv().await {
            match out {
                Outgoing::Message(text) => {
                    if write.send(Message::text(text)).await.is_err() {
                        break;
                    }
                }
                Outgoing::Close => {
                    let _ = write.close().await;
                    break;
                }
            }
        }
    });

    tokio::spawn(async move {
        let mut closed = None;
        while let Some(msg) = read.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    log::debug!("ws <- {}", truncate(&text, 300));
                    match serde_json::from_str::<ServerMessage>(&text) {
                        Ok(m) => {
                            let _ = event_tx.send(SignalingEvent::Message(m));
                        }
                        Err(e) => log::warn!("unknown control message ({e}): {}", truncate(&text, 200)),
                    }
                }
                Ok(Message::Close(frame)) => {
                    closed = Some(match frame {
                        Some(f) => (u16::from(f.code), f.reason.to_string()),
                        None => (u16::from(CloseCode::Status), String::new()),
                    });
                    break;
                }
                Ok(_) => {} // binary (WebSocket media transport), ping, pong
                Err(e) => {
                    log::debug!("ws read error: {e}");
                    break;
                }
            }
        }
        let (code, reason) = closed.unwrap_or((1006, String::new()));
        let _ = event_tx.send(SignalingEvent::Closed { code, reason });
    });

    Ok((SignalingSender { tx: out_tx }, event_rx))
}
