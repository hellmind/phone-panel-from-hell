//! Configuration: ~/.config/hellpanel/config.toml (or $HELLPANEL_CONFIG). Every key has a default; see
//! config.example.toml. Secrets (Home Assistant token, power-on webhook URL) are NOT in this file: only paths to the
//! files that hold them. They are read at startup and never logged.
use serde::Deserialize;

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    /// Panel port (phone via adb reverse or Wi-Fi). Binds 0.0.0.0.
    pub port: u16,
    /// Host-only port (binds 127.0.0.1, never reverse-forwarded): place updates, doorbell test, health.
    pub local_port: u16,
    /// Title on the panel (default: hostname in upper case).
    pub name: String,
    /// UI language: "en" or "es".
    pub lang: String,
    /// Fast values (CPU, RAM, network) period while someone is watching.
    pub fast_ms: u64,
    /// GPU busy period: each amdgpu read costs ~1 ms of CPU (firmware query).
    pub gpu_ms: u64,
    /// Network interface (default: the one with the default route).
    pub iface: String,
    pub ping: String,
    #[serde(rename = "disk")]
    pub disks: Vec<Disk>,
    pub weather: Weather,
    #[serde(rename = "button")]
    pub buttons: Vec<Button>,
    /// File with the URL that powers the PC on (e.g. a Home Assistant webhook). Embedded in the served page, so the
    /// "PC is off" screen can call it. Empty: no power-on.
    pub power_on_url_file: String,
    pub place: Place,
    pub doorbell: Doorbell,
    pub adb: Adb,
    /// Extra host names the panel may be opened by (besides IPs, `localhost`, names without dots and `.local`/`.lan`
    /// names), e.g. a Tailscale MagicDNS name. Requests with any other `Host` are refused (DNS rebinding).
    pub allowed_hosts: Vec<String>,
}

#[derive(Deserialize, Clone)]
pub struct Disk {
    pub name: String,
    pub path: String,
}

#[derive(Deserialize, Clone, Default)]
#[serde(default)]
pub struct Weather {
    /// Label (e.g. the city). Weather is off unless lat and lon are set.
    pub name: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// IANA timezone for the daily forecast ("auto" = from the coordinates).
    pub timezone: String,
}

#[derive(Deserialize, Clone)]
pub struct Button {
    pub id: String,
    pub label: String,
    pub cmd: Vec<String>,
}

/// "Place": the PC can be used from somewhere else (e.g. the living-room TV). While it is away, the phone goes dark;
/// a tap runs `wake_cmd` (bring the PC back to the desk). The place is pushed with PUT /api/place on `local_port`.
#[derive(Deserialize, Clone, Default)]
#[serde(default)]
pub struct Place {
    pub wake_cmd: Vec<String>,
    /// Optional texts for the dark "away" screen (default: per language).
    pub away_hint: String,
    pub waking_text: String,
    /// At startup, read the place from display-switch's files (`state` = saved place name, `conf` = INI with
    /// `[place]` sections and `panel = si|yes`). Empty: start as "here".
    pub startup_state: String,
    pub startup_conf: String,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Doorbell {
    /// File with `HA_URL=...` and `TOKEN=...` lines (Home Assistant). Empty: no doorbell.
    pub ha_credentials: String,
    /// Entity whose change to "on" means someone rang.
    pub entity: String,
    pub seconds: u64,
    /// go2rtc base URL (the phone connects to it directly for MSE video).
    pub go2rtc: String,
    #[serde(rename = "camera")]
    pub cameras: Vec<Camera>,
}

#[derive(Deserialize, Clone, serde::Serialize)]
pub struct Camera {
    pub src: String,
    pub label: String,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Adb {
    pub enabled: bool,
    pub server: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: 8780,
            local_port: 8781,
            name: String::new(),
            lang: "en".into(),
            fast_ms: 250,
            gpu_ms: 1000,
            iface: String::new(),
            ping: "1.1.1.1".into(),
            disks: vec![Disk { name: "/".into(), path: "/".into() }],
            weather: Weather::default(),
            buttons: vec![],
            power_on_url_file: String::new(),
            place: Place::default(),
            doorbell: Doorbell::default(),
            adb: Adb::default(),
            allowed_hosts: vec![],
        }
    }
}

impl Default for Doorbell {
    fn default() -> Self {
        Doorbell { ha_credentials: String::new(), entity: String::new(), seconds: 75, go2rtc: String::new(), cameras: vec![] }
    }
}

impl Default for Adb {
    fn default() -> Self {
        Adb { enabled: true, server: "127.0.0.1:5037".into() }
    }
}

pub fn load() -> Config {
    let p = std::env::var("HELLPANEL_CONFIG").map(std::path::PathBuf::from)
        .unwrap_or_else(|_| crate::util::path("~/.config/hellpanel/config.toml"));
    let mut c = match std::fs::read_to_string(&p) {
        Ok(s) => toml::from_str(&s).unwrap_or_else(|e| {
            eprintln!("config.toml has errors, using defaults: {e}");
            Config::default()
        }),
        Err(_) => {
            eprintln!("no {}: using defaults", p.display());
            Config::default()
        }
    };
    if c.name.is_empty() {
        c.name = crate::util::hostname().to_uppercase();
    }
    if c.iface.is_empty() {
        c.iface = crate::util::default_iface().unwrap_or_else(|| "eth0".into());
    }
    if c.weather.timezone.is_empty() {
        c.weather.timezone = "auto".into();
    }
    c
}
