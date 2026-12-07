//! Now playing: MPRIS players over D-Bus. No polling: everything is re-read when a player signals a change
//! (PropertiesChanged) or a player appears/disappears (NameOwnerChanged).
use crate::App;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use zbus::zvariant::OwnedValue;
use zbus::{Connection, MatchRule, MessageStream};

const PREFIX: &str = "org.mpris.MediaPlayer2.";

struct Player {
    name: String,
    playing: bool,
    title: String,
    artist: String,
}

fn text(v: &OwnedValue) -> String {
    <&str>::try_from(&**v).map(str::to_string).unwrap_or_default()
}

async fn read(c: &Connection, bus_name: &str) -> Option<Player> {
    let m = c.call_method(Some(bus_name), "/org/mpris/MediaPlayer2", Some("org.freedesktop.DBus.Properties"), "GetAll",
        &("org.mpris.MediaPlayer2.Player",)).await.ok()?;
    let p: HashMap<String, OwnedValue> = m.body().deserialize().ok()?;
    let status = p.get("PlaybackStatus").map(text).unwrap_or_default();
    let md: HashMap<String, OwnedValue> = p.get("Metadata").and_then(|v| v.try_clone().ok()).and_then(|v| v.try_into().ok()).unwrap_or_default();
    let title = md.get("xesam:title").map(text).unwrap_or_default();
    let artist = md.get("xesam:artist").and_then(|v| v.try_clone().ok()).and_then(|v| Vec::<String>::try_from(v).ok())
        .map(|a| a.join(", ")).unwrap_or_default();
    if status == "Stopped" || title.is_empty() {
        return None;
    }
    // "org.mpris.MediaPlayer2.firefox.instance_1_23" → "firefox"
    let short = bus_name[PREFIX.len()..].split('.').next().unwrap_or("").to_string();
    Some(Player { name: short, playing: status == "Playing", title, artist })
}

async fn refresh(app: &App, c: &Connection, chosen: &mut String) {
    let Ok(m) = c.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &()).await else { return };
    let names: Vec<String> = m.body().deserialize().unwrap_or_default();
    let mut l = vec![];
    for n in names.iter().filter(|n| n.starts_with(PREFIX)) {
        if let Some(r) = read(c, n).await {
            l.push(r);
        }
    }
    // the playing one (prefer the previous); else the previous one paused; else any paused one
    let i = l.iter().position(|r| r.playing && r.name == *chosen)
        .or_else(|| l.iter().position(|r| r.playing))
        .or_else(|| l.iter().position(|r| r.name == *chosen))
        .or(if l.is_empty() { None } else { Some(0) });
    let j = match i {
        Some(i) => {
            let r = &l[i];
            *chosen = r.name.clone();
            serde_json::json!({"app": r.name, "title": r.title, "artist": r.artist, "playing": r.playing})
        }
        None => serde_json::json!({}),
    };
    app.hub.set("media", j.to_string());
}

pub async fn task(app: Arc<App>) {
    loop {
        if let Err(e) = listen(&app).await {
            eprintln!("media (D-Bus): {e}");
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

async fn listen(app: &App) -> zbus::Result<()> {
    let c = Connection::session().await?;
    let changes = MatchRule::builder().msg_type(zbus::message::Type::Signal).interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?.path("/org/mpris/MediaPlayer2")?.build();
    let owners = MatchRule::builder().msg_type(zbus::message::Type::Signal).sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?.member("NameOwnerChanged")?.arg0ns(PREFIX.trim_end_matches('.'))?.build();
    let mut s = futures_util::stream::select(MessageStream::for_match_rule(changes, &c, Some(64)).await?,
        MessageStream::for_match_rule(owners, &c, Some(64)).await?);
    let mut chosen = String::new();
    refresh(app, &c, &mut chosen).await;
    while let Some(m) = s.next().await {
        m?;
        // coalesce the burst (a track change sends several signals)
        tokio::time::sleep(Duration::from_millis(150)).await;
        while let Some(Some(_)) = futures_util::FutureExt::now_or_never(s.next()) {}
        refresh(app, &c, &mut chosen).await;
    }
    Ok(())
}
