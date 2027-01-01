use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::{Path as RoutePath, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{task::spawn_blocking, time};
use uuid::Uuid;

use crate::{
    ApiError, ApiResult, App,
    art_cache::{ArtCache, LibraryCover, MAX_BYTES},
    jellyfin::{ArtworkError, Connection},
    playback::{Artwork, Play, cover_key},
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

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub struct Access {
    generation: String,
    available: bool,
}

struct Observation {
    generation: String,
    connection: Arc<Connection>,
    play: Option<Play>,
    observed: u64,
    sequence: u64,
}

pub struct ArtMode {
    prefs: ArtPreferences,
    access: Access,
    observations: u64,
    queue: VecDeque<Observation>,
    offers: VecDeque<(String, Artwork)>,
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
        (
            Self {
                prefs,
                access,
                observations: 0,
                queue: VecDeque::new(),
                offers: VecDeque::new(),
            },
            archive,
        )
    }

    // Capture under the model lock at each selection or poll. Snapshot wakeups can coalesce
    // while a download is pending; only discard the oldest observation on sustained overload.
    pub fn observe(&mut self, connection: Arc<Connection>, play: Option<Play>) {
        const MAX_PENDING: usize = 32;
        if !self.access.available || self.queue.back().is_some_and(|last| last.play == play) {
            return;
        }
        if self.queue.len() == MAX_PENDING {
            self.queue.pop_front();
        }
        self.observations += 1;
        self.queue.push_back(Observation {
            sequence: self.observations,
            generation: self.access.generation.clone(),
            connection,
            play,
            observed: now(),
        });
    }

    pub fn snapshot(&self) -> Value {
        let mut value = json!(self.prefs);
        value["available"] = json!(self.access.available);
        value["generation"] = json!(self.access.generation);
        value
    }

    pub fn generation(&self) -> &str {
        &self.access.generation
    }

    fn permits(&self, generation: &str) -> bool {
        self.access.available && self.generation() == generation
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
        if !available {
            return Some(self.deny());
        }
        self.queue.clear();
        self.access.available = true;
        Some(self.access.clone())
    }

    fn deny(&mut self) -> Access {
        self.queue.clear();
        self.offers.clear();
        self.access.generation = Uuid::new_v4().simple().to_string();
        self.access.available = false;
        self.access.clone()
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
    #[serde(default)]
    paused_since: Option<u64>,
}

struct PendingCover {
    artwork: Artwork,
    start: u64,
    played: u64,
    version: u64,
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

    fn pending(
        &mut self,
        play: Option<Play>,
        observed: u64,
        sequence: u64,
        days: u32,
    ) -> Option<PendingCover> {
        let path = self.root.join("last-play.json");
        let Some(play) = play else {
            // A transient offline report must not reset an old pause's expiry guard.
            if self
                .last
                .as_ref()
                .is_some_and(|last| last.paused_since.is_none())
            {
                self.last = None;
                let _ = fs::remove_file(path);
            }
            return None;
        };
        let (album, revision) = cover_key(&play.artwork);
        let cache = self.cache.as_mut()?;
        // A paused selection is album-scoped: a new session or track must not resurrect
        // an expired cover. A real play is still keyed by device, session and track.
        let identity = if play.paused { album } else { &play.identity };
        if self
            .last
            .as_ref()
            .is_none_or(|last| last.identity != identity)
        {
            let previous = self
                .last
                .as_ref()
                .filter(|last| last.identity == play.identity);
            let last = if play.paused {
                // A matching play can be newer than the cache if its download failed.
                let start = cache
                    .age_start(album)
                    .max(previous.map(|last| last.played))
                    .unwrap_or(observed);
                LastPlay {
                    identity: identity.to_owned(),
                    played: previous.map_or(0, |last| last.played),
                    paused_since: Some(start),
                }
            } else {
                LastPlay {
                    identity: identity.to_owned(),
                    played: observed,
                    paused_since: None,
                }
            };
            let _ = settings::save(&path, &last);
            self.last = Some(last);
        }
        let last = self.last.as_ref()?;
        let start = last.paused_since.unwrap_or_default().max(last.played);
        if expired(cache, album, start, days)
            || cache.touch(album, revision, last.played)
            || cache.pinned_after(album, sequence)
        {
            return None;
        }
        Some(PendingCover {
            artwork: play.artwork,
            start,
            played: last.played,
            version: cache.version(),
        })
    }
}

fn expired(cache: &ArtCache, album: &str, start: u64, days: u32) -> bool {
    // A complete listing can start a newer removal window even during the download.
    // Consult it without turning that date into a play or renewing the pause guard.
    let anchor = start.max(cache.age_start(album).unwrap_or_default());
    !cache.member(album) && now().saturating_sub(anchor) >= u64::from(days) * 86_400
}

pub async fn persist_access(app: App, access: Access) {
    let _ = spawn_blocking(move || {
        let archive = app.archive.lock().expect("archive lock");
        if app.model().art_mode.access == access {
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
    work: impl FnOnce(&mut Archive, u32, u64) -> T + Send + 'static,
) -> Option<T> {
    let worker = app.clone();
    let expected = generation.to_owned();
    let result = spawn_blocking(move || {
        let mut archive = worker.archive.lock().expect("archive lock");
        let (days, observations) = {
            let model = worker.model();
            if !model.art_mode.permits(&expected) {
                return None;
            }
            (
                model.art_mode.prefs.max_age_days,
                model.art_mode.observations,
            )
        };
        Some(work(&mut archive, days, observations))
    })
    .await
    .ok()??;
    app.model().art_mode.permits(generation).then_some(result)
}

#[derive(Deserialize)]
pub struct CoverQuery {
    generation: Option<String>,
}

impl CoverQuery {
    fn expected(self, app: &App) -> String {
        self.generation
            .unwrap_or_else(|| app.model().art_mode.generation().to_owned())
    }
}

pub async fn covers(State(app): State<App>, Query(query): Query<CoverQuery>) -> Response {
    let generation = query.expected(&app);
    match with_archive(&app, &generation, |archive, _, _| {
        archive.cache.as_ref().map(ArtCache::ids)
    })
    .await
    {
        Some(Some(ids)) => Json(ids).into_response(),
        Some(None) => cache_unavailable().into_response(),
        None => StatusCode::FORBIDDEN.into_response(),
    }
}

pub async fn cover(
    State(app): State<App>,
    RoutePath(id): RoutePath<String>,
    Query(query): Query<CoverQuery>,
) -> Response {
    serve_cover(app, id, query, ArtCache::read).await
}

pub async fn thumbnail(
    State(app): State<App>,
    RoutePath(id): RoutePath<String>,
    Query(query): Query<CoverQuery>,
) -> Response {
    serve_cover(app, id, query, ArtCache::thumbnail).await
}

async fn serve_cover(
    app: App,
    id: String,
    query: CoverQuery,
    read: fn(&ArtCache, &str) -> Option<Vec<u8>>,
) -> Response {
    let generation = query.expected(&app);
    match with_archive(&app, &generation, move |archive, _, _| {
        read(archive.cache.as_ref()?, &id)
    })
    .await
    {
        Some(Some(bytes)) => ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        Some(None) => StatusCode::NOT_FOUND.into_response(),
        None => StatusCode::FORBIDDEN.into_response(),
    }
}

fn cache_unavailable() -> ApiError {
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not open the cover cache. Check display storage and permissions, then restart PeekBead.",
    )
}

fn denied() -> ApiError {
    ApiError(
        StatusCode::FORBIDDEN,
        "Art Mode is not available for this connection.",
    )
}

pub async fn reject_credentials(app: &App, generation: &str) {
    let access = {
        let mut model = app.model();
        if model.art_mode.generation() != generation {
            return;
        }
        // Unlike serial session polls, a concurrent 401 can invalidate an
        // in-flight reauthorization even when access is already denied.
        model.art_mode.deny()
    };
    persist_access(app.clone(), access).await;
    app.publish();
}

pub async fn check_response<T>(
    app: &App,
    generation: &str,
    result: Result<T, ArtworkError>,
) -> Result<T, ApiError> {
    match result {
        Ok(value) => Ok(value),
        Err(ArtworkError::Unavailable) => Err(ApiError::upstream(
            "Could not retrieve artwork information from Jellyfin.",
        )),
        Err(ArtworkError::Unauthenticated) => {
            reject_credentials(app, generation).await;
            Err(denied())
        }
    }
}

fn picker_connection(model: &crate::Model, generation: &str) -> Result<Arc<Connection>, ApiError> {
    model
        .jellyfin
        .connection
        .clone()
        .filter(|_| model.art_mode.permits(generation))
        .ok_or_else(denied)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search<'a> {
    query: &'a str,
    generation: &'a str,
}

pub async fn search(app: &App, payload: &Value) -> ApiResult {
    // Keep several pages of offers so a second display can search independently.
    const MAX_OFFERS: usize = 160;
    let Search { query, generation } =
        Search::deserialize(payload).map_err(|_| "Expected a query and generation.")?;
    let query = query.trim();
    if !(1..=120).contains(&query.chars().count()) {
        return Err("Enter a search of 1–120 characters.".into());
    }
    let connection = picker_connection(&app.model(), generation)?;
    let result = connection.albums(&app.client, query).await;
    let results = check_response(app, generation, result).await?;
    let mut model = app.model();
    if !model.art_mode.permits(generation) {
        return Err(denied());
    }
    let offers = &mut model.art_mode.offers;
    let mut albums = Vec::new();
    for album in results {
        let id = Uuid::new_v4().simple().to_string();
        albums.push(json!({"id":id,"title":album.title,"artist":album.artist}));
        if offers.len() == MAX_OFFERS {
            offers.pop_front();
        }
        offers.push_back((id, album.artwork));
    }
    Ok(json!({"albums":albums}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin<'a> {
    id: &'a str,
    generation: &'a str,
}

// Do the expensive decode before taking the archive lock and rechecking generation.
async fn prepare_cover(artwork: &Artwork, bytes: Vec<u8>) -> Option<LibraryCover> {
    let artwork = artwork.clone();
    spawn_blocking(move || {
        let (album, revision) = cover_key(&artwork);
        LibraryCover::prepare(album, revision, &bytes).ok()
    })
    .await
    .ok()?
}

pub async fn pin(app: &App, payload: &Value) -> ApiResult {
    let Pin { id, generation } =
        Pin::deserialize(payload).map_err(|_| "Expected an album ID and generation.")?;
    let (connection, artwork) = {
        let model = app.model();
        let connection = picker_connection(&model, generation)?;
        let artwork = if id == "current" {
            model.jellyfin.current_art().ok_or(ApiError(
                StatusCode::CONFLICT,
                "No current album is available.",
            ))?
        } else {
            model
                .art_mode
                .offers
                .iter()
                .find_map(|(key, artwork)| (key == id).then_some(artwork))
                .ok_or("Search again and choose a listed album.")?
        };
        (connection, artwork.clone())
    };
    let selected = now();
    let lookup = artwork.clone();
    let (cached, version) = with_archive(app, generation, move |archive, _, observations| {
        let (album, revision) = cover_key(&lookup);
        let cache = archive.cache.as_mut()?;
        Some((
            cache.pin_cached(album, revision, observations),
            cache.version(),
        ))
    })
    .await
    .ok_or_else(denied)?
    .ok_or_else(cache_unavailable)?;
    if let Some(id) = cached {
        return Ok(json!({"id":id}));
    }
    let result = connection.artwork(&app.client, &artwork).await;
    let (bytes, _) = check_response(app, generation, result).await?;
    let image = prepare_cover(&artwork, bytes).await;
    let id = with_archive(app, generation, move |archive, _, observations| {
        let (album, revision) = cover_key(&artwork);
        let failed = || ApiError::upstream("Could not save the album cover.");
        let cache = archive.cache.as_mut().ok_or_else(failed)?;
        // Reuse a concurrent import, but never overwrite a different intervening revision.
        if let Some(id) = cache.pin_cached(album, revision, observations) {
            return Ok(id);
        }
        if cache.superseded(album, version) {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "The album cover changed. Try again.",
            ));
        }
        cache
            .store_selected(image.ok_or_else(failed)?, selected)
            .map_err(|_| failed())?;
        cache
            .pin_cached(album, revision, observations)
            .ok_or_else(failed)
    })
    .await
    .ok_or_else(denied)??;
    Ok(json!({"id":id}))
}

async fn save_play(app: &App, observation: Observation) -> bool {
    let Observation {
        generation,
        connection,
        play,
        observed,
        sequence,
    } = observation;
    let pending = with_archive(app, &generation, move |archive, days, _| {
        archive.pending(play, observed, sequence, days)
    })
    .await;
    let Some(pending) = pending else {
        return false;
    };
    let Some(pending) = pending else {
        return true;
    };
    let result = connection.artwork(&app.client, &pending.artwork).await;
    let Ok((bytes, _)) = check_response(app, &generation, result).await else {
        return false;
    };
    let image = prepare_cover(&pending.artwork, bytes).await;
    with_archive(app, &generation, move |archive, days, _| {
        let (album, revision) = cover_key(&pending.artwork);
        archive.cache.as_mut().is_some_and(|cache| {
            // A superseded observation is handled, not a failed fetch to retry.
            expired(cache, album, pending.start, days)
                || cache.touch(album, revision, pending.played)
                || cache.superseded(album, pending.version)
                || image.is_some_and(|image| {
                    if pending.played == 0 {
                        cache.store_selected(image, pending.start).is_ok()
                    } else {
                        cache.store_played(image, pending.played).is_ok()
                    }
                })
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
        let next = app.model().art_mode.queue.pop_front();
        if let Some(observation) = next {
            let key = (observation.generation.clone(), observation.play.clone());
            if saved.as_ref() != Some(&key) {
                saved = save_play(&app, observation).await.then_some(key);
            }
            // Drain any backlog without starving hourly pruning.
            updates.mark_changed();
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
