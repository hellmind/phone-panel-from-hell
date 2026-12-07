//! PC measurements, all from /proc and /sys (no external processes).
//! - fast (CPU, GPU busy, RAM, network): every `fast_ms` while watched; otherwise every 3 s, only for the history.
//! - slow (temperatures, GPU power, RAM GB, ping): every 2 s, only while watched.
//! - disks: every 60 s, only while watched.
//! Measured costs on the reference PC (Ryzen + RX 9070 XT, Chelsio NIC): any amdgpu read (gpu_busy_percent,
//! gpu_metrics, hwmon temps/power) costs ~1 ms of CPU (synchronous firmware query), so GPU data comes from ONE
//! gpu_metrics read per `gpu_ms`. /proc/stat ~20 µs, /proc/meminfo ~2 µs, statistics/*_bytes ~45 µs, /proc/net/dev
//! ~90 µs. Files stay open and are re-read with pread.
use crate::{util, App};
use std::collections::VecDeque;
use std::fs;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::time::sleep_until;

/// One history bar per STEP; N bars = 6 min.
pub const STEP: Duration = Duration::from_secs(3);
pub const N: usize = 120;

pub struct Sample {
    c: f64,
    g: f64,
    r: f64,
    d: f64,
    u: f64,
}

pub struct History {
    series: [VecDeque<f32>; 5],
    acc: [f64; 5],
    n: u32,
    t0: Instant,
}

impl History {
    pub fn new() -> Mutex<History> {
        Mutex::new(History { series: Default::default(), acc: [0.0; 5], n: 0, t0: Instant::now() })
    }

    fn add(&mut self, m: &Sample) {
        for (a, v) in self.acc.iter_mut().zip([m.c, m.g, m.r, m.d, m.u]) {
            *a += v;
        }
        self.n += 1;
        if self.t0.elapsed() >= STEP {
            for (s, a) in self.series.iter_mut().zip(self.acc.iter_mut()) {
                s.push_back((*a / self.n as f64) as f32);
                if s.len() > N {
                    s.pop_front();
                }
                *a = 0.0;
            }
            self.n = 0;
            self.t0 = Instant::now();
        }
    }

    /// History sent to a panel when it connects.
    pub fn json(&self) -> String {
        let s = |i: usize, dec: bool| -> Vec<f64> {
            self.series[i].iter().map(|&v| if dec { util::r1(v as f64) } else { v.round() as f64 }).collect()
        };
        serde_json::json!({"step": STEP.as_millis() as u64, "n": N,
            "cpu": s(0, true), "gpu": s(1, true), "ram": s(2, true), "dn": s(3, false), "up": s(4, false)})
        .to_string()
    }
}

/// A /proc or /sys file kept open and re-read from offset 0 with pread (cheaper than reopening).
struct OpenFile {
    f: Option<fs::File>,
    buf: Vec<u8>,
}

impl OpenFile {
    fn new(p: impl AsRef<Path>) -> OpenFile {
        OpenFile { f: fs::File::open(p).ok(), buf: vec![0; 4096] }
    }

    /// Reads up to `max` bytes from the start.
    fn read(&mut self, max: usize) -> &str {
        use std::os::unix::fs::FileExt;
        let Some(f) = &self.f else { return "" };
        if self.buf.len() < max {
            self.buf.resize(max, 0);
        }
        let n = f.read_at(&mut self.buf[..max], 0).unwrap_or(0);
        std::str::from_utf8(&self.buf[..n]).unwrap_or("")
    }

    fn num(&mut self) -> Option<f64> {
        self.read(64).trim().parse().ok()
    }

    fn bytes(&mut self, max: usize) -> &[u8] {
        use std::os::unix::fs::FileExt;
        let Some(f) = &self.f else { return &[] };
        if self.buf.len() < max {
            self.buf.resize(max, 0);
        }
        let n = f.read_at(&mut self.buf[..max], 0).unwrap_or(0);
        &self.buf[..n]
    }
}

fn read_num(p: &Path) -> Option<f64> {
    fs::read_to_string(p).ok()?.trim().parse().ok()
}

/// (idle, total) jiffies from the first line of /proc/stat.
fn cpu(f: &mut OpenFile) -> (u64, u64) {
    let v: Vec<u64> = f.read(512).lines().next().unwrap_or("").split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return (0, 0);
    }
    (v[3] + v[4], v.iter().sum())
}

/// (total, available) kB.
pub fn ram() -> (u64, u64) {
    ram_from(&fs::read_to_string("/proc/meminfo").unwrap_or_default())
}

fn ram_from(s: &str) -> (u64, u64) {
    let (mut t, mut a) = (0, 0);
    for l in s.lines() {
        let v = || l.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
        if l.starts_with("MemTotal:") {
            t = v();
        } else if l.starts_with("MemAvailable:") {
            a = v();
            break;
        }
    }
    (t, a)
}

#[derive(Clone, Copy)]
pub struct Gpu {
    busy: f64,
    edge: f64,
    junction: f64,
    watts: f64,
}

/// Parses amdgpu gpu_metrics v1.1-v1.3: after the 4-byte header, temperatures in °C from byte 4, average gfx activity
/// at 16, socket power in W at 22. Other layouts return None (then the separate sysfs files are used).
fn gpu_metrics(f: &mut OpenFile) -> Option<Gpu> {
    let b = f.bytes(128);
    let u = |i: usize| b.get(i..i + 2).map(|x| u16::from_le_bytes([x[0], x[1]]) as f64);
    if b.len() < 24 || b[2] != 1 || !(1..=3).contains(&b[3]) {
        return None;
    }
    let (edge, junction, busy, watts) = (u(4)?, u(6)?, u(16)?, u(22)?);
    if edge == 65535.0 || busy > 100.0 {
        return None;
    }
    Some(Gpu { busy, edge, junction, watts })
}

struct Reader {
    stat: OpenFile,
    meminfo: OpenFile,
    gpu_busy: OpenFile,
    gpu_metrics: Option<OpenFile>,
    gpu_period: Duration,
    gpu_t: Option<Instant>,
    gpu_v: f64,
    rx: OpenFile,
    tx: OpenFile,
    cpu0: (u64, u64),
    net0: (u64, u64),
    t0: Instant,
}

impl Reader {
    fn new(iface: &str, gpu_period: Duration) -> Reader {
        let busy = fs::read_dir("/sys/class/drm").ok().and_then(|d| {
            d.flatten().map(|e| e.path().join("device/gpu_busy_percent")).find(|p| p.exists())
        }).unwrap_or_default();
        let mut gm = Some(OpenFile::new(busy.with_file_name("gpu_metrics")));
        if gm.as_mut().and_then(gpu_metrics).is_none() {
            gm = None;
        }
        let st = format!("/sys/class/net/{iface}/statistics");
        let mut r = Reader { stat: OpenFile::new("/proc/stat"), meminfo: OpenFile::new("/proc/meminfo"),
            gpu_busy: OpenFile::new(busy), gpu_metrics: gm, gpu_period, gpu_t: None, gpu_v: 0.0,
            rx: OpenFile::new(format!("{st}/rx_bytes")), tx: OpenFile::new(format!("{st}/tx_bytes")),
            cpu0: (0, 0), net0: (0, 0), t0: Instant::now() };
        (r.cpu0, r.net0) = (cpu(&mut r.stat), r.net());
        r
    }

    fn net(&mut self) -> (u64, u64) {
        (self.rx.num().unwrap_or(0.0) as u64, self.tx.num().unwrap_or(0.0) as u64)
    }

    fn sample(&mut self, gpu: &Mutex<Option<Gpu>>) -> Sample {
        let (c1, n1, t1) = (cpu(&mut self.stat), self.net(), Instant::now());
        let dt = (t1 - self.t0).as_secs_f64().max(1e-3);
        let total = c1.1.saturating_sub(self.cpu0.1).max(1) as f64;
        let c = 100.0 * (1.0 - c1.0.saturating_sub(self.cpu0.0) as f64 / total);
        let d = n1.0.saturating_sub(self.net0.0) as f64 / dt;
        let u = n1.1.saturating_sub(self.net0.1) as f64 / dt;
        (self.cpu0, self.net0, self.t0) = (c1, n1, t1);
        let (mt, ma) = ram_from(self.meminfo.read(256));
        if self.gpu_t.is_none_or(|t| t.elapsed() + Duration::from_millis(20) >= self.gpu_period) {
            self.gpu_t = Some(Instant::now());
            match self.gpu_metrics.as_mut().and_then(gpu_metrics) {
                Some(g) => {
                    self.gpu_v = g.busy;
                    *gpu.lock().unwrap() = Some(g);
                }
                None => self.gpu_v = self.gpu_busy.num().unwrap_or(0.0),
            }
        }
        Sample { c: c.clamp(0.0, 100.0), g: self.gpu_v, r: 100.0 * (1.0 - ma as f64 / mt.max(1) as f64), d, u }
    }
}

pub async fn fast(app: Arc<App>) {
    let mut r = Reader::new(&app.cfg.iface, Duration::from_millis(app.cfg.gpu_ms));
    let mut cl = app.hub.clients();
    let period = Duration::from_millis(app.cfg.fast_ms.max(50));
    let mut next = Instant::now();
    loop {
        let watched = *cl.borrow() > 0;
        next += if watched { period } else { STEP };
        if next < Instant::now() {
            next = Instant::now(); // fell behind (suspend): don't catch up in a burst
        }
        tokio::select! {
            _ = sleep_until(next.into()) => {}
            _ = cl.changed() => {
                if *cl.borrow() > 0 && !watched { next = Instant::now(); } else { continue; }
            }
        }
        let m = r.sample(&app.gpu);
        app.history.lock().unwrap().add(&m);
        if *cl.borrow() > 0 {
            app.hub.send("fast", format!(r#"{{"c":{},"g":{},"r":{},"d":{},"u":{}}}"#,
                util::r1(m.c), m.g.round(), util::r1(m.r), m.d.round(), m.u.round()));
        }
    }
}

/// hwmon sensors by chip name.
struct Sensors {
    tctl: Option<PathBuf>,
    edge: Option<PathBuf>,
    junction: Option<PathBuf>,
    power: Option<PathBuf>,
}

impl Sensors {
    fn new() -> Sensors {
        let mut s = Sensors { tctl: None, edge: None, junction: None, power: None };
        for e in fs::read_dir("/sys/class/hwmon").into_iter().flatten().flatten() {
            let h = e.path();
            let name = fs::read_to_string(h.join("name")).unwrap_or_default();
            let temp = |label: &str| -> Option<PathBuf> {
                (1..10).find(|i| fs::read_to_string(h.join(format!("temp{i}_label"))).is_ok_and(|l| l.trim() == label))
                    .map(|i| h.join(format!("temp{i}_input")))
            };
            match name.trim() {
                "k10temp" => s.tctl = temp("Tctl"),
                "coretemp" if s.tctl.is_none() => s.tctl = temp("Package id 0"),
                "amdgpu" => {
                    s.edge = temp("edge");
                    s.junction = temp("junction");
                    s.power = ["power1_average", "power1_input"].iter().map(|f| h.join(f)).find(|p| p.exists());
                }
                _ => {}
            }
        }
        s
    }
}

/// One unprivileged ICMP echo (ICMP datagram socket, allowed by net.ipv4.ping_group_range).
fn ping(host: Ipv4Addr, seq: u16) -> Option<f64> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::IPPROTO_ICMP) };
    if fd < 0 {
        return None;
    }
    let s = unsafe { UdpSocket::from_raw_fd(fd) };
    s.set_read_timeout(Some(Duration::from_millis(1500))).ok()?;
    // echo request (type 8); the kernel fills in the identifier and checksum
    let mut p = [0u8; 16];
    p[0] = 8;
    p[6..8].copy_from_slice(&seq.to_be_bytes());
    let t = Instant::now();
    s.send_to(&p, (host, 0)).ok()?;
    let mut b = [0u8; 128];
    loop {
        let n = s.recv(&mut b).ok()?;
        if n >= 8 && b[0] == 0 && b[6..8] == seq.to_be_bytes() {
            return Some(t.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

fn disks(app: &App) -> String {
    let l: Vec<_> = app.cfg.disks.iter().filter_map(|d| {
        let c = std::ffi::CString::new(util::path(&d.path).to_string_lossy().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        // like df: used / (used + available to users)
        let used = (st.f_blocks - st.f_bfree) as f64;
        let pct = 100.0 * used / (used + st.f_bavail as f64).max(1.0);
        Some(serde_json::json!({"n": d.name, "p": pct.round(),
            "free": util::r1(st.f_bavail as f64 * st.f_frsize as f64 / 1e9)}))
    }).collect();
    serde_json::Value::Array(l).to_string()
}

pub async fn slow(app: Arc<App>) {
    let s = Sensors::new();
    let host: Option<Ipv4Addr> = app.cfg.ping.parse().ok();
    let mut cl = app.hub.clients();
    let (mut seq, mut last_disks) = (0u16, None::<Instant>);
    loop {
        crate::hub::wait_for_clients(&mut cl).await;
        let t = Instant::now();
        let c = |p: &Option<PathBuf>, div: f64| p.as_deref().and_then(read_num).map(|v| util::r1(v / div));
        let (mt, ma) = ram();
        seq = seq.wrapping_add(1);
        let ms = match host {
            Some(h) => tokio::task::spawn_blocking(move || ping(h, seq)).await.ok().flatten(),
            None => None,
        };
        // GPU from gpu_metrics (read by the fast loop) when available; otherwise hwmon
        let g = *app.gpu.lock().unwrap();
        let (gt, gj, gw) = match g {
            Some(g) => (Some(g.edge), Some(g.junction), Some(g.watts)),
            None => (c(&s.edge, 1000.0), c(&s.junction, 1000.0), c(&s.power, 1e6).map(f64::round)),
        };
        app.hub.set("slow", serde_json::json!({
            "cpuT": c(&s.tctl, 1000.0), "gpuT": gt, "gpuJ": gj, "gpuW": gw,
            "ramU": util::r1((mt - ma) as f64 / 1048576.0), "ramT": util::r1(mt as f64 / 1048576.0),
            "ping": ms.map(f64::round)}).to_string());
        if last_disks.is_none_or(|u| u.elapsed() >= Duration::from_secs(60)) {
            last_disks = Some(Instant::now());
            app.hub.set("disks", disks(&app));
        }
        tokio::select! {
            _ = sleep_until((t + Duration::from_secs(2)).into()) => {}
            _ = cl.wait_for(|n| *n == 0) => { last_disks = None; }
        }
    }
}
