use std::{
    collections::HashSet,
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::{spawn_blocking, yield_now};
use uuid::Uuid;

use crate::{
    ApiResult, App,
    art_cache::{ArtCache, IMPORT_BATCH_SIZE, LibraryCover, MAX_BYTES},
    art_mode::{self, Archive, ArtMode, denied, now},
    jellyfin::{ArtworkError, Connection},
    playback::cover_key,
    settings,
};

const SETTINGS: &str = "art-library.json";
const DAY: u64 = 86_400;
const RETRY: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum State {
    #[default]
    Idle,
    Syncing,
    Full,
    Error,
    Partial,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
struct Progress {
    state: State,
    processed: usize,
    total: usize,
    failed: usize,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    automatic: bool,
    collect_playing: bool,
    #[serde(default)]
    switch_revision: i32,
    last_sync: Option<u64>,
    #[serde(flatten)]
    progress: Progress,
}

pub struct Library {
    settings: Settings,
    stats: (usize, u64),
    scan: Option<Uuid>,
    retry: Option<Instant>,
}

impl Library {
    pub fn open(archive: &Archive, configured: bool) -> Self {
        let mut settings = configured
            .then(|| settings::load(&archive.root.join(SETTINGS)))
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or(Settings {
                automatic: true,
                collect_playing: true,
                switch_revision: 0,
                last_sync: None,
                progress: Progress::default(),
            });
        if settings.progress.state == State::Syncing {
            settings.progress = Progress::default();
        }
        Self {
            settings,
            stats: archive
                .cache
                .as_ref()
                .map(ArtCache::stats)
                .unwrap_or_default(),
            scan: None,
            retry: None,
        }
    }

    pub fn collect_playing(&self) -> bool {
        self.settings.collect_playing
    }

    // Snapshots read only the model, never the archive mutex or the filesystem.
    pub fn set_stats(&mut self, stats: (usize, u64)) -> bool {
        std::mem::replace(&mut self.stats, stats) != stats
    }

    pub fn snapshot(&self, available: bool) -> Value {
        let mut value = json!(self.settings);
        let (count, bytes) = if available { self.stats } else { (0, 0) };
        value["count"] = json!(count);
        value["bytes"] = json!(bytes);
        value["limitBytes"] = json!(MAX_BYTES);
        if !available {
            value["lastSync"] = Value::Null;
            value["processed"] = json!(0);
            value["total"] = json!(0);
            value["failed"] = json!(0);
        }
        value
    }

    pub fn deny(&mut self) {
        self.scan = None;
        self.settings.progress = Progress {
            state: State::Error,
            ..Progress::default()
        };
        self.retry = Some(Instant::now() + RETRY);
    }

    fn request(&mut self) -> Uuid {
        *self.scan.get_or_insert_with(|| {
            self.settings.progress = Progress {
                state: State::Syncing,
                ..Progress::default()
            };
            Uuid::new_v4()
        })
    }

    fn due(&self, timestamp: u64) -> bool {
        self.settings.automatic
            && self.retry.map_or_else(
                || {
                    self.settings
                        .last_sync
                        .is_none_or(|last| timestamp.saturating_sub(last) >= DAY)
                },
                |retry| Instant::now() >= retry,
            )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Switch {
    Automatic,
    CollectPlaying,
}

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Command {
    Sync {
        generation: String,
    },
    Clear {
        generation: String,
    },
    SetSwitch {
        generation: String,
        name: Switch,
        enabled: bool,
    },
    Configure {
        generation: String,
        automatic: bool,
        collect_playing: bool,
    },
}

pub async fn change(app: App, payload: Value) -> ApiResult {
    let command: Command = serde_json::from_value(payload)
        .map_err(|_| "Expected a valid library action, generation and switch settings.")?;
    spawn_blocking(move || {
        let mut archive = app.archive.lock().expect("archive lock");
        let generation = match &command {
            Command::Sync { generation }
            | Command::Clear { generation }
            | Command::SetSwitch { generation, .. }
            | Command::Configure { generation, .. } => generation,
        };
        let clear = matches!(command, Command::Clear { .. });
        let single = matches!(command, Command::SetSwitch { .. });
        let (mut next, cancel) = {
            let mut model = app.model();
            if !model.art_mode.permits(generation) {
                return Err(denied());
            }
            let library = &mut model.art_mode.library;
            // Merge each touch with the current pair under the same archive lock as the save.
            let mut next = library.settings;
            match command {
                Command::Sync { .. } => {
                    library.request();
                    return Ok(json!({"ok": true}));
                }
                Command::SetSwitch { name, enabled, .. } => match name {
                    Switch::Automatic => next.automatic = enabled,
                    Switch::CollectPlaying => next.collect_playing = enabled,
                },
                Command::Configure {
                    automatic,
                    collect_playing,
                    ..
                } => {
                    next.automatic = automatic;
                    next.collect_playing = collect_playing;
                }
                Command::Clear { .. } => {
                    next.automatic = false;
                    next.collect_playing = false;
                    next.last_sync = None;
                }
            }
            (
                next,
                clear || (library.settings.automatic && !next.automatic),
            )
        };
        next.switch_revision = next.switch_revision.saturating_add(1);
        if clear || (cancel && next.progress.state == State::Syncing) {
            next.progress = Progress::default();
        }
        settings::save(&archive.root.join(SETTINGS), next)?;
        {
            let mut model = app.model();
            let mode = &mut model.art_mode;
            let changed = mode.library.collect_playing() != next.collect_playing;
            if changed || clear {
                mode.reset_collection();
            }
            if cancel {
                mode.library.scan = None;
                mode.library.retry = None;
            } else {
                // Progress can advance while the preferences file is syncing.
                next.progress = mode.library.settings.progress;
            }
            mode.library.settings = next;
            if changed && next.collect_playing {
                model.observe_art();
            }
        }
        if clear {
            let result = archive.clear(&app);
            archive.publish_stats(&app);
            app.publish();
            result?;
        }
        if single {
            return Ok(json!({
                "ok": true,
                "automatic": next.automatic,
                "collectPlaying": next.collect_playing,
                "switchRevision": next.switch_revision,
            }));
        }
        Ok(json!({"ok":true}))
    })
    .await
    .expect("library preferences worker")
}

struct Scan {
    app: App,
    connection: Arc<Connection>,
    generation: String,
    id: Uuid,
}

impl Scan {
    fn start(app: &App) -> Option<Self> {
        let mut model = app.model();
        let connection = model.jellyfin.connection.clone()?;
        let mode = &mut model.art_mode;
        let generation = mode.generation().to_owned();
        if !mode.permits(&generation) || (mode.library.scan.is_none() && !mode.library.due(now())) {
            return None;
        }
        Some(Self {
            app: app.clone(),
            connection,
            generation,
            id: mode.library.request(),
        })
    }

    fn current(&self, mode: &ArtMode) -> bool {
        mode.permits(&self.generation) && mode.library.scan == Some(self.id)
    }

    async fn cache<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut ArtCache) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let id = self.id;
        art_mode::guarded_archive(
            &self.app,
            &self.generation,
            move |mode| mode.library.scan == Some(id),
            move |archive, _, _| work(archive.cache.as_mut().ok_or(io::ErrorKind::NotFound)?),
        )
        .await
        .ok_or(io::ErrorKind::Interrupted)?
    }

    // Wait between requests, never gate a foreground request on a background one.
    async fn yield_foreground(&self) {
        yield_now().await;
        let _ = self
            .app
            .foreground
            .subscribe()
            .wait_for(|count| *count == 0)
            .await;
    }

    fn report(&self, progress: Progress) {
        let mut model = self.app.model();
        if self.current(&model.art_mode) {
            model.art_mode.library.settings.progress = progress;
            self.app.publish();
        }
    }

    async fn import(
        &self,
        batch: Vec<LibraryCover>,
        since: u64,
        progress: &mut Progress,
    ) -> io::Result<bool> {
        self.yield_foreground().await;
        let count = batch.len();
        let skipped = match self
            .cache(move |cache| cache.import_batch(batch, since, now()))
            .await
        {
            Ok(result) => result.skipped,
            Err(error) if error.kind() == io::ErrorKind::StorageFull => count,
            Err(error) => return Err(error),
        };
        progress.failed += skipped;
        Ok(skipped > 0)
    }

    async fn list(&self, progress: &mut Progress) -> io::Result<State> {
        let mut members = HashSet::new();
        let mut full = false;
        loop {
            self.yield_foreground().await;
            let since = self.cache(|cache| Ok(cache.version())).await?;
            let page = self
                .connection
                .album_page(&self.app.client, progress.processed)
                .await;
            let page = art_mode::check_response(&self.app, &self.generation, page)
                .await
                .map_err(|_| io::ErrorKind::InvalidData)?;
            if progress.processed > 0 && page.total != progress.total {
                return Err(io::ErrorKind::InvalidData.into());
            }
            progress.total = page.total;
            let raw = page.albums.len();
            let previous = members.len();
            let mut pending = Vec::new();
            for artwork in page.albums {
                let (album, revision) = cover_key(&artwork);
                if !members.insert(album.to_owned()) {
                    continue;
                }
                if revision.is_empty() {
                    progress.failed += 1;
                } else {
                    pending.push(artwork);
                }
            }
            if raw > 0 && members.len() == previous {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let missing = self
                .cache(move |cache| {
                    pending.retain(|artwork| {
                        let (album, revision) = cover_key(artwork);
                        !cache.superseded(album, since) && !cache.has_revision(album, revision)
                    });
                    Ok(pending)
                })
                .await?;
            let end = progress.processed + raw;
            progress.processed = end - missing.len();
            self.report(*progress);
            let mut batch = Vec::new();
            let mut reported = Instant::now();
            for artwork in missing {
                // We still list subsequent pages and exclude their cache hits when full.
                if full {
                    progress.failed += end - progress.processed;
                    break;
                }
                self.yield_foreground().await;
                // A foreground selection can finish after the page-wide cache lookup.
                let album = cover_key(&artwork).0.to_owned();
                if self
                    .cache(move |cache| Ok(cache.superseded(&album, since)))
                    .await?
                {
                    progress.processed += 1;
                    continue;
                }
                let result = self.connection.artwork(&self.app.client, &artwork).await;
                let image = match result {
                    Ok((bytes, _)) => art_mode::prepare_cover(&artwork, bytes).await,
                    Err(ArtworkError::Unavailable) => None,
                    Err(ArtworkError::Unauthenticated) => {
                        art_mode::reject_credentials(&self.app, &self.generation).await;
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                };
                if let Some(image) = image {
                    batch.push(image);
                } else {
                    progress.failed += 1;
                }
                progress.processed += 1;
                if batch.len() == IMPORT_BATCH_SIZE {
                    full = self
                        .import(std::mem::take(&mut batch), since, progress)
                        .await?;
                    self.report(*progress);
                    reported = Instant::now();
                } else if reported.elapsed() >= Duration::from_secs(1) {
                    self.report(*progress);
                    reported = Instant::now();
                }
            }
            if !batch.is_empty() {
                full = self.import(batch, since, progress).await?;
            }
            progress.processed = end;
            if end == progress.total {
                break;
            }
        }
        // Raw offsets can reach the reported total despite overlap. Keep imports,
        // but only a complete set of distinct IDs proves that an album is absent.
        if members.len() != progress.total {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.cache(move |cache| cache.reconcile(&members, now()))
            .await?;
        Ok(if full {
            State::Full
        } else if progress.failed > 0 {
            State::Partial
        } else {
            State::Idle
        })
    }

    async fn execute(&self) {
        let mut progress = Progress {
            state: State::Syncing,
            ..Progress::default()
        };
        let outcome = self.list(&mut progress).await;
        progress.state = match outcome {
            Ok(state) => state,
            Err(ref error) if error.kind() == io::ErrorKind::StorageFull => State::Full,
            Err(_) => {
                progress.failed += 1;
                if progress.processed == 0 {
                    State::Error
                } else {
                    State::Partial
                }
            }
        };
        let app = self.app.clone();
        let id = self.id;
        let _ = art_mode::guarded_archive(
            &self.app,
            &self.generation,
            move |mode| mode.library.scan == Some(id),
            move |archive, _, _| {
                let mut settings = app.model().art_mode.library.settings;
                settings.progress = progress;
                let mut retry = outcome.is_err();
                if !retry {
                    let last_sync = settings.last_sync;
                    settings.last_sync = Some(now());
                    if settings::save(&archive.root.join(SETTINGS), settings).is_err() {
                        settings.last_sync = last_sync;
                        settings.progress.state = State::Error;
                        retry = true;
                    }
                }
                let mut model = app.model();
                let library = &mut model.art_mode.library;
                if library.scan == Some(id) {
                    library.settings = settings;
                    library.retry = retry.then(|| Instant::now() + RETRY);
                    library.scan = None;
                    app.publish();
                }
            },
        )
        .await;
    }
}

pub async fn run(app: App) {
    let mut updates = app.updated.subscribe();
    loop {
        updates.borrow_and_update();
        if let Some(scan) = Scan::start(&app) {
            app.publish();
            tokio::select! {
                biased;
                _ = art_mode::cancelled(&app, &scan.generation, |mode| mode.library.scan == Some(scan.id)) => {},
                _ = scan.execute() => {},
            }
            continue;
        }
        tokio::select! {
            _ = updates.changed() => {},
            _ = tokio::time::sleep(Duration::from_secs(60)) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn art_library_full_counts_partial_batch_remainder_and_later_missing_but_not_hits() {
        use axum::{Json, Router, extract::Query, routing::get};
        let temp = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        settings::save(
            &temp.path().join("connection.json"),
            json!({
                "url":format!("http://{}", listener.local_addr().unwrap()),
                "device_id":"test", "token":"token", "user_id":"listener"
            }),
        )
        .unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(8, 8)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        let app = crate::Display::new(temp.path().to_owned(), false).unwrap();
        let total = IMPORT_BATCH_SIZE + 4;
        {
            let mut archive = app.archive.lock().unwrap();
            let cache = archive.cache.as_mut().unwrap();
            let hit = LibraryCover::prepare(&format!("{total:032x}"), "tiny", &png).unwrap();
            cache.store_selected(hit, now()).unwrap();
            cache.prune(now(), 90, cache.stats().1 * 2);
        }
        let routes = Router::new()
            .route("/Items", get(move |Query(q): Query<Value>| async move {
                let cut = IMPORT_BATCH_SIZE + 2;
                let range = if q["startIndex"] == "0" { 1..=cut } else { cut + 1..=total };
                let items: Vec<_> = range.map(|id| json!({"Id":format!("{id:032x}"),"Type":"MusicAlbum", "ImageTags":{"Primary":"tiny"}})).collect();
                Json(json!({"Items":items, "TotalRecordCount":total}))
            }))
            .route("/Items/{id}/Images/Primary", get(move || async move { ([("content-type", "image/png")],png) }));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Scan::start(&app).unwrap().execute().await;
        let snapshot = app.model().art_mode.library_snapshot();
        assert_eq!(snapshot["state"], "full");
        assert_eq!(snapshot["count"], 2);
        assert_eq!(snapshot["processed"], total);
        assert_eq!(snapshot["failed"], total - 2);
        server.abort();
    }

    #[test]
    fn art_library_schedule_and_snapshots_do_not_need_the_archive_lock() {
        let temp = tempfile::tempdir().unwrap();
        let app = crate::Display::new(temp.path().to_owned(), false).unwrap();
        let _archive = app.archive.lock().unwrap();
        let mut model = app.model();
        let library = &mut model.art_mode.library;
        assert!(library.due(1));
        library.settings.last_sync = Some(1);
        assert!(!library.due(86_400));
        assert!(library.due(86_401));
        library.deny();
        assert!(!library.due(86_401));
        library.retry = Some(Instant::now());
        assert!(library.due(86_401));
        library.settings.automatic = false;
        assert!(!library.due(86_401));
        let _ = model.message();
    }
}
