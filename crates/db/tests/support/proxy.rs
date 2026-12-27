//! A TCP proxy in front of the database that understands packet framing. It
//! records the commands a client sends, can answer one with an error, and
//! can offer TLS on behalf of a server that has none.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gqlgate_db::DbOptions;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

pub const PING: u8 = 0x0e;
pub const QUERY: u8 = 0x03;
pub const PREPARE: u8 = 0x16;
pub const EXECUTE: u8 = 0x17;
pub const CLOSE: u8 = 0x19;
pub const RESET: u8 = 0x1f;

const CLIENT_SSL: u8 = 0x08; // in the second capability byte

#[derive(Default)]
struct Shared {
    commands: Mutex<Vec<(u8, String)>>,
    errors: Mutex<VecDeque<(u8, u16, &'static str)>>,
    connections: AtomicUsize,
    encrypted: AtomicUsize,
}

pub struct Proxy {
    shared: Arc<Shared>,
}

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

struct Packet {
    seq: u8,
    body: Vec<u8>,
}

async fn read(r: &mut Reader) -> io::Result<Packet> {
    let mut head = [0; 4];
    r.read_exact(&mut head).await?;
    let mut body = vec![0; u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize];
    r.read_exact(&mut body).await?;
    Ok(Packet { seq: head[3], body })
}

async fn write(w: &mut Writer, p: &Packet) -> io::Result<()> {
    let len = (p.body.len() as u32).to_le_bytes();
    let mut data = vec![len[0], len[1], len[2], p.seq];
    data.extend_from_slice(&p.body);
    w.write_all(&data).await?;
    w.flush().await
}

impl Proxy {
    /// Starts a proxy for the server of `options`, which it redirects here.
    pub async fn start(options: &mut DbOptions, tls: Option<TlsAcceptor>) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let target = (options.host.clone(), options.port);
        options.host = "localhost".to_owned();
        options.port = port;
        let shared = Arc::new(Shared::default());
        let state = shared.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                state.connections.fetch_add(1, Ordering::Relaxed);
                let server = TcpStream::connect(target.clone()).await.unwrap();
                let _ = server.set_nodelay(true);
                let _ = client.set_nodelay(true);
                // Errors only mean that one side hung up.
                tokio::spawn(serve(client, server, tls.clone(), state.clone()));
            }
        });
        Proxy { shared }
    }

    /// How often `command` was sent.
    pub fn count(&self, command: u8) -> usize {
        self.shared.commands.lock().unwrap().iter().filter(|(c, _)| *c == command).count()
    }

    /// The texts sent with `command`.
    pub fn texts(&self, command: u8) -> Vec<String> {
        self.shared.commands.lock().unwrap().iter().filter(|(c, _)| *c == command).map(|(_, t)| t.clone()).collect()
    }

    pub fn clear(&self) {
        self.shared.commands.lock().unwrap().clear();
    }

    /// Answers the next `command` with an error instead of passing it on.
    pub fn fail_next(&self, command: u8, code: u16, message: &'static str) {
        self.shared.errors.lock().unwrap().push_back((command, code, message));
    }

    pub fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::Relaxed)
    }

    pub fn encrypted(&self) -> usize {
        self.shared.encrypted.load(Ordering::Relaxed)
    }
}

async fn serve(client: TcpStream, server: TcpStream, tls: Option<TlsAcceptor>, shared: Arc<Shared>) -> io::Result<()> {
    let (r, w) = server.into_split();
    let (mut from_server, mut to_server): (Reader, Writer) = (Box::new(r), Box::new(w));
    let (mut from_client, mut to_client): (Reader, Writer);
    // After a TLS request the client's login packets are numbered one higher
    // than the server, which knows nothing of it, expects.
    let mut shift = 0;
    let mut greeting = read(&mut from_server).await?;
    match tls {
        Some(tls) => {
            // Version text, thread id, first scramble, filler, capabilities.
            let version_end = 1 + greeting.body[1..].iter().position(|b| *b == 0).unwrap();
            greeting.body[version_end + 1 + 4 + 8 + 1 + 1] |= CLIENT_SSL;
            let (r, w) = client.into_split();
            let (mut plain_r, mut plain_w): (Reader, Writer) = (Box::new(r), Box::new(w));
            write(&mut plain_w, &greeting).await?;
            let request = read(&mut plain_r).await?;
            let stream = tokio::io::join(plain_r, plain_w);
            if request.body.len() == 32 {
                let (r, w) = tokio::io::split(tls.accept(stream).await?);
                (from_client, to_client) = (Box::new(r), Box::new(w));
                shared.encrypted.fetch_add(1, Ordering::Relaxed);
                shift = 1;
            } else {
                let (r, w) = tokio::io::split(stream);
                (from_client, to_client) = (Box::new(r), Box::new(w));
                write(&mut to_server, &request).await?;
            }
        }
        None => {
            let (r, w) = client.into_split();
            (from_client, to_client) = (Box::new(r), Box::new(w));
            write(&mut to_client, &greeting).await?;
        }
    }

    let to_client = Arc::new(tokio::sync::Mutex::new(to_client));
    let back = to_client.clone();
    let downstream = async move {
        let mut login = true;
        loop {
            let mut p = read(&mut from_server).await?;
            if login {
                p.seq += shift;
                login = p.body.first() != Some(&0);
            }
            write(&mut *back.lock().await, &p).await?;
        }
    };
    let upstream = async move {
        let mut login = true;
        loop {
            let mut p = read(&mut from_client).await?;
            if p.seq == 0 {
                login = false;
                let command = p.body[0];
                shared
                    .commands
                    .lock()
                    .unwrap()
                    .push((command, String::from_utf8_lossy(&p.body[1..p.body.len().min(1000)]).into_owned()));
                let error = {
                    let mut errors = shared.errors.lock().unwrap();
                    if errors.front().is_some_and(|(c, ..)| *c == command) { errors.pop_front() } else { None }
                };
                if let Some((_, code, message)) = error {
                    let mut body = vec![0xff];
                    body.extend(code.to_le_bytes());
                    body.extend(b"#42000");
                    body.extend(message.as_bytes());
                    write(&mut *to_client.lock().await, &Packet { seq: 1, body }).await?;
                    continue;
                }
            } else if login {
                if shift == 1 && p.seq == 2 {
                    p.body[1] &= !CLIENT_SSL;
                }
                p.seq -= shift;
            }
            write(&mut to_server, &p).await?;
        }
    };
    // When one side is gone both connections are closed.
    let result: io::Result<()> = tokio::select! {
        r = downstream => r,
        r = upstream => r,
    };
    result
}
