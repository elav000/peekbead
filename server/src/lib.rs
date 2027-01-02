mod art_cache;
mod art_library;
mod art_mode;
mod brightness;
mod glance;
mod jellyfin;
mod jellyfin_screen;
mod photos;
mod playback;
mod services;
mod settings;

use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        Path as RoutePath, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Notify, watch},
};

const THEMES: &[(&str, &str)] = &[
    ("original", "Jellyfin"),
    ("catppuccin", "Catppuccin"),
    ("latte", "Catppuccin Latte"),
    ("nord", "Nord"),
    ("ristretto", "Ristretto"),
    ("rose-pine", "Rosé Pine"),
    ("rose-dawn", "Rosé Pine Dawn"),
    ("rose-moon", "Rosé Pine Moon"),
    ("tokyo", "Tokyo Night"),
];
const LAYOUTS: &[&str] = &["side-by-side", "large-cover"];
const APPEARANCE: &[&str] = &["theme", "cover-style", "title-scroll", "playback-layout"];

struct ApiError(StatusCode, &'static str);
type ApiResult = Result<Value, ApiError>;

impl ApiError {
    fn upstream(message: &'static str) -> Self {
        Self(StatusCode::BAD_GATEWAY, message)
    }
}

impl From<&'static str> for ApiError {
    fn from(message: &'static str) -> Self {
        Self(StatusCode::BAD_REQUEST, message)
    }
}

impl From<std::io::Error> for ApiError {
    fn from(_: std::io::Error) -> Self {
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save the display settings.",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

fn cover_style(payload: &Value) -> ApiResult {
    let fit = settings::text(&payload["fit"]);
    let radius = payload["radius"].as_u64();
    let edge = payload["edge"].as_u64();
    if !matches!(fit, "cover" | "contain")
        || !radius.is_some_and(|n| n <= 40)
        || !edge.is_some_and(|n| n <= 32)
    {
        return Err(
            "Choose a cover fit, a corner radius of 0–40, and edge softness of 0–32.".into(),
        );
    }
    Ok(json!({"fit": fit, "radius": radius, "edge": edge}))
}

fn title_scroll(payload: &Value) -> ApiResult {
    let repeat = settings::text(&payload["repeat"]);
    let speed = payload["speed"].as_u64();
    if !matches!(repeat, "once" | "twice" | "continuous")
        || !speed.is_some_and(|n| (20..=100).contains(&n))
    {
        return Err(
            "Choose a title scroll mode and a speed from 20 to 100 pixels per second.".into(),
        );
    }
    Ok(json!({"repeat": repeat, "speed": speed, "reduceMotion": payload["reduceMotion"] == true}))
}

fn theme(payload: &Value) -> ApiResult {
    if THEMES.iter().any(|(id, _)| payload["theme"] == *id) {
        Ok(payload["theme"].clone())
    } else {
        Err("Choose a listed theme.".into())
    }
}

fn layout(payload: &Value) -> ApiResult {
    if LAYOUTS.iter().any(|id| payload["layout"] == *id) {
        Ok(payload["layout"].clone())
    } else {
        Err("Choose a listed playback layout.".into())
    }
}

fn appearance(path: &Path) -> Value {
    let saved = settings::load(path);
    json!({
        "theme": theme(&saved).unwrap_or_else(|_| json!("original")),
        "cover": cover_style(&saved["cover"]).unwrap_or_else(|_| json!({"fit": "cover", "radius": 10, "edge": 0})),
        "titleScroll": title_scroll(&saved["titleScroll"]).unwrap_or_else(|_| json!({"repeat": "once", "speed": 42, "reduceMotion": false})),
        "layout": layout(&saved).unwrap_or_else(|_| json!("side-by-side")),
    })
}

struct Model {
    demo: bool,
    appearance: Value,
    brightness: Option<brightness::Brightness>,
    art_mode: art_mode::ArtMode,
    photos: photos::Photos,
    jellyfin: jellyfin_screen::Jellyfin,
    glance: glance::Glance,
    services: services::Services,
}

impl Model {
    fn new(directory: &Path, demo: bool) -> (Self, art_mode::Archive) {
        let jellyfin = jellyfin_screen::Jellyfin::new(directory, demo);
        let (art_mode, archive) =
            art_mode::ArtMode::open(directory, jellyfin.connection.as_deref(), demo);
        (
            Self {
                demo,
                appearance: appearance(&directory.join("appearance.json")),
                brightness: None,
                photos: photos::Photos::open(directory, jellyfin.connection.as_deref(), demo),
                jellyfin,
                art_mode,
                glance: glance::Glance::new(&directory.join("clock-weather.json")),
                services: services::Services::new(&directory.join("services.json"), demo),
            },
            archive,
        )
    }

    fn observe_art(&mut self) {
        if let Some((connection, play)) = self.jellyfin.art_selection() {
            self.art_mode.observe(connection, play);
        }
    }

    fn message(&self) -> Message {
        let mut value = self.jellyfin.snapshot();
        value["demo"] = json!(self.demo);
        value["theme"] = self.appearance["theme"].clone();
        value["themes"] = json!(THEMES);
        value["coverStyle"] = self.appearance["cover"].clone();
        value["titleScroll"] = self.appearance["titleScroll"].clone();
        value["playbackLayout"] = self.appearance["layout"].clone();
        value["artMode"] = self.art_mode.snapshot();
        value["atAGlance"] = self.photos.snapshot();
        value["artLibrary"] = self.art_mode.library_snapshot();
        value["brightness"] = self
            .brightness
            .as_ref()
            .map_or(Value::Null, brightness::Brightness::snapshot);
        value["glance"] = self.glance.snapshot();
        value["services"] = self.services.snapshot();
        Message::text(value.to_string())
    }

    fn change_appearance(
        &mut self,
        directory: &Path,
        command: &str,
        payload: &Value,
    ) -> Result<(), ApiError> {
        let (field, value) = match command {
            "theme" => ("theme", theme(payload)?),
            "cover-style" => ("cover", cover_style(payload)?),
            "title-scroll" => {
                let mut style = title_scroll(payload)?;
                if payload.get("reduceMotion").is_none() {
                    style["reduceMotion"] = self.appearance["titleScroll"]["reduceMotion"].clone();
                }
                ("titleScroll", style)
            }
            "playback-layout" => ("layout", layout(payload)?),
            _ => return Err("Unknown appearance setting.".into()),
        };
        let mut next = self.appearance.clone();
        next[field] = value;
        settings::save(&directory.join("appearance.json"), &next)?;
        self.appearance = next;
        Ok(())
    }
}

type App = Arc<Display>;

struct Display {
    model: Mutex<Model>,
    archive: Mutex<art_mode::Archive>,
    foreground: watch::Sender<usize>,
    photo_decode: Arc<tokio::sync::Semaphore>,
    photo_listing: Arc<tokio::sync::Semaphore>,
    directory: PathBuf,
    client: reqwest::Client,
    updated: watch::Sender<u64>,
    jellyfin_changed: watch::Sender<u64>,
    playback_refresh: Notify,
    brightness_changed: Notify,
    services_changed: Notify,
    weather_changed: Notify,
}

impl Display {
    fn new(directory: PathBuf, demo: bool) -> Result<App, reqwest::Error> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?;
        let (model, archive) = Model::new(&directory, demo);
        Ok(Arc::new(Self {
            model: Mutex::new(model),
            archive: Mutex::new(archive),
            foreground: watch::channel(0).0,
            photo_decode: Arc::new(tokio::sync::Semaphore::new(1)),
            photo_listing: Arc::new(tokio::sync::Semaphore::new(1)),
            directory,
            client,
            updated: watch::channel(0).0,
            jellyfin_changed: watch::channel(0).0,
            playback_refresh: Notify::new(),
            brightness_changed: Notify::new(),
            services_changed: Notify::new(),
            weather_changed: Notify::new(),
        }))
    }

    fn model(&self) -> MutexGuard<'_, Model> {
        self.model.lock().expect("display state lock")
    }

    fn publish(&self) {
        self.updated.send_modify(|revision| *revision += 1);
    }
}

struct Viewer {
    app: App,
    showing: bool,
    art_visible: bool,
}

impl Viewer {
    fn set(&mut self, showing: bool, art_visible: bool) {
        let mut model = self.app.model();
        if self.art_visible != art_visible
            && let Some(state) = &mut model.brightness
        {
            self.art_visible = art_visible;
            state.set_viewer(art_visible);
            self.app.brightness_changed.notify_one();
        }
        if self.showing != showing {
            self.showing = showing;
            if model.jellyfin.set_viewer(showing) {
                self.app
                    .jellyfin_changed
                    .send_modify(|revision| *revision += 1);
                self.app.publish();
            }
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.set(false, false);
    }
}

fn same_origin(headers: &HeaderMap) -> bool {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    matches!((origin, host), (Some(origin), Some(host)) if origin.strip_prefix("http://") == Some(host))
}

async fn perimeter(request: axum::extract::Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let mut response = if host
        .is_some_and(|host| matches!(host.split(':').next(), Some("127.0.0.1" | "localhost")))
    {
        next.run(request).await
    } else {
        StatusCode::BAD_REQUEST.into_response()
    };
    let headers = response.headers_mut();
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    ));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn stream(State(app): State<App>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade
        .max_message_size(4096)
        .max_frame_size(4096)
        .on_upgrade(move |socket| send_snapshots(app, socket))
}

async fn send_snapshots(app: App, mut socket: WebSocket) {
    let mut viewer = Viewer {
        app: app.clone(),
        showing: false,
        art_visible: false,
    };
    let mut updated = app.updated.subscribe();
    updated.mark_changed();
    loop {
        tokio::select! {
            _ = updated.changed() => {
                let message = app.model().message();
                if socket.send(message).await.is_err() { return; }
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&text)
                        && let Some(screen) = value.get("screen")
                        && (screen.is_string() || screen.is_null())
                    {
                        viewer.set(screen == "jellyfin", value["artVisible"] == true);
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                _ => {}
            }
        }
    }
}

async fn commands(
    State(app): State<App>,
    RoutePath(command): RoutePath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !APPEARANCE.contains(&command.as_str())
        && !matches!(
            command.as_str(),
            "selection"
                | "playback"
                | "setup"
                | "jellyfin-updates"
                | "services"
                | "art-mode"
                | "at-a-glance"
                | "art-library"
                | "brightness"
                | "art-search"
                | "art-pin"
                | "clock-weather"
                | "weather-search"
        )
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !same_origin(&headers) {
        return ApiError(
            StatusCode::FORBIDDEN,
            "Open this page on the local display.",
        )
        .into_response();
    }
    let media = headers
        .get(header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .and_then(|media| media.split(';').next());
    if media != Some("application/json") {
        return ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected JSON.").into_response();
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(Value::Object(value)) => Value::Object(value),
        _ => return ApiError::from("Expected a JSON object.").into_response(),
    };
    let result = run_command(&app, &command, &payload).await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn run_command(app: &App, command: &str, payload: &Value) -> ApiResult {
    match command {
        "playback" => return jellyfin_screen::playback(app, payload).await,
        "weather-search" => return glance::search(&app.client, payload).await,
        "art-library" => {
            let result = art_library::change(app.clone(), payload.clone()).await?;
            app.publish();
            return Ok(result);
        }
        "art-mode" => art_mode::change(app.clone(), payload.clone()).await?,
        "at-a-glance" => photos::change(app, payload).await?,
        "brightness" => {
            brightness::change(app, payload.clone()).await?;
            return Ok(json!({"ok": true}));
        }
        "art-search" => return art_mode::search(app, payload).await,
        "art-pin" => return art_mode::pin(app, payload).await,
        "setup" => jellyfin_screen::setup(app, payload)?,
        "selection" => {
            let mut model = app.model();
            model.jellyfin.select(payload)?;
            model.observe_art();
        }
        "jellyfin-updates" => {
            let mut model = app.model();
            if model.jellyfin.change_updates(&app.directory, payload)? {
                app.jellyfin_changed.send_modify(|revision| *revision += 1);
            }
        }
        "services" => {
            app.model()
                .services
                .change(&app.directory.join("services.json"), payload)?;
            app.services_changed.notify_one();
        }
        "clock-weather" => {
            if app
                .model()
                .glance
                .change(&app.directory.join("clock-weather.json"), payload)?
            {
                app.weather_changed.notify_one();
            }
        }
        _ => app
            .model()
            .change_appearance(&app.directory, command, payload)?,
    }
    app.publish();
    Ok(json!({"ok": true}))
}

async fn artwork(State(app): State<App>, RoutePath(key): RoutePath<String>) -> Response {
    match jellyfin_screen::artwork(&app, &key).await {
        Some((bytes, media)) => (
            [
                (header::CONTENT_TYPE, media),
                (header::CACHE_CONTROL, "private, max-age=300".to_owned()),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn asset(name: &str) -> Response {
    const SCRIPT: &str = "text/javascript; charset=utf-8";
    let (media, bytes): (&str, &[u8]) = match name {
        "index.html" => (
            "text/html; charset=utf-8",
            include_bytes!("../../web/index.html"),
        ),
        "display.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../../web/display.css"),
        ),
        "display.js" => (SCRIPT, include_bytes!("../../web/display.js")),
        "at-a-glance.js" => (SCRIPT, include_bytes!("../../web/at-a-glance.js")),
        "art-mode.js" => (SCRIPT, include_bytes!("../../web/art-mode.js")),
        "touch-settings.js" => (SCRIPT, include_bytes!("../../web/touch-settings.js")),
        "art-picker.js" => (SCRIPT, include_bytes!("../../web/art-picker.js")),
        "jellyfin-screen.js" => (SCRIPT, include_bytes!("../../web/jellyfin-screen.js")),
        "services-screen.js" => (SCRIPT, include_bytes!("../../web/services-screen.js")),
        "ui.js" => (SCRIPT, include_bytes!("../../web/ui.js")),
        "demo-cover.webp" => ("image/webp", include_bytes!("../../web/demo-cover.webp")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, media)], bytes).into_response()
}

fn router(app: App) -> Router {
    Router::new()
        .route("/", get(|| async { asset("index.html") }))
        .route("/health", get(|| async { Json(json!({"ready": true})) }))
        .route(
            "/static/{file}",
            get(|RoutePath(file): RoutePath<String>| async move { asset(&file) }),
        )
        .route("/api/{command}", post(commands))
        .route("/api/artwork/{key}", get(artwork))
        .route("/api/photos/libraries", get(photos::libraries))
        .route("/api/photos", get(photos::list))
        .route("/api/photos/{id}", get(photos::photo))
        .route("/api/art-mode/covers", get(art_mode::covers))
        .route("/api/art-mode/covers/{id}", get(art_mode::cover))
        .route(
            "/api/art-mode/covers/{id}/thumbnail",
            get(art_mode::thumbnail),
        )
        .route("/ws", get(stream))
        .layer(axum::extract::DefaultBodyLimit::max(8192))
        .layer(middleware::from_fn(perimeter))
        .with_state(app)
}

/// Run the display service on an already bound loopback listener.
pub async fn serve(
    listener: TcpListener,
    directory: PathBuf,
    demo: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    serve_until(listener, directory, demo, std::future::pending()).await
}

/// Run an embedded service until its host closes the window.
pub async fn serve_until(
    listener: TcpListener,
    directory: PathBuf,
    demo: bool,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Box<dyn std::error::Error>> {
    if listener.local_addr()?.ip() != Ipv4Addr::LOCALHOST {
        return Err("PeekBead requires a loopback listener.".into());
    }
    let (app, controller) = tokio::task::spawn_blocking(move || {
        let app = Display::new(directory, demo)?;
        let controller = brightness::Controller::discover(&app);
        Ok::<_, reqwest::Error>((app, controller))
    })
    .await??;
    serve_display(listener, app, controller, shutdown).await?;
    Ok(())
}

async fn serve_display(
    listener: TcpListener,
    app: App,
    controller: Option<brightness::Controller>,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()> {
    let demo = app.model().demo;
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(jellyfin_screen::poll(app.clone(), demo));
    tasks.spawn(jellyfin_screen::poll_album(app.clone()));
    tasks.spawn(art_mode::collect(app.clone()));
    tasks.spawn(art_library::run(app.clone()));
    tasks.spawn(glance::poll(app.clone()));
    if !demo {
        tasks.spawn(services::poll(app.clone()));
    }
    // Never cancel an in-flight panel write. Stop accepting requests, then wait
    // for the same controller to apply the non-Art level before the host exits.
    let stop = Notify::new();
    let routes = router(app.clone());
    let server = async {
        let result = tokio::select! {
            result = axum::serve(listener, routes) => result,
            _ = shutdown => Ok(()),
        };
        stop.notify_one();
        result
    };
    let display = async {
        if let Some(controller) = controller {
            controller.run(app, stop.notified()).await?;
        }
        Ok(())
    };
    let (served, restored) = tokio::join!(server, display);
    served.and(restored)
}

pub fn settings_directory() -> PathBuf {
    settings::data_dir()
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut port = 8765;
    let mut demo = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                port = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .filter(|port| *port != 0)
                    .ok_or("--port needs a value from 1 to 65535")?
            }
            "--demo" => demo = true,
            "-h" | "--help" => {
                println!("Usage: peekbead [--port PORT] [--demo]");
                return Ok(());
            }
            _ => return Err("Use --port PORT or --demo. Run --help for usage.".into()),
        }
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    println!("PeekBead is running at http://127.0.0.1:{port}");
    serve(listener, settings_directory(), demo).await
}
