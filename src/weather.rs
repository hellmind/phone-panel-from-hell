//! Weather from Open-Meteo (no key): every 15 min, only while watched, only if lat/lon are configured. Passed through
//! as `current` + `daily`.
use crate::App;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn fetch(app: &App, lat: f64, lon: f64) -> Result<String, String> {
    let w = &app.cfg.weather;
    let url = format!("https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}\
        &current=temperature_2m,apparent_temperature,relative_humidity_2m,weather_code\
        &daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max\
        &timezone={}&forecast_days=3", query_escape(&w.timezone));
    let v: serde_json::Value = ureq::get(&url).timeout(Duration::from_secs(15)).call().map_err(|e| e.to_string())?
        .into_json().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"name": w.name, "current": v["current"], "daily": v["daily"]}).to_string())
}

/// Percent-encodes a query value: everything but RFC 3986 unreserved characters. `Etc/GMT+3` must not reach the API
/// as `Etc/GMT 3` (`+` means space in a query), nor `&` start another parameter.
fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub async fn task(app: Arc<App>) {
    let (Some(lat), Some(lon)) = (app.cfg.weather.lat, app.cfg.weather.lon) else { return };
    let mut cl = app.hub.clients();
    let mut last: Option<Instant> = None;
    loop {
        crate::hub::wait_for_clients(&mut cl).await;
        if last.is_none_or(|u| u.elapsed() >= Duration::from_secs(900)) {
            let a = app.clone();
            match tokio::task::spawn_blocking(move || fetch(&a, lat, lon)).await.unwrap() {
                Ok(j) => {
                    last = Some(Instant::now());
                    app.hub.set("weather", j);
                }
                Err(e) => {
                    eprintln!("weather: {e}");
                    last = Some(Instant::now() - Duration::from_secs(840)); // retry in a minute
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn timezone_is_percent_encoded() {
        use super::query_escape as q;
        assert_eq!(q("auto"), "auto");
        assert_eq!(q("America/Argentina/Buenos_Aires"), "America%2FArgentina%2FBuenos_Aires");
        assert_eq!(q("Etc/GMT+3"), "Etc%2FGMT%2B3");
        assert_eq!(q("a b&c=d#e%"), "a%20b%26c%3Dd%23e%25");
        assert_eq!(q("Zoné"), "Zon%C3%A9");
    }
}
