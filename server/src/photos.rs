use std::{
    collections::HashMap,
    ffi::OsString,
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    Json,
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::{ApiError, App, art_mode, jellyfin::Connection, playback, same_origin, settings};

const FILE: &str = "at-a-glance.json";
const MAX_PHOTOS: usize = 100_000;
const TOO_MANY: ApiError = ApiError(
    StatusCode::UNPROCESSABLE_ENTITY,
    "Choose a source with no more than 100,000 photos.",
);
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND, "Photo no longer available.");
const FOLDER: ApiError = ApiError(
    StatusCode::NOT_FOUND,
    "Create a readable Pictures/PeekBead folder without symlinks.",
);
const CORRUPT: ApiError = ApiError(
    StatusCode::UNPROCESSABLE_ENTITY,
    "Photo is unreadable, unsupported or too large.",
);
const OFFLINE: ApiError = ApiError(
    StatusCode::BAD_GATEWAY,
    "Could not retrieve photos from Jellyfin.",
);
const DENIED: ApiError = ApiError(
    StatusCode::FORBIDDEN,
    "This Jellyfin photo library is not available to this account.",
);
const STALE: ApiError = ApiError(
    StatusCode::CONFLICT,
    "Photo settings changed. Refresh and try again.",
);

type Result<T> = std::result::Result<T, ApiError>;

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    #[default]
    Local,
    Covers,
    Jellyfin,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Options {
    slideshow: bool,
    source: Source,
    second_hand: bool,
    library_id: String,
}

#[derive(Default, Deserialize, Serialize)]
struct Saved {
    options: Options,
    scope: Option<String>,
}

#[derive(Clone)]
enum Photo {
    Local(OsString),
    Jellyfin(String),
}

pub struct Photos {
    saved: Saved,
    folder: PathBuf,
    generation: String,
    entries: Arc<HashMap<String, Photo>>,
    // An empty listing is still authorized. Suppress repeated denial snapshots
    // until another successful listing or a settings change restores access.
    revoked: bool,
}

impl Photos {
    pub fn open(directory: &Path, connection: Option<&Connection>, demo: bool) -> Self {
        // Isolate embedded instances with private settings, just like the album cache.
        let home = if directory == settings::data_dir() {
            std::env::home_dir().unwrap_or_default()
        } else {
            directory.to_owned()
        };
        let mut saved: Saved =
            serde_json::from_value(settings::load(&directory.join(FILE))).unwrap_or_default();
        let scope = connection.map(Connection::cache_scope);
        if saved.scope != scope {
            saved.scope = scope;
            saved.options.library_id.clear();
            if !demo && directory.join(FILE).exists() {
                let _ = settings::save(&directory.join(FILE), &saved);
            }
        }
        Self {
            saved,
            folder: home.join("Pictures/PeekBead"),
            generation: Uuid::new_v4().simple().to_string(),
            entries: Arc::default(),
            revoked: false,
        }
    }

    pub fn snapshot(&self) -> Value {
        let mut value = json!(self.saved.options);
        value["folder"] = json!(self.folder.to_string_lossy());
        value["generation"] = json!(self.generation);
        value
    }

    fn rotate(&mut self) {
        self.generation = Uuid::new_v4().simple().to_string();
        self.entries = Arc::default();
        self.revoked = false;
    }

    pub fn replace_connection(&mut self, directory: &Path, connection: &Connection) {
        self.saved.scope = Some(connection.cache_scope());
        self.saved.options.library_id.clear();
        self.rotate();
        // Even if this write fails, open() rejects the previous identity's selection.
        let _ = settings::save(&directory.join(FILE), &self.saved);
    }

    pub fn revoke(&mut self) -> bool {
        if self.saved.options.source != Source::Jellyfin || self.revoked {
            return false;
        }
        self.rotate();
        self.revoked = true;
        true
    }

    fn check(&self, generation: &str) -> Result<()> {
        if self.generation == generation {
            Ok(())
        } else {
            Err(STALE)
        }
    }
}

pub async fn change(app: &App, payload: &Value) -> Result<()> {
    let mut fields = payload.as_object().expect("command object").clone();
    let generation = fields
        .remove("generation")
        .ok_or("Expected photo generation.")?;
    let generation = generation.as_str().ok_or("Expected photo generation.")?;
    let options: Options = serde_json::from_value(Value::Object(fields))
        .map_err(|_| "Choose valid At a Glance options.")?;
    let validate = {
        let model = app.model();
        model.photos.check(generation)?;
        !options.library_id.is_empty()
            && options.library_id != model.photos.saved.options.library_id
    };
    if validate {
        if playback::id(&json!(options.library_id)).as_ref() != Some(&options.library_id) {
            return Err("Choose a listed photo library.".into());
        }
        let views = visible_libraries(app, generation).await?;
        if !views.iter().any(|view| view.id == options.library_id) {
            return Err(DENIED);
        }
    }
    let mut model = app.model();
    let photos = &mut model.photos;
    photos.check(generation)?;
    let old = &photos.saved.options;
    let rotate = old.slideshow != options.slideshow
        || old.source != options.source
        || old.library_id != options.library_id;
    let saved = Saved {
        options,
        scope: photos.saved.scope.clone(),
    };
    settings::save(&app.directory.join(FILE), &saved)?;
    photos.saved = saved;
    if rotate {
        photos.rotate();
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct PhotoQuery {
    generation: String,
    validate: Option<u8>,
}

impl PhotoQuery {
    fn check(&self, app: &App, headers: &HeaderMap) -> Result<()> {
        if (headers.contains_key(header::ORIGIN) && !same_origin(headers))
            || headers
                .get("sec-fetch-site")
                .is_some_and(|site| site != "same-origin" && site != "none")
        {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "Open this page on the local display.",
            ));
        }
        app.model().photos.check(&self.generation)
    }
}

// Abort obsolete network work promptly; also check after the last await so a
// response and a concurrent settings notification cannot race publication.
async fn guarded<T>(
    app: &App,
    generation: &str,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut updates = app.updated.subscribe();
    tokio::pin!(work);
    let result = loop {
        app.model().photos.check(generation)?;
        tokio::select! {
            _ = updates.changed() => continue,
            result = &mut work => break result,
        }
    };
    let rejected = {
        let mut model = app.model();
        model.photos.check(generation)?;
        match &result {
            Err(ApiError(StatusCode::UNAUTHORIZED, _)) => {
                Some(model.art_mode.generation().to_owned())
            }
            Err(ApiError(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND, _)) => {
                // Invalidate both clients' frames and any concurrent image loads,
                // without denying album access for an item-specific error.
                if model.photos.revoke() {
                    app.publish();
                }
                None
            }
            _ => None,
        }
    };
    if let Some(generation) = rejected {
        art_mode::reject_credentials(app, &generation).await;
    }
    result
}

pub async fn libraries(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<PhotoQuery>,
) -> Result<Json<Vec<Library>>> {
    query.check(&app, &headers)?;
    visible_libraries(&app, &query.generation).await.map(Json)
}

async fn visible_libraries(app: &App, generation: &str) -> Result<Vec<Library>> {
    let remote = Remote::new(app, generation)?;
    let views = guarded(app, generation, remote.libraries()).await?;
    let mut model = app.model();
    let photos = &mut model.photos;
    photos.check(generation)?;
    let selected = &photos.saved.options.library_id;
    if !selected.is_empty() && !views.iter().any(|view| &view.id == selected) && photos.revoke() {
        app.publish();
    }
    Ok(views)
}

pub async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<PhotoQuery>,
) -> Result<Response> {
    query.check(&app, &headers)?;
    // Bound complete listings independently of image loads and access checks.
    let permit = app
        .photo_listing
        .clone()
        .acquire_owned()
        .await
        .expect("photo listing");
    let generation = query.generation;
    let (options, folder, previous) = {
        let model = app.model();
        let photos = &model.photos;
        photos.check(&generation)?;
        (
            photos.saved.options.clone(),
            photos.folder.clone(),
            photos.entries.clone(),
        )
    };
    let remote_items = match options.source {
        Source::Covers => return Err(MISSING),
        Source::Local => None,
        Source::Jellyfin => {
            let remote = Remote::new(&app, &generation)?;
            Some(guarded(&app, &generation, remote.list(&options.library_id)).await?)
        }
    };
    spawn_blocking(move || {
        let _permit = permit;
        let entries = if let Some(items) = remote_items {
            let mut entries = HashMap::with_capacity(items.len());
            for item in items {
                let id = format!(
                    "{:x}",
                    Sha256::new()
                        .chain_update(&generation)
                        .chain_update(&item)
                        .finalize()
                );
                if entries.insert(id, Photo::Jellyfin(item)).is_some() {
                    return Err(OFFLINE);
                }
            }
            entries
        } else {
            local::list(&folder, &generation)?
        };
        let removed = options.source == Source::Jellyfin
            && previous.keys().any(|id| !entries.contains_key(id));
        if removed {
            let mut model = app.model();
            model.photos.check(&generation)?;
            model.photos.revoke();
            app.publish();
            // Empty is still useful to settings. Never return surviving IDs
            // scoped to a generation we just invalidated.
            return if entries.is_empty() {
                Ok(Json(Vec::<String>::new()).into_response())
            } else {
                Err(STALE)
            };
        }
        let response = Json(entries.keys().collect::<Vec<_>>()).into_response();
        let mut model = app.model();
        model.photos.check(&generation)?;
        model.photos.entries = Arc::new(entries);
        model.photos.revoked = false;
        Ok(response)
    })
    .await
    .map_err(|_| OFFLINE)?
}

pub async fn photo(
    State(app): State<App>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
    Query(query): Query<PhotoQuery>,
) -> Result<Response> {
    query.check(&app, &headers)?;
    let generation = &query.generation;
    let (entry, folder, library) = {
        let model = app.model();
        let photos = &model.photos;
        photos.check(generation)?;
        (
            photos.entries.get(&id).cloned().ok_or(MISSING)?,
            photos.folder.clone(),
            photos.saved.options.library_id.clone(),
        )
    };
    let validate = query.validate == Some(1);
    let work = async {
        enum Input {
            File(OsString),
            Download(Vec<u8>),
        }
        // Validation must never queue behind a hung preload. Only transfers and
        // decodes share a permit, which stays on the worker after cancellation.
        let permit = if validate {
            None
        } else {
            Some(
                app.photo_decode
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("photo decoder"),
            )
        };
        let input = match entry {
            Photo::Local(name) => Input::File(name),
            Photo::Jellyfin(item) => {
                let remote = Remote::new(&app, generation)?;
                remote.check_item(&library, &item).await?;
                if validate {
                    return Ok(StatusCode::NO_CONTENT.into_response());
                }
                Input::Download(remote.image(&library, &item).await?)
            }
        };
        spawn_blocking(move || {
            let _permit = permit;
            let bytes = match input {
                Input::Download(bytes) => bytes,
                Input::File(name) => local::read(&folder, &name, validate)?,
            };
            if validate {
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            let jpeg = fit(&bytes).ok_or(CORRUPT)?;
            Ok(([(header::CONTENT_TYPE, "image/jpeg")], jpeg).into_response())
        })
        .await
        .map_err(|_| CORRUPT)?
    };
    let image = guarded(&app, generation, work).await?;
    if !app.model().photos.entries.contains_key(&id) {
        return Err(MISSING);
    }
    Ok(image)
}

fn fit(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format()?,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().ok()?;
    limits.reserve(decoder.total_bytes()).ok()?;
    let orientation = decoder.orientation().ok()?;
    let (width, height) = if orientation.to_exif() >= 5 {
        (324, 218)
    } else {
        (218, 324)
    };
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if image.color().has_alpha() {
        // Flatten against the dashboard before filtering: even fully transparent
        // pixels can contain private RGB data that JPEG would otherwise expose.
        let mut rgba = image.into_rgba8();
        for pixel in rgba.pixels_mut() {
            let alpha = u16::from(pixel[3]);
            for (channel, background) in pixel.0[..3].iter_mut().zip([9, 14, 21]) {
                *channel =
                    ((u16::from(*channel) * alpha + background * (255 - alpha) + 127) / 255) as u8;
            }
            pixel[3] = 255;
        }
        image = DynamicImage::ImageRgba8(rgba);
    }
    if image.width() > width || image.height() > height {
        image = image.thumbnail(width, height);
    }
    image.apply_orientation(orientation);
    let mut jpeg = vec![];
    JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&image.into_rgb8())
        .ok()?;
    Some(jpeg)
}

#[cfg(unix)]
mod local {
    use super::*;
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat};
    use std::{fs::File, io::Read, os::unix::ffi::OsStringExt};

    // Resolve both directory components and each filename relative to pinned
    // directory descriptors. No path supplied by a client reaches openat.
    fn directory(folder: &Path) -> Result<File> {
        if !folder.is_absolute() {
            return Err(FOLDER);
        }
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
        let pictures =
            open(folder.parent().ok_or(FOLDER)?, flags, Mode::empty()).map_err(|_| FOLDER)?;
        openat(pictures, "PeekBead", flags, Mode::empty())
            .map(File::from)
            .map_err(|_| FOLDER)
    }

    pub fn list(folder: &Path, generation: &str) -> Result<HashMap<String, Photo>> {
        let directory = directory(folder)?;
        let mut files = HashMap::new();
        for entry in Dir::read_from(&directory).map_err(|_| FOLDER)? {
            let entry = entry.map_err(|_| FOLDER)?;
            let name = entry.file_name();
            let filename = OsString::from_vec(name.to_bytes().to_vec());
            if !Path::new(&filename).extension().is_some_and(|ext| {
                ["jpg", "jpeg", "png", "webp"]
                    .iter()
                    .any(|suffix| ext.eq_ignore_ascii_case(suffix))
            }) {
                continue;
            }
            if let Ok(stat) = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)
                && FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
            {
                // A replacement or in-place repair must invalidate both held and broken IDs.
                let revision = Sha256::new()
                    .chain_update(generation)
                    .chain_update(stat.st_ino.to_le_bytes())
                    .chain_update(stat.st_size.to_le_bytes())
                    .chain_update(stat.st_mtime.to_le_bytes())
                    .chain_update(stat.st_mtime_nsec.to_le_bytes())
                    .chain_update(stat.st_ctime.to_le_bytes())
                    .chain_update(stat.st_ctime_nsec.to_le_bytes())
                    .chain_update(name.to_bytes())
                    .finalize();
                files.insert(format!("{revision:x}"), Photo::Local(filename));
                if files.len() > MAX_PHOTOS {
                    return Err(TOO_MANY);
                }
            }
        }
        Ok(files)
    }

    pub fn read(folder: &Path, name: &OsString, validate: bool) -> Result<Vec<u8>> {
        const MAX_BYTES: u64 = 16 * 1024 * 1024;
        let dir = directory(folder)?;
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = File::from(openat(dir, name, flags, Mode::empty()).map_err(|_| MISSING)?);
        let info = file.metadata().map_err(|_| MISSING)?;
        if !info.is_file() {
            return Err(MISSING);
        }
        if info.len() > MAX_BYTES {
            return Err(CORRUPT);
        }
        if validate {
            return Ok(Vec::new());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| CORRUPT)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(CORRUPT);
        }
        Ok(bytes)
    }
}

#[cfg(not(unix))]
mod local {
    use super::*;
    pub fn list(_: &Path, _: &str) -> Result<HashMap<String, Photo>> {
        Err(FOLDER)
    }
    pub fn read(_: &Path, _: &OsString, _: bool) -> Result<Vec<u8>> {
        Err(FOLDER)
    }
}

#[derive(Serialize)]
pub struct Library {
    id: String,
    name: String,
}

struct Remote<'a> {
    client: &'a reqwest::Client,
    connection: Arc<Connection>,
}

impl<'a> Remote<'a> {
    fn new(app: &'a App, generation: &str) -> Result<Self> {
        let model = app.model();
        model.photos.check(generation)?;
        let connection = model.jellyfin.connection.clone().ok_or(ApiError(
            StatusCode::UNAUTHORIZED,
            "Sign in to Jellyfin to view photos.",
        ))?;
        Ok(Self {
            client: &app.client,
            connection,
        })
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.connection
            .request(self.client, reqwest::Method::GET, path)
    }

    async fn bytes(request: reqwest::RequestBuilder, oversized: ApiError) -> Result<Vec<u8>> {
        const MAX_BYTES: usize = 2 * 1024 * 1024;
        let mut response = request.send().await.map_err(|_| OFFLINE)?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::UNAUTHORIZED => {
                return Err(ApiError(
                    StatusCode::UNAUTHORIZED,
                    "Jellyfin sign-in expired.",
                ));
            }
            StatusCode::FORBIDDEN => return Err(DENIED),
            StatusCode::NOT_FOUND => return Err(MISSING),
            _ => return Err(OFFLINE),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| OFFLINE)? {
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err(oversized);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn json(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let request = request.query(&[("userId", &self.connection.user_id)]);
        serde_json::from_slice(&Self::bytes(request, OFFLINE).await?).map_err(|_| OFFLINE)
    }

    async fn libraries(&self) -> Result<Vec<Library>> {
        let data = self.json(self.get("UserViews")).await?;
        let views = data["Items"].as_array().ok_or(OFFLINE)?;
        Ok(views
            .iter()
            .filter_map(|view| {
                let kind = settings::text(&view["CollectionType"]);
                if !kind.eq_ignore_ascii_case("photos") && !kind.eq_ignore_ascii_case("homevideos")
                {
                    return None;
                }
                Some(Library {
                    id: playback::id(&view["Id"])?,
                    name: view["Name"].as_str()?.to_owned(),
                })
            })
            .collect())
    }

    async fn authorize(&self, library: &str) -> Result<()> {
        if library.is_empty() {
            return Err(ApiError(
                StatusCode::NOT_FOUND,
                "Choose a Jellyfin photo library.",
            ));
        }
        if !self
            .libraries()
            .await?
            .iter()
            .any(|view| view.id == library)
        {
            return Err(DENIED);
        }
        Ok(())
    }

    fn items(&self, library: &str) -> reqwest::RequestBuilder {
        self.get("Items").query(&[
            ("parentId", library),
            ("recursive", "true"),
            ("includeItemTypes", "Photo"),
            ("enableImages", "false"),
            ("enableUserData", "false"),
        ])
    }

    async fn list(&self, library: &str) -> Result<Vec<String>> {
        self.authorize(library).await?;
        let mut photos = Vec::new();
        loop {
            let offset = photos.len();
            let page = self
                .json(self.items(library).query(&[
                    ("startIndex", offset.to_string().as_str()),
                    ("limit", "100"),
                    ("sortBy", "SortName"),
                    ("sortOrder", "Ascending"),
                    ("enableTotalRecordCount", "true"),
                ]))
                .await?;
            let items = page["Items"].as_array().ok_or(OFFLINE)?;
            let total = page["TotalRecordCount"].as_u64().ok_or(OFFLINE)?;
            if total > MAX_PHOTOS as u64 {
                return Err(TOO_MANY);
            }
            if page
                .get("StartIndex")
                .is_some_and(|n| n.as_u64() != Some(offset as u64))
                || items.len() > 100
                || (offset + items.len()) as u64 > total
                || (items.is_empty() && offset as u64 != total)
            {
                return Err(OFFLINE);
            }
            for item in items {
                if item["Type"] != "Photo" {
                    return Err(OFFLINE);
                }
                photos.push(playback::id(&item["Id"]).ok_or(OFFLINE)?);
            }
            if photos.len() as u64 == total {
                return Ok(photos);
            }
        }
    }

    // The image endpoint alone does not establish the user's access. Scope the
    // exact item lookup to the selected library on every load and validation.
    async fn check_item(&self, library: &str, item: &str) -> Result<()> {
        self.authorize(library).await?;
        let page = self
            .json(self.items(library).query(&[("ids", item), ("limit", "1")]))
            .await?;
        let items = page["Items"].as_array().ok_or(OFFLINE)?;
        if items.len() != 1
            || items[0]["Type"] != "Photo"
            || playback::id(&items[0]["Id"]).as_deref() != Some(item)
        {
            return Err(MISSING);
        }
        Ok(())
    }

    async fn image(&self, library: &str, item: &str) -> Result<Vec<u8>> {
        let request = self
            .get(&format!("Items/{item}/Images/Primary"))
            .header(header::ACCEPT, "image/*")
            .query(&[("maxWidth", "218"), ("maxHeight", "324")]);
        match Self::bytes(request, CORRUPT).await {
            Err(ApiError(StatusCode::NOT_FOUND, _)) => {
                // The item may still be authorized but lack a primary image.
                self.check_item(library, item).await?;
                Err(CORRUPT)
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fit;
    use image::{ImageEncoder, RgbImage, codecs::jpeg::JpegEncoder};

    #[test]
    fn photos_fit_orients_before_applying_the_portrait_bounds() {
        // Little-endian TIFF: one Orientation tag, 90 degrees clockwise.
        let exif = vec![
            73, 73, 42, 0, 8, 0, 0, 0, 1, 0, 18, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
        ];
        let mut jpeg = vec![];
        let mut encoder = JpegEncoder::new(&mut jpeg);
        encoder.set_exif_metadata(exif).unwrap();
        encoder.encode_image(&RgbImage::new(600, 300)).unwrap();
        let fitted = image::load_from_memory(&fit(&jpeg).unwrap()).unwrap();
        assert_eq!((fitted.width(), fitted.height()), (162, 324));
    }

    #[test]
    fn photos_fit_rejects_unsupported_and_over_dimension_inputs() {
        for (width, format) in [
            (1, image::ImageFormat::Gif),
            (8193, image::ImageFormat::Png),
        ] {
            let mut bytes = std::io::Cursor::new(Vec::new());
            RgbImage::new(width, 1)
                .write_to(&mut bytes, format)
                .unwrap();
            assert!(fit(bytes.get_ref()).is_none());
        }
    }

    #[test]
    fn photos_fit_composites_transparency_before_downsampling() {
        let image = image::RgbaImage::from_fn(436, 40, |x, _| {
            if x < 200 || x % 2 == 0 {
                image::Rgba([255, 0, 0, 0])
            } else {
                image::Rgba([9, 14, 21, 255])
            }
        });
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let fitted = image::load_from_memory(&fit(png.get_ref()).unwrap())
            .unwrap()
            .into_rgb8();
        for pixel in fitted.pixels() {
            assert!(
                pixel
                    .0
                    .into_iter()
                    .zip([9, 14, 21])
                    .all(|(got, expected)| got.abs_diff(expected) <= 3),
                "{pixel:?}"
            );
        }
    }

    #[tokio::test]
    async fn photos_queued_listing_cannot_publish_after_generation_changes() {
        use axum::{
            extract::{Query, State},
            http::{HeaderMap, StatusCode},
        };
        let temp = tempfile::tempdir().unwrap();
        let app = crate::Display::new(temp.path().to_owned(), false).unwrap();
        let generation = app.model().photos.generation.clone();
        let folder = app.model().photos.folder.clone();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("test.jpg"), b"test").unwrap();
        let busy = app.photo_listing.acquire().await.unwrap();
        let listing = super::list(
            State(app.clone()),
            HeaderMap::new(),
            Query(super::PhotoQuery {
                generation,
                validate: None,
            }),
        );
        tokio::pin!(listing);
        assert!(futures_util::poll!(&mut listing).is_pending());
        app.model().photos.rotate();
        drop(busy);
        assert!(matches!(
            listing.await,
            Err(crate::ApiError(StatusCode::CONFLICT, _))
        ));
        assert!(app.model().photos.entries.is_empty());
    }
}
