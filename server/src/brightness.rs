use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use axum::http::StatusCode;
use chrono::{Local, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
    time::{self, Instant},
};

use crate::{ApiError, App, settings};

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Preferences {
    normal: u8,
    art_enabled: bool,
    art: u8,
    night_enabled: bool,
    night: u8,
    #[serde(with = "clock")]
    start: u16,
    #[serde(with = "clock")]
    end: u16,
}

mod clock {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<u16, D::Error> {
        let text = String::deserialize(input)?;
        if let [a, b, b':', c, d] = *text.as_bytes()
            && [a, b, c, d].iter().all(u8::is_ascii_digit)
        {
            let hour = (a - b'0') * 10 + (b - b'0');
            let minute = (c - b'0') * 10 + (d - b'0');
            if hour < 24 && minute < 60 {
                return Ok(u16::from(hour) * 60 + u16::from(minute));
            }
        }
        Err(D::Error::custom("Expected HH:MM"))
    }

    pub fn serialize<S: Serializer>(minute: &u16, output: S) -> Result<S::Ok, S::Error> {
        output.serialize_str(&format!("{:02}:{:02}", minute / 60, minute % 60))
    }
}

impl Preferences {
    fn merge(self, patch: Value) -> Option<Self> {
        let Value::Object(fields) = patch else {
            return None;
        };
        if fields.is_empty() {
            return None;
        }
        let mut next = json!(self);
        for (key, value) in fields {
            next[key] = value;
        }
        Self::parse(next)
    }

    fn parse(value: Value) -> Option<Self> {
        let prefs: Self = serde_json::from_value(value).ok()?;
        (prefs.start != prefs.end
            && [prefs.normal, prefs.art, prefs.night]
                .iter()
                .all(|level| (5..=100).contains(level)))
        .then_some(prefs)
    }
}

fn effective(prefs: &Preferences, art: bool, minute: u16) -> u8 {
    let level = if art && prefs.art_enabled {
        prefs.art
    } else {
        prefs.normal
    };
    let night = if prefs.start < prefs.end {
        (prefs.start..prefs.end).contains(&minute)
    } else {
        minute >= prefs.start || minute < prefs.end
    };
    if prefs.night_enabled && night {
        level.min(prefs.night)
    } else {
        level
    }
}

fn raw(level: u8, max: u32) -> u32 {
    ((u64::from(level) * u64::from(max) + 50) / 100).max(1) as u32
}

const MAX_BATCH: usize = 64;
type Change = (Value, oneshot::Sender<Result<(), ApiError>>);

pub struct Brightness {
    prefs: Preferences,
    effective: u8,
    failed: bool,
    viewers: usize,
    changes: mpsc::Sender<Change>,
}

impl Brightness {
    pub fn snapshot(&self) -> Value {
        let mut value = json!(self.prefs);
        value["effective"] = json!(self.effective);
        value["error"] = json!(
            self.failed
                .then_some("Could not set the display brightness.")
        );
        value
    }

    pub fn set_viewer(&mut self, visible: bool) {
        if visible {
            self.viewers += 1;
        } else {
            self.viewers -= 1;
        }
    }
}

pub async fn change(app: &App, payload: Value) -> Result<(), ApiError> {
    let unavailable = || {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Display brightness is unavailable.",
        )
    };
    let changes = app
        .model()
        .brightness
        .as_ref()
        .ok_or_else(unavailable)?
        .changes
        .clone();
    let (reply, saved) = oneshot::channel();
    changes
        .send((payload, reply))
        .await
        .map_err(|_| unavailable())?;
    saved.await.map_err(|_| unavailable())?
}

pub struct Controller {
    path: PathBuf,
    max: u32,
    current: u32,
    persisted: bool,
    changes: mpsc::Receiver<Change>,
}

impl Controller {
    pub fn discover(app: &App) -> Option<Self> {
        // Embedded servers with isolated settings (including integration tests) never own the panel.
        if !cfg!(target_os = "linux")
            || cfg!(test)
            || app.model().demo
            || app.directory != settings::data_dir()
        {
            return None;
        }
        Self::attach(app, Path::new("/sys/class/backlight"))
    }

    fn attach(app: &App, root: &Path) -> Option<Self> {
        let mut devices: Vec<_> = fs::read_dir(root).ok()?.flatten().collect();
        devices.sort_by_key(|entry| (entry.file_name() != "10-0045", entry.file_name()));
        devices.into_iter().find_map(|entry| {
            let path = entry.path().join("brightness");
            let max: u32 = fs::read_to_string(entry.path().join("max_brightness"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            let current: u32 = fs::read_to_string(&path).ok()?.trim().parse().ok()?;
            if max == 0 || current > max || fs::metadata(&path).ok()?.permissions().readonly() {
                return None;
            }
            fs::OpenOptions::new().write(true).open(&path).ok()?;
            let max64 = u64::from(max);
            let level = ((u64::from(current) * 100 + max64 / 2) / max64).clamp(5, 100) as u8;
            let saved = Preferences::parse(settings::load(&app.directory.join("brightness.json")));
            let prefs = saved.unwrap_or(Preferences {
                normal: level,
                art_enabled: false,
                art: 50,
                night_enabled: false,
                night: 15,
                start: 22 * 60,
                end: 7 * 60,
            });
            let (tx, changes) = mpsc::channel(MAX_BATCH);
            app.model().brightness = Some(Brightness {
                prefs,
                effective: level,
                failed: false,
                viewers: 0,
                changes: tx,
            });
            Some(Self {
                path,
                max,
                current,
                persisted: saved.is_some(),
                changes,
            })
        })
    }

    async fn apply(&mut self, target: u8) -> bool {
        let next = raw(target, self.max);
        if next == self.current {
            return true;
        }
        let path = self.path.clone();
        let result = spawn_blocking(move || {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(path)?;
            file.write_all(format!("{next}\n").as_bytes())
        })
        .await;
        if matches!(result, Ok(Ok(()))) {
            self.current = next;
            true
        } else {
            false
        }
    }

    pub async fn run(mut self, app: App, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        tokio::pin!(shutdown);
        let mut stopping = false;
        let mut batch: Vec<Change> = Vec::new();
        loop {
            let (mut prefs, previous) = {
                let model = app.model();
                let state = model.brightness.as_ref().unwrap();
                (state.prefs, state.effective)
            };
            // Merge in arrival order, including edits from other clients in the same burst.
            let mut next = prefs;
            let mut replies = Vec::new();
            for (patch, reply) in batch.drain(..) {
                if let Some(merged) = next.merge(patch) {
                    next = merged;
                    replies.push(reply);
                } else {
                    let _ = reply.send(Err("Choose brightness from 5 to 100 and distinct start and end times in HH:MM.".into()));
                }
            }
            let mut saved = true;
            if !replies.is_empty() && (!self.persisted || next != prefs) {
                let path = app.directory.join("brightness.json");
                saved = matches!(
                    spawn_blocking(move || settings::save(&path, next)).await,
                    Ok(Ok(()))
                );
                if saved {
                    self.persisted = true;
                    prefs = next;
                }
            }
            let art = !stopping && app.model().brightness.as_ref().unwrap().viewers != 0;
            let now = Local::now();
            let target = effective(&prefs, art, (now.num_seconds_from_midnight() / 60) as u16);
            let boundary = Instant::now() + Duration::from_secs(60 - u64::from(now.second()))
                - Duration::from_nanos(u64::from(now.nanosecond()));
            // The initial raw value need not round-trip through a whole percentage.
            let below_minimum = self.persisted && self.current < raw(5, self.max);
            let failed = (previous != target || below_minimum) && !self.apply(target).await;
            let level = if failed { previous } else { target };
            {
                let mut model = app.model();
                let state = model.brightness.as_mut().unwrap();
                if (state.prefs, state.effective, state.failed) != (prefs, level, failed) {
                    state.prefs = prefs;
                    state.effective = level;
                    state.failed = failed;
                    app.publish();
                }
            }
            for reply in replies {
                let _ = reply.send(if saved {
                    Ok(())
                } else {
                    Err(ApiError(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not save the display settings.",
                    ))
                });
            }
            if stopping {
                return if failed {
                    Err(io::Error::other(
                        "Could not restore the display brightness.",
                    ))
                } else {
                    Ok(())
                };
            }
            time::sleep(Duration::from_millis(100)).await;
            tokio::select! {
                biased;
                _ = &mut shutdown => stopping = true,
                _ = self.changes.recv_many(&mut batch, MAX_BATCH) => {},
                _ = app.brightness_changed.notified() => {},
                _ = time::sleep_until(boundary) => {},
                _ = time::sleep(Duration::from_secs(5)), if failed => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Display, router};
    use futures_util::{SinkExt, StreamExt, future::join_all};
    use tokio::{net::TcpListener, time::timeout};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };

    fn prefs() -> Value {
        json!({"normal":40, "artEnabled":true, "art":10,
            "nightEnabled":true, "night":15, "start":"22:00", "end":"07:00"})
    }

    #[test]
    fn brightness_rounds_safely_and_caps_at_local_boundaries() {
        assert_eq!(raw(5, 255), 13);
        assert_eq!(raw(5, 1), 1);
        assert_eq!(raw(100, u32::MAX), u32::MAX);
        let mut value = prefs();
        let p = Preferences::parse(value.clone()).unwrap();
        for (minute, level) in [
            (1319, 40),
            (1320, 15),
            (1439, 15),
            (0, 15),
            (419, 15),
            (420, 40),
        ] {
            assert_eq!(effective(&p, false, minute), level);
            assert_eq!(effective(&p, true, minute), 10);
        }
        value["start"] = json!("01:00");
        value["artEnabled"] = json!(false);
        let p = Preferences::parse(value).unwrap();
        for (minute, level) in [(59, 40), (60, 15), (419, 15), (420, 40)] {
            assert_eq!(effective(&p, true, minute), level);
        }
    }

    #[test]
    fn brightness_rejects_invalid_preferences() {
        for (key, value) in [
            ("normal", json!(4)),
            ("normal", json!(101)),
            ("art", json!(0)),
            ("night", json!(5.5)),
            ("nightEnabled", json!(1)),
            ("artEnabled", Value::Null),
            ("start", json!("7:30")),
            ("start", json!("24:00")),
            ("end", json!("06:60")),
            ("end", json!("22:00")),
            ("end", json!("+1:00")),
            ("path", json!("other")),
            ("effective", json!(50)),
            ("error", Value::Null),
        ] {
            let mut bad = prefs();
            bad[key] = value;
            assert!(Preferences::parse(bad).is_none(), "{key}");
        }
    }

    fn panel(root: &Path, current: u32) -> PathBuf {
        let dir = root.join("10-0045");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("max_brightness"), "255\n").unwrap();
        let path = dir.join("brightness");
        fs::write(&path, format!("{current}\n")).unwrap();
        path
    }

    fn state(app: &App) -> Value {
        app.model().brightness.as_ref().unwrap().snapshot()
    }

    #[test]
    fn brightness_requires_a_valid_writable_device_and_preserves_initial_level() {
        let tmp = tempfile::tempdir().unwrap();
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        assert!(Controller::attach(&app, tmp.path()).is_none());
        let path = panel(tmp.path(), 256);
        assert!(Controller::attach(&app, tmp.path()).is_none());
        fs::write(&path, "102\n").unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        let original = perms.clone();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms).unwrap();
        assert!(Controller::attach(&app, tmp.path()).is_none());
        fs::set_permissions(&path, original).unwrap();
        let mut bad = prefs();
        bad["normal"] = json!(0);
        settings::save(&tmp.path().join("brightness.json"), bad).unwrap();
        let _controller = Controller::attach(&app, tmp.path()).unwrap();
        assert_eq!(
            state(&app),
            json!({"normal":40, "artEnabled":false, "art":50,
            "nightEnabled":false, "night":15, "start":"22:00", "end":"07:00",
            "effective":40, "error":null})
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "102\n");
    }

    async fn wait(app: &App, condition: impl Fn(&Value) -> bool) {
        let mut updated = app.updated.subscribe();
        timeout(Duration::from_secs(2), async {
            while !condition(&state(app)) {
                updated.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn brightness_restores_a_saved_minimum_even_if_the_panel_is_off() {
        let tmp = tempfile::tempdir().unwrap();
        let path = panel(tmp.path(), 0);
        let mut value = prefs();
        value["normal"] = json!(5);
        settings::save(&tmp.path().join("brightness.json"), value).unwrap();
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        let controller = Controller::attach(&app, tmp.path()).unwrap();
        let task = tokio::spawn(controller.run(app.clone(), std::future::pending()));
        assert!(
            change(&app, settings::load(&tmp.path().join("brightness.json")))
                .await
                .is_ok()
        );
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "13");
        task.abort();
    }

    #[tokio::test]
    async fn brightness_saves_unchanged_defaults_and_does_not_apply_an_unsaved_change() {
        let tmp = tempfile::tempdir().unwrap();
        let path = panel(tmp.path(), 102);
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        let controller = Controller::attach(&app, tmp.path()).unwrap();
        let task = tokio::spawn(controller.run(app.clone(), std::future::pending()));
        let settings_path = tmp.path().join("brightness.json");
        let defaults = json!({"normal":40, "artEnabled":false, "art":50,
            "nightEnabled":false, "night":15, "start":"22:00", "end":"07:00"});
        assert!(change(&app, defaults.clone()).await.is_ok());
        assert_eq!(settings::load(&settings_path), defaults);
        fs::remove_file(&settings_path).unwrap();
        fs::create_dir(&settings_path).unwrap();
        let mut next = defaults;
        next["normal"] = json!(80);
        assert!(matches!(
            change(&app, next).await,
            Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, _))
        ));
        assert_eq!(state(&app)["normal"], 40);
        assert_eq!(fs::read_to_string(&path).unwrap(), "102\n");
        task.abort();
    }

    #[tokio::test]
    async fn brightness_coalesces_slider_writes_restores_after_restart_and_reports_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let path = panel(tmp.path(), 101);
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        let controller = Controller::attach(&app, tmp.path()).unwrap();
        let task = tokio::spawn(controller.run(app.clone(), std::future::pending()));
        let mut value = prefs();
        value["nightEnabled"] = json!(false);
        let start = Instant::now();
        assert!(change(&app, value.clone()).await.is_ok());
        // 101 rounds to 40%, but a raw 40% write would incorrectly move it to 102.
        assert_eq!(fs::read_to_string(&path).unwrap(), "101\n");
        let before = *app.updated.borrow();
        let responses = join_all((41..=60).map(|level| {
            let mut next = value.clone();
            next["normal"] = json!(level);
            change(&app, next)
        }))
        .await;
        assert!(responses.iter().all(Result::is_ok));
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(*app.updated.borrow() - before, 1);
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "153");
        task.abort();
        fs::write(&path, "50\n").unwrap();
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        let controller = Controller::attach(&app, tmp.path()).unwrap();
        let task = tokio::spawn(controller.run(app.clone(), std::future::pending()));
        wait(&app, |s| s["effective"] == 60).await;
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "153");
        fs::remove_file(&path).unwrap();
        assert!(change(&app, value.clone()).await.is_ok());
        assert!(!path.exists());
        assert!(state(&app)["error"].is_string());
        assert_eq!(state(&app)["effective"], 60);
        fs::write(&path, "153\n").unwrap();
        // No further POST, viewer event or manual wakeup: the retry timer must recover.
        let mut updated = app.updated.subscribe();
        timeout(Duration::from_secs(8), updated.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(state(&app)["error"].is_null());
        assert_eq!(state(&app)["effective"], 40);
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "102");
        task.abort();
    }

    #[tokio::test]
    async fn brightness_merges_two_clients_and_rejects_only_invalid_edits() {
        let tmp = tempfile::tempdir().unwrap();
        panel(tmp.path(), 102);
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        let controller = Controller::attach(&app, tmp.path()).unwrap();
        let worker = tokio::spawn(controller.run(app.clone(), std::future::pending()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let routes = router(app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let post = |v| {
            reqwest::Client::new()
                .post(format!("{origin}/api/brightness"))
                .header("origin", &origin)
                .json(&v)
                .send()
        };
        let (native, browser) = tokio::join!(
            post(json!({"normal":75})),
            post(json!({"nightEnabled":true}))
        );
        assert_eq!(native.unwrap().status(), 200);
        assert_eq!(browser.unwrap().status(), 200);
        assert_eq!(state(&app)["normal"], 75);
        assert_eq!(state(&app)["nightEnabled"], true);
        let (first, invalid, last) = tokio::join!(
            biased;
            change(&app, json!({"start":"08:00"})),
            change(&app, json!({"end":"08:00", "normal":10})),
            change(&app, json!({"art":35})),
        );
        assert!(first.is_ok() && last.is_ok());
        assert!(matches!(invalid, Err(ApiError(StatusCode::BAD_REQUEST, _))));
        for bad in [json!({}), json!({"normal":null}), json!({"path":"other"})] {
            assert_eq!(post(bad).await.unwrap().status(), 400);
        }
        assert_eq!(
            settings::load(&tmp.path().join("brightness.json")),
            json!({"normal":75,"nightEnabled":true,"night":15,"artEnabled":false,"art":35,"start":"08:00","end":"07:00"})
        );
        server.abort();
        worker.abort();
    }

    #[tokio::test]
    async fn brightness_embedded_shutdown_restores_before_return_with_a_live_pinned_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let path = panel(tmp.path(), 102);
        let mut value = prefs();
        value["nightEnabled"] = json!(false);
        settings::save(&tmp.path().join("brightness.json"), value).unwrap();
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        let controller = Controller::attach(&app, tmp.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (close_window, closed) = oneshot::channel();
        let service = tokio::spawn(crate::serve_display(
            listener,
            app.clone(),
            Some(controller),
            async { closed.await.unwrap() },
        ));
        let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", format!("http://{addr}").parse().unwrap());
        let mut pinned = connect_async(request).await.unwrap().0;
        pinned
            .send(Message::text(r#"{"screen":"services","artVisible":true}"#))
            .await
            .unwrap();
        wait(&app, |s| s["effective"] == 10).await;
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "26");
        close_window.send(()).unwrap();
        timeout(Duration::from_secs(2), service)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "102");
        drop(pinned);
    }

    #[tokio::test]
    async fn brightness_last_visible_socket_disconnect_restores_normal() {
        let tmp = tempfile::tempdir().unwrap();
        let path = panel(tmp.path(), 102);
        let app = Display::new(tmp.path().to_owned(), false).unwrap();
        let controller = Controller::attach(&app, tmp.path()).unwrap();
        let worker = tokio::spawn(controller.run(app.clone(), std::future::pending()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let routes = router(app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let mut value = prefs();
        value["nightEnabled"] = json!(false);
        let post = |v| {
            reqwest::Client::new()
                .post(format!("{origin}/api/brightness"))
                .header("origin", &origin)
                .json(&v)
                .send()
        };
        assert_eq!(post(json!({"normal":0})).await.unwrap().status(), 400);
        assert_eq!(post(value).await.unwrap().status(), 200);
        let connect = || async {
            let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
            let mut socket = connect_async(request).await.unwrap().0;
            let snapshot = socket.next().await.unwrap().unwrap();
            let snapshot: Value = serde_json::from_str(snapshot.to_text().unwrap()).unwrap();
            assert_eq!(snapshot["brightness"]["art"], 10);
            socket
        };
        let mut a = connect().await;
        let mut b = connect().await;
        let visible = Message::text(r#"{"screen":null,"artVisible":true}"#);
        a.send(visible.clone()).await.unwrap();
        a.send(visible.clone()).await.unwrap();
        wait(&app, |s| s["effective"] == 10).await;
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "26");
        a.send(Message::text(r#"{"screen":null}"#)).await.unwrap();
        wait(&app, |s| s["effective"] == 40).await;
        a.send(visible.clone()).await.unwrap();
        wait(&app, |s| s["effective"] == 10).await;
        b.send(visible).await.unwrap();
        // The Jellyfin transition is a barrier for b's preceding frame message.
        let mut changed = app.jellyfin_changed.subscribe();
        b.send(Message::text(r#"{"screen":"jellyfin","artVisible":true}"#))
            .await
            .unwrap();
        timeout(Duration::from_secs(2), changed.changed())
            .await
            .unwrap()
            .unwrap();
        a.send(Message::text(r#"{"screen":null,"artVisible":false}"#))
            .await
            .unwrap();
        a.close(None).await.unwrap();
        timeout(Duration::from_secs(2), async {
            while app.model().brightness.as_ref().unwrap().viewers != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(state(&app)["effective"], 10);
        drop(b);
        wait(&app, |s| s["effective"] == 40).await;
        assert_eq!(fs::read_to_string(path).unwrap().trim(), "102");
        server.abort();
        worker.abort();
    }
}
