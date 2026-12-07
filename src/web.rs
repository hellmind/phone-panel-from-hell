//! HTTP: the panel, the SSE streams and the actions. Two listeners:
//! - `port` (0.0.0.0): what the phone uses. NOTE: through adb reverse the phone also connects from 127.0.0.1, so
//!   "localhost only" cannot be checked by address on this port.
//! - `local_port` (127.0.0.1, never reverse-forwarded): host-only endpoints (place, doorbell test).
use crate::hub::{Event, Hub};
use crate::{util, App};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{self, KeepAlive, Sse};
use axum::response::IntoResponse;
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
        .with_state(app)
}

pub fn local_routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/place", put(place))
        .route("/api/doorbell/test", post(doorbell_test))
        .route("/api/health", get(health))
        .with_state(app)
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

async fn events(State(app): State<Arc<App>>) -> impl IntoResponse {
    let hist = app.history.lock().unwrap().json();
    let hello = format!(r#"{{"v":"{}","t":{},"hist":{}}}"#, app.version, util::now_ms(), hist);
    sse(&app.hub, Some(Event { name: "hello", data: hello.into() }))
}

async fn procs(State(app): State<Arc<App>>) -> impl IntoResponse {
    sse(&app.hub_procs, None)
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

/// Only commands listed in the config can run; nothing arbitrary comes from the phone.
async fn button(State(app): State<Arc<App>>, Path(id): Path<String>) -> StatusCode {
    match app.cfg.buttons.iter().find(|b| b.id == id) {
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
