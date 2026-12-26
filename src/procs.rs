//! btop-like process view: per-core usage and the programs using the most CPU, grouped (Firefox children add up in
//! "firefox"), with proportional memory (PSS). Every 2 s, only while the Processes page is open (its own SSE stream).
use crate::{metrics, util, App};
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

const STEP: Duration = Duration::from_secs(2);
const TOP: usize = 14;

struct Proc {
    t: u64,
    rss: u64,
    comm: String,
}

#[derive(Default)]
struct State {
    cores: Vec<(u64, u64)>,
    procs: HashMap<u32, Proc>,
    /// pid → (comm it was named under, group name). The comm is kept so a pid that exec'd another program (or was
    /// reused while the view was closed) is named again instead of keeping its old group for the rest of its life.
    names: HashMap<u32, (String, String)>,
    t0: Option<Instant>,
    pss_t: Option<Instant>,
    pss: HashMap<String, u64>,
}

fn cores() -> Vec<(u64, u64)> {
    fs::read_to_string("/proc/stat").unwrap_or_default().lines()
        .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
        .map(|l| {
            let v: Vec<u64> = l.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
            (v.get(3).unwrap_or(&0) + v.get(4).unwrap_or(&0), v.iter().sum())
        })
        .collect()
}

fn processes(page: u64) -> HashMap<u32, Proc> {
    let mut d = HashMap::new();
    for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(s) = fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let (Some(a), Some(b)) = (s.find('('), s.rfind(')')) else { continue };
        let c: Vec<&str> = s[b + 2..].split_whitespace().collect();
        if c.len() < 22 {
            continue;
        }
        let t = c[11].parse::<u64>().unwrap_or(0) + c[12].parse::<u64>().unwrap_or(0);
        let rss = c[21].parse::<u64>().unwrap_or(0) * page;
        if rss == 0 {
            continue; // kernel threads
        }
        d.insert(pid, Proc { t, rss, comm: s[a + 1..b].to_string() });
    }
    d
}

/// Group name: executable name, unless it is an interpreter (then the process name).
fn name(pid: u32, comm: &str) -> String {
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        let n = exe.file_name().map(|x| x.to_string_lossy().replace(" (deleted)", "")).unwrap_or_default();
        if !n.is_empty() && !["python", "bash", "sh", "node", "wine"].iter().any(|p| n.starts_with(p)) {
            return n;
        }
    }
    comm.to_string()
}

fn pss(pids: &[u32]) -> u64 {
    pids.iter().filter_map(|pid| {
        let s = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
        s.lines().find(|l| l.starts_with("Pss:"))?.split_whitespace().nth(1)?.parse::<u64>().ok().map(|k| k * 1024)
    }).sum()
}

/// One round: returns the JSON (None on the first, which only takes the baseline).
fn measure(e: &mut State) -> Option<String> {
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    let (bc, bp, t1) = (cores(), processes(page), Instant::now());
    let Some(t0) = e.t0 else {
        (e.cores, e.procs, e.t0) = (bc, bp, Some(t1));
        return None;
    };
    let dt = (t1 - t0).as_secs_f64().max(1e-3);
    let ncpu = bc.len().max(1) as f64;
    let per_core: Vec<f64> = e.cores.iter().zip(&bc).map(|(a, b)| {
        util::r1(100.0 * (1.0 - b.0.saturating_sub(a.0) as f64 / b.1.saturating_sub(a.1).max(1) as f64))
    }).collect();
    // groups: name -> (cpu, rss, count, pids)
    let mut g: HashMap<String, (f64, u64, u32, Vec<u32>)> = HashMap::new();
    for (pid, p) in &bp {
        let n = match e.names.get(pid) {
            Some((c, n)) if *c == p.comm => n.clone(),
            _ => {
                let n = name(*pid, &p.comm);
                e.names.insert(*pid, (p.comm.clone(), n.clone()));
                n
            }
        };
        let usage = match e.procs.get(pid) {
            Some(a) if a.comm == p.comm => p.t.saturating_sub(a.t) as f64 / hz / dt * 100.0 / ncpu,
            _ => 0.0,
        };
        let x = g.entry(n).or_default();
        x.0 += usage;
        x.1 += p.rss;
        x.2 += 1;
        x.3.push(*pid);
    }
    e.names.retain(|pid, _| bp.contains_key(pid));
    let mut l: Vec<_> = g.into_iter().collect();
    l.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then(b.1 .1.cmp(&a.1 .1)));
    l.truncate(TOP);
    if e.pss_t.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
        // PSS is expensive (smaps_rollup): every 10 s
        e.pss_t = Some(t1);
        e.pss = l.iter().map(|(n, x)| (n.clone(), pss(&x.3))).collect();
    }
    let (mt, ma) = metrics::ram();
    let mut load = [0f64; 1];
    unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
    let procs: Vec<_> = l.iter().map(|(n, x)| {
        let mem = e.pss.get(n).copied().filter(|&v| v > 0).unwrap_or(x.1);
        serde_json::json!({"n": n, "cpu": util::r1(x.0), "mem": mem, "c": x.2})
    }).collect();
    (e.cores, e.procs, e.t0) = (bc, bp, Some(t1));
    Some(serde_json::json!({"cores": per_core, "memTotal": mt * 1024, "memUsed": (mt - ma) * 1024,
        "load": util::r1(load[0]), "procs": procs}).to_string())
}

pub async fn task(app: Arc<App>) {
    let mut cl = app.hub_procs.clients();
    let mut e = State::default();
    loop {
        crate::hub::wait_for_clients(&mut cl).await;
        e.t0 = None; // resuming: first round only takes the baseline
        let mut t = Instant::now();
        let mut first = true;
        while *cl.borrow() > 0 {
            let (e2, r) = tokio::task::spawn_blocking(move || { let r = measure(&mut e); (e, r) }).await.unwrap();
            e = e2;
            if let Some(j) = r {
                app.hub_procs.set("procs", j);
            }
            // first data after 0.5 s so the page is not empty
            t += if first { Duration::from_millis(500) } else { STEP };
            first = false;
            tokio::select! {
                _ = tokio::time::sleep_until(t.into()) => {}
                _ = cl.wait_for(|n| *n == 0) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comm(pid: u32) -> String {
        fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string()
    }

    /// A shell that later `exec`s a program keeps its pid: it must move to the new program's group.
    #[test]
    fn exec_renames_the_group() {
        let mut ch = std::process::Command::new("sh").args(["-c", "sleep 0.5; exec sleep 30"]).spawn().unwrap();
        let pid = ch.id();
        let mut e = State::default();
        measure(&mut e); // baseline
        measure(&mut e);
        let before = e.names.get(&pid).map(|x| x.1.clone());
        let t = Instant::now();
        while comm(pid) != "sleep" && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        measure(&mut e);
        let after = e.names.get(&pid).map(|x| x.1.clone());
        let _ = ch.kill();
        let _ = ch.wait();
        assert!(before.is_some() && before.as_deref() != Some("sleep"), "named before the exec: {before:?}");
        assert_eq!(after.as_deref(), Some("sleep"));
    }
}
