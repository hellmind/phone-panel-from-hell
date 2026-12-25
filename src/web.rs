//! HTTP: the panel, the SSE streams and the actions. Two listeners:
//! - `port` (0.0.0.0): what the phone uses. NOTE: through adb reverse the phone also connects from 127.0.0.1, so
//!   "localhost only" cannot be checked by address on this port.
//! - `local_port` (127.0.0.1, never reverse-forwarded): host-only endpoints (place, doorbell test).
use crate::hub::{Event, Hub};
use crate::{util, App};
use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{self, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::Stream;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;

const PANEL: &str = include_str!("../web/panel.html");
const MONO_400: &[u8] = include_bytes!("../web/panelmono-400.woff2");
const MONO_700: &[u8] = include_bytes!("../web/panelmono-700.woff2");

/// Builds the panel HTML: embedded font, client config and the power-on URL (read from its file, outside git, never
/// logged). Returns the page and its version (hash): when it changes, open panels reload themselves.
pub fn build_panel(cfg: &crate::config::Config) -> (Bytes, String) {
    let ff = |weight: u32, b: &[u8]| {
        format!(r#"@font-face{{font-family:"PanelMono";font-weight:{weight};src:url(data:font/woff2;base64,{}) format("woff2")}}"#,
            util::base64(b))
    };
    let power_on = if cfg.power_on_url_file.is_empty() { String::new() } else {
        std::fs::read_to_string(util::path(&cfg.power_on_url_file)).map(|s| s.trim().to_string()).unwrap_or_else(|_| {
            eprintln!("cannot read power_on_url_file {}: the 'PC is off' screen cannot power it on", cfg.power_on_url_file);
            String::new()
        })
    };
    let buttons: Vec<_> = cfg.buttons.iter().map(|b| serde_json::json!({"id": b.id, "label": b.label})).collect();
    let conf = serde_json::json!({"name": cfg.name, "lang": cfg.lang, "buttons": buttons,
        "go2rtc": cfg.doorbell.go2rtc, "cameras": cfg.doorbell.cameras,
        "awayHint": cfg.place.away_hint, "wakingText": cfg.place.waking_text, "canWake": !cfg.place.wake_cmd.is_empty()});
    let h = PANEL.replace("/*FONT*/", &(ff(400, MONO_400) + &ff(700, MONO_700)))
        .replace("\"__CONF__\"", &conf.to_string())
        .replace("\"__POWER_ON_URL__\"", &serde_json::Value::String(power_on).to_string());
    let v = h.bytes().fold(0xcbf29ce484222325u64, |a, b| (a ^ b as u64).wrapping_mul(0x100000001b3));
    let v = format!("{:08x}", v as u32);
    (Bytes::from(h.replace("__VERSION__", &v)), v)
}

pub fn routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(panel))
        .route("/api/events", get(events))
        .route("/api/procs", get(procs))
        .route("/api/button/{id}", post(button))
        .route("/api/wake", post(wake))
        .route("/api/health", get(health))
        .layer(middleware::from_fn_with_state(Arc::new(app.cfg.allowed_hosts.clone()), guard))
        .with_state(app)
}

pub fn local_routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/place", put(place))
        .route("/api/doorbell/test", post(doorbell_test))
        .route("/api/health", get(health))
        .layer(middleware::from_fn_with_state(Arc::new(app.cfg.allowed_hosts.clone()), guard))
        .with_state(app)
}

/// Both listeners are reachable from any web page open in a browser on the PC (127.0.0.1) or on the LAN, and a page
/// can send a POST without reading the answer (form or `fetch` no-cors: no CORS preflight). Without this, any site
/// could press the buttons (`POST /api/button/ID`) or fire the doorbell view, and with DNS rebinding (a public name
/// that resolves to 127.0.0.1) it could also read the SSE streams (notification texts). So:
/// - `Host` must be an IP address, a name without dots (`localhost`, the hostname), a LAN-only suffix (`.local`,
///   `.lan`, `.localhost`, `.home.arpa`, `.internal`) or one of `allowed_hosts`: a rebinding attacker only controls
///   public names.
/// - a POST/PUT/… that carries `Origin` (browsers always send it) must come from the page served on that same host.
///   Clients without `Origin` (curl, scripts, the app's health probe) are not browsers and pass.
async fn guard(State(extra): State<Arc<Vec<String>>>, req: Request, next: Next) -> Response {
    let h = req.headers();
    let host = h.get(header::HOST).map(|v| v.to_str().unwrap_or(""));
    let origin = h.get(header::ORIGIN).map(|v| v.to_str().unwrap_or("null"));
    if allowed(req.method(), host, origin, &extra) {
        next.run(req).await
    } else {
        eprintln!("refused {} {} (Host {:?}, Origin {:?})", req.method(), req.uri().path(), host, origin);
        StatusCode::FORBIDDEN.into_response()
    }
}

fn allowed(method: &Method, host: Option<&str>, origin: Option<&str>, extra: &[String]) -> bool {
    let Some(host) = host else { return true }; // HTTP/1.0 without Host: not a browser
    if !host_ok(host, extra) {
        return false;
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    match origin {
        None => true,
        // "null" (sandboxed iframe, file:) and any other site are refused
        Some(o) => o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")).is_some_and(|o| o.eq_ignore_ascii_case(host)),
    }
}

fn host_ok(host: &str, extra: &[String]) -> bool {
    if let Some(r) = host.strip_prefix('[') {
        // [IPv6]:port
        return r.split_once(']').is_some_and(|(ip, _)| ip.parse::<std::net::Ipv6Addr>().is_ok());
    }
    let name = match host.rsplit_once(':') {
        Some((n, p)) if p.bytes().all(|b| b.is_ascii_digit()) => n,
        _ => host,
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() {
        return false;
    }
    name.parse::<std::net::Ipv4Addr>().is_ok()
        || !name.contains('.')
        || [".localhost", ".local", ".lan", ".home.arpa", ".internal"].iter().any(|s| name.ends_with(s))
        || extra.iter().any(|x| x.trim_end_matches('.').eq_ignore_ascii_case(&name))
}

async fn panel(State(app): State<Arc<App>>) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], app.panel.clone())
}

/// SSE stream: optional first event, then the hub's remembered values, then live events.
fn sse(hub: &Arc<Hub>, first: Option<Event>) -> Sse<impl Stream<Item = Result<sse::Event, Infallible>>> {
    let (snap, rx, guard) = hub.subscribe();
    let queue: VecDeque<Event> = first.into_iter().chain(snap).collect();
    let s = futures_util::stream::unfold((rx, queue, guard, hub.clone()), |(mut rx, mut q, g, hub)| async move {
        loop {
            if let Some(e) = q.pop_front() {
                let ev = sse::Event::default().event(e.name).data(&*e.data);
                return Some((Ok(ev), (rx, q, g, hub)));
            }
            match rx.recv().await {
                Ok(e) => q.push_back(e),
                // the client fell behind: resend everything remembered
                Err(RecvError::Lagged(_)) => q.extend(hub.snapshot()),
                Err(RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(s).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

/// Open SSE streams (`/api/events` + `/api/procs`) at most. A phone uses one or two; each stream costs a socket and
/// keeps the measurers running. Beyond it: 503 (the client's EventSource is recreated later by the panel's watchdog).
pub const MAX_STREAMS: usize = 32;

fn streams_full(app: &App) -> bool {
    let n = app.hub.count() + app.hub_procs.count();
    if n >= MAX_STREAMS {
        eprintln!("refused SSE stream: {n} open");
    }
    n >= MAX_STREAMS
}

async fn events(State(app): State<Arc<App>>) -> Response {
    if streams_full(&app) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let hist = app.history.lock().unwrap().json();
    let hello = format!(r#"{{"v":"{}","t":{},"hist":{}}}"#, app.version, util::now_ms(), hist);
    sse(&app.hub, Some(Event { name: "hello", data: hello.into() })).into_response()
}

async fn procs(State(app): State<Arc<App>>) -> Response {
    if streams_full(&app) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    sse(&app.hub_procs, None).into_response()
}

/// Runs a command outside the service cgroup (systemd-run), so restarting hellpanel does not kill what it opened.
fn launch(cmd: &[String]) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let args: Vec<String> = cmd.iter().map(|a| if a.starts_with("~/") { util::path(a).to_string_lossy().into() } else { a.clone() }).collect();
    let r = tokio::process::Command::new("systemd-run")
        .args(["--user", "--collect", "--quiet", "--"])
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn();
    match r {
        Ok(mut h) => {
            tokio::spawn(async move { let _ = h.wait().await; });
            true
        }
        Err(e) => {
            eprintln!("cannot launch {}: {e}", args[0]);
            false
        }
    }
}

/// Button presses allowed: 20 at once, then 5 per second. Faster than anyone taps (repeated volume taps included), but
/// a script hammering `/api/button/ID` cannot fork thousands of `systemd-run` per second.
pub fn taps() -> crate::limits::Bucket {
    crate::limits::Bucket::new(20, Duration::from_millis(200))
}

/// Only commands listed in the config can run; nothing arbitrary comes from the phone.
async fn button(State(app): State<Arc<App>>, Path(id): Path<String>) -> StatusCode {
    match app.cfg.buttons.iter().find(|b| b.id == id) {
        Some(_) if !app.taps.lock().unwrap().take(std::time::Instant::now()) => StatusCode::TOO_MANY_REQUESTS,
        Some(b) if launch(&b.cmd) => StatusCode::NO_CONTENT,
        Some(_) => StatusCode::INTERNAL_SERVER_ERROR,
        None => StatusCode::NOT_FOUND,
    }
}

/// Tap on the dark "away" screen: runs `place.wake_cmd` (at most every 15 s).
async fn wake(State(app): State<Arc<App>>) -> StatusCode {
    if !app.away() || app.cfg.place.wake_cmd.is_empty() {
        return StatusCode::NO_CONTENT;
    }
    {
        let mut w = app.woken.lock().unwrap();
        if w.is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
            return StatusCode::ACCEPTED;
        }
        *w = Some(Instant::now());
    }
    if launch(&app.cfg.place.wake_cmd) { StatusCode::ACCEPTED } else { StatusCode::INTERNAL_SERVER_ERROR }
}

async fn health(State(app): State<Arc<App>>) -> impl IntoResponse {
    Json(serde_json::json!({"version": app.version, "uptime": app.started.elapsed().as_secs(),
        "clients": app.hub.count(), "procs_clients": app.hub_procs.count()}))
}

#[derive(serde::Deserialize)]
struct PlaceBody {
    place: String,
    panel: bool,
}

/// PUT /api/place {"place": "tv", "panel": false}: pushed by the place switcher (e.g. display-switch).
async fn place(State(app): State<Arc<App>>, Json(l): Json<PlaceBody>) -> StatusCode {
    app.hub.set("place", serde_json::json!({"place": l.place, "panel": l.panel}).to_string());
    StatusCode::NO_CONTENT
}

/// At startup: the place saved by the switcher (`place.startup_state`: a file with the place name, or its `key`
/// number) and whether it has the panel (`place.startup_conf`: INI with `[name]` sections, `panel = si|yes|true`).
pub fn load_place(app: &App) {
    let st = std::fs::read_to_string(util::path(&app.cfg.place.startup_state)).unwrap_or_default();
    let st = st.trim();
    let conf = std::fs::read_to_string(util::path(&app.cfg.place.startup_conf)).unwrap_or_default();
    let mut places: Vec<(String, String, bool)> = vec![]; // (name, key, panel)
    for l in conf.lines().map(str::trim) {
        if let Some(n) = l.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
            places.push((n.to_string(), String::new(), false));
        } else if let (Some((k, v)), Some(x)) = (l.split_once('='), places.last_mut()) {
            match k.trim() {
                "tecla" | "key" => x.1 = v.trim().to_string(),
                "panel" => x.2 = matches!(v.trim(), "si" | "yes" | "true"),
                _ => {}
            }
        }
    }
    let j = match places.iter().find(|x| x.0 == st || (!x.1.is_empty() && x.1 == st)).or(places.first()) {
        Some(x) => serde_json::json!({"place": x.0, "panel": x.2}),
        None => serde_json::json!({"place": "", "panel": true}),
    };
    eprintln!("place at startup: {j}");
    app.hub.set("place", j.to_string());
}

/// Tells the panels someone rang: the Doorbell view stays `doorbell.seconds` and goes away by itself.
pub fn rang(app: &Arc<App>) {
    let ts = util::now_ms();
    let secs = app.cfg.doorbell.seconds;
    eprintln!("doorbell rang {}", util::local_hhmm());
    app.hub.set("doorbell", serde_json::json!({"h": util::local_hhmm(), "ts": ts, "secs": secs}).to_string());
    let a = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(secs)).await;
        if a.hub.get("doorbell").is_some_and(|t| t.contains(&format!(r#""ts":{ts}"#))) {
            a.hub.clear("doorbell");
        }
    });
}

async fn doorbell_test(State(app): State<Arc<App>>) -> StatusCode {
    rang(&app);
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    const GET: &Method = &Method::GET;
    const POST: &Method = &Method::POST;

    #[test]
    fn hosts() {
        let none: &[String] = &[];
        for h in ["127.0.0.1:8780", "192.168.1.10:8780", "[::1]:8780", "localhost:8780", "LOCALHOST", "nuc:8780",
            "nuc.local:8780", "pc.lan", "pc.home.arpa:8780", "a.localhost:8780", "localhost.:8780"] {
            assert!(host_ok(h, none), "{h}");
        }
        for h in ["evil.example:8780", "127.0.0.1.nip.io:8780", "rebind.attacker.com", "", ":8780", "[evil]:8780",
            "pc.lan.evil.com"] {
            assert!(!host_ok(h, none), "{h}");
        }
        let extra = vec!["pc.tail1234.ts.net".to_string()];
        assert!(host_ok("PC.tail1234.ts.net:8780", &extra));
        assert!(!host_ok("other.ts.net:8780", &extra));
    }

    #[test]
    fn requests() {
        let h = Some("127.0.0.1:8780");
        // the panel itself, curl, the app's probe
        assert!(allowed(POST, h, Some("http://127.0.0.1:8780"), &[]));
        assert!(allowed(POST, Some("192.168.1.10:8780"), Some("http://192.168.1.10:8780"), &[]));
        assert!(allowed(POST, h, None, &[]));
        assert!(allowed(GET, h, Some("https://evil.example"), &[]));
        assert!(allowed(POST, None, None, &[]));
        // another site (CSRF), a sandboxed frame, DNS rebinding
        assert!(!allowed(POST, h, Some("https://evil.example"), &[]));
        assert!(!allowed(POST, h, Some("http://127.0.0.1:9999"), &[]));
        assert!(!allowed(POST, h, Some("null"), &[]));
        assert!(!allowed(POST, Some("evil.example:8780"), Some("http://evil.example:8780"), &[]));
        assert!(!allowed(GET, Some("evil.example:8780"), None, &[]));
    }

    /// Through the real middleware and HTTP stack.
    #[tokio::test]
    async fn layer() {
        use std::future::IntoFuture;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let r = Router::new().route("/b", post(|| async { StatusCode::NO_CONTENT }))
            .layer(middleware::from_fn_with_state(Arc::new(vec![]), guard));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        tokio::spawn(axum::serve(l, r).into_future());
        let status = |extra: String| async move {
            let mut s = tokio::net::TcpStream::connect(a).await.unwrap();
            let req = format!("POST /b HTTP/1.1\r\nHost: {a}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut b = String::new();
            s.read_to_string(&mut b).await.unwrap();
            b[9..12].to_string()
        };
        assert_eq!(status(String::new()).await, "204");
        assert_eq!(status(format!("Origin: http://{a}\r\n")).await, "204");
        assert_eq!(status("Origin: https://evil.example\r\n".into()).await, "403");
    }

    fn test_app(cfg: crate::config::Config) -> Arc<App> {
        Arc::new(App {
            hub: crate::hub::Hub::new(),
            hub_procs: crate::hub::Hub::new(),
            history: crate::metrics::History::new(),
            gpu: std::sync::Mutex::new(None),
            panel: Bytes::new(),
            version: "v".into(),
            woken: std::sync::Mutex::new(None),
            taps: std::sync::Mutex::new(taps()),
            started: Instant::now(),
            cfg,
        })
    }

    #[tokio::test]
    async fn sse_streams_are_capped() {
        let app = test_app(Default::default());
        let mut open = vec![];
        for i in 0..MAX_STREAMS {
            let r = if i % 2 == 0 { events(State(app.clone())).await } else { procs(State(app.clone())).await };
            assert_eq!(r.status(), StatusCode::OK);
            open.push(r);
        }
        assert_eq!(events(State(app.clone())).await.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(procs(State(app.clone())).await.status(), StatusCode::SERVICE_UNAVAILABLE);
        open.pop(); // a client goes away: its place is free again
        assert_eq!(events(State(app.clone())).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn button_presses_are_rate_limited() {
        // empty cmd: launch() refuses (500) without running anything
        let b = crate::config::Button { id: "x".into(), label: "X".into(), cmd: vec![] };
        let app = test_app(crate::config::Config { buttons: vec![b], ..Default::default() });
        for _ in 0..20 {
            assert_eq!(button(State(app.clone()), Path("x".into())).await, StatusCode::INTERNAL_SERVER_ERROR);
        }
        assert_eq!(button(State(app.clone()), Path("x".into())).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(button(State(app.clone()), Path("nope".into())).await, StatusCode::NOT_FOUND);
    }
}
