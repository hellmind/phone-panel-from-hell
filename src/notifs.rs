//! Desktop notifications: eavesdrops `Notify` on the session bus (BecomeMonitor) and keeps the last 20.
//! - Also watches the notification daemon's reply to learn each notification id: one that replaces another
//!   (replaces_id: progress, new track) overwrites its row instead of adding one.
//! - The same notification repeated within 10 min moves to the top with "(×N)" instead of duplicating.
//! - Skips transient ones (hint `transient`) and OSDs (`x-canonical-private-synchronous`).
//! - The list is saved to ~/.local/state/hellpanel/notifs.json (survives restarts).
//! Note: a monitor connection must never send anything after BecomeMonitor (the bus would drop it); zbus does not
//! reply to method calls unless an ObjectServer is used, so this is safe.
use crate::{util, App};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use zbus::message::Type;
use zbus::zvariant::OwnedValue;

const IGNORE: [&str; 1] = ["hellpanel"];
const REPEAT_MS: u64 = 10 * 60 * 1000;
const MAX: usize = 20;

#[derive(Serialize, Deserialize, Clone)]
struct Item {
    ts: u64,
    h: String,
    app: String,
    title: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    n: Option<u32>,
    /// original title (without "×N")
    #[serde(skip_serializing_if = "Option::is_none")]
    t0: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nid: Option<u32>,
    /// unique per row added in this run (0 = loaded from disk): what a pending Notify waits on. Not `ts`: a burst of
    /// notifications lands in the same millisecond.
    #[serde(skip)]
    seq: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct List {
    items: Vec<Item>,
}

/// Strips HTML tags and entities, collapses whitespace, truncates to `n` chars.
fn clean(s: &str, n: usize) -> String {
    let mut o = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::new();
            for d in chars.by_ref() {
                if d == '>' {
                    break;
                }
                tag.push(d.to_ascii_lowercase());
            }
            if tag.starts_with("br") || tag == "/p" {
                o.push(' ');
            }
        } else {
            o.push(c);
        }
    }
    let o = o.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'")
        .replace("&apos;", "'").replace("&nbsp;", " ").replace("&amp;", "&");
    let o = o.split_whitespace().collect::<Vec<_>>().join(" ");
    if o.chars().count() <= n { o } else { o.chars().take(n - 1).collect::<String>() + "…" }
}

struct Notifs {
    items: VecDeque<Item>,
    /// (sender, serial of the Notify call) → item seq, until the daemon replies with the id
    pending: VecDeque<((String, u32), u64)>,
    seq: u64,
}

impl Notifs {
    fn publish(&self, app: &App) {
        let j = serde_json::json!({"items": self.items}).to_string();
        util::save(&util::state_file("notifs.json"), &j);
        app.hub.set("notifs", j);
    }

    fn notify(&mut self, app_name: &str, replaces: u32, title: &str, body: &str, hints: &HashMap<String, OwnedValue>,
              key: (String, u32)) -> bool {
        let flag = |k: &str| hints.get(k).and_then(|v| bool::try_from(&**v).ok()).unwrap_or(false);
        if flag("transient") || hints.contains_key("x-canonical-private-synchronous") {
            return false;
        }
        let mut app = clean(app_name, 40);
        if app.is_empty() {
            app = hints.get("desktop-entry").and_then(|v| <&str>::try_from(&**v).ok()).map(|s| clean(s, 40)).unwrap_or_default();
        }
        let (title, body) = (clean(title, 200), clean(body, 200));
        if IGNORE.contains(&app.as_str()) || (title.is_empty() && body.is_empty()) {
            return false;
        }
        let app = if app.is_empty() { "?".to_string() } else { app };
        let now = util::now_ms();
        let old = self.items.iter().position(|x| replaces != 0 && x.nid == Some(replaces)).or_else(|| {
            self.items.iter().position(|x| x.app == app && x.t0.as_deref().unwrap_or(&x.title) == title
                && x.text == body && now.saturating_sub(x.ts) < REPEAT_MS)
        });
        self.seq += 1;
        let mut it = Item { ts: now, h: util::local_hhmm(), app, title: title.clone(), text: body, n: None, t0: None, nid: None,
            seq: self.seq };
        if let Some(i) = old {
            let v = self.items.remove(i).unwrap();
            if replaces == 0 || v.nid != Some(replaces) {
                let times = v.n.unwrap_or(1) + 1;
                it.n = Some(times);
                it.title = if title.is_empty() { format!("(×{times})") } else { format!("{title} (×{times})") };
                it.t0 = Some(title);
            }
            it.nid = v.nid;
        }
        self.pending.push_back((key, self.seq));
        if self.pending.len() > 50 {
            self.pending.pop_front();
        }
        self.items.push_front(it);
        self.items.truncate(MAX);
        true
    }

    fn reply(&mut self, key: (String, u32), id: u32) -> bool {
        let Some(i) = self.pending.iter().position(|p| p.0 == key) else { return false };
        let (_, seq) = self.pending.remove(i).unwrap();
        match self.items.iter_mut().find(|x| x.seq == seq) {
            Some(it) => {
                it.nid = Some(id);
                true
            }
            None => false,
        }
    }
}

pub async fn task(app: Arc<App>) {
    let l: List = std::fs::read_to_string(util::state_file("notifs.json")).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let mut n = Notifs { items: l.items.into_iter().take(MAX).collect(), pending: VecDeque::new(), seq: 0 };
    n.publish(&app);
    loop {
        if let Err(e) = listen(&app, &mut n).await {
            eprintln!("notifications (D-Bus): {e}");
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

async fn listen(app: &App, n: &mut Notifs) -> zbus::Result<()> {
    let c = zbus::connection::Builder::session()?.build().await?;
    let rules = vec!["type='method_call',interface='org.freedesktop.Notifications',member='Notify'",
                     "type='method_return',sender='org.freedesktop.Notifications'"];
    let mut s = zbus::MessageStream::from(&c);
    c.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus.Monitoring"),
        "BecomeMonitor", &(rules, 0u32)).await?;
    eprintln!("listening for notifications ({} saved)", n.items.len());
    while let Some(m) = s.next().await {
        let m = m?;
        let h = m.header();
        match h.message_type() {
            Type::MethodCall if h.member().is_some_and(|x| x.as_str() == "Notify")
                && h.interface().is_some_and(|x| x.as_str() == "org.freedesktop.Notifications") => {
                type Args = (String, u32, String, String, String, Vec<String>, HashMap<String, OwnedValue>, i32);
                let Ok(a) = m.body().deserialize::<Args>() else { continue };
                let key = (h.sender().map(|x| x.to_string()).unwrap_or_default(), h.primary().serial_num().get());
                if n.notify(&a.0, a.1, &a.3, &a.4, &a.6, key) {
                    n.publish(app);
                }
            }
            Type::MethodReturn => {
                let (Some(d), Some(r)) = (h.destination(), h.reply_serial()) else { continue };
                if let Ok(id) = m.body().deserialize::<u32>() {
                    if n.reply((d.to_string(), r.get()), id) {
                        n.publish(app);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(serial: u32) -> (String, u32) {
        (":1.42".to_string(), serial)
    }

    /// Two notifications in the same millisecond (a chat or mail client's burst): each daemon reply must give its id
    /// to its own row, so a later update (replaces_id) of the first one overwrites it instead of adding a row.
    #[test]
    fn burst_keeps_each_id() {
        let hints = HashMap::new();
        for _ in 0..1000 {
            let mut n = Notifs { items: VecDeque::new(), pending: VecDeque::new(), seq: 0 };
            n.notify("chat", 0, "Ana", "one", &hints, key(10));
            n.notify("chat", 0, "Bea", "two", &hints, key(11));
            if n.items[0].ts != n.items[1].ts {
                continue; // a millisecond boundary fell between them; try again
            }
            assert!(n.reply(key(10), 7));
            assert!(n.reply(key(11), 8));
            let id = |t: &str| n.items.iter().find(|x| x.title == t).and_then(|x| x.nid);
            assert_eq!((id("Ana"), id("Bea")), (Some(7), Some(8)));
            n.notify("chat", 7, "Ana", "one, edited", &hints, key(12));
            assert_eq!(n.items.len(), 2);
            assert_eq!(n.items[0].text, "one, edited");
            return;
        }
        panic!("never got two notifications in the same millisecond");
    }
}
