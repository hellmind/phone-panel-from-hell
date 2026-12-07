//! USB link to the phone: `adb reverse tcp:PORT tcp:PORT`, speaking the adb server protocol (127.0.0.1:5037)
//! directly instead of spawning `adb`.
//! - `host:track-devices`: the server reports every device change; a newly seen device gets the reverse.
//! - NEVER `reverse:list-forward` (`adb reverse --list`): on the reference phone (LG G3 Stylus, Android 5.0.2) it
//!   crashes adbd and the USB device re-enumerates. Not needed: the reverse is only lost when adbd restarts (the
//!   device reappears in track-devices) or the adb server restarts (track-devices drops; on reconnect every device
//!   counts as new).
//! - NEVER `kill-server` nor a private server on another port (would cut other adb users). If there is no server,
//!   one is started with `adb start-server` in its own systemd scope (so a hellpanel restart does not kill it), at
//!   most once a minute.
use crate::App;
use std::collections::HashSet;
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

async fn set_reverse(app: &App, serial: &str) -> io::Result<()> {
    let p = app.cfg.port;
    let mut s = TcpStream::connect(&app.cfg.adb.server).await?;
    request(&mut s, &format!("host:transport:{serial}")).await?;
    request(&mut s, &format!("reverse:forward:tcp:{p};tcp:{p}")).await?;
    let _ = timeout(Duration::from_secs(2), status(&mut s)).await; // second OKAY (reverse in place)
    eprintln!("adb: reverse tcp:{p} set on {serial}");
    Ok(())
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
        let mut ready: HashSet<String> = HashSet::new();
        while let Some(l) = rx.recv().await {
            for serial in l.difference(&ready) {
                eprintln!("adb: {serial} connected");
                tokio::time::sleep(Duration::from_millis(500)).await; // adbd may need a moment
                if let Err(e) = set_reverse(&app, serial).await {
                    eprintln!("adb: reverse on {serial}: {e}");
                }
            }
            for serial in ready.difference(&l) {
                eprintln!("adb: {serial} disconnected");
            }
            ready = l;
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
