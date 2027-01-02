use std::{
    path::Path,
    time::{Duration, Instant},
};

use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};

use crate::{
    ApiResult, App,
    settings::{self, rows, text},
};

const FORECAST: &str = "https://api.open-meteo.com/v1/forecast";
const AIR_QUALITY: &str = "https://air-quality-api.open-meteo.com/v1/air-quality";
const GEOCODING: &str = "https://geocoding-api.open-meteo.com/v1/search";
const MAX_AGE: Duration = Duration::from_secs(3600);
const MODES: &[&str] = &["12-hour", "24-hour", "analog"];
const UNITS: &[&str] = &["F", "C"];

fn location(value: &Value) -> Result<Value, &'static str> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let label = text(&value["label"]).trim();
    let latitude = value["latitude"]
        .as_f64()
        .filter(|n| (-90.0..=90.0).contains(n));
    let longitude = value["longitude"]
        .as_f64()
        .filter(|n| (-180.0..=180.0).contains(n));
    if let (Some(latitude), Some(longitude)) = (latitude, longitude)
        && (1..=180).contains(&label.chars().count())
    {
        return Ok(json!({"label": label, "latitude": latitude, "longitude": longitude}));
    }
    Err("Choose a city from the search results.")
}

pub struct Glance {
    saved: Value,
    observation: Value,
    last_observation: Option<Instant>,
    details: Value,
    last_forecast: Option<Instant>,
    air: Option<(i32, Instant)>,
    status: &'static str,
}

impl Glance {
    pub fn new(path: &Path) -> Self {
        let saved = settings::load(path);
        let clock = text(&saved["clock"]);
        let unit = text(&saved["unit"]);
        let location = location(&saved["location"]).unwrap_or_default();
        let status = if location.is_null() {
            "disabled"
        } else {
            "loading"
        };
        Self {
            saved: json!({"clock": if MODES.contains(&clock) { clock } else { "12-hour" },
                "unit": if UNITS.contains(&unit) { unit } else { "F" }, "location": location}),
            observation: Value::Null,
            last_observation: None,
            details: Value::Null,
            last_forecast: None,
            air: None,
            status,
        }
    }

    pub fn snapshot(&self) -> Value {
        let mut value = self.saved.clone();
        value["observation"] = self.observation.clone();
        value["details"] = self.details.clone();
        value["status"] = json!(self.status);
        value
    }

    pub fn change(&mut self, path: &Path, payload: &Value) -> Result<bool, crate::ApiError> {
        let clock = text(&payload["clock"]);
        let unit = text(&payload["unit"]);
        if !MODES.contains(&clock) || !UNITS.contains(&unit) {
            return Err("Choose a clock style and temperature unit.".into());
        }
        let location = location(&payload["location"])?;
        let saved = json!({"clock": clock, "unit": unit, "location": location});
        settings::save(path, &saved)?;
        let refresh =
            self.saved["location"] != saved["location"] || self.saved["unit"] != saved["unit"];
        self.saved = saved;
        if refresh {
            self.observation = Value::Null;
            self.last_observation = None;
            self.details = Value::Null;
            self.last_forecast = None;
            self.air = None;
            self.status = if location.is_null() {
                "disabled"
            } else {
                "loading"
            };
        }
        Ok(refresh)
    }

    fn update(
        &mut self,
        location: &Value,
        unit: &Value,
        forecast: Option<Value>,
        aqi: Option<i32>,
        now: Instant,
    ) -> Option<u64> {
        if self.saved["location"] != *location || self.saved["unit"] != *unit {
            return None;
        }
        // The player requires all three fields; partial forecasts refresh only the dashboard.
        let player = forecast.as_ref().filter(|data| {
            ["temperature", "code", "day"]
                .iter()
                .all(|key| !data[key].is_null())
        });
        let delay = if let Some(player) = player {
            self.observation = player.clone();
            self.last_observation = Some(now);
            self.status = "ready";
            900
        } else {
            if self
                .last_observation
                .is_some_and(|time| now.duration_since(time) >= MAX_AGE)
            {
                self.observation = Value::Null;
            }
            self.status = if self.observation.is_null() {
                "unavailable"
            } else {
                "stale"
            };
            120
        };
        self.air = aqi.map(|value| (value, now)).or_else(|| {
            self.air
                .filter(|(_, time)| now.duration_since(*time) < MAX_AGE)
        });
        if let Some(forecast) = forecast {
            self.details = forecast;
            self.last_forecast = Some(now);
            self.details["stale"] = json!(false);
        } else if self
            .last_forecast
            .is_some_and(|time| now.duration_since(time) < MAX_AGE)
        {
            self.details["stale"] = json!(true);
        } else if self.air.is_some() {
            self.details = forecast_fields(&Value::Null);
            self.details["stale"] = json!(false);
        } else {
            self.details = Value::Null;
        }
        for reading in [&mut self.observation, &mut self.details] {
            if !reading.is_null() {
                reading["aqi"] = json!(self.air.map(|(value, _)| value));
                reading["aqiStale"] = json!(self.air.is_some() && aqi.is_none());
            }
        }
        Some(delay)
    }
}

pub async fn search(client: &Client, payload: &Value) -> ApiResult {
    let query = text(&payload["query"]).trim();
    if !(2..=100).contains(&query.chars().count()) {
        return Err("Enter a city or postal code.".into());
    }
    let response: Value = async {
        client
            .get(GEOCODING)
            .query(&[("name", query), ("count", "5"), ("language", "en")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
    .await
    .map_err(|_: reqwest::Error| {
        crate::ApiError::upstream("Could not reach the weather search. Try again shortly.")
    })?;
    let locations: Vec<_> = rows(&response["results"]).filter_map(|row| {
        let mut parts = Vec::new();
        for key in ["name", "admin1", "country"] {
            let part = text(&row[key]);
            if !part.is_empty() && !parts.contains(&part) {
                parts.push(part);
            }
        }
        location(&json!({"label": parts.join(", "), "latitude": row["latitude"], "longitude": row["longitude"]})).ok()
    }).collect();
    Ok(json!({"locations": locations}))
}

fn request(client: &Client, endpoint: &str, location: &Value) -> RequestBuilder {
    client.get(endpoint).query(&[
        ("latitude", location["latitude"].to_string()),
        ("longitude", location["longitude"].to_string()),
    ])
}

fn forecast_request(client: &Client, location: &Value, unit: &Value) -> RequestBuilder {
    let (temperature, speed) = if unit == "F" {
        ("fahrenheit", "mph")
    } else {
        ("celsius", "kmh")
    };
    request(client, FORECAST, location).query(&[
        (
            "current",
            "temperature_2m,weather_code,is_day,apparent_temperature,wind_speed_10m",
        ),
        ("daily", "temperature_2m_max,temperature_2m_min"),
        ("hourly", "precipitation_probability"),
        ("timezone", "auto"),
        ("forecast_days", "2"),
        ("timeformat", "unixtime"),
        ("temperature_unit", temperature),
        ("wind_speed_unit", speed),
    ])
}

fn air_request(client: &Client, location: &Value) -> RequestBuilder {
    request(client, AIR_QUALITY, location).query(&[("current", "us_aqi")])
}

async fn fetch(request: RequestBuilder) -> Option<Value> {
    request
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()
}

fn rounded(value: &Value) -> Option<i32> {
    let number = value.as_f64()?.round_ties_even();
    (i32::MIN as f64..=i32::MAX as f64)
        .contains(&number)
        .then_some(number as i32)
}

fn nonnegative(value: &Value) -> Option<i32> {
    if value.as_f64()? < 0.0 {
        return None;
    }
    rounded(value)
}

fn parse_aqi(data: &Value) -> Option<i32> {
    nonnegative(&data["current"]["us_aqi"])
}

fn precipitation(data: &Value) -> Option<(i32, u64)> {
    let now = data["current"]["time"].as_u64()?;
    let hourly = &data["hourly"];
    let times = hourly["time"].as_array()?;
    let chances = hourly["precipitation_probability"].as_array()?;
    // Compare elapsed seconds rather than local clock labels across midnight and DST.
    let mut peak = None;
    for (time, chance) in times.iter().zip(chances) {
        let Some(seconds @ 1..=14400) = time.as_u64().and_then(|t| t.checked_sub(now)) else {
            continue;
        };
        let Some(chance) = chance.as_f64().filter(|p| (0.0..=100.0).contains(p)) else {
            continue;
        };
        if peak.is_none_or(|(best, _)| chance > best) {
            peak = Some((chance, seconds.div_ceil(3600)));
        }
    }
    peak.map(|(chance, hours)| (chance.round_ties_even() as i32, hours))
}

fn parse_forecast(data: &Value) -> Option<Value> {
    let fields = forecast_fields(data);
    fields
        .as_object()?
        .values()
        .any(|value| !value.is_null())
        .then_some(fields)
}

fn forecast_fields(data: &Value) -> Value {
    let value = &data["current"];
    let daily = &data["daily"];
    let (precip, hours) = precipitation(data).unzip();
    json!({
        "temperature": value["temperature_2m"].as_f64().map(f64::round_ties_even),
        "code": value["weather_code"].as_u64().filter(|code| *code <= 99),
        "day": value["is_day"].as_u64().filter(|day| *day <= 1).map(|day| day == 1),
        "high": rounded(&daily["temperature_2m_max"][0]),
        "low": rounded(&daily["temperature_2m_min"][0]),
        "feelsLike": rounded(&value["apparent_temperature"]),
        "wind": nonnegative(&value["wind_speed_10m"]),
        "precip": precip,
        "precipHours": hours,
    })
}

pub async fn poll(app: App) {
    loop {
        let changed = app.weather_changed.notified();
        let (location, unit) = {
            let model = app.model();
            let value = &model.glance.saved;
            (value["location"].clone(), value["unit"].clone())
        };
        if location.is_null() {
            changed.await;
            continue;
        }
        let (forecast, air) = tokio::select! {
            result = async {
                tokio::join!(
                    fetch(forecast_request(&app.client, &location, &unit)),
                    fetch(air_request(&app.client, &location)),
                )
            } => result,
            () = changed => continue,
        };
        let forecast = forecast.as_ref().and_then(parse_forecast);
        let aqi = air.as_ref().and_then(parse_aqi);
        let Some(delay) =
            app.model()
                .glance
                .update(&location, &unit, forecast, aqi, Instant::now())
        else {
            continue;
        };
        app.publish();
        let _ =
            tokio::time::timeout(Duration::from_secs(delay), app.weather_changed.notified()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weather() -> Value {
        // Local 22:45 (UTC+05:30), with slots from 22:00 to 03:00 the next day.
        json!({
            "current": {"time": 62100, "temperature_2m": -2.5, "weather_code": 3,
                "is_day": 0, "apparent_temperature": -6.8, "wind_speed_10m": 13.4},
            "daily": {"temperature_2m_max": [4.6, 9.0], "temperature_2m_min": [-8.7, 1.0]},
            "hourly": {"time": [59400, 63000, 66600, 70200, 73800, 77400],
                "precipitation_probability": [98, 35, 12, 30, 35, 99]}
        })
    }

    #[test]
    fn forecast_keeps_today_and_earliest_peak_across_midnight() {
        let mut data = weather();
        let observation = parse_forecast(&data).unwrap();
        assert_eq!(observation["temperature"], json!(-2.0));
        assert_eq!(observation["code"], 3);
        assert_eq!(observation["day"], false);
        assert_eq!(observation["high"], 5);
        assert_eq!(observation["low"], -9);
        assert_eq!(observation["feelsLike"], -7);
        assert_eq!(observation["wind"], 13);
        assert_eq!(observation["precip"], 35);
        assert_eq!(observation["precipHours"], 1);

        data["hourly"]["precipitation_probability"][4] = json!(40);
        let observation = parse_forecast(&data).unwrap();
        assert_eq!(observation["precip"], 40);
        assert_eq!(observation["precipHours"], 4);
    }

    #[test]
    fn optional_readings_fail_independently_and_zero_is_a_valid_chance() {
        let mut data = weather();
        data["daily"]["temperature_2m_max"] = json!([]);
        data["current"]["wind_speed_10m"] = json!(-1);
        data["current"]["apparent_temperature"] = json!("bad");
        data["hourly"]["precipitation_probability"] = json!([90, null, 101, -1, 0]);
        let observation = parse_forecast(&data).unwrap();
        assert_eq!(observation["low"], -9);
        for key in ["high", "wind", "feelsLike"] {
            assert_eq!(observation.get(key), Some(&Value::Null));
        }
        assert_eq!(observation["precip"], 0);
        assert_eq!(observation["precipHours"], 4);
        data["hourly"] = Value::Null;
        let observation = parse_forecast(&data).unwrap();
        assert_eq!(observation.get("precip"), Some(&Value::Null));
        assert_eq!(observation.get("precipHours"), Some(&Value::Null));
        data["current"]["is_day"] = json!(2);
        assert_eq!(parse_forecast(&data).unwrap()["day"], Value::Null);
        assert!(parse_forecast(&json!({})).is_none());
        assert_eq!(parse_aqi(&json!({"current":{"us_aqi":32.3}})), Some(32));
        assert_eq!(parse_aqi(&json!({"current":{"us_aqi":-1}})), None);
        assert_eq!(parse_aqi(&json!({"current":{"european_aqi":20}})), None);
    }

    fn preferences() -> Value {
        json!({"clock":"analog", "unit":"F", "location":{
            "label":"Test city", "latitude":10.0, "longitude":20.0}})
    }

    #[test]
    fn requests_cover_local_tomorrow_and_pair_wind_with_temperature_units() {
        let client = Client::new();
        let location = &preferences()["location"];
        for (unit, temperature, speed) in [("F", "fahrenheit", "mph"), ("C", "celsius", "kmh")] {
            let request = forecast_request(&client, location, &json!(unit))
                .build()
                .unwrap();
            let fields: std::collections::HashMap<_, _> = request.url().query_pairs().collect();
            assert_eq!(fields["timezone"], "auto");
            assert_eq!(fields["forecast_days"], "2");
            assert_eq!(fields["timeformat"], "unixtime");
            assert_eq!(fields["temperature_unit"], temperature);
            assert_eq!(fields["wind_speed_unit"], speed);
            assert_eq!(fields["hourly"], "precipitation_probability");
        }
        let request = air_request(&client, location).build().unwrap();
        assert_eq!(
            request.url().host_str(),
            Some("air-quality-api.open-meteo.com")
        );
        let fields: std::collections::HashMap<_, _> = request.url().query_pairs().collect();
        assert_eq!(fields["current"], "us_aqi");
        assert_eq!(fields["latitude"], "10.0");
        assert_eq!(fields["longitude"], "20.0");
    }

    #[test]
    fn missing_player_fields_do_not_hide_other_dashboard_readings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weather.json");
        let settings = preferences();
        let mut glance = Glance::new(&path);
        assert!(matches!(glance.change(&path, &settings), Ok(true)));
        for (missing, key) in [
            ("temperature_2m", "temperature"),
            ("weather_code", "code"),
            ("is_day", "day"),
        ] {
            let mut data = weather();
            data["current"].as_object_mut().unwrap().remove(missing);
            glance
                .update(
                    &settings["location"],
                    &settings["unit"],
                    parse_forecast(&data),
                    None,
                    Instant::now(),
                )
                .unwrap();
            let snapshot = glance.snapshot();
            assert!(snapshot["observation"].is_null());
            assert_eq!(snapshot["status"], "unavailable");
            let mut expected = json!({
                "temperature": -2.0, "code": 3, "day": false,
                "high": 5, "low": -9, "feelsLike": -7, "wind": 13,
                "precip": 35, "precipHours": 1, "aqi": null,
                "stale": false, "aqiStale": false,
            });
            expected[key] = Value::Null;
            assert_eq!(snapshot["details"], expected);
        }
    }

    #[test]
    fn fresh_partial_details_outlive_the_stale_player_forecast() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weather.json");
        let settings = preferences();
        let mut glance = Glance::new(&path);
        assert!(matches!(glance.change(&path, &settings), Ok(true)));
        let now = Instant::now();
        let mut poll = |seconds, forecast| {
            glance
                .update(
                    &settings["location"],
                    &settings["unit"],
                    forecast,
                    None,
                    now + Duration::from_secs(seconds),
                )
                .unwrap();
            glance.snapshot()
        };
        poll(0, parse_forecast(&weather()));
        let partial = json!({"current": {"temperature_2m": 10.0}});
        let snapshot = poll(900, parse_forecast(&partial));
        assert_eq!(snapshot["status"], "stale");
        assert_eq!(snapshot["observation"]["temperature"], json!(-2.0));
        assert_eq!(snapshot["details"]["temperature"], json!(10.0));
        assert!(snapshot["details"]["code"].is_null());
        assert_eq!(snapshot["details"]["stale"], false);
        let snapshot = poll(3600, None);
        assert!(snapshot["observation"].is_null());
        assert_eq!(snapshot["details"]["temperature"], json!(10.0));
        assert_eq!(snapshot["details"]["stale"], true);
        assert_eq!(poll(4500, None).get("details"), Some(&Value::Null));
    }

    #[test]
    fn forecast_and_air_fail_and_expire_independently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weather.json");
        let settings = preferences();
        let mut glance = Glance::new(&path);
        assert!(matches!(glance.change(&path, &settings), Ok(true)));
        let now = Instant::now();
        let mut poll = |seconds, forecast, air| {
            glance
                .update(
                    &settings["location"],
                    &settings["unit"],
                    forecast,
                    air,
                    now + Duration::from_secs(seconds),
                )
                .unwrap();
            glance.snapshot()
        };
        let fresh = || parse_forecast(&weather());
        let snapshot = poll(0, fresh(), None);
        assert_eq!(snapshot["status"], "ready");
        assert_eq!(snapshot["observation"]["high"], 5);
        assert_eq!(snapshot["observation"].get("aqi"), Some(&Value::Null));
        assert_eq!(snapshot["observation"]["aqiStale"], false);
        let snapshot = poll(900, fresh(), Some(32));
        assert_eq!(snapshot["observation"]["aqi"], 32);
        let snapshot = poll(1800, fresh(), None);
        assert_eq!(snapshot["status"], "ready");
        assert_eq!(snapshot["observation"]["aqi"], 32);
        assert_eq!(snapshot["observation"]["aqiStale"], true);
        let snapshot = poll(4500, fresh(), None);
        assert!(snapshot["observation"]["aqi"].is_null());
        assert_eq!(snapshot["observation"]["aqiStale"], false);
        let snapshot = poll(5400, None, Some(41));
        assert_eq!(snapshot["status"], "stale");
        assert_eq!(snapshot["observation"]["high"], 5);
        assert_eq!(snapshot["observation"]["aqi"], 41);
        assert_eq!(snapshot["observation"]["aqiStale"], false);
        let snapshot = poll(8100, None, Some(43));
        assert_eq!(snapshot["status"], "unavailable");
        assert!(snapshot["observation"].is_null());
        assert_eq!(
            snapshot["details"],
            json!({
                "temperature": null, "code": null, "day": null,
                "high": null, "low": null, "feelsLike": null, "wind": null,
                "precip": null, "precipHours": null, "aqi": 43,
                "stale": false, "aqiStale": false,
            })
        );
        let snapshot = poll(8220, fresh(), None);
        assert_eq!(snapshot["observation"]["aqi"], 43);
        assert_eq!(snapshot["observation"]["aqiStale"], true);

        assert_eq!(snapshot["details"]["aqiStale"], true);
        assert_eq!(snapshot["details"]["stale"], false);

        let mut clock_only = settings;
        clock_only["clock"] = json!("24-hour");
        assert!(matches!(glance.change(&path, &clock_only), Ok(false)));
        assert_eq!(glance.snapshot()["observation"], snapshot["observation"]);
    }

    #[test]
    fn changing_units_or_location_clears_stale_readings_and_rejects_late_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weather.json");
        let mut glance = Glance::new(&path);
        let mut settings = preferences();
        assert!(matches!(glance.change(&path, &settings), Ok(true)));
        for field in ["unit", "location"] {
            let previous = settings.clone();
            let location = &previous["location"];
            let unit = &previous["unit"];
            let now = Instant::now();
            glance
                .update(location, unit, parse_forecast(&weather()), Some(7), now)
                .unwrap();
            glance.update(location, unit, None, None, now).unwrap();
            assert_eq!(glance.snapshot()["observation"]["aqiStale"], true);
            match field {
                "unit" => settings["unit"] = json!("C"),
                _ => settings["location"]["latitude"] = json!(11.0),
            }
            assert!(matches!(glance.change(&path, &settings), Ok(true)));
            assert!(
                glance
                    .update(location, unit, parse_forecast(&weather()), Some(7), now)
                    .is_none()
            );
            assert_eq!(glance.snapshot()["status"], "loading");
            assert!(glance.snapshot()["observation"].is_null());
            assert_eq!(glance.snapshot().get("details"), Some(&Value::Null));
            glance
                .update(
                    &settings["location"],
                    &settings["unit"],
                    parse_forecast(&weather()),
                    None,
                    now,
                )
                .unwrap();
            assert!(glance.snapshot()["observation"]["aqi"].is_null());
        }
    }
}
