//! Current weather for the Background-movie overlay (date / time /
//! weather shown over passive scenery like a fireplace loop).
//!
//! US-only and keyless, same sources the GeniusTV gateway uses:
//!   ZIP → lat/lon via api.zippopotam.us, then the nearest US National
//!   Weather Service station's latest observation (api.weather.gov).
//! Cached in memory for 20 minutes; a failed refresh keeps the last
//! good value so the overlay never flickers to "no weather".

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::time::{Duration, Instant};

const UA: &str = "FreedomVideoPlayer/0.1 (desktop video player)";
const TTL: Duration = Duration::from_secs(20 * 60);

#[derive(Clone, Serialize)]
pub struct WeatherNow {
    pub temp_f: Option<i64>,
    /// NWS short text, e.g. "Partly Cloudy", "Light Snow".
    pub conditions: Option<String>,
    /// "City, ST" for the ZIP.
    pub place: Option<String>,
}

struct Cache {
    zip: String,
    at: Instant,
    value: WeatherNow,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn get_json(url: &str) -> Result<Value, String> {
    let body = ureq::get(url)
        .set("User-Agent", UA)
        .set("Accept", "application/json")
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| format!("GET {url}: {e}"))?
        .into_string()
        .map_err(|e| format!("read {url}: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("parse {url}: {e}"))
}

fn fetch(zip: &str) -> Result<WeatherNow, String> {
    let geo = get_json(&format!("https://api.zippopotam.us/us/{zip}"))?;
    let p = &geo["places"][0];
    let lat: f64 = p["latitude"].as_str().and_then(|s| s.parse().ok()).ok_or("no latitude")?;
    let lon: f64 = p["longitude"].as_str().and_then(|s| s.parse().ok()).ok_or("no longitude")?;
    let place = match (p["place name"].as_str(), p["state abbreviation"].as_str()) {
        (Some(c), Some(s)) => Some(format!("{c}, {s}")),
        _ => None,
    };

    let pts = get_json(&format!("https://api.weather.gov/points/{lat:.4},{lon:.4}"))?;
    let stations_url = pts["properties"]["observationStations"]
        .as_str()
        .ok_or("no observationStations")?;
    let stations = get_json(stations_url)?;
    let list = stations["features"].as_array().cloned().unwrap_or_default();

    let mut temp_f = None;
    let mut conditions = None;
    // Nearest stations first; some report no temperature.
    for st in list.iter().take(4) {
        let Some(id) = st["id"].as_str() else { continue };
        let Ok(obs) = get_json(&format!("{}/observations/latest", id.trim_end_matches('/'))) else {
            continue;
        };
        let props = &obs["properties"];
        if conditions.is_none() {
            conditions = props["textDescription"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string());
        }
        if let Some(c) = props["temperature"]["value"].as_f64() {
            temp_f = Some((c * 9.0 / 5.0 + 32.0).round() as i64);
            break;
        }
    }
    Ok(WeatherNow { temp_f, conditions, place })
}

/// Current weather for a US ZIP code. `Ok(None)` when the ZIP is blank.
#[tauri::command]
pub async fn weather_current(zip: String) -> Result<Option<WeatherNow>, String> {
    let zip: String = zip.trim().chars().filter(|c| c.is_ascii_digit()).take(5).collect();
    if zip.len() != 5 {
        return Ok(None);
    }
    {
        let c = CACHE.lock();
        if let Some(c) = c.as_ref() {
            if c.zip == zip && c.at.elapsed() < TTL {
                return Ok(Some(c.value.clone()));
            }
        }
    }
    let z = zip.clone();
    let res = tauri::async_runtime::spawn_blocking(move || fetch(&z))
        .await
        .map_err(|e| format!("join error: {e}"))?;
    let mut c = CACHE.lock();
    match res {
        Ok(v) => {
            *c = Some(Cache { zip, at: Instant::now(), value: v.clone() });
            Ok(Some(v))
        }
        Err(e) => {
            crate::log!("weather", "fetch failed: {e}");
            match c.as_ref() {
                Some(old) if old.zip == zip => Ok(Some(old.value.clone())),
                _ => Err(e),
            }
        }
    }
}
