//! Doorbell: listens for `doorbell.entity` → "on" on the Home Assistant websocket API (subscribe_trigger).
//! HA_URL and TOKEN are read at startup from `doorbell.ha_credentials` and are never logged or stored.
//! Test without ringing: POST 127.0.0.1:<local_port>/api/doorbell/test. Do not fake the real sensor in HA: other
//! automations (e.g. phone/WhatsApp alerts) may fire.
use crate::{util, App};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

fn credentials(app: &App) -> Option<(String, String)> {
    let s = std::fs::read_to_string(util::path(&app.cfg.doorbell.ha_credentials)).ok()?;
    let value = |k: &str| -> Option<String> {
        let l = s.lines().find(|l| l.starts_with(k))?;
        let v = l[k.len()..].trim();
        let v = v.split('#').next().unwrap_or("").trim().trim_matches(|c| c == '"' || c == '\'');
        (!v.is_empty()).then(|| v.to_string())
    };
    Some((value("HA_URL=")?.trim_end_matches('/').to_string(), value("TOKEN=")?))
}

enum End {
    Auth,
    Other(String),
}

fn other(e: impl std::fmt::Display) -> End {
    End::Other(e.to_string())
}

async fn listen(app: &Arc<App>, url: &str, token: &str) -> Result<(), End> {
    let ws_url = format!("{}/api/websocket", url.replacen("http", "ws", 1));
    let (mut ws, _) = timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(ws_url.as_str())).await
        .map_err(|_| other("connect timeout"))?.map_err(other)?;
    let recv = async |ws: &mut tokio_tungstenite::WebSocketStream<_>, secs: u64| -> Result<Option<serde_json::Value>, End> {
        loop {
            match timeout(Duration::from_secs(secs), ws.next()).await {
                Err(_) => return Ok(None),
                Ok(None) => return Err(other("Home Assistant closed the connection")),
                Ok(Some(Err(e))) => return Err(other(e)),
                Ok(Some(Ok(Message::Text(t)))) => return serde_json::from_str(&t).map(Some).map_err(other),
                Ok(Some(Ok(Message::Close(_)))) => return Err(other("Home Assistant closed the websocket")),
                Ok(Some(Ok(_))) => {} // ping/pong (tungstenite answers)
            }
        }
    };
    let msg = |v: serde_json::Value| Message::text(v.to_string());
    recv(&mut ws, 20).await?; // auth_required
    ws.send(msg(serde_json::json!({"type": "auth", "access_token": token}))).await.map_err(other)?;
    match recv(&mut ws, 20).await? {
        Some(r) if r["type"] == "auth_ok" => {}
        Some(r) if r["type"] == "auth_invalid" => return Err(End::Auth),
        _ => return Err(other("no auth_ok")),
    }
    let entity = &app.cfg.doorbell.entity;
    ws.send(msg(serde_json::json!({"id": 1, "type": "subscribe_trigger",
        "trigger": {"platform": "state", "entity_id": entity, "to": "on"}}))).await.map_err(other)?;
    match recv(&mut ws, 20).await? {
        Some(r) if r["success"] == true => {}
        r => return Err(other(format!("subscribe failed: {}", r.map(|r| r["error"].to_string()).unwrap_or_default()))),
    }
    eprintln!("doorbell: listening to {entity}");
    let (mut id, mut last) = (2u64, None::<Instant>);
    loop {
        let m = match recv(&mut ws, 45).await? {
            Some(m) => m,
            None => {
                // idle: check the connection is alive
                ws.send(msg(serde_json::json!({"id": id, "type": "ping"}))).await.map_err(other)?;
                id += 1;
                recv(&mut ws, 15).await?.ok_or_else(|| other("no answer to ping"))?
            }
        };
        if m["type"] == "event" && m["id"] == 1 {
            // sensor bounce: don't repeat
            if last.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
                last = Some(Instant::now());
                crate::web::rang(app);
            }
        }
    }
}

pub async fn task(app: Arc<App>) {
    if app.cfg.doorbell.ha_credentials.is_empty() || app.cfg.doorbell.entity.is_empty() {
        return;
    }
    let Some((url, token)) = credentials(&app) else {
        eprintln!("doorbell: HA_URL/TOKEN not found in {}; doorbell off", app.cfg.doorbell.ha_credentials);
        return;
    };
    let mut wait = 5;
    loop {
        let start = Instant::now();
        match listen(&app, &url, &token).await {
            Ok(()) => {}
            Err(End::Auth) => {
                eprintln!("doorbell: Home Assistant rejected the token");
                wait = 300;
            }
            Err(End::Other(e)) => {
                eprintln!("doorbell: connection lost: {e}");
                wait = if start.elapsed() > Duration::from_secs(120) { 5 } else { (wait * 2).min(120) };
            }
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}
