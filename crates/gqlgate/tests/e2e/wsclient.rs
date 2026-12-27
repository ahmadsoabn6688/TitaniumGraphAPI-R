//! WebSocket client for the graphql-transport-ws endpoint (subscriptions).
//!
//! ```ignore
//! let ws = env.dial_ws(auth_payload(&token)).await; // init + ack
//! ws.subscribe("1", "subscription { posts_aggregate { count } }", json!(null)).await;
//! let r = ws.next("1", WAIT).await.result();
//! let (code, reason) = ws.wait_close(WAIT).await;
//! ```
//!
//! The framing is tungstenite's, so the server is tested against an
//! independent implementation. The upgrade request is written here, because a
//! test must see a refusal's HTTP status and a server that selects no
//! subprotocol.

// Not every helper is used by the tests at any one time.
#![allow(dead_code)]

use std::panic::Location;
use std::time::Duration;

use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde_json::{Value as Json, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::{Error, Message};

use crate::harness::{Env, GqlErr, GqlResult, HttpResponse, read_body, read_head, request_head};

/// The subprotocol the gateway speaks.
pub const WS_SUBPROTOCOL: &str = "graphql-transport-ws";

// Close codes.
pub const NORMAL_CLOSURE: i32 = 1000;
pub const GOING_AWAY: i32 = 1001;
pub const TRY_AGAIN_LATER: i32 = 1013;

/// The close code when the connection ended without a close frame.
pub const NO_CLOSE_FRAME: i32 = -1;

/// One graphql-transport-ws message.
#[derive(Clone, Debug, Default)]
pub struct WsMessage {
    /// "" when absent.
    pub id: String,
    pub typ: String,
    /// Null when absent.
    pub payload: Json,
}

impl WsMessage {
    /// Decodes a next message's payload as a GraphQL result.
    #[track_caller]
    pub fn result(&self) -> GqlResult {
        GqlResult::decode(200, Vec::new(), self.payload.to_string())
            .unwrap_or_else(|e| panic!("decode {} payload: {e}", self.typ))
    }

    /// Decodes an error message's payload.
    #[track_caller]
    pub fn errors(&self) -> Vec<GqlErr> {
        assert!(self.payload.is_array(), "decode error payload: not a list: {self:?}");
        GqlErr::decode_list(&self.payload).unwrap_or_else(|e| panic!("decode error payload: {e}"))
    }
}

/// Why a WebSocket could not be opened: the server's HTTP answer, or an I/O or
/// protocol error (status 0).
#[derive(Debug)]
pub struct DialError {
    pub status: u16,
    pub message: String,
    pub response: HttpResponse,
}

impl DialError {
    fn other(message: impl std::fmt::Display) -> Self {
        DialError { status: 0, message: message.to_string(), response: HttpResponse::default() }
    }
}

type Closed = Option<(i32, String)>;

/// One WebSocket connection to the gateway. Dropping it cuts the connection.
#[derive(Debug)]
pub struct WsClient {
    /// The subprotocol the server selected.
    pub subprotocol: Option<String>,
    sink: Mutex<SplitSink<WebSocketStream<TcpStream>, Message>>,
    messages: Mutex<mpsc::UnboundedReceiver<WsMessage>>,
    closed: watch::Receiver<Closed>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for WsClient {
    fn drop(&mut self) {
        // The reader owns the other half of the stream.
        self.reader.abort();
    }
}

/// The connection_init payload carrying a bearer token ("" = anonymous).
pub fn auth_payload(token: &str) -> Json {
    if token.is_empty() { json!({}) } else { json!({"Authorization": format!("Bearer {token}")}) }
}

impl Env {
    /// The ws:// URL of the GraphQL endpoint.
    pub fn ws_url(&self) -> String {
        format!("ws://{}{}", self.addr, self.config.server.path)
    }

    /// Opens a WebSocket without sending connection_init. `headers` go on the
    /// upgrade request; subprotocol "" offers graphql-transport-ws.
    pub async fn dial_ws_raw(&self, headers: &[(&str, &str)], subprotocol: &str) -> Result<WsClient, DialError> {
        let subprotocol = if subprotocol.is_empty() { WS_SUBPROTOCOL } else { subprotocol };
        match timeout(Duration::from_secs(10), self.dial(headers, subprotocol)).await {
            Ok(r) => r,
            Err(_) => Err(DialError::other("no answer within 10 seconds")),
        }
    }

    async fn dial(&self, headers: &[(&str, &str)], subprotocol: &str) -> Result<WsClient, DialError> {
        // Any 16 bytes in base64 will do.
        const KEY: &str = "Z3FsZ2F0ZS1lMmUtdGVzdA==";
        let upgrade = [
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", KEY),
            ("Sec-WebSocket-Protocol", subprotocol),
        ];
        let headers: Vec<_> = upgrade.iter().chain(headers).copied().collect();
        let request = request_head("GET", &self.config.server.path, self.addr, &headers) + "\r\n";
        let mut stream = TcpStream::connect(self.addr).await.map_err(DialError::other)?;
        stream.set_nodelay(true).map_err(DialError::other)?;
        stream.write_all(request.as_bytes()).await.map_err(DialError::other)?;
        let (response, rest) = read_head(&mut stream).await.map_err(DialError::other)?;
        if response.status != 101 {
            let response = read_body(&mut stream, response, rest).await.map_err(DialError::other)?;
            let message = format!("expected HTTP 101, got {}: {}", response.status, response.body);
            return Err(DialError { status: response.status, message, response });
        }
        let is = |name, want: &str| response.header(name).is_some_and(|v| v.eq_ignore_ascii_case(want));
        if !is("upgrade", "websocket") || !is("connection", "upgrade") {
            return Err(DialError::other(format!("not a WebSocket upgrade: {:?}", response.headers)));
        }
        if response.header("sec-websocket-accept") != Some(&derive_accept_key(KEY.as_bytes())) {
            return Err(DialError::other(format!("wrong Sec-WebSocket-Accept: {:?}", response.headers)));
        }
        let selected = response.header("sec-websocket-protocol").map(str::to_owned);
        if selected.as_deref().is_some_and(|s| s != subprotocol) {
            return Err(DialError::other(format!(
                "the server selected {selected:?}, only {subprotocol:?} was offered"
            )));
        }

        let socket = WebSocketStream::from_partially_read(stream, rest, Role::Client, None).await;
        let (sink, source) = socket.split();
        let (send, messages) = mpsc::unbounded_channel();
        let (set_closed, closed) = watch::channel(None);
        let reader = tokio::spawn(read_loop(source, send, set_closed));
        Ok(WsClient { subprotocol: selected, sink: Mutex::new(sink), messages: Mutex::new(messages), closed, reader })
    }

    /// Opens a WebSocket, sends connection_init with `payload` and waits for
    /// connection_ack.
    #[track_caller]
    pub fn dial_ws(&self, payload: Json) -> impl Future<Output = WsClient> + Send {
        let at = Location::caller();
        async move {
            let ws = match self.dial_ws_raw(&[], "").await {
                Ok(ws) => ws,
                Err(e) => panic!("dial {}: {} (called at {at})", self.ws_url(), e.message),
            };
            ws.send(json!({"type": "connection_init", "payload": payload})).await;
            let m = ws.read(Duration::from_secs(10)).await;
            assert_eq!(m.typ, "connection_ack", "expected connection_ack, got {m:?} (called at {at})");
            ws
        }
    }
}

async fn read_loop(
    mut source: SplitStream<WebSocketStream<TcpStream>>,
    messages: mpsc::UnboundedSender<WsMessage>,
    closed: watch::Sender<Closed>,
) {
    let mut end = (NO_CLOSE_FRAME, String::new());
    // After a close frame the stream goes on until the reply is sent and the
    // connection is down.
    while let Some(message) = source.next().await {
        match message {
            Ok(Message::Text(text)) => {
                let Ok(m) = serde_json::from_str::<Json>(&text) else { continue };
                let _ = messages.send(WsMessage {
                    id: m["id"].as_str().unwrap_or_default().to_owned(),
                    typ: m["type"].as_str().unwrap_or_default().to_owned(),
                    payload: m["payload"].clone(),
                });
            }
            Ok(Message::Close(Some(CloseFrame { code, reason }))) => {
                end = (u16::from(code).into(), reason.to_string());
            }
            // 1005: a close frame without a code.
            Ok(Message::Close(None)) => end = (1005, String::new()),
            Ok(_) => {}
            Err(e) => {
                if end.0 == NO_CLOSE_FRAME {
                    end.1 = e.to_string();
                }
                break;
            }
        }
    }
    let _ = closed.send(Some(end));
}

impl WsClient {
    /// Writes one message.
    #[track_caller]
    pub fn send(&self, message: Json) -> impl Future<Output = ()> + Send {
        self.send_text(message.to_string())
    }

    /// Writes one text message as it is.
    #[track_caller]
    pub fn send_text(&self, text: impl Into<String>) -> impl Future<Output = ()> + Send {
        let at = Location::caller();
        let message = Message::text(text.into());
        async move {
            if let Err(e) = self.write(message).await {
                panic!("websocket write: {e} (called at {at})");
            }
        }
    }

    /// Writes any frame, returning a failure.
    pub async fn write(&self, message: Message) -> Result<(), String> {
        match timeout(Duration::from_secs(5), async { self.sink.lock().await.send(message).await }).await {
            Ok(r) => r.map_err(|e: Error| e.to_string()),
            Err(_) => Err("not accepted within 5 seconds".to_owned()),
        }
    }

    /// Starts an operation.
    #[track_caller]
    pub fn subscribe(&self, id: &str, query: &str, vars: Json) -> impl Future<Output = ()> + Send {
        self.send(json!({"id": id, "type": "subscribe", "payload": {"query": query, "variables": vars}}))
    }

    /// Stops an operation.
    #[track_caller]
    pub fn complete(&self, id: &str) -> impl Future<Output = ()> + Send {
        self.send(json!({"id": id, "type": "complete"}))
    }

    /// Returns the next message (of any operation), failing the test when none
    /// arrives in time or the socket closes.
    #[track_caller]
    pub fn read(&self, within: Duration) -> impl Future<Output = WsMessage> + Send {
        let at = Location::caller();
        async move {
            match timeout(within, async { self.messages.lock().await.recv().await }).await {
                Ok(Some(m)) => m,
                Ok(None) => panic!(
                    "websocket closed ({}) while waiting for a message (called at {at})",
                    self.close_status().await
                ),
                Err(_) => panic!("no websocket message within {within:?} (called at {at})"),
            }
        }
    }

    /// Returns the next message for operation `id`, failing on a message for
    /// another operation.
    #[track_caller]
    pub fn next(&self, id: &str, within: Duration) -> impl Future<Output = WsMessage> + Send {
        let at = Location::caller();
        let message = self.read(within);
        async move {
            let m = message.await;
            assert_eq!(m.id, id, "expected a message for {id:?}, got {m:?} (called at {at})");
            m
        }
    }

    /// Asserts that no message arrives within `d`.
    #[track_caller]
    pub fn quiet(&self, d: Duration) -> impl Future<Output = ()> + Send {
        let at = Location::caller();
        async move {
            match timeout(d, async { self.messages.lock().await.recv().await }).await {
                Ok(Some(m)) => panic!("expected no message, got {m:?} (called at {at})"),
                Ok(None) => {
                    panic!("websocket closed ({}) unexpectedly (called at {at})", self.close_status().await)
                }
                Err(_) => {}
            }
        }
    }

    async fn close_status(&self) -> String {
        let mut closed = self.closed.clone();
        let _ = timeout(Duration::from_secs(1), closed.wait_for(Option::is_some)).await;
        match &*self.closed.borrow() {
            Some((code, reason)) => format!("status {code} {reason:?}"),
            None => "status unknown".to_owned(),
        }
    }

    /// Waits for the server to close the socket and returns the close code
    /// ([`NO_CLOSE_FRAME`] if it only hung up) and reason. Messages arriving
    /// meanwhile are discarded.
    #[track_caller]
    pub fn wait_close(&self, within: Duration) -> impl Future<Output = (i32, String)> + Send {
        let at = Location::caller();
        async move {
            let deadline = Instant::now() + within;
            let mut closed = self.closed.clone();
            let end = match timeout_at(deadline, closed.wait_for(Option::is_some)).await {
                Ok(Ok(end)) => end.clone(),
                _ => panic!("websocket not closed within {within:?} (called at {at})"),
            };
            while self.messages.lock().await.try_recv().is_ok() {}
            end.unwrap_or((NO_CLOSE_FRAME, String::new()))
        }
    }

    /// Closes the client side: sends a close frame and gives the server a
    /// moment to answer.
    pub async fn close(&self) {
        let frame = CloseFrame { code: (NORMAL_CLOSURE as u16).into(), reason: "".into() };
        let _ = self.write(Message::Close(Some(frame))).await;
        let mut closed = self.closed.clone();
        tokio::select! {
            _ = closed.wait_for(Option::is_some) => {}
            () = sleep(Duration::from_secs(5)) => {}
        }
    }
}
