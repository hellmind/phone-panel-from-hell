//! USB link to the phone: `adb reverse tcp:PORT tcp:PORT`, speaking the adb server protocol (127.0.0.1:5037)
//! directly instead of spawning `adb`.
//! - `host:track-devices`: the server reports every device change; a newly seen device gets the reverse. If setting
//!   it fails (adbd not ready yet, device offline) or stalls, it is retried every 5 s, up to 12 times, while the
//!   device stays connected: track-devices says nothing more until the device changes, so without a retry the phone
//!   would stay without the reverse until it is plugged in again.
//! - NEVER `reverse:list-forward` (`adb reverse --list`): on the reference phone (LG G3 Stylus, Android 5.0.2) it
//!   crashes adbd and the USB device re-enumerates. Not needed: the reverse is only lost when adbd restarts (the
//!   device reappears in track-devices) or the adb server restarts (track-devices drops; on reconnect every device
//!   counts as new).
//! - NEVER `kill-server` nor a private server on another port (would cut other adb users). If there is no server,
//!   one is started with `adb start-server` in its own systemd scope (so a hellpanel restart does not kill it), at
//!   most once a minute.
use crate::App;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

async fn request(s: &mut TcpStream, cmd: &str) -> io::Result<()> {
    s.write_all(format!("{:04x}{cmd}", cmd.len()).as_bytes()).await?;
    status(s).await
}

async fn status(s: &mut TcpStream) -> io::Result<()> {
    let mut st = [0u8; 4];
    s.read_exact(&mut st).await?;
    match &st {
        b"OKAY" => Ok(()),
        b"FAIL" => Err(io::Error::other(length_prefixed(s).await.unwrap_or_default())),
        _ => Err(io::Error::other(format!("unexpected adb reply: {:?}", String::from_utf8_lossy(&st)))),
    }
}

/// A message preceded by its length (4 hex digits).
async fn length_prefixed(s: &mut TcpStream) -> io::Result<String> {
    let mut n = [0u8; 4];
    s.read_exact(&mut n).await?;
    let n = usize::from_str_radix(std::str::from_utf8(&n).unwrap_or("0"), 16).unwrap_or(0);
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).await?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

const RETRY: Duration = Duration::from_secs(5);
const TRIES: u32 = 12;

/// `limit` bounds the whole exchange: a stalled server or adbd must not freeze the device loop.
async fn set_reverse(server: &str, p: u16, serial: &str, limit: Duration) -> io::Result<()> {
    timeout(limit, async {
        let mut s = TcpStream::connect(server).await?;
        request(&mut s, &format!("host:transport:{serial}")).await?;
        request(&mut s, &format!("reverse:forward:tcp:{p};tcp:{p}")).await?;
        let _ = timeout(Duration::from_secs(2), status(&mut s)).await; // second OKAY (reverse in place)
        Ok(())
    }).await.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "no answer")))
}

/// Devices in "device" state and the ones still waiting for their reverse (serial → tries left).
#[derive(Default)]
struct Devices {
    ready: HashSet<String>,
    pending: HashMap<String, u32>,
}

impl Devices {
    /// New device list from track-devices: new ones wait for the reverse, gone ones are forgotten.
    fn update(&mut self, l: HashSet<String>) {
        for serial in l.difference(&self.ready) {
            eprintln!("adb: {serial} connected");
            self.pending.insert(serial.clone(), TRIES);
        }
        for serial in self.ready.difference(&l) {
            eprintln!("adb: {serial} disconnected");
            self.pending.remove(serial);
        }
        self.ready = l;
    }

    fn todo(&self) -> Vec<String> {
        self.pending.keys().cloned().collect()
    }

    fn result(&mut self, serial: &str, ok: bool) {
        let Some(n) = self.pending.get_mut(serial) else { return };
        *n -= 1;
        if ok || *n == 0 {
            if !ok {
                eprintln!("adb: giving up on the reverse for {serial} until it reconnects");
            }
            self.pending.remove(serial);
        }
    }
}

/// Reads the device list on every change (own task: a cancelled partial read would lose bytes).
async fn track(app: Arc<App>, tx: mpsc::Sender<HashSet<String>>) -> io::Result<()> {
    let mut s = TcpStream::connect(&app.cfg.adb.server).await?;
    request(&mut s, "host:track-devices").await?;
    loop {
        let l = length_prefixed(&mut s).await?;
        let ready = l.lines().filter_map(|x| x.split_once('\t')).filter(|x| x.1 == "device").map(|x| x.0.to_string()).collect();
        if tx.send(ready).await.is_err() {
            return Ok(());
        }
    }
}

pub async fn task(app: Arc<App>) {
    if !app.cfg.adb.enabled {
        return;
    }
    let mut started: Option<Instant> = None;
    loop {
        let (tx, mut rx) = mpsc::channel(4);
        let tracker = tokio::spawn(track(app.clone(), tx));
        let mut dev = Devices::default();
        loop {
            let l = if dev.pending.is_empty() {
                rx.recv().await
            } else {
                // mpsc recv is cancel-safe: a list arriving during the wait is not lost
                tokio::select! {
                    l = rx.recv() => l,
                    _ = tokio::time::sleep(RETRY) => Some(dev.ready.clone()),
                }
            };
            let Some(l) = l else { break };
            dev.update(l);
            for serial in dev.todo() {
                tokio::time::sleep(Duration::from_millis(500)).await; // adbd may need a moment
                let p = app.cfg.port;
                let r = set_reverse(&app.cfg.adb.server, p, &serial, Duration::from_secs(10)).await;
                match &r {
                    Ok(()) => eprintln!("adb: reverse tcp:{p} set on {serial}"),
                    Err(e) => eprintln!("adb: reverse on {serial}: {e}"),
                }
                dev.result(&serial, r.is_ok());
            }
        }
        match tracker.await {
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
                if started.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                    started = Some(Instant::now());
                    eprintln!("adb: no server; starting one");
                    let _ = tokio::process::Command::new("systemd-run")
                        .args(["--user", "--scope", "--collect", "--quiet", "--unit=adb-server", "adb", "start-server"])
                        .stdin(std::process::Stdio::null()).status().await;
                }
            }
            Ok(Err(e)) => eprintln!("adb: {e}"),
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(l: &[&str]) -> HashSet<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn failed_reverse_is_retried_while_connected() {
        let mut d = Devices::default();
        d.update(set(&["A"]));
        assert_eq!(d.todo(), ["A"]);
        d.result("A", false); // adbd not ready yet
        assert_eq!(d.todo(), ["A"]); // retried on the next tick, though track-devices sent nothing new
        d.result("A", true);
        assert!(d.todo().is_empty());
        d.update(set(&["A"])); // same list again: nothing to do
        assert!(d.todo().is_empty());
        d.update(set(&[])); // unplugged
        d.update(set(&["A"])); // plugged again: new reverse
        assert_eq!(d.todo(), ["A"]);
        d.update(set(&[]));
        assert!(d.todo().is_empty()); // gone while pending: forgotten
    }

    #[test]
    fn gives_up_after_tries() {
        let mut d = Devices::default();
        d.update(set(&["A"]));
        for _ in 0..TRIES {
            assert_eq!(d.todo(), ["A"]);
            d.result("A", false);
        }
        assert!(d.todo().is_empty());
    }

    #[tokio::test]
    async fn stalled_server_times_out() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap().to_string();
        let held = tokio::spawn(async move { l.accept().await.map(std::mem::forget) }); // accepts, never answers
        let t = Instant::now();
        let r = set_reverse(&a, 8780, "A", Duration::from_millis(300)).await;
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(5));
        held.abort();
    }

    #[tokio::test]
    async fn fail_reply_is_an_error() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut b = [0u8; 64];
            let _ = c.read(&mut b).await;
            c.write_all(b"FAIL0014device 'A' not found").await.unwrap();
        });
        let r = set_reverse(&a, 8780, "A", Duration::from_secs(5)).await;
        assert_eq!(r.unwrap_err().to_string(), "device 'A' not found");
    }
}
