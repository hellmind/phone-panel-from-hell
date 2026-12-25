//! Limits for the panel port, which is open to the LAN without authentication. axum's `serve` has no header read
//! timeout and no connection limit, so one host could hold sockets (and file descriptors) forever: open connections
//! and never finish the request (slowloris), or keep idle keep-alive connections. `Limited` wraps the listener:
//! - at most `max_total` connections, and `max_per_ip` from one LAN address (loopback is exempt: through adb reverse
//!   the phone arrives from 127.0.0.1, and so does any browser on the PC). Over the limit the socket is closed at once.
//! - a request must arrive whole within `header` of its first byte (or of the accept), else the connection is closed.
//! - a connection with no traffic either way for `idle` is closed. SSE streams write at least every 15 s (keep-alive
//!   comments), so they never hit it; idle keep-alive sockets do, and browsers simply open a new one.
use axum::serve::Listener;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Sleep};

#[derive(Clone, Copy)]
pub struct Limits {
    pub max_total: usize,
    pub max_per_ip: usize,
    pub header: Duration,
    pub idle: Duration,
}

/// Generous for one phone (a WebView opens at most 6 connections per origin, plus the app's probes) and a few
/// browsers; small next to the default 1024 file descriptors and the unit's MemoryMax. `max_per_ip` is half of
/// `web::MAX_STREAMS`, so one LAN host cannot take every SSE slot.
pub const PANEL: Limits =
    Limits { max_total: 256, max_per_ip: 16, header: Duration::from_secs(10), idle: Duration::from_secs(120) };

#[derive(Default)]
struct Counts {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

pub struct Limited {
    inner: TcpListener,
    limits: Limits,
    counts: Arc<Mutex<Counts>>,
    /// Last "over the limit" log line (do not flood the journal while someone hammers the port).
    logged: Option<std::time::Instant>,
}

impl Limited {
    pub fn new(inner: TcpListener, limits: Limits) -> Limited {
        Limited { inner, limits, counts: Arc::default(), logged: None }
    }

    /// Takes a slot for `ip`, or None if over a limit.
    fn admit(&self, ip: IpAddr) -> Option<Slot> {
        let mut c = self.counts.lock().unwrap();
        let mine = c.per_ip.get(&ip).copied().unwrap_or(0);
        if c.total >= self.limits.max_total || (!ip.is_loopback() && mine >= self.limits.max_per_ip) {
            return None;
        }
        c.total += 1;
        *c.per_ip.entry(ip).or_default() += 1;
        Some(Slot { ip, counts: self.counts.clone() })
    }
}

impl Listener for Limited {
    type Io = Conn;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Conn, SocketAddr) {
        loop {
            let (s, addr) = Listener::accept(&mut self.inner).await;
            match self.admit(addr.ip()) {
                Some(slot) => {
                    let deadline = Instant::now() + self.limits.header;
                    let timer = Box::pin(tokio::time::sleep_until(deadline));
                    return (Conn { io: s, timer, waiting: true, limits: self.limits, _slot: slot }, addr);
                }
                None => {
                    if self.logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                        self.logged = Some(std::time::Instant::now());
                        eprintln!("refused connection from {} (too many open connections)", addr.ip());
                    }
                    drop(s);
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

/// Frees the connection's place in the counts when it closes.
struct Slot {
    ip: IpAddr,
    counts: Arc<Mutex<Counts>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut c = self.counts.lock().unwrap();
        c.total = c.total.saturating_sub(1);
        if let Some(n) = c.per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                c.per_ip.remove(&self.ip);
            }
        }
    }
}

/// An accepted connection with its deadline: `waiting` (a request is being read) → `header` from its first byte; else
/// `idle` from the last write. A write means the request was read, so it ends the header wait.
pub struct Conn {
    io: TcpStream,
    timer: Pin<Box<Sleep>>,
    waiting: bool,
    limits: Limits,
    _slot: Slot,
}

impl Conn {
    pub fn tcp_mut(&mut self) -> &mut TcpStream {
        &mut self.io
    }

    fn wrote(&mut self, n: usize) {
        if n > 0 {
            self.waiting = false;
            self.timer.as_mut().reset(Instant::now() + self.limits.idle);
        }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "request or idle timeout")
}

impl AsyncRead for Conn {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = &mut *self;
        // checked before reading too: a client trickling one byte at a time is always "ready"
        if Instant::now() >= me.timer.deadline() {
            return Poll::Ready(Err(timed_out()));
        }
        let before = buf.filled().len();
        match Pin::new(&mut me.io).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before && !me.waiting {
                    me.waiting = true;
                    me.timer.as_mut().reset(Instant::now() + me.limits.header);
                }
                Poll::Ready(Ok(()))
            }
            Poll::Pending => match me.timer.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(timed_out())),
                Poll::Pending => Poll::Pending,
            },
            r => r,
        }
    }
}

impl AsyncWrite for Conn {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[u8]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write(cx, b);
        if let Poll::Ready(Ok(n)) = r {
            self.wrote(n);
        }
        r
    }

    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write_vectored(cx, b);
        if let Poll::Ready(Ok(n)) = r {
            self.wrote(n);
        }
        r
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Token bucket: `burst` actions at once, then one every `every`.
pub struct Bucket {
    burst: f64,
    every: Duration,
    tokens: f64,
    at: std::time::Instant,
}

impl Bucket {
    pub fn new(burst: u32, every: Duration) -> Bucket {
        Bucket { burst: burst as f64, every, tokens: burst as f64, at: std::time::Instant::now() }
    }

    pub fn take(&mut self, now: std::time::Instant) -> bool {
        let refill = now.saturating_duration_since(self.at).as_secs_f64() / self.every.as_secs_f64();
        self.tokens = (self.tokens + refill).min(self.burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::IntoFuture;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const FAST: Limits =
        Limits { max_total: 4, max_per_ip: 4, header: Duration::from_millis(300), idle: Duration::from_millis(600) };

    async fn server(limits: Limits) -> SocketAddr {
        let r = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let l = Limited::new(TcpListener::bind("127.0.0.1:0").await.unwrap(), limits);
        let a = l.local_addr().unwrap();
        tokio::spawn(axum::serve(l, r).into_future());
        a
    }

    /// Reads until the server closes; Err if it is still open after `max`.
    async fn closed_within(s: &mut TcpStream, max: Duration) -> Result<String, ()> {
        let mut b = vec![];
        match tokio::time::timeout(max, s.read_to_end(&mut b)).await {
            Ok(_) => Ok(String::from_utf8_lossy(&b).into_owned()),
            Err(_) => Err(()),
        }
    }

    #[tokio::test]
    async fn unfinished_request_is_closed() {
        let a = server(FAST).await;
        let mut s = TcpStream::connect(a).await.unwrap();
        // trickle a request that never ends
        for _ in 0..5 {
            if s.write_all(b"X-A: b\r\n").await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(closed_within(&mut s, Duration::from_secs(2)).await.is_ok());
        // silent connection too
        let mut s = TcpStream::connect(a).await.unwrap();
        assert!(closed_within(&mut s, Duration::from_secs(2)).await.is_ok());
    }

    #[tokio::test]
    async fn keep_alive_works_then_idle_is_closed() {
        let a = server(FAST).await;
        let mut s = TcpStream::connect(a).await.unwrap();
        let req = format!("GET / HTTP/1.1\r\nHost: {a}\r\n\r\n");
        let mut b = [0u8; 256];
        for _ in 0..2 {
            s.write_all(req.as_bytes()).await.unwrap();
            let n = s.read(&mut b).await.unwrap();
            assert!(String::from_utf8_lossy(&b[..n]).starts_with("HTTP/1.1 200"));
            // longer than `header`, shorter than `idle`: still open after a response
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        assert!(closed_within(&mut s, Duration::from_secs(2)).await.is_ok());
    }

    #[tokio::test]
    async fn connection_cap() {
        let a = server(Limits { header: Duration::from_secs(30), idle: Duration::from_secs(30), ..FAST }).await;
        let mut held = vec![];
        for _ in 0..FAST.max_total {
            held.push(TcpStream::connect(a).await.unwrap());
        }
        let mut extra = TcpStream::connect(a).await.unwrap();
        assert_eq!(closed_within(&mut extra, Duration::from_secs(2)).await, Ok(String::new()));
        drop(held.pop());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut s = TcpStream::connect(a).await.unwrap();
        s.write_all(format!("GET / HTTP/1.1\r\nHost: {a}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        assert!(closed_within(&mut s, Duration::from_secs(2)).await.unwrap().starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn per_ip_cap_spares_loopback() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let lim = Limits { max_total: 3, max_per_ip: 2, ..FAST };
            let l = Limited::new(TcpListener::bind("127.0.0.1:0").await.unwrap(), lim);
            let lan: IpAddr = "192.168.1.20".parse().unwrap();
            let lo: IpAddr = "127.0.0.1".parse().unwrap();
            let mut held: Vec<Slot> = (0..2).map(|_| l.admit(lan).unwrap()).collect();
            assert!(l.admit(lan).is_none());
            held.push(l.admit(lo).unwrap());
            assert!(l.admit(lo).is_none()); // total
            held.clear();
            assert_eq!(l.counts.lock().unwrap().total, 0);
            assert!(l.counts.lock().unwrap().per_ip.is_empty());
        });
    }

    #[test]
    fn bucket() {
        let mut b = Bucket::new(3, Duration::from_millis(200));
        let t = b.at;
        assert!((0..3).all(|_| b.take(t)));
        assert!(!b.take(t));
        assert!(b.take(t + Duration::from_millis(200)));
        assert!(!b.take(t + Duration::from_millis(250)));
        assert!((0..3).all(|_| b.take(t + Duration::from_secs(10))));
        assert!(!b.take(t + Duration::from_secs(10)));
    }
}
