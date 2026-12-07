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
        &timezone={}&forecast_days=3", w.timezone.replace('/', "%2F"));
    let v: serde_json::Value = ureq::get(&url).timeout(Duration::from_secs(15)).call().map_err(|e| e.to_string())?
        .into_json().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"name": w.name, "current": v["current"], "daily": v["daily"]}).to_string())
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
