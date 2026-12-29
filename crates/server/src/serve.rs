//! The listener: HTTP/1.1 and h2c connections, and their graceful end.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use hyper::service::service_fn;
use hyper::{StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OwnedSemaphorePermit;
use tokio::task::JoinSet;
use tokio::time::{Instant, Sleep};

use crate::Server;

/// How long a client may take to send a request's header.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a shutdown waits for requests and WebSockets to finish.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often an HTTP/2 connection is pinged, and how long the answer may
/// take: a client that vanished without closing its connection (or keeps it
/// idle forever) would otherwise hold it until the TCP keep-alive of the
/// operating system gives up, hours later.
const H2_PING_INTERVAL: Duration = Duration::from_secs(30);
const H2_PING_TIMEOUT: Duration = Duration::from_secs(10);

impl Server {
    /// Serves connections until `shutdown` completes, then stops accepting,
    /// closes the WebSockets (code 1001) and waits up to 5 seconds for the
    /// requests in flight; what is still running then is dropped.
    pub async fn serve(self: &Arc<Self>, listener: TcpListener, shutdown: impl Future) -> io::Result<()> {
        self.serve_with(listener, shutdown, HEADER_TIMEOUT).await
    }

    pub(crate) async fn serve_with(
        self: &Arc<Self>,
        listener: TcpListener,
        shutdown: impl Future,
        header_timeout: Duration,
    ) -> io::Result<()> {
        let mut http = auto::Builder::new(TokioExecutor::new());
        // hyper's own header timeout also runs while a kept-alive connection
        // is idle, which breaks the connection pools of clients and proxies.
        http.http1().header_read_timeout(None);
        http.http2()
            .timer(TokioTimer::new())
            .max_concurrent_streams(250)
            .keep_alive_interval(H2_PING_INTERVAL)
            .keep_alive_timeout(H2_PING_TIMEOUT);
        let graceful = GracefulShutdown::new();
        let mut connections = JoinSet::new();
        let mut shutdown = std::pin::pin!(shutdown);
        let mut backoff = Duration::ZERO;
        loop {
            // At server.max_connections, connections wait in the listen
            // backlog until one ends.
            let next = async {
                let slot = match &self.connections {
                    Some(slots) => slots.clone().acquire_owned().await.ok(),
                    None => None,
                };
                (slot, listener.accept().await)
            };
            let (slot, accepted) = tokio::select! {
                _ = &mut shutdown => break,
                Some(_) = connections.join_next() => continue,
                a = next => a,
            };
            let (stream, peer) = match accepted {
                Ok(a) => a,
                // The client gave up while it was queued.
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => {
                    continue;
                }
                // Out of file descriptors or memory: wait for some to be freed.
                Err(e) => {
                    backoff = (backoff * 2).clamp(Duration::from_millis(5), Duration::from_secs(1));
                    tracing::error!(err = %e, retry_in = ?backoff, "accepting a connection");
                    tokio::select! {
                        _ = &mut shutdown => break,
                        _ = tokio::time::sleep(backoff) => continue,
                    }
                }
            };
            backoff = Duration::ZERO;
            // Responses are written in one piece; waiting to fill a packet
            // only adds latency.
            let _ = stream.set_nodelay(true);
            let connection = self.connection(&http, Socket { stream, _slot: slot }, peer, header_timeout);
            let connection = graceful.watch(connection);
            connections.spawn(async move {
                if let Err(e) = connection.await {
                    tracing::debug!(%peer, err = %e, "connection ended");
                }
            });
        }
        drop(listener);
        let requests = tokio::time::timeout(SHUTDOWN_TIMEOUT, graceful.shutdown());
        let _ = tokio::join!(requests, self.shutdown(SHUTDOWN_TIMEOUT));
        connections.shutdown().await;
        Ok(())
    }

    fn connection(
        self: &Arc<Self>,
        http: &auto::Builder<TokioExecutor>,
        socket: Socket,
        peer: SocketAddr,
        header_timeout: Duration,
    ) -> impl hyper_util::server::graceful::GracefulConnection<Error = Box<dyn std::error::Error + Send + Sync>>
    + Send
    + 'static {
        let phase = Arc::new(Phase::default());
        let io = TokioIo::new(HeaderTimeout {
            socket,
            phase: phase.clone(),
            limit: header_timeout,
            timer: Box::pin(tokio::time::sleep(header_timeout)),
        });
        let server = self.clone();
        let service = service_fn(move |req| {
            let (server, phase) = (server.clone(), phase.clone());
            // The streams of an HTTP/2 connection overlap; it has shown by
            // now that it is no idler.
            let multiplexed = req.version() == Version::HTTP_2;
            phase.set(if multiplexed { Phase::OFF } else { Phase::BUSY });
            async move {
                let reply = server.handle_from(req, Some(peer)).await;
                if !multiplexed {
                    let upgraded = reply.status() == StatusCode::SWITCHING_PROTOCOLS;
                    phase.set(if upgraded { Phase::OFF } else { Phase::IDLE });
                }
                Ok::<_, Infallible>(reply)
            }
        });
        http.serve_connection_with_upgrades(io, service).into_owned()
    }
}

/// What a connection is doing, as far as the header timeout is concerned.
#[derive(Default)]
struct Phase(AtomicU8);

impl Phase {
    /// A request's header is awaited, and the time is running: from the
    /// start of the connection, later from the header's first byte.
    const HEADER: u8 = 0;
    /// A request is being served.
    const BUSY: u8 = 1;
    /// Between requests: may take any time.
    const IDLE: u8 = 2;
    /// No longer watched.
    const OFF: u8 = 3;

    fn set(&self, phase: u8) {
        self.0.store(phase, Relaxed);
    }
    fn get(&self) -> u8 {
        self.0.load(Relaxed)
    }
}

/// An accepted connection, with its place among server.max_connections:
/// it is given back when the connection is dropped, also after a WebSocket
/// upgrade took the connection over.
struct Socket {
    stream: TcpStream,
    _slot: Option<OwnedSemaphorePermit>,
}

/// Fails reads once a client takes too long to send a request header.
struct HeaderTimeout {
    socket: Socket,
    phase: Arc<Phase>,
    limit: Duration,
    timer: Pin<Box<Sleep>>,
}

impl AsyncRead for HeaderTimeout {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.socket.stream).poll_read(cx, buf);
        match self.phase.get() {
            Phase::HEADER if read.is_pending() => {
                ready!(self.timer.as_mut().poll(cx));
                Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
            }
            Phase::IDLE if buf.filled().len() > before => {
                let deadline = Instant::now() + self.limit;
                self.timer.as_mut().reset(deadline);
                self.phase.set(Phase::HEADER);
                read
            }
            _ => read,
        }
    }
}

impl AsyncWrite for HeaderTimeout {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket.stream).poll_write(cx, buf)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket.stream).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.socket.stream.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket.stream).poll_shutdown(cx)
    }
}
