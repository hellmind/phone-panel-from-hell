//! Small helpers shared by all modules.
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Expands a leading `~/` to `$HOME/`.
pub fn path(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(r) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(r),
        None => PathBuf::from(p),
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Local time as "HH:MM" (timezone from libc, like `date`).
pub fn local_hhmm() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

pub fn hostname() -> String {
    let mut b = [0u8; 256];
    unsafe { libc::gethostname(b.as_mut_ptr() as *mut libc::c_char, b.len()) };
    let n = b.iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf8_lossy(&b[..n]).into_owned()
}

pub fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

/// Rounds to one decimal (keeps the JSON short).
pub fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Atomic write (temp file + rename). Owner-only (0600, new directories 0700): the saved notifications hold private
/// messages and login codes, and with the default umask they would be readable by every local user.
pub fn save(p: &Path, data: &str) {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    if let Some(d) = p.parent() {
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d);
    }
    let tmp = p.with_extension("tmp");
    let w = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).and_then(|mut f| {
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?; // a leftover temp file keeps its old mode
        f.write_all(data.as_bytes())
    });
    if w.is_ok() {
        let _ = std::fs::rename(&tmp, p);
    }
}

/// File under ~/.local/state/hellpanel/.
pub fn state_file(name: &str) -> PathBuf {
    path("~/.local/state/hellpanel").join(name)
}

/// Interface of the default IPv4 route (from /proc/net/route).
pub fn default_iface() -> Option<String> {
    let s = std::fs::read_to_string("/proc/net/route").ok()?;
    s.lines().skip(1).map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|c| c.len() > 2 && c[1] == "00000000").map(|c| c[0].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn save_is_private() {
        let d = std::env::temp_dir().join(format!("hellpanel-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("state/notifs.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        // an old world-readable file and a leftover temp file
        for f in [p.clone(), p.with_extension("tmp")] {
            std::fs::write(&f, "old").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        save(&p, "new");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        save(&d.join("fresh/x.json"), "{}");
        assert_eq!(std::fs::metadata(d.join("fresh")).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(d.join("fresh/x.json")).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
