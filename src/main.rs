//! hellpanel: agent that turns an old Android phone into a status panel for a Linux PC.
//! Serves the panel (web/panel.html) and streams data over SSE, measuring only while someone is watching.
//! See AGENTS.md for the contract, costs and pitfalls.
mod adb;
mod audio;
mod config;
mod doorbell;
mod hub;
mod limits;
mod media;
mod metrics;
mod notifs;
mod procs;
mod util;
mod weather;
mod web;

use axum::serve::ListenerExt;
use std::future::IntoFuture;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub struct App {
    pub cfg: config::Config,
    pub hub: Arc<hub::Hub>,
    pub hub_procs: Arc<hub::Hub>,
    pub history: Mutex<metrics::History>,
    /// Last gpu_metrics read (temperatures and power for the slow values).
    pub gpu: Mutex<Option<metrics::Gpu>>,
    pub panel: axum::body::Bytes,
    pub version: String,
    /// Last wake command run from the phone (do not repeat it on every tap).
    pub woken: Mutex<Option<Instant>>,
    /// Button presses (each one forks systemd-run): see `web::button`.
    pub taps: Mutex<limits::Bucket>,
    pub started: Instant,
}

impl App {
    /// Is the PC "away" (in a place without the panel)?
    pub fn away(&self) -> bool {
        self.hub.get("place").is_some_and(|l| l.contains(r#""panel":false"#))
    }
}

/// Logs the anonymous memory (resident - file-backed) every time it doubles past 8 MB (checked every 60 s; reading
/// /proc/self/statm is ~1 µs). Normal is ~2 MB; the unit has MemoryMax=64M as a safety net.
async fn memory_watch() {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    let mut threshold = 8 << 20;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let f: Vec<u64> = std::fs::read_to_string("/proc/self/statm").unwrap_or_default()
            .split_whitespace().filter_map(|x| x.parse().ok()).collect();
        let rss = f.get(1).zip(f.get(2)).map(|(r, s)| r.saturating_sub(*s)).unwrap_or(0) * page;
        if rss >= threshold {
            eprintln!("memory: anon {} MB", rss >> 20);
            while threshold <= rss {
                threshold *= 2;
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cfg = config::load();
    let (panel, version) = web::build_panel(&cfg);
    let app = Arc::new(App {
        hub: hub::Hub::new(),
        hub_procs: hub::Hub::new(),
        history: metrics::History::new(),
        gpu: Mutex::new(None),
        panel,
        version,
        woken: Mutex::new(None),
        taps: Mutex::new(web::taps()),
        started: Instant::now(),
        cfg,
    });
    web::load_place(&app);
    tokio::spawn(metrics::fast(app.clone()));
    tokio::spawn(metrics::slow(app.clone()));
    tokio::spawn(procs::task(app.clone()));
    tokio::spawn(weather::task(app.clone()));
    tokio::spawn(media::task(app.clone()));
    tokio::spawn(notifs::task(app.clone()));
    tokio::spawn(adb::task(app.clone()));
    tokio::spawn(doorbell::task(app.clone()));
    audio::start(app.clone());
    tokio::spawn(memory_watch());

    let local = tokio::net::TcpListener::bind(("127.0.0.1", app.cfg.local_port)).await
        .unwrap_or_else(|e| panic!("cannot bind 127.0.0.1:{}: {e}", app.cfg.local_port));
    let lan = tokio::net::TcpListener::bind(("0.0.0.0", app.cfg.port)).await
        .unwrap_or_else(|e| panic!("cannot bind port {}: {e}", app.cfg.port));
    eprintln!("hellpanel {} on :{} (local :{})", app.version, app.cfg.port, app.cfg.local_port);
    tokio::spawn(axum::serve(local, web::local_routes(app.clone())).into_future());
    let lan = limits::Limited::new(lan, limits::PANEL).tap_io(|c| drop_dead_peers(c.tcp_mut()));
    axum::serve(lan, web::routes(app)).await.unwrap();
}

/// A phone that leaves the network (Wi-Fi off, out of range) never closes its SSE stream: without this the agent keeps
/// counting it as a viewer (and measuring) until the kernel gives up, ~15 min later. TCP_USER_TIMEOUT closes the
/// connection when sent data stays unacknowledged for 30 s (SSE sends every `fast_ms`, so this is what fires);
/// keepalive covers idle connections. Via adb reverse the peer is the local adb server, which closes by itself.
fn drop_dead_peers(s: &mut tokio::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = s.as_raw_fd();
    let set = |level, opt, v: libc::c_int| unsafe {
        libc::setsockopt(fd, level, opt, &v as *const _ as *const libc::c_void, std::mem::size_of::<libc::c_int>() as u32);
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 20);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 5);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3);
    set(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 30_000);
}
