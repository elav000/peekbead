use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::AbortHandle;

use crate::{
    ApiError, ApiResult, App, art_mode,
    jellyfin::{self, Connection},
    playback::{Artwork, Devices, Play},
    settings::{self, text},
};

const POLL_INTERVAL: Duration = Duration::from_secs(4);
const PLAYBACK_CONFIRM_INTERVAL: Duration = Duration::from_millis(400);

pub struct Jellyfin {
    pub connection: Option<Arc<Connection>>,
    pub viewers: usize,
    pub paused: bool,
    status: &'static str,
    setup: Value,
    setup_task: Option<AbortHandle>,
    devices: Devices,
    pin_path: PathBuf,
    album_years: Vec<(String, Option<u64>)>,
    demo: bool,
}

impl Jellyfin {
    pub fn new(directory: &Path, demo: bool) -> Self {
        let connection = if demo {
            None
        } else {
            Connection::load(settings::load(&directory.join("connection.json")))
        };
        let (devices, pin_path) = Self::load_devices(directory, connection.as_deref(), demo);
        let status = if connection.is_some() {
            "connecting"
        } else {
            "unconfigured"
        };
        let mut display = Self {
            connection,
            viewers: 0,
            paused: settings::load(&directory.join("jellyfin-updates.json"))["paused"] == true,
            status,
            setup: json!({}),
            setup_task: None,
            devices,
            pin_path,
            album_years: Vec::new(),
            demo,
        };
        if demo {
            display.devices.selected = display
                .devices
                .pinned
                .clone()
                .or_else(|| Some("demo-tv".to_owned()));
            display.update_demo(0.0);
        }
        display
    }

    fn load_devices(
        directory: &Path,
        connection: Option<&Connection>,
        demo: bool,
    ) -> (Devices, PathBuf) {
        let scope = if let Some(connection) = connection {
            digest(
                format!("{}\n{}", connection.url, connection.user_id).as_bytes(),
                24,
            )
        } else if demo {
            "demo".to_owned()
        } else {
            "none".to_owned()
        };
        let pin_path = directory.join("devices").join(format!("{scope}.json"));
        let devices = Devices::new(
            connection.map_or("", |config| config.device_id.as_str()),
            &settings::load(&pin_path),
        );
        (devices, pin_path)
    }

    // Reset must either cancel before this point or report that commit already began.
    fn begin_commit(&mut self, task: tokio::task::Id) -> bool {
        if self
            .setup_task
            .as_ref()
            .is_none_or(|handle| handle.id() != task)
        {
            return false;
        }
        self.setup = json!({"state": "committing"});
        true
    }

    fn update_demo(&mut self, elapsed: f64) {
        let mut sessions: Value =
            serde_json::from_str(include_str!("demo-sessions.json")).expect("valid bundled demo");
        if let Some(rows) = sessions.as_array_mut() {
            for row in rows {
                let play = &mut row["PlayState"];
                if play["IsPaused"] != true {
                    play["PositionTicks"] = json!(
                        play["PositionTicks"].as_i64().unwrap_or_default()
                            + (elapsed * 10_000_000.0) as i64
                    );
                }
            }
        }
        self.devices.update(&sessions);
        self.status = "ready";
    }

    fn active(&self) -> Option<&Arc<Connection>> {
        if self.paused || self.viewers == 0 {
            return None;
        }
        self.connection.as_ref()
    }

    fn same_connection(&self, expected: &Arc<Connection>) -> bool {
        self.active()
            .is_some_and(|connection| Arc::ptr_eq(connection, expected))
    }

    pub fn art_selection(&self) -> Option<(Arc<Connection>, Option<Play>)> {
        if self.status != "ready" || self.devices.selected.is_none() {
            return None;
        }
        Some((self.active()?.clone(), self.devices.selected_play()))
    }

    pub fn current_art(&self) -> Option<&Artwork> {
        if self.status != "ready" {
            return None;
        }
        self.active()?;
        self.devices.current_art()
    }

    fn artwork(&self) -> Option<(String, &Artwork)> {
        if self.status != "ready" {
            return None;
        }
        let connection = self.active()?;
        let refs = self.devices.artwork()?;
        let identity = serde_json::to_vec(&(&connection.device_id, refs)).ok()?;
        Some((digest(&identity, 32), refs))
    }

    pub fn snapshot(&self) -> Value {
        let mut devices = self.devices.snapshot(self.status == "ready");
        if let Some(selected) = self.devices.selected.as_ref()
            && let Some(row) = devices
                .iter_mut()
                .find(|row| row["id"] == selected.as_str())
            && let Some(playback) = row.get_mut("playback")
        {
            if self.demo && selected == "demo-audio" {
                playback["artworkUrl"] = json!("/static/demo-cover.webp");
                playback["albumYear"] = json!(2024);
            } else if let Some((key, _)) = self.artwork() {
                playback["artworkUrl"] = json!(format!("/api/artwork/{key}"));
            }
            if let Some(id) = self.devices.album_id()
                && let Some((_, Some(year))) = self.album_years.iter().find(|(key, _)| key == id)
            {
                playback["albumYear"] = json!(year);
            }
        }
        json!({
            "status": self.status, "setup": self.setup, "shared": self.connection.as_ref().is_some_and(|c| c.shared_sessions),
            "updatesPaused": self.paused, "selected": self.devices.selected, "pinned": self.devices.pinned, "devices": devices
        })
    }

    pub fn set_viewer(&mut self, showing: bool) -> bool {
        let previous = self.viewers != 0;
        if showing {
            self.viewers += 1;
        } else {
            self.viewers -= 1;
        }
        if !self.demo && self.viewers == 0 && self.status == "ready" {
            self.status = "connecting";
        }
        !self.demo && previous != (self.viewers != 0)
    }

    pub fn change_updates(&mut self, directory: &Path, payload: &Value) -> Result<bool, ApiError> {
        let paused = payload["paused"]
            .as_bool()
            .ok_or("Choose whether to pause Jellyfin updates.")?;
        if paused == self.paused {
            return Ok(false);
        }
        settings::save(
            &directory.join("jellyfin-updates.json"),
            json!({"paused": paused}),
        )?;
        self.paused = paused;
        if paused && self.status == "ready" {
            self.status = "connecting";
        }
        Ok(true)
    }

    pub fn select(&mut self, payload: &Value) -> Result<(), ApiError> {
        let devices = &mut self.devices;
        let id = text(&payload["id"]);
        if !devices.known.contains_key(id) {
            return Err("Choose a known device.".into());
        }
        let mut pin = devices.pinned.clone();
        let mut names = devices.names.clone();
        let action = text(&payload["action"]);
        match action {
            "select" if pin.as_deref().is_some_and(|pinned| pinned != id) => {
                return Err("Unpin the current device before switching.".into());
            }
            "select" => {}
            "pin" => pin = Some(id.to_owned()),
            "unpin" if pin.as_deref() == Some(id) => pin = None,
            "unpin" => return Err("This device is no longer pinned.".into()),
            "rename" => {
                let name = payload["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|name| name.chars().count() <= 60)
                    .ok_or("Enter a device nickname of up to 60 characters.")?;
                names.remove(id);
                if !name.is_empty() {
                    names.insert(id.to_owned(), name.to_owned());
                }
            }
            _ => return Err("Unknown selection action.".into()),
        }
        if action != "select" {
            let record = pin.as_ref().and_then(|id| devices.known.get(id));
            settings::save(&self.pin_path, json!({"pin": record, "names": names}))?;
            devices.pinned = pin;
            devices.names = names;
        }
        if action != "rename" {
            devices.selected = Some(id.to_owned());
        }
        Ok(())
    }
}

fn digest(bytes: &[u8], length: usize) -> String {
    let hash = format!("{:x}", Sha256::digest(bytes));
    hash[..length].to_owned()
}

pub async fn artwork(app: &App, key: &str) -> Option<(Vec<u8>, String)> {
    let mut lifecycle = app.jellyfin_changed.subscribe();
    let (connection, refs, generation) = {
        let model = app.model();
        let (current_key, refs) = model.jellyfin.artwork()?;
        if key != current_key {
            return None;
        }
        (
            model.jellyfin.active()?.clone(),
            refs.clone(),
            model.art_mode.generation().to_owned(),
        )
    };
    let result = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(8), connection.artwork(&app.client, &refs)) => result.ok()?,
        _ = lifecycle.changed() => return None,
    };
    let result = art_mode::check_response(app, &generation, result)
        .await
        .ok();
    let model = app.model();
    if model.jellyfin.same_connection(&connection)
        && model
            .jellyfin
            .artwork()
            .is_some_and(|(selected, _)| selected == key)
    {
        return result;
    }
    None
}

pub async fn playback(app: &App, payload: &Value) -> ApiResult {
    let command = text(&payload["command"]);
    if !matches!(command, "PreviousTrack" | "PlayPause" | "NextTrack") {
        return Err("Choose Previous, Play/Pause, or Next.".into());
    }
    let (connection, session, generation) = {
        let model = app.model();
        let jellyfin = &model.jellyfin;
        let unavailable = || {
            ApiError(
                StatusCode::CONFLICT,
                "The displayed player is no longer available for control.",
            )
        };
        if jellyfin.status != "ready"
            || jellyfin.devices.selected.as_deref() != payload["id"].as_str()
        {
            return Err(unavailable());
        }
        (
            jellyfin.active().ok_or_else(unavailable)?.clone(),
            jellyfin
                .devices
                .control()
                .ok_or_else(unavailable)?
                .to_owned(),
            model.art_mode.generation().to_owned(),
        )
    };
    if let Err((status, message)) = connection.playback(&app.client, &session, command).await {
        if status == StatusCode::UNAUTHORIZED {
            art_mode::reject_credentials(app, &generation).await;
            return Err(ApiError(StatusCode::FORBIDDEN, message));
        }
        return Err(ApiError(status, message));
    }
    if app.model().jellyfin.same_connection(&connection) {
        app.playback_refresh.notify_one();
    }
    Ok(json!({"ok": true}))
}

pub fn setup(app: &App, payload: &Value) -> Result<(), ApiError> {
    let mut model = app.model();
    let jellyfin = &mut model.jellyfin;
    if jellyfin.demo {
        return Err("Quick Connect is available when the app runs in live mode.".into());
    }
    match text(&payload["action"]) {
        "start" => {
            let url = settings::http_url(&payload["url"])?;
            if jellyfin
                .setup_task
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            {
                return Err("Cancel the current Quick Connect code before starting again.".into());
            }
            jellyfin.setup = json!({"state": "starting"});
            let shared = payload["shared"] == true;
            let allow_admin = payload["allowAdmin"] == true;
            let app = app.clone();
            jellyfin.setup_task = Some(
                tokio::spawn(async move {
                    let result = tokio::time::timeout(
                        Duration::from_secs(300),
                        jellyfin::quick_connect(&app.client, url, shared, allow_admin, |code| {
                            app.model().jellyfin.setup = json!({"state": "waiting", "code": code});
                            app.publish();
                        }),
                    )
                    .await
                    .unwrap_or(Err("The Quick Connect code expired. Request a new code."));
                    let task = tokio::task::id();
                    let _ =
                        tokio::task::spawn_blocking(move || finish_setup(&app, task, result)).await;
                })
                .abort_handle(),
            );
        }
        "reset" => {
            if jellyfin.setup["state"] == "committing" {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    "The Jellyfin connection is being saved.",
                ));
            }
            if let Some(task) = jellyfin.setup_task.take() {
                task.abort();
            }
            jellyfin.setup = json!({});
        }
        _ => return Err("Unknown setup action.".into()),
    }
    Ok(())
}

fn finish_setup(app: &App, task: tokio::task::Id, result: Result<Connection, &'static str>) {
    let mut archive = app.archive.lock().expect("archive lock");
    if !app.model().jellyfin.begin_commit(task) {
        return;
    }
    // Commit the connection and prepare its cache without holding the display lock during I/O.
    let result = result.and_then(|config| {
        settings::save(&app.directory.join("connection.json"), &config)
            .map_err(|_| "Could not save the Jellyfin connection.")?;
        let (devices, pin_path) = Jellyfin::load_devices(&app.directory, Some(&config), false);
        let (art_mode, cache) = art_mode::ArtMode::open(&app.directory, Some(&config), false);
        *archive = cache;
        Ok((config, devices, pin_path, art_mode))
    });
    let mut model = app.model();
    let state = match result {
        Ok((config, devices, pin_path, art_mode)) => {
            model.art_mode = art_mode;
            model.photos.replace_connection(&app.directory, &config);
            let jellyfin = &mut model.jellyfin;
            jellyfin.connection = Some(Arc::new(config));
            jellyfin.devices = devices;
            jellyfin.pin_path = pin_path;
            jellyfin.album_years.clear();
            jellyfin.status = "connecting";
            app.jellyfin_changed.send_modify(|tick| *tick += 1);
            json!({"state": "done"})
        }
        Err(message) => json!({"state": "error", "message": message}),
    };
    model.jellyfin.setup = state;
    app.publish();
}

pub async fn poll(app: App, demo: bool) {
    let mut changed = app.jellyfin_changed.subscribe();
    let mut refresh_after_command = false;
    let started = Instant::now();
    loop {
        changed.borrow_and_update();
        let (connection, paused, generation) = {
            let model = app.model();
            (
                model.jellyfin.active().cloned(),
                model.jellyfin.paused,
                model.art_mode.generation().to_owned(),
            )
        };
        if demo && !paused {
            app.model()
                .jellyfin
                .update_demo(started.elapsed().as_secs_f64());
            app.publish();
        } else if let Some(connection) = connection {
            let result = tokio::select! {
                result = connection.sessions(&app.client) => result,
                _ = changed.changed() => { refresh_after_command = false; continue; },
            };
            let denied = matches!(result.0, "unauthenticated" | "forbidden");
            let lifecycle = changed.clone();
            let apply = move |app: &App| {
                let mut model = app.model();
                if lifecycle.has_changed().unwrap_or(true)
                    || !model.jellyfin.same_connection(&connection)
                    || model.art_mode.generation() != generation
                {
                    return None;
                }
                model.jellyfin.status = result.0;
                if denied {
                    model.photos.revoke();
                }
                let access = model.art_mode.authorize(result.0);
                if result.0 == "ready" {
                    model.jellyfin.devices.update(&result.1);
                    model.observe_art();
                }
                Some(access)
            };
            // Only denial rotates the archive generation. Serialize that transition
            // with commits, without making normal polling wait for storage.
            let applied = if denied {
                let app = app.clone();
                tokio::task::spawn_blocking(move || {
                    let _archive = app.archive.lock().expect("archive lock");
                    apply(&app)
                })
                .await
                .expect("authorization worker")
            } else {
                apply(&app)
            };
            let Some(access) = applied else {
                continue;
            };
            if let Some(access) = access {
                art_mode::persist_access(app.clone(), access).await;
            }
            app.publish();
        } else {
            refresh_after_command = false;
            let _ = changed.changed().await;
            continue;
        }

        let interval = if refresh_after_command {
            PLAYBACK_CONFIRM_INTERVAL
        } else {
            POLL_INTERVAL
        };
        refresh_after_command = tokio::select! {
            biased;
            _ = changed.changed() => false,
            () = app.playback_refresh.notified() => true,
            () = tokio::time::sleep(interval) => false,
        };
    }
}

pub async fn poll_album(app: App) {
    let mut updates = app.updated.subscribe();
    let mut changed = app.jellyfin_changed.subscribe();
    loop {
        updates.borrow_and_update();
        changed.borrow_and_update();
        let query = {
            let model = app.model();
            let jellyfin = &model.jellyfin;
            jellyfin
                .active()
                .zip(jellyfin.devices.album_id())
                .filter(|(_, id)| {
                    jellyfin.status == "ready"
                        && !jellyfin.album_years.iter().any(|(cached, _)| cached == id)
                })
                .map(|(config, id)| {
                    (
                        config.clone(),
                        id.to_owned(),
                        model.art_mode.generation().to_owned(),
                    )
                })
        };
        let Some((connection, id, generation)) = query else {
            let _ = updates.changed().await;
            continue;
        };
        let result = tokio::select! {
            year = connection.album_year(&app.client, &id) => year,
            _ = changed.changed() => continue,
        };
        let year = art_mode::check_response(&app, &generation, result)
            .await
            .ok();
        {
            let mut model = app.model();
            if !model.jellyfin.same_connection(&connection) {
                continue;
            }
            let cache = &mut model.jellyfin.album_years;
            if cache.len() >= 64 {
                cache.remove(0);
            }
            cache.push((id, year));
        }
        app.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn art_mode_reset_cannot_cancel_a_connection_commit() {
        let temp = tempfile::tempdir().unwrap();
        let app = crate::Display::new(temp.path().to_owned(), false).unwrap();
        let canceled = tokio::spawn(std::future::pending::<()>());
        app.model().jellyfin.setup_task = Some(canceled.abort_handle());
        assert!(setup(&app, &json!({"action":"reset"})).is_ok());
        assert!(!app.model().jellyfin.begin_commit(canceled.id()));
        assert!(canceled.await.unwrap_err().is_cancelled());

        let task = tokio::spawn(std::future::pending::<()>());
        app.model().jellyfin.setup_task = Some(task.abort_handle());
        assert!(app.model().jellyfin.begin_commit(task.id()));
        assert!(matches!(
            setup(&app, &json!({"action":"reset"})),
            Err(ApiError(StatusCode::CONFLICT, _))
        ));
        assert!(app.model().jellyfin.setup_task.is_some());
        task.abort();
    }
}
