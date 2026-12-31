use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::{Path as RoutePath, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{task::spawn_blocking, time};
use uuid::Uuid;

use crate::{
    ApiError, App,
    art_cache::{ArtCache, MAX_BYTES},
    jellyfin::Connection,
    playback::Play,
    settings,
};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ArtPreferences {
    automatic: bool,
    interval_seconds: u32,
    max_age_days: u32,
}

impl ArtPreferences {
    fn parse(value: Value) -> Option<Self> {
        let prefs: Self = serde_json::from_value(value).ok()?;
        ((5..=3600).contains(&prefs.interval_seconds) && (1..=365).contains(&prefs.max_age_days))
            .then_some(prefs)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Access {
    generation: String,
    available: bool,
}

pub struct ArtMode {
    prefs: ArtPreferences,
    access: Access,
}

impl ArtMode {
    pub fn open(directory: &Path, connection: Option<&Connection>, demo: bool) -> (Self, Archive) {
        let prefs = ArtPreferences::parse(settings::load(&directory.join("art-mode.json")))
            .unwrap_or(ArtPreferences {
                automatic: false,
                interval_seconds: 30,
                max_age_days: 90,
            });
        let (access, archive) = Archive::open(directory, connection, demo, prefs.max_age_days);
        (Self { prefs, access }, archive)
    }

    pub fn snapshot(&self) -> Value {
        let mut value = json!(self.prefs);
        value["available"] = json!(self.access.available);
        value["generation"] = json!(self.access.generation);
        value
    }

    pub fn authorize(&mut self, status: &str) -> Option<Access> {
        let available = match status {
            "ready" => true,
            "unauthenticated" | "forbidden" => false,
            _ => return None,
        };
        if self.access.available == available {
            return None;
        }
        self.access.available = available;
        Some(self.access.clone())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Serialize, Deserialize)]
struct LastPlay {
    identity: String,
    played: u64,
}

// All archive operations run on blocking workers. Lock the archive before briefly checking
// the model, never the other way around: replacement must serialize with in-flight writes.
pub struct Archive {
    root: PathBuf,
    cache: Option<ArtCache>,
    last: Option<LastPlay>,
}

impl Archive {
    fn open(
        directory: &Path,
        connection: Option<&Connection>,
        demo: bool,
        days: u32,
    ) -> (Access, Self) {
        let parent = settings::art_cache_dir(directory);
        let scope = connection.map(Connection::cache_scope);
        if !demo && let Ok(entries) = fs::read_dir(&parent) {
            for entry in entries.flatten() {
                if entry.file_name().to_str() != scope.as_deref() {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        let mut access = Access {
            generation: Uuid::new_v4().simple().to_string(),
            available: false,
        };
        let mut archive = Self {
            root: parent,
            cache: None,
            last: None,
        };
        if let Some(scope) = scope {
            archive.root.push(scope);
            let path = archive.root.join("access.json");
            access = serde_json::from_value(settings::load(&path)).unwrap_or_else(|_| {
                // A missing/corrupt authorization record for an existing cache fails closed.
                access.available = !archive.root.exists();
                let _ = settings::save(&path, &access);
                access
            });
            archive.last =
                serde_json::from_value(settings::load(&archive.root.join("last-play.json"))).ok();
            archive.cache = ArtCache::open(archive.root.clone(), now(), days).ok();
        }
        (access, archive)
    }

    fn prune(&mut self, days: u32) {
        if let Some(cache) = &mut self.cache {
            cache.prune(now(), days, MAX_BYTES);
        }
    }

    fn pending(&mut self, play: Option<Play>, days: u32) -> Option<(Play, u64)> {
        let path = self.root.join("last-play.json");
        let Some(play) = play else {
            if self.last.take().is_some() {
                let _ = fs::remove_file(path);
            }
            return None;
        };
        if self
            .last
            .as_ref()
            .is_none_or(|last| last.identity != play.identity)
        {
            let last = LastPlay {
                identity: play.identity.clone(),
                played: now(),
            };
            let _ = settings::save(&path, &last);
            self.last = Some(last);
        }
        let played = self.last.as_ref()?.played;
        if expired(played, days)
            || self
                .cache
                .as_mut()?
                .touch(play.album(), play.revision(), played)
        {
            return None;
        }
        Some((play, played))
    }
}

fn expired(played: u64, days: u32) -> bool {
    now().saturating_sub(played) >= u64::from(days) * 86_400
}

pub async fn persist_access(app: App, access: Access) {
    let _ = spawn_blocking(move || {
        let archive = app.archive.lock().expect("archive lock");
        if app.model().art_mode.access.generation == access.generation {
            let path = archive.root.join("access.json");
            if settings::save(&path, &access).is_err() && !access.available {
                let _ = fs::remove_file(path);
            }
        }
    })
    .await;
}

pub async fn change(app: App, payload: Value) -> Result<(), ApiError> {
    let prefs = ArtPreferences::parse(payload).ok_or(
        "Choose automatic mode, a 5–3600 second interval and 1–365 days of cover history.",
    )?;
    spawn_blocking(move || {
        let mut archive = app.archive.lock().expect("archive lock");
        settings::save(&app.directory.join("art-mode.json"), prefs)?;
        archive.prune(prefs.max_age_days);
        app.model().art_mode.prefs = prefs;
        Ok(())
    })
    .await
    .expect("art preferences worker")
}

async fn with_archive<T: Send + 'static>(
    app: &App,
    generation: &str,
    work: impl FnOnce(&mut Archive, u32) -> T + Send + 'static,
) -> Option<T> {
    let worker = app.clone();
    let expected = generation.to_owned();
    let result = spawn_blocking(move || {
        let mut archive = worker.archive.lock().expect("archive lock");
        let days = {
            let model = worker.model();
            let access = &model.art_mode.access;
            if !access.available || access.generation != expected {
                return None;
            }
            model.art_mode.prefs.max_age_days
        };
        Some(work(&mut archive, days))
    })
    .await
    .ok()??;
    let model = app.model();
    let access = &model.art_mode.access;
    (access.available && access.generation == generation).then_some(result)
}

pub async fn covers(State(app): State<App>) -> Response {
    let generation = app.model().art_mode.access.generation.clone();
    match with_archive(&app, &generation, |archive, _| {
        archive
            .cache
            .as_ref()
            .map(ArtCache::ids)
            .unwrap_or_default()
    })
    .await
    {
        Some(ids) => Json(ids).into_response(),
        None => StatusCode::FORBIDDEN.into_response(),
    }
}

pub async fn cover(State(app): State<App>, RoutePath(id): RoutePath<String>) -> Response {
    let generation = app.model().art_mode.access.generation.clone();
    match with_archive(&app, &generation, move |archive, _| {
        archive.cache.as_ref()?.read(&id)
    })
    .await
    {
        Some(Some(bytes)) => ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        Some(None) => StatusCode::NOT_FOUND.into_response(),
        None => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn save_play(
    app: &App,
    generation: &str,
    connection: &Connection,
    play: Option<Play>,
) -> bool {
    let pending = with_archive(app, generation, move |archive, days| {
        archive.pending(play, days)
    })
    .await;
    let Some(pending) = pending else {
        return false;
    };
    let Some((play, played)) = pending else {
        return true;
    };
    let Some((bytes, _)) = connection.artwork(&app.client, &play.artwork).await else {
        return false;
    };
    with_archive(app, generation, move |archive, days| {
        expired(played, days)
            || archive.cache.as_mut().is_some_and(|cache| {
                cache
                    .store(play.album(), play.revision(), &bytes, played)
                    .is_ok()
            })
    })
    .await
    .unwrap_or(false)
}

pub async fn collect(app: App) {
    let mut updates = app.updated.subscribe();
    let hour = Duration::from_secs(3600);
    let mut prune = time::interval_at(time::Instant::now() + hour, hour);
    let mut saved = None;
    loop {
        updates.borrow_and_update();
        let selected = {
            let model = app.model();
            let access = &model.art_mode.access;
            model
                .jellyfin
                .art_selection()
                .filter(|_| access.available)
                .map(|(connection, play)| (connection, (access.generation.clone(), play)))
        };
        if let Some((connection, key)) = selected
            && saved.as_ref() != Some(&key)
        {
            saved = save_play(&app, &key.0, &connection, key.1.clone())
                .await
                .then_some(key);
        }
        tokio::select! {
            _ = updates.changed() => {},
            _ = prune.tick() => {
                let app = app.clone();
                let _ = spawn_blocking(move || {
                    let mut archive = app.archive.lock().expect("archive lock");
                    let days = app.model().art_mode.prefs.max_age_days;
                    archive.prune(days);
                }).await;
            }
        }
    }
}
