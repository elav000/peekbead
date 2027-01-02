use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

async fn kiosk(directory: &Path, demo: bool) -> (String, JoinHandle<()>) {
    let listener = listener().await;
    let base = format!("http://{}", listener.local_addr().unwrap());
    let directory = directory.to_owned();
    let task =
        tokio::spawn(async move { peekbead::serve(listener, directory, demo).await.unwrap() });
    (base, task)
}

async fn websocket(origin: &str) -> Socket {
    let url = format!("ws://{}/ws", &origin[7..]);
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", origin.parse().unwrap());
    connect_async(request).await.unwrap().0
}

async fn view(socket: &mut Socket, screen: Value) {
    socket
        .send(Message::text(json!({"screen": screen}).to_string()))
        .await
        .unwrap();
}

async fn snapshot(
    socket: &mut Socket,
    within: Duration,
    matched: impl Fn(&Value) -> bool,
) -> Value {
    timeout(within, async {
        loop {
            let frame = socket.next().await.unwrap().unwrap();
            if let Ok(text) = frame.to_text()
                && let Ok(value) = serde_json::from_str(text)
                && matched(&value)
            {
                return value;
            }
        }
    })
    .await
    .expect("snapshot deadline")
}

async fn command(origin: &str, endpoint: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{origin}/api/{endpoint}"))
        .header("origin", origin)
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn demo_preserves_the_browser_and_native_contract() {
    let temp = tempfile::tempdir().unwrap();
    let (base, task) = kiosk(temp.path(), true).await;
    let client = reqwest::Client::new();
    let blocked = client
        .post(format!("{base}/api/theme"))
        .header("origin", "http://example.test")
        .json(&json!({"theme": "tokyo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), 403);
    let blocked = client
        .get(format!("{base}/health"))
        .header("host", "example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), 400);

    let page = client.get(&base).send().await.unwrap();
    assert!(
        page.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert!(page.text().await.unwrap().contains("display.js"));
    for file in [
        "display.css",
        "display.js",
        "art-mode.js",
        "at-a-glance.js",
        "jellyfin-screen.js",
        "services-screen.js",
        "ui.js",
        "demo-cover.webp",
    ] {
        assert!(
            client
                .get(format!("{base}/static/{file}"))
                .send()
                .await
                .unwrap()
                .status()
                .is_success()
        );
    }
    let mut socket = websocket(&base).await;
    view(&mut socket, json!("jellyfin")).await;
    let initial = snapshot(&mut socket, Duration::from_secs(1), |state| {
        state["status"] == "ready"
    })
    .await;
    assert_eq!(initial["devices"].as_array().unwrap().len(), 5);
    assert_eq!(initial["services"].as_array().unwrap().len(), 3);
    for (endpoint, payload) in [
        ("theme", json!({"theme": "tokyo"})),
        (
            "cover-style",
            json!({"fit": "contain", "radius": 18, "edge": 4}),
        ),
        (
            "title-scroll",
            json!({"repeat": "twice", "speed": 62, "reduceMotion": true}),
        ),
        ("playback-layout", json!({"layout": "large-cover"})),
        (
            "clock-weather",
            json!({"clock": "24-hour", "unit": "C", "location": null}),
        ),
        ("selection", json!({"action": "select", "id": "demo-audio"})),
        (
            "selection",
            json!({"action": "rename", "id": "demo-audio", "name": "Demo speakers"}),
        ),
        ("selection", json!({"action": "pin", "id": "demo-audio"})),
    ] {
        assert_eq!(
            command(&base, endpoint, payload).await.status(),
            200,
            "{endpoint}"
        );
    }
    let state = snapshot(&mut socket, Duration::from_secs(1), |state| {
        state["pinned"] == "demo-audio"
    })
    .await;
    assert_eq!(state["theme"], "tokyo");
    assert_eq!(state["coverStyle"]["edge"], 4);
    assert_eq!(state["titleScroll"]["repeat"], "twice");
    assert_eq!(state["titleScroll"]["reduceMotion"], true);
    assert_eq!(state["playbackLayout"], "large-cover");
    assert_eq!(state["glance"]["clock"], "24-hour");
    let row = state["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "demo-audio")
        .unwrap();
    assert_eq!(row["name"], "Demo speakers");
    assert_eq!(row["playback"]["artworkUrl"], "/static/demo-cover.webp");
    assert_eq!(row["playback"]["audioCodec"], "flac");
    assert_eq!(
        command(
            &base,
            "selection",
            json!({"action": "select", "id": "demo-tv"})
        )
        .await
        .status(),
        400
    );
    assert_eq!(
        command(&base, "jellyfin-updates", json!({"paused": true}))
            .await
            .status(),
        200
    );
    socket.close(None).await.unwrap();
    task.abort();

    let (base, task) = kiosk(temp.path(), true).await;
    let mut socket = websocket(&base).await;
    let state = snapshot(&mut socket, Duration::from_secs(1), |_| true).await;
    assert_eq!(state["theme"], "tokyo");
    assert_eq!(state["pinned"], "demo-audio");
    assert_eq!(state["updatesPaused"], true);
    task.abort();
}

#[derive(Default)]
struct Jellyfin {
    polls: AtomicUsize,
    after_command: AtomicUsize,
    command: AtomicBool,
    changed: Notify,
    hang: AtomicBool,
}

async fn sessions(State(fake): State<Arc<Jellyfin>>, headers: HeaderMap) -> Json<Value> {
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .contains("Token=\"local-token\"")
    );
    let after_command = fake
        .command
        .load(Ordering::Relaxed)
        .then(|| fake.after_command.fetch_add(1, Ordering::Relaxed));
    fake.polls.fetch_add(1, Ordering::Relaxed);
    fake.changed.notify_one();
    if fake.hang.load(Ordering::Relaxed) {
        std::future::pending::<()>().await;
    }
    Json(json!([
        123,
        {"DeviceId": 42, "NowPlayingItem": []},
        {"Id": "11111111111111111111111111111111", "DeviceId": "desk", "DeviceName": "Desk Speakers", "UserId": "listener",
         "SupportsRemoteControl": true, "NowPlayingItem": {"Type": "Audio", "Name": "A Quiet Orbit", "Id": "33333333333333333333333333333333",
             "AlbumId": "22222222222222222222222222222222", "AlbumPrimaryImageTag": "cover", "RunTimeTicks": 2400000000i64},
         "PlayState": {"IsPaused": after_command.is_some_and(|count| count >= 1), "PositionTicks": 1000000000i64}},
        {"Id": "44444444444444444444444444444444", "DeviceId": "private", "UserId": "another-user"}
    ]))
}

#[tokio::test]
async fn live_polling_is_viewer_scoped_and_command_refresh_reaches_both_viewers() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = listener().await;
    let url = format!("http://{}/jellyfin", upstream.local_addr().unwrap());
    let fake = Arc::new(Jellyfin::default());
    let server = Router::new()
        .route("/jellyfin/Sessions", get(sessions))
        .route(
            "/jellyfin/Sessions/11111111111111111111111111111111/Playing/PlayPause",
            post(|State(fake): State<Arc<Jellyfin>>| async move {
                fake.command.store(true, Ordering::Relaxed);
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/jellyfin/Items/22222222222222222222222222222222",
            get(|| async { Json(json!({"ProductionYear": 2008})) }),
        )
        .route(
            "/jellyfin/Items/22222222222222222222222222222222/Images/Primary",
            get(|| async { ([("content-type", "image/webp")], [1u8, 2, 3]) }),
        )
        .with_state(fake.clone());
    let upstream = tokio::spawn(async move { axum::serve(upstream, server).await.unwrap() });
    std::fs::write(
        temp.path().join("connection.json"),
        json!({
            "url": url, "device_id": "peekbead", "token": "local-token", "user_id": "listener"
        })
        .to_string(),
    )
    .unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    let mut a = websocket(&base).await;
    let mut b = websocket(&base).await;
    let initial = snapshot(&mut a, Duration::from_secs(1), |_| true).await;
    assert_eq!(initial["status"], "connecting");
    view(&mut a, json!("services")).await;
    assert!(
        timeout(Duration::from_millis(80), fake.changed.notified())
            .await
            .is_err()
    );
    view(&mut a, json!("jellyfin")).await;
    let ready = snapshot(&mut a, Duration::from_secs(1), |state| {
        state["status"] == "ready"
    })
    .await;
    assert_eq!(ready["devices"].as_array().unwrap().len(), 1);
    view(&mut b, json!("jellyfin")).await;
    assert_eq!(
        command(
            &base,
            "selection",
            json!({"action": "select", "id": "desk"})
        )
        .await
        .status(),
        200
    );
    let selected = snapshot(&mut b, Duration::from_secs(1), |state| {
        state["devices"][0]["playback"]["albumYear"] == 2008
    })
    .await;
    let artwork = selected["devices"][0]["playback"]["artworkUrl"]
        .as_str()
        .unwrap();
    let response = reqwest::get(format!("{base}{artwork}")).await.unwrap();
    assert_eq!(response.headers()["content-type"], "image/webp");
    assert_eq!(response.bytes().await.unwrap().as_ref(), &[1, 2, 3]);
    assert_eq!(
        command(
            &base,
            "playback",
            json!({"command": "PlayPause", "id": "private"})
        )
        .await
        .status(),
        409
    );

    let start = Instant::now();
    assert_eq!(
        command(
            &base,
            "playback",
            json!({"command": "PlayPause", "id": "desk"})
        )
        .await
        .status(),
        200
    );
    let matches_pause = |state: &Value| state["devices"][0]["state"] == "paused";
    tokio::join!(
        snapshot(&mut a, Duration::from_secs(2), matches_pause),
        snapshot(&mut b, Duration::from_secs(2), matches_pause)
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(fake.after_command.load(Ordering::Relaxed), 2);
    view(&mut a, json!("services")).await;
    b.close(None).await.unwrap();
    snapshot(&mut a, Duration::from_secs(1), |state| {
        state["status"] == "connecting"
    })
    .await;
    assert_eq!(
        reqwest::get(format!("{base}{artwork}"))
            .await
            .unwrap()
            .status(),
        404
    );

    fake.hang.store(true, Ordering::Relaxed);
    let before = fake.polls.load(Ordering::Relaxed);
    view(&mut a, json!("jellyfin")).await;
    timeout(Duration::from_secs(1), async {
        while fake.polls.load(Ordering::Relaxed) == before {
            fake.changed.notified().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        command(&base, "jellyfin-updates", json!({"paused": true}))
            .await
            .status(),
        200
    );
    fake.hang.store(false, Ordering::Relaxed);
    assert_eq!(
        command(&base, "jellyfin-updates", json!({"paused": false}))
            .await
            .status(),
        200
    );
    snapshot(&mut a, Duration::from_secs(1), |state| {
        state["status"] == "ready"
    })
    .await;
    upstream.abort();
    task.abort();
}

#[tokio::test]
async fn quick_connect_approves_admin_opt_in_and_persists_the_connection() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = listener().await;
    let url = format!("http://{}", upstream.local_addr().unwrap());
    let server = Router::new()
        .route("/QuickConnect/Initiate", post(|| async { Json(json!({"Secret": "mock-secret", "Code": "123456"})) }))
        .route("/QuickConnect/Connect", get(|| async { Json(json!({"Authenticated": true})) }))
        .route("/Users/AuthenticateWithQuickConnect", post(|Json(payload): Json<Value>| async move {
            assert_eq!(payload["Secret"], "mock-secret");
            Json(json!({"AccessToken": "sample-token", "User": {"Id": "demo", "Policy": {"IsAdministrator": true}}}))
        }));
    let upstream = tokio::spawn(async move { axum::serve(upstream, server).await.unwrap() });
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;

    for allow_admin in [false, true] {
        assert_eq!(
            command(
                &base,
                "setup",
                json!({"action": "start", "url": url, "allowAdmin": allow_admin})
            )
            .await
            .status(),
            200
        );
        snapshot(&mut socket, Duration::from_secs(1), |state| {
            state["setup"]["code"] == "123456"
        })
        .await;
        snapshot(&mut socket, Duration::from_secs(5), |state| {
            state["setup"]["state"] == if allow_admin { "done" } else { "error" }
        })
        .await;
        assert_eq!(temp.path().join("connection.json").exists(), allow_admin);
    }
    let contents = std::fs::read_to_string(temp.path().join("connection.json")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&contents).unwrap()["token"],
        "sample-token"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(temp.path().join("connection.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    upstream.abort();
    task.abort();
}

#[tokio::test]
async fn services_updates_are_independent_of_playback_viewers() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = listener().await;
    let url = format!("http://{}/ready", upstream.local_addr().unwrap());
    let health_checks = Arc::new(AtomicUsize::new(0));
    let count = health_checks.clone();
    let health = Router::new().route(
        "/ready",
        get(move || {
            count.fetch_add(1, Ordering::Relaxed);
            async { StatusCode::UNAUTHORIZED }
        }),
    );
    let upstream = tokio::spawn(async move { axum::serve(upstream, health).await.unwrap() });
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    view(&mut socket, json!("services")).await;
    assert_eq!(
        command(
            &base,
            "services",
            json!({"action": "add", "name": "Home NAS", "url": url})
        )
        .await
        .status(),
        200
    );
    let state = snapshot(&mut socket, Duration::from_secs(1), |state| {
        state["services"][0]["status"] == "protected"
    })
    .await;
    assert_eq!(state["services"][0]["name"], "Home NAS");
    assert_eq!(state["services"][0]["code"], 401);
    assert_eq!(state["status"], "unconfigured");
    assert_eq!(health_checks.load(Ordering::Relaxed), 1);
    assert_eq!(command(&base, "clock-weather", json!({
        "clock": "analog", "unit": "F", "location": {"label": "Invalid", "latitude": 95, "longitude": 0}
    })).await.status(), 400);
    assert_eq!(
        command(
            &base,
            "services",
            json!({"action": "remove", "id": state["services"][0]["id"]})
        )
        .await
        .status(),
        200
    );
    snapshot(&mut socket, Duration::from_secs(1), |state| {
        state["services"] == json!([])
    })
    .await;
    upstream.abort();
    task.abort();
}

#[tokio::test]
async fn brightness_is_unavailable_in_demo_and_isolated_servers() {
    for demo in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let (base, task) = kiosk(temp.path(), demo).await;
        let mut socket = websocket(&base).await;
        let initial = snapshot(&mut socket, Duration::from_secs(1), |_| true).await;
        assert_eq!(initial.get("brightness"), Some(&Value::Null));
        let prefs = json!({"normal":40, "artEnabled":false, "art":50,
            "nightEnabled":false, "night":15, "start":"22:00", "end":"07:00"});
        assert_eq!(command(&base, "brightness", prefs).await.status(), 503);
        assert!(!temp.path().join("brightness.json").exists());
        task.abort();
    }
}

#[tokio::test]
async fn art_mode_preferences() {
    let temp = tempfile::tempdir().unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    let prefs = json!({"automatic":true, "intervalSeconds":5, "maxAgeDays":365});
    assert_eq!(
        command(&base, "art-mode", prefs.clone()).await.status(),
        200
    );
    for (key, value) in [
        ("intervalSeconds", json!(4)),
        ("intervalSeconds", json!(3601)),
        ("intervalSeconds", json!(5.5)),
        ("maxAgeDays", json!(0)),
        ("maxAgeDays", json!(366)),
        ("automatic", json!(1)),
        ("available", json!(true)),
        ("generation", json!("spoof")),
    ] {
        let mut invalid = prefs.clone();
        invalid[key] = value;
        assert_eq!(command(&base, "art-mode", invalid).await.status(), 400);
    }
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    let state = snapshot(&mut socket, Duration::from_secs(1), |_| true).await;
    let art = &state["artMode"];
    assert_eq!(art["automatic"], true);
    assert_eq!(art["intervalSeconds"], 5);
    assert_eq!(art["maxAgeDays"], 365);
    assert_eq!(art["available"], false);
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
}

#[derive(Default)]
struct ArtServer {
    pages: std::sync::Mutex<Vec<(usize, Value)>>,
    listings: std::sync::Mutex<Vec<Value>>,
    session: std::sync::Mutex<Value>,
    searches: std::sync::Mutex<Vec<Value>>,
    playback: AtomicUsize,
    delay_poll: AtomicBool,
    year_error: std::sync::Mutex<Option<StatusCode>>,
    searching: Notify,
    resume_search: Notify,
    requests: AtomicUsize,
    fail_first: AtomicBool,
    delayed: Notify,
    release: Notify,
}

impl ArtServer {
    fn play(&self, track: &str, revision: &str, paused: bool) {
        *self.session.lock().unwrap() = json!([{
            "Id":"session", "DeviceId":"desk", "UserId":"listener",
            "NowPlayingItem": {"Type":"Audio", "Id":track, "Name":track,
                "AlbumId":"22222222222222222222222222222222", "AlbumPrimaryImageTag":revision},
            "PlayState":{"IsPaused":paused}
        }]);
    }
}

const PICKER_ALBUM: &str = "22222222222222222222222222222222";

async fn album_search(
    State(fake): State<Arc<ArtServer>>,
    headers: HeaderMap,
    Query(query): Query<Value>,
) -> Result<Json<Value>, StatusCode> {
    if query["searchTerm"].is_null() {
        let user = query["userId"].as_str().unwrap();
        let token = if user == "other" {
            "new-token"
        } else {
            "test-token"
        };
        assert!(
            headers["authorization"]
                .to_str()
                .unwrap()
                .contains(&format!("Token=\"{token}\""))
        );
        fake.listings.lock().unwrap().push(query.clone());
        let start = query["startIndex"]
            .as_str()
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let pages = fake.pages.lock().unwrap();
        let page = pages
            .iter()
            .find(|(i, _)| *i == start)
            .map(|(_, p)| p.clone())
            .unwrap_or(json!({"Items":[],"TotalRecordCount":0}));
        return match page.as_u64() {
            Some(code) => Err(StatusCode::from_u16(code as u16).unwrap()),
            None => Ok(Json(page)),
        };
    }
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .contains("Token=\"test-token\"")
    );
    fake.searches.lock().unwrap().push(query.clone());
    let term = query["searchTerm"].as_str().unwrap();
    match term {
        "denied" => return Err(StatusCode::UNAUTHORIZED),
        "offline" => return Err(StatusCode::SERVICE_UNAVAILABLE),
        "wait" => {
            fake.searching.notify_one();
            fake.resume_search.notified().await;
        }
        _ => {}
    }
    let album = json!({"Type":"MusicAlbum", "Id":PICKER_ALBUM, "Name":"Piano & Strings",
        "AlbumArtist":"Quartet", "ImageTags":{"Primary":term}});
    if term.chars().count() == 120 {
        let items: Vec<_> = (1..=45)
            .map(|i| {
                let mut row = album.clone();
                row["Id"] = json!(format!("{i:032x}"));
                row["ImageTags"]["Primary"] = json!("cover");
                row
            })
            .collect();
        return Ok(Json(json!({"Items":items})));
    }
    Ok(Json(json!({"Items":[
        {"Type":"Audio", "Id":"33333333333333333333333333333333", "Name":"Track", "ImageTags":{"Primary":"track"}},
        {"Type":"MusicAlbum", "Id":"44444444444444444444444444444444", "Name":"No cover"},
        {"Type":"MusicAlbum", "Id":"../Sessions", "Name":"Invalid", "ImageTags":{"Primary":"unsafe"}},
        album
    ]})))
}

async fn art_server(temp: &Path) -> (Arc<ArtServer>, String, JoinHandle<()>) {
    let fixture = library_server(temp).await;
    // Existing picker/collector tests exercise only foreground requests.
    use sha2::{Digest, Sha256};
    let identity = (
        &fixture.1,
        "listener",
        "peekbead",
        "test-token",
        false,
        false,
    );
    let scope = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&identity).unwrap())
    );
    let root = temp.join("cache/art-mode").join(scope);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("access.json"),
        json!({"available":true,"generation":uuid::Uuid::new_v4().simple().to_string()})
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("art-library.json"),
        r#"{"automatic":false,"collectPlaying":true}"#,
    )
    .unwrap();
    fixture
}

async fn library_server(temp: &Path) -> (Arc<ArtServer>, String, JoinHandle<()>) {
    let upstream = listener().await;
    let url = format!("http://{}", upstream.local_addr().unwrap());
    let fake = Arc::new(ArtServer::default());
    fake.play("first", "v1", false);
    let server = Router::new()
        .route("/Items", get(album_search))
        .route("/Sessions/{*command}", post(|State(fake): State<Arc<ArtServer>>, path: axum::extract::Path<String>| async move {
            fake.playback.fetch_add(1, Ordering::Relaxed);
            match path.rsplit('/').next() {
                Some("NextTrack") => StatusCode::FORBIDDEN,
                Some("PlayPause") => StatusCode::UNAUTHORIZED,
                _ => StatusCode::NO_CONTENT,
            }
        }))
        .route("/Items/{id}", get(|State(fake): State<Arc<ArtServer>>| async move {
            let error = *fake.year_error.lock().unwrap();
            let Some(error) = error else { return StatusCode::NOT_FOUND };
            fake.delayed.notify_one();
            fake.release.notified().await;
            error
        }))
        .route("/Sessions", get(|State(fake): State<Arc<ArtServer>>| async move {
            let data = fake.session.lock().unwrap().clone();
            if fake.delay_poll.swap(false, Ordering::Relaxed) {
                fake.delayed.notify_one();
                fake.release.notified().await;
            }
            match data.as_u64() {
                Some(code) => Err(StatusCode::from_u16(code as u16).unwrap()),
                None => Ok(Json(data)),
            }
        }))
        .route("/Items/{id}/Images/Primary", get(|State(fake): State<Arc<ArtServer>>, Query(query): Query<Value>| async move {
            let request = fake.requests.fetch_add(1, Ordering::Relaxed);
            if fake.fail_first.swap(false, Ordering::Relaxed) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            if query["tag"] == "tiny" {
                let mut png = std::io::Cursor::new(Vec::new());
                image::RgbImage::new(8,8).write_to(&mut png,image::ImageFormat::Png).unwrap();
                return Ok(([("content-type", "image/png")],png.into_inner()));
            }
            if query["tag"] == "unauthorized" {
                *fake.session.lock().unwrap() = json!(503);
                return Err(StatusCode::UNAUTHORIZED);
            }
            if query["tag"].is_null() {
                return Err(StatusCode::FORBIDDEN);
            }
            if query["tag"] == "delayed" || (query["tag"] == "slow-first" && request == 0) {
                fake.delayed.notify_one();
                fake.release.notified().await;
            }
            Ok(([("content-type", "image/webp")], include_bytes!("../../web/demo-cover.webp").to_vec()))
        }))
        .route("/QuickConnect/Initiate", post(|| async { Json(json!({"Secret":"secret","Code":"123456"})) }))
        .route("/QuickConnect/Connect", get(|| async { Json(json!({"Authenticated":true})) }))
        .route("/Users/AuthenticateWithQuickConnect", post(|| async {
            Json(json!({"AccessToken":"new-token", "User":{"Id":"other", "Policy":{"IsAdministrator":false}}}))
        }))
        .with_state(fake.clone());
    let task = tokio::spawn(async move { axum::serve(upstream, server).await.unwrap() });
    std::fs::write(
        temp.join("connection.json"),
        json!({
            "url":url, "device_id":"peekbead", "token":"test-token", "user_id":"listener"
        })
        .to_string(),
    )
    .unwrap();
    (fake, url, task)
}

const ART_WAIT: Duration = Duration::from_secs(2);

async fn art_get(base: &str, suffix: &str) -> reqwest::Response {
    let response = reqwest::get(format!("{base}/api/art-mode/covers{suffix}"))
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    response
}

async fn cover_ids(base: &str) -> Vec<String> {
    let response = art_get(base, "").await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn wait_for_cover(base: &str, previous: &str) -> String {
    timeout(ART_WAIT, async {
        loop {
            let ids = cover_ids(base).await;
            if !ids.is_empty() && ids[0] != previous {
                assert_eq!(ids.len(), 1);
                return ids[0].clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

async fn pin_desk(base: &str) -> Socket {
    let mut socket = websocket(base).await;
    view(&mut socket, json!("jellyfin")).await;
    snapshot(&mut socket, ART_WAIT, |s| s["status"] == "ready").await;
    assert_eq!(
        command(base, "selection", json!({"action":"pin","id":"desk"}))
            .await
            .status(),
        200
    );
    snapshot(&mut socket, ART_WAIT, |s| s["pinned"] == "desk").await;
    socket
}

async fn repoll(socket: &mut Socket, status: &str) -> Value {
    view(socket, Value::Null).await;
    snapshot(socket, ART_WAIT, |s| s["status"] == "connecting").await;
    view(socket, json!("jellyfin")).await;
    snapshot(socket, ART_WAIT, |s| s["status"] == status).await
}

fn art_root(temp: &Path) -> std::path::PathBuf {
    std::fs::read_dir(temp.join("cache/art-mode"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

fn played(index: &Path) -> u64 {
    serde_json::from_slice::<Value>(&std::fs::read(index).unwrap()).unwrap()[0]["played"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn library_cache_paused_first_sight_survives_restart_without_renewal_or_resurrection() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.play("paused", "v1", true);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    wait_for_cover(&base, "").await;
    let paused_ids = cover_ids(&base).await;
    assert_eq!(paused_ids.len(), 1);
    let root = art_root(temp.path());
    let index = root.join("index.json");
    let initial = std::fs::read(&index).unwrap();
    assert_eq!(played(&index), 0);
    tokio::time::sleep(Duration::from_secs(1)).await;
    repoll(&mut socket, "ready").await;
    assert_eq!(cover_ids(&base).await, paused_ids);
    assert_eq!(std::fs::read(&index).unwrap(), initial);
    socket.close(None).await.unwrap();
    task.abort();

    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    repoll(&mut socket, "ready").await;
    assert_eq!(cover_ids(&base).await, paused_ids);
    assert_eq!(std::fs::read(&index).unwrap(), initial);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 1);
    socket.close(None).await.unwrap();
    task.abort();

    // Advance the age of the same paused observation and its cached cover past expiry.
    let past = chrono::Utc::now().timestamp() - 91 * 86_400;
    let mut data: Value = serde_json::from_slice(&initial).unwrap();
    data[0]["added"] = json!(past);
    std::fs::write(&index, data.to_string()).unwrap();
    let path = root.join("last-play.json");
    let mut last: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    last["paused_since"] = json!(past);
    std::fs::write(&path, last.to_string()).unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    repoll(&mut socket, "ready").await;
    // A delayed resume is a barrier for all previous paused observations.
    fake.play("paused", "delayed", false);
    repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    assert!(cover_ids(&base).await.is_empty());
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    fake.release.notify_one();
    wait_for_cover(&base, "").await;
    assert!(played(&index) > 0);
    assert_eq!(fake.playback.load(Ordering::Relaxed), 0);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn library_cache_paused_retry_after_missing_jpeg_restores_both_dates() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.play("paused", "v1", true);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let original = wait_for_cover(&base, "").await;
    socket.close(None).await.unwrap();
    task.abort();

    // Day 91: the day-1 play is expired, but the day-2 manual save is not.
    // The paused observation is all that survives the missing JPEG on restart.
    let root = art_root(temp.path());
    let now = chrono::Utc::now().timestamp();
    let played = now - 90 * 86_400;
    let added = now - 89 * 86_400;
    let path = root.join("last-play.json");
    let mut last: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    last["played"] = json!(played);
    last["paused_since"] = json!(added);
    std::fs::write(path, last.to_string()).unwrap();
    std::fs::remove_file(root.join(format!("{original}.jpg"))).unwrap();

    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let replacement = wait_for_cover(&base, &original).await;
    let saved: Value =
        serde_json::from_slice(&std::fs::read(root.join("index.json")).unwrap()).unwrap();
    assert_eq!(saved[0]["played"], played);
    assert_eq!(saved[0]["added"], added);
    socket.close(None).await.unwrap();
    task.abort();

    // Startup pruning must retain the replacement without another download.
    let (base, task) = kiosk(temp.path(), false).await;
    assert_eq!(cover_ids(&base).await, [replacement]);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    let prefs = json!({"automatic":false,"intervalSeconds":30,"maxAgeDays":89});
    assert_eq!(command(&base, "art-mode", prefs).await.status(), 200);
    assert!(cover_ids(&base).await.is_empty());
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn library_cache_paused_retry_retains_real_play_after_confirmed_removal() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.fail_first.store(true, Ordering::Relaxed);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    timeout(ART_WAIT, async {
        while fake.fail_first.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(cover_ids(&base).await.is_empty());
    socket.close(None).await.unwrap();
    task.abort();

    // Day 90: an album removed on day 2 played on day 89, but its JPEG failed.
    let now = chrono::Utc::now().timestamp();
    let removed = now - 88 * 86_400;
    let played = now - 86_400;
    let root = art_root(temp.path());
    let index = root.join("index.json");
    std::fs::write(
        &index,
        json!({"covers":[], "confirmed":{(PICKER_ALBUM):removed}}).to_string(),
    )
    .unwrap();
    let path = root.join("last-play.json");
    let mut last: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    last["played"] = json!(played);
    std::fs::write(&path, last.to_string()).unwrap();

    fake.play("first", "v1", true);
    let (base, task) = kiosk(temp.path(), false).await;
    let _socket = pin_desk(&base).await;
    wait_for_cover(&base, "").await;
    let saved: Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    let cover = &saved["covers"][0];
    assert_eq!(cover["removed"], removed);
    assert_eq!(cover["played"], played);
    let last: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(last["paused_since"], played);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn library_cache_paused_revision_uses_newer_confirmed_removal() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.play("paused", "v1", true);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let original = wait_for_cover(&base, "").await;
    socket.close(None).await.unwrap();
    task.abort();

    // On day 95 the paused guard inherited the day-1 member's age. A completed
    // scan then established removal on day 96. A day-97 revision is still eligible.
    let root = art_root(temp.path());
    let now = chrono::Utc::now().timestamp();
    let added = now - 96 * 86_400;
    let removed = now - 86_400;
    let index = root.join("index.json");
    let mut covers: Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    covers[0]["added"] = json!(added);
    covers[0]["removed"] = json!(removed);
    std::fs::write(&index, covers.to_string()).unwrap();
    let path = root.join("last-play.json");
    let mut last: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    last["paused_since"] = json!(added);
    std::fs::write(path, last.to_string()).unwrap();

    fake.play("paused", "v2", true);
    let (base, task) = kiosk(temp.path(), false).await;
    let _socket = pin_desk(&base).await;
    wait_for_cover(&base, &original).await;
    let covers: Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    assert_eq!(covers[0]["revision"], "v2");
    assert_eq!(covers[0]["removed"], removed);
    assert_eq!(played(&index), 0);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_collection() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let first = wait_for_cover(&base, "").await;
    let index = art_root(temp.path()).join("index.json");
    let first_play = played(&index);
    tokio::time::sleep(Duration::from_secs(1)).await;
    fake.play("second", "v1", false);
    let state = repoll(&mut socket, "ready").await;
    let art = &state["artMode"];
    assert_eq!(art["automatic"], false);
    assert_eq!(art["intervalSeconds"], 30);
    assert_eq!(art["maxAgeDays"], 90);
    assert_eq!(art["available"], true);
    let generation = art["generation"].as_str().unwrap();
    assert!(!generation.is_empty() && !generation.contains("test-token"));
    timeout(ART_WAIT, async {
        while played(&index) == first_play {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let last = played(&index);
    let ids = cover_ids(&base).await;
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0], first);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 1);
    socket.close(None).await.unwrap();
    task.abort();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    view(&mut socket, json!("jellyfin")).await;
    snapshot(&mut socket, ART_WAIT, |s| {
        s["devices"][0]["state"] == "playing"
    })
    .await;
    fake.play("second", "v1", true);
    for _ in 0..2 {
        let state = repoll(&mut socket, "ready").await;
        assert_eq!(state["devices"][0]["state"], "paused");
    }
    assert_eq!(cover_ids(&base).await, ids);
    assert_eq!(played(&index), last);
    fake.play("second", "v2", false);
    repoll(&mut socket, "ready").await;
    let revised = wait_for_cover(&base, &first).await;
    assert_eq!(art_get(&base, &format!("/{first}")).await.status(), 404);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    socket.close(None).await.unwrap();
    task.abort();

    *fake.session.lock().unwrap() = json!(503);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    view(&mut socket, json!("jellyfin")).await;
    let offline = snapshot(&mut socket, ART_WAIT, |s| s["status"] == "unavailable").await;
    assert_eq!(offline["artMode"]["generation"], generation);
    assert_eq!(offline["artMode"]["available"], true);
    assert_eq!(cover_ids(&base).await, std::slice::from_ref(&revised));
    let suffix = format!("/{revised}");
    let jpeg = art_get(&base, &suffix).await;
    assert_eq!(jpeg.headers()["content-type"], "image/jpeg");
    assert!(image::load_from_memory(&jpeg.bytes().await.unwrap()).is_ok());
    *fake.session.lock().unwrap() = json!(401);
    view(&mut socket, Value::Null).await;
    view(&mut socket, json!("jellyfin")).await;
    let denied = snapshot(&mut socket, ART_WAIT, |s| s["status"] == "unauthenticated").await;
    assert_eq!(denied["artMode"]["available"], false);
    let status = art_get(&base, "").await.status();
    assert_eq!(status, 403);
    assert_eq!(art_get(&base, &suffix).await.status(), 403);
    socket.close(None).await.unwrap();
    task.abort();
    *fake.session.lock().unwrap() = json!(503);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    view(&mut socket, json!("jellyfin")).await;
    snapshot(&mut socket, ART_WAIT, |s| s["status"] == "unavailable").await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    *fake.session.lock().unwrap() = json!([]);
    view(&mut socket, Value::Null).await;
    view(&mut socket, json!("jellyfin")).await;
    snapshot(&mut socket, ART_WAIT, |s| s["status"] == "ready").await;
    assert_eq!(cover_ids(&base).await, [revised]);
    socket.close(None).await.unwrap();
    task.abort();
    std::fs::remove_file(temp.path().join("connection.json")).unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    assert_eq!(art_get(&base, &suffix).await.status(), 403);
    assert!(!index.exists());
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_collection_discards_delayed_fetch_after_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, url, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let id = wait_for_cover(&base, "").await;
    fake.play("second", "delayed", false);
    let previous = repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    let old_root = art_root(temp.path());
    fake.session.lock().unwrap()[0]["UserId"] = json!("other");
    assert_eq!(
        command(&base, "setup", json!({"action":"start", "url":url}))
            .await
            .status(),
        200
    );
    let next = snapshot(&mut socket, Duration::from_secs(5), |s| {
        s["setup"]["state"] == "done"
    })
    .await;
    assert_ne!(
        next["artMode"]["generation"],
        previous["artMode"]["generation"]
    );
    assert!(!old_root.exists());
    fake.release.notify_one();
    snapshot(&mut socket, ART_WAIT, |s| s["status"] == "ready").await;
    assert_eq!(
        command(&base, "selection", json!({"action":"select","id":"desk"}))
            .await
            .status(),
        200
    );
    // Reaching the second fetch means the collector finished handling the stale response.
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    assert_eq!(art_get(&base, &format!("/{id}")).await.status(), 404);
    assert!(cover_ids(&base).await.is_empty());
    fake.release.notify_one();
    let replacement = wait_for_cover(&base, &id).await;
    // A display can still be awaiting the new snapshot when it next requests artwork.
    let stale = previous["artMode"]["generation"].as_str().unwrap();
    let current = next["artMode"]["generation"].as_str().unwrap();
    for path in [
        String::new(),
        format!("/{replacement}"),
        format!("/{replacement}/thumbnail"),
    ] {
        for (generation, expected) in [(stale, 403), (current, 200)] {
            let response = art_get(&base, &format!("{path}?generation={generation}")).await;
            assert_eq!(
                response.status(),
                expected,
                "{path} generation {generation}"
            );
        }
    }
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_manifest_reports_an_unreadable_cache_index() {
    let temp = tempfile::tempdir().unwrap();
    let (_, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    assert!(cover_ids(&base).await.is_empty());
    task.abort();
    let directory = temp.path().to_owned();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir(art_root(&directory).join("index.json"))
    })
    .await
    .unwrap()
    .unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    let response = art_get(&base, "").await;
    assert_eq!(response.status(), 500);
    let message = response.json::<Value>().await.unwrap();
    assert!(message["error"].as_str().unwrap().contains("storage"));
    assert_eq!(art_get(&base, "?generation=stale").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_manifest_omits_missing_last_file_without_restarting() {
    let temp = tempfile::tempdir().unwrap();
    let (_, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let id = wait_for_cover(&base, "").await;
    let root = art_root(temp.path());
    std::fs::remove_file(root.join(format!("{id}.jpg"))).unwrap();
    assert_eq!(art_get(&base, &format!("/{id}")).await.status(), 404);
    assert!(cover_ids(&base).await.is_empty());
    let index: Value =
        serde_json::from_slice(&std::fs::read(root.join("index.json")).unwrap()).unwrap();
    assert_eq!(index[0]["id"], id);
    socket.close(None).await.unwrap();
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_collection_retries_and_prunes_without_reviving_an_expired_play() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.fail_first.store(true, Ordering::Relaxed);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    timeout(ART_WAIT, async {
        while fake.fail_first.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    repoll(&mut socket, "ready").await;
    let id = wait_for_cover(&base, "").await;
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    socket.close(None).await.unwrap();
    task.abort();
    let root = art_root(temp.path());
    let past = chrono::Utc::now().timestamp() - 2 * 86_400;
    for file in ["index.json", "last-play.json"] {
        let path = root.join(file);
        let mut data: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let record = if data.is_array() {
            &mut data[0]
        } else {
            &mut data
        };
        record["played"] = json!(past);
        std::fs::write(path, data.to_string()).unwrap();
    }
    let (base, task) = kiosk(temp.path(), false).await;
    assert_eq!(cover_ids(&base).await, [id]);
    let prefs = json!({"automatic":false,"intervalSeconds":30,"maxAgeDays":1});
    assert_eq!(command(&base, "art-mode", prefs).await.status(), 200);
    assert!(cover_ids(&base).await.is_empty());
    let mut socket = websocket(&base).await;
    view(&mut socket, json!("jellyfin")).await;
    snapshot(&mut socket, ART_WAIT, |s| s["status"] == "ready").await;
    fake.play("second", "delayed", false);
    repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    assert!(cover_ids(&base).await.is_empty());
    assert_eq!(fake.requests.load(Ordering::Relaxed), 3);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_queues_distinct_plays_while_a_cover_is_delayed() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.play("a", "delayed", false);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    for (track, album) in [("b", "3"), ("c", "4")] {
        fake.play(track, track, false);
        fake.session.lock().unwrap()[0]["NowPlayingItem"]["AlbumId"] = json!(album.repeat(32));
        let state = repoll(&mut socket, "ready").await;
        assert_eq!(state["devices"][0]["title"], track);
    }
    let observed = chrono::Utc::now().timestamp();
    tokio::time::sleep(Duration::from_secs(1)).await;
    fake.release.notify_one();
    timeout(ART_WAIT, async {
        while cover_ids(&base).await.len() != 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("all three observed albums should be collected");
    let index = std::fs::read(art_root(temp.path()).join("index.json")).unwrap();
    for cover in serde_json::from_slice::<Vec<Value>>(&index).unwrap() {
        assert!(cover["played"].as_i64().unwrap() <= observed);
    }
    assert_eq!(fake.requests.load(Ordering::Relaxed), 3);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_stale_sessions_success_cannot_undo_search_denial() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.delay_poll.store(true, Ordering::Relaxed);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    let initial = snapshot(&mut socket, ART_WAIT, |_| true).await;
    let generation = &initial["artMode"]["generation"];
    view(&mut socket, json!("jellyfin")).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    *fake.session.lock().unwrap() = json!(503);
    let rejected = command(
        &base,
        "art-search",
        json!({"query":"denied","generation":generation}),
    )
    .await;
    assert_eq!(rejected.status(), 403);
    let denied = snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    fake.release.notify_one();
    // The next fresh poll fails. The stale success must never restore access, even briefly.
    let next = snapshot(&mut socket, ART_WAIT, |s| s["status"] != "connecting").await;
    assert_eq!(next["artMode"], denied["artMode"]);
    assert_eq!(next["status"], "unavailable");
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_repeated_401_invalidates_an_inflight_reauthorization() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    {
        let mut session = fake.session.lock().unwrap();
        session[0]["Id"] = json!("1".repeat(32));
        session[0]["SupportsRemoteControl"] = json!(true);
    }
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    wait_for_cover(&base, "").await;
    let reject = || {
        command(
            &base,
            "playback",
            json!({"id":"desk","command":"PlayPause"}),
        )
    };
    assert_eq!(reject().await.status(), 403);
    snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;

    // The next poll captures a success, but a second rejection arrives first.
    fake.delay_poll.store(true, Ordering::Relaxed);
    timeout(Duration::from_secs(7), fake.delayed.notified())
        .await
        .unwrap();
    *fake.session.lock().unwrap() = json!(503);
    assert_eq!(reject().await.status(), 403);
    fake.release.notify_one();
    let state = snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == true || s["status"] == "unavailable"
    })
    .await;
    assert_eq!(state["artMode"]["available"], false);
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_playback_401_blocks_cache_but_control_403_does_not() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    {
        let mut session = fake.session.lock().unwrap();
        session[0]["Id"] = json!("1".repeat(32));
        session[0]["SupportsRemoteControl"] = json!(true);
    }
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let id = wait_for_cover(&base, "").await;
    *fake.session.lock().unwrap() = json!(503);
    for (action, status) in [("NextTrack", 200), ("PlayPause", 403)] {
        let response = command(&base, "playback", json!({"id":"desk","command":action})).await;
        assert_eq!(response.status(), 403);
        assert_eq!(art_get(&base, &format!("/{id}")).await.status(), status);
    }
    snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_album_year_401_blocks_cache_but_item_403_does_not() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    *fake.year_error.lock().unwrap() = Some(StatusCode::FORBIDDEN);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let id = wait_for_cover(&base, "").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    fake.release.notify_one();
    let after = snapshot(&mut socket, ART_WAIT, |_| true).await;
    assert_eq!(after["artMode"]["available"], true);
    assert_eq!(cover_ids(&base).await, std::slice::from_ref(&id));
    *fake.year_error.lock().unwrap() = Some(StatusCode::UNAUTHORIZED);
    fake.play("second", "v2", true);
    fake.session.lock().unwrap()[0]["NowPlayingItem"]["AlbumId"] = json!("3".repeat(32));
    repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    *fake.session.lock().unwrap() = json!(503);
    fake.release.notify_one();
    snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    assert_eq!(art_get(&base, &format!("/{id}")).await.status(), 403);
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_image_401_persists_denial_but_item_403_does_not() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let first = wait_for_cover(&base, "").await;
    fake.play("33333333333333333333333333333333", "", false);
    fake.session.lock().unwrap()[0]["NowPlayingItem"]["ImageTags"] = json!({"Primary":"delayed"});
    repoll(&mut socket, "ready").await;
    // The untagged album returned 403. A fallback request proves it was processed.
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    assert_eq!(cover_ids(&base).await, std::slice::from_ref(&first));
    fake.release.notify_one();
    wait_for_cover(&base, &first).await;
    fake.play("rejected", "unauthorized", false);
    repoll(&mut socket, "ready").await;
    snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    socket.close(None).await.unwrap();
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    view(&mut socket, json!("jellyfin")).await;
    snapshot(&mut socket, ART_WAIT, |s| s["status"] == "unavailable").await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_mode_narrowing_session_visibility_replaces_the_scope() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.session.lock().unwrap()[0]["UserId"] = json!("another-user");
    let path = temp.path().join("connection.json");
    let mut connection: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    connection["shared_sessions"] = json!(true);
    connection["is_admin"] = json!(true);
    std::fs::write(&path, connection.to_string()).unwrap();
    for field in ["is_admin", "shared_sessions"] {
        let (base, task) = kiosk(temp.path(), false).await;
        let mut socket = pin_desk(&base).await;
        let id = wait_for_cover(&base, "").await;
        let old_root = art_root(temp.path());
        socket.close(None).await.unwrap();
        task.abort();
        connection[field] = json!(false);
        std::fs::write(&path, connection.to_string()).unwrap();
        let (base, task) = kiosk(temp.path(), false).await;
        assert!(cover_ids(&base).await.is_empty(), "narrowed {field}");
        assert_eq!(art_get(&base, &format!("/{id}")).await.status(), 404);
        assert!(!old_root.exists());
        task.abort();
    }
    upstream.abort();
}

async fn search(base: &str, generation: &Value, query: &str) -> Vec<Value> {
    let response = command(
        base,
        "art-search",
        json!({"query":query,"generation":generation}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let mut data = response.json::<Value>().await.unwrap();
    serde_json::from_value(data["albums"].take()).unwrap()
}

async fn pin_art(base: &str, generation: &Value, id: &str) -> reqwest::Response {
    command(base, "art-pin", json!({"id":id,"generation":generation})).await
}

#[tokio::test]
async fn art_picker_scopes_search_and_only_imports_selected_albums_once() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    let state = snapshot(&mut socket, ART_WAIT, |_| true).await;
    let generation = &state["artMode"]["generation"];
    for invalid in [json!(" \n"), json!("x".repeat(121)), json!(23)] {
        assert_eq!(
            command(
                &base,
                "art-search",
                json!({"query":invalid, "generation":generation})
            )
            .await
            .status(),
            400
        );
    }
    assert_eq!(
        command(
            &base,
            "art-search",
            json!({"query":"a", "generation":generation, "token":"arbitrary"})
        )
        .await
        .status(),
        400
    );
    assert_eq!(
        command(
            &base,
            "art-search",
            json!({"query":"a", "generation":"stale"})
        )
        .await
        .status(),
        403
    );
    assert!(fake.searches.lock().unwrap().is_empty());
    let albums = search(&base, generation, "  piano & strings  ").await;
    assert_eq!(albums.len(), 1);
    let offered = albums[0]["id"].as_str().unwrap();
    assert_eq!(
        albums[0],
        json!({"id":offered,"title":"Piano & Strings","artist":"Quartet"})
    );
    assert_ne!(offered, PICKER_ALBUM);
    assert!(!offered.contains("test-token"));
    {
        let searches = fake.searches.lock().unwrap();
        assert_eq!(searches.len(), 1);
        assert_eq!(searches[0]["userId"], "listener");
        assert_eq!(searches[0]["includeItemTypes"], "MusicAlbum");
        assert_eq!(searches[0]["recursive"], "true");
        assert_eq!(searches[0]["searchTerm"], "piano & strings");
        assert_eq!(searches[0]["limit"], "40");
    }
    for unoffered in [
        PICKER_ALBUM,
        "33333333333333333333333333333333",
        "../connection.json",
        "http://example.test/art",
    ] {
        assert_eq!(pin_art(&base, generation, unoffered).await.status(), 400);
    }
    assert_eq!(pin_art(&base, &json!("old"), offered).await.status(), 403);
    assert_eq!(pin_art(&base, generation, "current").await.status(), 409);
    let ids = cover_ids(&base).await;
    assert!(ids.is_empty());
    assert_eq!(fake.requests.load(Ordering::Relaxed), 0);
    let first: Value = pin_art(&base, generation, offered)
        .await
        .json()
        .await
        .unwrap();
    let index = art_root(temp.path()).join("index.json");
    let initial = played(&index);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let second: Value = pin_art(&base, generation, offered)
        .await
        .json()
        .await
        .unwrap();
    let ids = cover_ids(&base).await;
    assert_eq!(ids.len(), 1);
    assert_eq!(first, json!({"id":ids[0]}));
    assert_eq!(first, second);
    assert_ne!(ids[0], offered);
    assert!(!art_root(temp.path()).join("last-play.json").exists());
    upstream.abort();
    let response = art_get(&base, &format!("/{}/thumbnail", ids[0])).await;
    assert_eq!(response.headers()["content-type"], "image/jpeg");
    let bytes = response.bytes().await.unwrap();
    assert_eq!(
        image::guess_format(&bytes).unwrap(),
        image::ImageFormat::Jpeg
    );
    let thumb = image::load_from_memory(&bytes).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (160, 160));
    assert_eq!(art_get(&base, "/unknown/thumbnail").await.status(), 404);
    assert_eq!(played(&index), initial);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 1);
    assert_eq!(fake.playback.load(Ordering::Relaxed), 0);
    task.abort();
}

#[tokio::test]
async fn art_picker_limits_results_and_invalidates_offers_on_denial() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    let state = snapshot(&mut socket, ART_WAIT, |_| true).await;
    let generation = &state["artMode"]["generation"];
    let albums = search(&base, generation, &"é".repeat(120)).await;
    assert_eq!(albums.len(), 40);
    let offered = albums[0]["id"].as_str().unwrap();
    for (query, status) in [("offline", 502), ("denied", 403), ("blocked", 403)] {
        assert_eq!(
            command(
                &base,
                "art-search",
                json!({"query":query,"generation":generation})
            )
            .await
            .status(),
            status
        );
    }
    assert_eq!(fake.searches.lock().unwrap().len(), 3);
    assert_eq!(pin_art(&base, generation, offered).await.status(), 403);
    assert_eq!(art_get(&base, "/unknown/thumbnail").await.status(), 403);
    let denied = snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    assert_ne!(denied["artMode"]["generation"], *generation);
    view(&mut socket, json!("jellyfin")).await;
    let ready = snapshot(&mut socket, ART_WAIT, |s| s["status"] == "ready").await;
    let generation = &ready["artMode"]["generation"];
    assert_eq!(denied["artMode"]["generation"], *generation);
    assert_eq!(pin_art(&base, generation, offered).await.status(), 400);
    let albums = search(&base, generation, "unauthorized").await;
    assert_eq!(
        pin_art(&base, generation, albums[0]["id"].as_str().unwrap())
            .await
            .status(),
        403
    );
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_picker_can_pin_paused_current_and_live_art_401_blocks_the_cache() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.play("paused", "v1", true);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let state = repoll(&mut socket, "ready").await;
    let generation = &state["artMode"]["generation"];
    let collected = wait_for_cover(&base, "").await;
    let pinned: Value = pin_art(&base, generation, "current")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(pinned, json!({"id":collected}));
    assert_eq!(fake.requests.load(Ordering::Relaxed), 1);
    assert_eq!(fake.playback.load(Ordering::Relaxed), 0);
    let live = |s: &Value| {
        format!(
            "{base}{}",
            s["devices"][0]["playback"]["artworkUrl"].as_str().unwrap()
        )
    };
    // Keep collection busy so only the live artwork endpoint can see the 401.
    fake.play("other", "delayed", false);
    repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    fake.play("paused", "unauthorized", true);
    let next = repoll(&mut socket, "ready").await;
    assert_eq!(reqwest::get(live(&state)).await.unwrap().status(), 404);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    assert_eq!(reqwest::get(live(&next)).await.unwrap().status(), 404);
    assert_eq!(art_get(&base, "").await.status(), 403);
    snapshot(&mut socket, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_picker_queued_collector_cannot_replace_newer_pin() {
    pin_with_queued_play(false).await;
}

#[tokio::test]
async fn art_picker_queued_collector_cannot_replace_cache_hit_pin() {
    pin_with_queued_play(true).await;
}

async fn pin_with_queued_play(cached: bool) {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.play("b", "v2", false);
    if !cached {
        fake.session.lock().unwrap()[0]["NowPlayingItem"]["Type"] = json!("Movie");
    }
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let original = if cached {
        Some(wait_for_cover(&base, "").await)
    } else {
        None
    };
    fake.play("a", "delayed", false);
    fake.session.lock().unwrap()[0]["NowPlayingItem"]["AlbumId"] = json!("3".repeat(32));
    repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    fake.play("b", "v1", false);
    repoll(&mut socket, "ready").await;
    fake.play("b", "v2", true);
    let state = repoll(&mut socket, "ready").await;
    let pin = pin_art(&base, &state["artMode"]["generation"], "current").await;
    assert_eq!(pin.status(), 200);
    let pinned = pin.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    if let Some(original) = original {
        assert_eq!(pinned, original);
    }
    // Queue a barrier so we know both A and the older B have been processed.
    fake.play("c", "delayed", false);
    fake.session.lock().unwrap()[0]["NowPlayingItem"]["AlbumId"] = json!("4".repeat(32));
    repoll(&mut socket, "ready").await;
    fake.release.notify_one();
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    assert_eq!(art_get(&base, &format!("/{pinned}")).await.status(), 200);
    let ids = cover_ids(&base).await;
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&pinned));
    assert_eq!(fake.requests.load(Ordering::Relaxed), 3);
    // A subsequent play of B can still refresh its artwork.
    fake.play("b", "v3", false);
    repoll(&mut socket, "ready").await;
    fake.release.notify_one();
    timeout(ART_WAIT, async {
        while cover_ids(&base).await.contains(&pinned) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(cover_ids(&base).await.len(), 3);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_picker_pin_survives_a_concurrent_collector_download() {
    pin_during_collection(None, None).await;
}

#[tokio::test]
async fn art_picker_late_collector_cannot_replace_newer_revision() {
    pin_during_collection(None, Some("newer")).await;
}

#[tokio::test]
async fn art_picker_late_collector_cannot_replace_cache_hit_pin() {
    pin_during_collection(Some("cached"), Some("cached")).await;
}

async fn pin_during_collection(initial: Option<&str>, new_revision: Option<&str>) {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    fake.play("playing", initial.unwrap_or("slow-first"), false);
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let cached = if initial.is_some() {
        let cached = wait_for_cover(&base, "").await;
        fake.play("playing", "delayed", false);
        repoll(&mut socket, "ready").await;
        Some(cached)
    } else {
        None
    };
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    if let Some(revision) = new_revision {
        // This observation queues behind the outstanding collection; the pin must win.
        fake.play("playing", revision, true);
    }
    let state = repoll(&mut socket, "ready").await;
    let pinned: Value = pin_art(&base, &state["artMode"]["generation"], "current")
        .await
        .json()
        .await
        .unwrap();
    if let Some(cached) = cached {
        assert_eq!(pinned["id"], cached);
        assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    }
    fake.release.notify_one();
    // A different album always starts a fetch once the collector has handled the late response.
    fake.play("next", "delayed", false);
    fake.session.lock().unwrap()[0]["NowPlayingItem"]["AlbumId"] = json!("3".repeat(32));
    repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    assert_pinned_cover(&base, &pinned).await;
    task.abort();
    upstream.abort();
}

async fn assert_pinned_cover(base: &str, pinned: &Value) {
    let id = pinned["id"].as_str().unwrap();
    let response = art_get(base, &format!("/{id}")).await;
    assert_eq!(response.status(), 200);
    assert!(image::load_from_memory(&response.bytes().await.unwrap()).is_ok());
    assert_eq!(cover_ids(base).await, [id]);
}

#[tokio::test]
async fn art_picker_late_pin_cannot_replace_newer_revision() {
    pin_during_download("newer").await;
}

#[tokio::test]
async fn art_picker_late_pin_cannot_replace_cache_hit_pin() {
    pin_during_download("original").await;
}

async fn pin_during_download(revision: &str) {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    let state = snapshot(&mut socket, ART_WAIT, |_| true).await;
    let generation = &state["artMode"]["generation"];
    let original = search(&base, generation, "original").await;
    let original = pin_art(&base, generation, original[0]["id"].as_str().unwrap()).await;
    assert_eq!(original.status(), 200);
    let cached: Value = original.json().await.unwrap();
    let older = search(&base, generation, "delayed").await;
    let (late, pinned) = tokio::join!(
        pin_art(&base, generation, older[0]["id"].as_str().unwrap()),
        async {
            timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
            let newer = search(&base, generation, revision).await;
            let response = pin_art(&base, generation, newer[0]["id"].as_str().unwrap()).await;
            assert_eq!(response.status(), 200);
            let pinned: Value = response.json().await.unwrap();
            fake.release.notify_one();
            pinned
        }
    );
    if revision == "original" {
        assert_eq!(pinned, cached);
        assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    }
    assert_pinned_cover(&base, &pinned).await;
    assert_eq!(late.status(), 409);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_picker_eviction_does_not_supersede_a_pending_pin() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = pin_desk(&base).await;
    let id = wait_for_cover(&base, "").await;
    socket.close(None).await.unwrap();
    task.abort();
    let index = art_root(temp.path()).join("index.json");
    let mut covers: Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    covers[0]["played"] = json!(chrono::Utc::now().timestamp() - 2 * 86_400);
    std::fs::write(index, covers.to_string()).unwrap();

    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    let state = snapshot(&mut socket, ART_WAIT, |_| true).await;
    let generation = &state["artMode"]["generation"];
    assert_eq!(cover_ids(&base).await, [id]);
    let results = search(&base, generation, "delayed").await;
    let (pin, ()) = tokio::join!(
        pin_art(&base, generation, results[0]["id"].as_str().unwrap()),
        async {
            timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
            let prefs = json!({"automatic":false,"intervalSeconds":30,"maxAgeDays":1});
            assert_eq!(command(&base, "art-mode", prefs).await.status(), 200);
            assert!(cover_ids(&base).await.is_empty());
            fake.release.notify_one();
        }
    );
    assert_eq!(pin.status(), 200);
    assert_pinned_cover(&base, &pin.json().await.unwrap()).await;
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_picker_discards_in_flight_search_and_pin_on_connection_change() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, url, upstream) = art_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let mut socket = websocket(&base).await;
    let state = snapshot(&mut socket, ART_WAIT, |_| true).await;
    let generation = &state["artMode"]["generation"];
    let albums = search(&base, generation, "delayed").await;
    let offered = albums[0]["id"].as_str().unwrap();
    let (search, pin, next) = tokio::join!(
        command(
            &base,
            "art-search",
            json!({"query":"wait","generation":generation})
        ),
        pin_art(&base, generation, offered),
        async {
            timeout(ART_WAIT, fake.searching.notified()).await.unwrap();
            timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
            assert_eq!(
                command(&base, "setup", json!({"action":"start", "url":url}))
                    .await
                    .status(),
                200
            );
            let next = snapshot(&mut socket, Duration::from_secs(5), |s| {
                s["setup"]["state"] == "done"
            })
            .await;
            fake.resume_search.notify_one();
            fake.release.notify_one();
            next
        }
    );
    assert_eq!(search.status(), 403);
    assert_eq!(pin.status(), 403);
    assert_eq!(
        pin_art(&base, &next["artMode"]["generation"], offered)
            .await
            .status(),
        400
    );
    assert!(cover_ids(&base).await.is_empty());
    task.abort();
    upstream.abort();
}

fn library_album(id: &str, tag: &str) -> Value {
    json!({"Id":id,"Type":"MusicAlbum","Name":"Album","ImageTags":{"Primary":tag}})
}

fn page(items: Vec<Value>, total: usize) -> Value {
    json!({"Items":items,"TotalRecordCount":total})
}

async fn library_action(base: &str, generation: &Value, mut body: Value) {
    body["generation"] = generation.clone();
    assert_eq!(command(base, "art-library", body).await.status(), 200);
}

async fn library_state(base: &str, matches: impl Fn(&Value) -> bool) -> Value {
    snapshot(&mut websocket(base).await, ART_WAIT, |s| {
        matches(&s["artLibrary"])
    })
    .await
}

fn library_index(temp: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(art_root(temp).join("index.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn art_library_initial_incremental_pages_and_paused_playback_share_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    let album = library_album("22222222-2222-2222-2222-222222222222", "v1");
    let other = library_album("33333333333333333333333333333333", "v2");
    *fake.pages.lock().unwrap() = vec![
        (0, page(vec![album.clone(), album.clone()], 4)),
        (2, page(vec![album.clone(), other.clone()], 4)),
    ];
    let (base, task) = kiosk(temp.path(), false).await;
    let initial = library_state(&base, |s| s["state"] != "syncing" && s["processed"] == 4).await;
    let generation = &initial["artMode"]["generation"];
    let state = &initial["artLibrary"];
    assert_eq!(state["automatic"], true);
    assert_eq!(state["collectPlaying"], true);
    assert_eq!(state["count"], 2);
    assert_eq!(state["processed"], 4);
    assert_eq!(state["total"], 4);
    assert_eq!(state["state"], "partial");
    assert!(state["lastSync"].is_null());
    assert_eq!(state["limitBytes"], 2_000_000_000);
    assert!(state["bytes"].as_u64().unwrap() > 0);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    {
        let listings = fake.listings.lock().unwrap();
        assert_eq!(listings.len(), 2);
        for (q, start) in listings.iter().zip(["0", "2"]) {
            assert_eq!(q["userId"], "listener");
            assert_eq!(q["includeItemTypes"], "MusicAlbum");
            assert_eq!(q["recursive"], "true");
            assert_eq!(q["limit"], "100");
            assert_eq!(q["startIndex"], start);
            assert!(q["imageTypes"].is_null());
        }
    }
    fake.play("track", "v1", true);
    let _socket = pin_desk(&base).await;
    timeout(ART_WAIT, async {
        while !art_root(temp.path()).join("last-play.json").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    *fake.pages.lock().unwrap() = vec![(0, page(vec![album], 2)), (1, page(vec![other], 2))];
    library_action(&base, generation, json!({"action":"sync"})).await;
    library_state(&base, |s| {
        s["state"] == "idle" && s["lastSync"].is_u64() && fake.listings.lock().unwrap().len() >= 4
    })
    .await;
    let second_run_image_requests = fake.requests.load(Ordering::Relaxed) - 2;
    assert_eq!(second_run_image_requests, 0);
    fake.pages.lock().unwrap()[1].1["Items"][0]["ImageTags"]["Primary"] = json!("v3");
    library_action(&base, generation, json!({"action":"sync"})).await;
    library_state(&base, |s| {
        s["state"] == "idle" && fake.listings.lock().unwrap().len() >= 6
    })
    .await;
    assert_eq!(fake.requests.load(Ordering::Relaxed), 3);
    assert_eq!(fake.playback.load(Ordering::Relaxed), 0);
    assert!(
        library_index(temp.path())["covers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["played"] == 0)
    );
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_sync_repairs_a_rejected_jpeg_without_a_tag_change() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    *fake.pages.lock().unwrap() = vec![(0, page(vec![library_album(PICKER_ALBUM, "tiny")], 1))];
    let (base, task) = kiosk(temp.path(), false).await;
    let done = library_state(&base, |s| s["lastSync"].is_u64()).await;
    let id = cover_ids(&base).await.remove(0);
    let path = art_root(temp.path()).join(format!("{id}.jpg"));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] = 0;
    std::fs::write(path, bytes).unwrap();
    assert_eq!(art_get(&base, &format!("/{id}")).await.status(), 404);
    assert!(cover_ids(&base).await.is_empty());
    library_action(
        &base,
        &done["artMode"]["generation"],
        json!({"action":"sync"}),
    )
    .await;
    let repaired = wait_for_cover(&base, &id).await;
    assert_eq!(art_get(&base, &format!("/{repaired}")).await.status(), 200);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_partial_pages_no_reconcile_restart_resumes_and_401_denies() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    let first = library_album(PICKER_ALBUM, "v1");
    let other = library_album("33333333333333333333333333333333", "v1");
    *fake.pages.lock().unwrap() = vec![(0, page(vec![first.clone()], 2)), (1, json!(503))];
    let (base, task) = kiosk(temp.path(), false).await;
    let partial = library_state(&base, |s| s["state"] == "partial").await;
    assert_eq!(partial["artLibrary"]["count"], 1);
    assert!(partial["artLibrary"]["lastSync"].is_null());
    task.abort();
    let _ = task.await;
    fake.pages.lock().unwrap()[1].1 = page(vec![other.clone()], 2);
    let (base, task) = kiosk(temp.path(), false).await;
    let done = library_state(&base, |s| s["lastSync"].is_u64()).await;
    let generation = &done["artMode"]["generation"];
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    for broken in [
        json!(500),
        page(vec![other.clone()], 2),
        page(vec![], 2),
        page(vec![json!({"Id":"../bad"})], 2),
    ] {
        *fake.pages.lock().unwrap() = vec![(0, page(vec![other.clone()], 2)), (1, broken)];
        library_action(&base, generation, json!({"action":"sync"})).await;
        library_state(&base, |s| s["state"] == "partial").await;
        assert_eq!(
            library_index(temp.path())["confirmed"][PICKER_ALBUM],
            Value::Null
        );
        assert!(
            library_index(temp.path())["covers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["member"] == true)
        );
    }
    *fake.pages.lock().unwrap() = vec![(0, json!(401))];
    library_action(&base, generation, json!({"action":"sync"})).await;
    snapshot(&mut websocket(&base).await, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_overlapping_pages_cannot_remove_a_member_even_with_correct_offsets() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    let albums: Vec<_> = (1..=4)
        .map(|i| library_album(&format!("{i:032x}"), "tiny"))
        .collect();
    let mut second = page(albums[2..].to_vec(), 4);
    second["StartIndex"] = json!(2);
    *fake.pages.lock().unwrap() = vec![(0, page(albums[..2].to_vec(), 4)), (2, second)];
    let (base, task) = kiosk(temp.path(), false).await;
    let done = library_state(&base, |s| s["lastSync"].is_u64()).await;
    let before = library_index(temp.path());
    assert_eq!(before["confirmed"].as_object().unwrap().len(), 4);
    // [A,B] + [B,C] includes a new ID and reaches the reported total, but skips D.
    let mut overlap = page(albums[1..3].to_vec(), 4);
    overlap["StartIndex"] = json!(1);
    fake.pages.lock().unwrap()[1].1 = overlap;
    library_action(
        &base,
        &done["artMode"]["generation"],
        json!({"action":"sync"}),
    )
    .await;
    let stopped = library_state(&base, |s| s["state"] != "syncing").await;
    assert_eq!(stopped["artLibrary"]["state"], "partial");
    assert_eq!(stopped["artLibrary"]["processed"], 2);
    assert_eq!(
        stopped["artLibrary"]["lastSync"],
        done["artLibrary"]["lastSync"]
    );
    assert_eq!(library_index(temp.path()), before);
    fake.pages.lock().unwrap()[1].1["StartIndex"] = json!(2);
    library_action(
        &base,
        &done["artMode"]["generation"],
        json!({"action":"sync"}),
    )
    .await;
    let stopped = library_state(&base, |s| s["state"] != "syncing").await;
    assert_eq!(stopped["artLibrary"]["processed"], 4);
    assert_eq!(stopped["artLibrary"]["state"], "partial");
    assert_eq!(
        stopped["artLibrary"]["lastSync"],
        done["artLibrary"]["lastSync"]
    );
    assert_eq!(library_index(temp.path()), before);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_set_switch_merges_under_lock_and_returns_the_committed_revision() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    *fake.pages.lock().unwrap() = vec![(0, page(vec![], 0))];
    let (base, task) = kiosk(temp.path(), false).await;
    let state = library_state(&base, |_| true).await;
    let generation = &state["artMode"]["generation"];
    let set = |name: &str| {
        command(
            &base,
            "art-library",
            json!({"action":"setSwitch","generation":generation,"name":name,"enabled":false}),
        )
    };
    let (a, b) = tokio::join!(set("automatic"), set("collectPlaying"));
    assert_eq!(a.status(), 200);
    assert_eq!(b.status(), 200);
    let mut replies = [
        a.json::<Value>().await.unwrap(),
        b.json::<Value>().await.unwrap(),
    ];
    replies.sort_by_key(|s| s["switchRevision"].as_u64().unwrap());
    assert_eq!(replies[0]["switchRevision"], 1);
    assert_ne!(replies[0]["automatic"], replies[0]["collectPlaying"]);
    assert_eq!(
        replies[1],
        json!({"ok":true,"switchRevision":2,"automatic":false,"collectPlaying":false})
    );
    let state = library_state(&base, |_| true).await;
    assert_eq!(state["artLibrary"]["switchRevision"], 2);
    assert_eq!(state["artLibrary"]["automatic"], false);
    assert_eq!(state["artLibrary"]["collectPlaying"], false);
    assert_eq!(set("unknown").await.status(), 400);
    assert_eq!(
        command(
            &base,
            "art-library",
            json!({"action":"setSwitch","generation":"stale","name":"automatic","enabled":true})
        )
        .await
        .status(),
        403
    );
    library_action(
        &base,
        generation,
        json!({"action":"configure","automatic":false,"collectPlaying":true}),
    )
    .await;
    let state = library_state(&base, |_| true).await;
    assert_eq!(state["artLibrary"]["switchRevision"], 3);
    assert_eq!(state["artLibrary"]["collectPlaying"], true);
    task.abort();
    let _ = task.await;
    let (base, task) = kiosk(temp.path(), false).await;
    let restored = library_state(&base, |_| true).await;
    assert_eq!(restored["artLibrary"]["switchRevision"], 3);
    assert_eq!(restored["artLibrary"]["automatic"], false);
    assert_eq!(restored["artLibrary"]["collectPlaying"], true);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_clear_cancels_import_and_collection_and_persists_switches() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    *fake.pages.lock().unwrap() = vec![(0, page(vec![library_album(PICKER_ALBUM, "delayed")], 1))];
    let (base, task) = kiosk(temp.path(), false).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    let mut socket = pin_desk(&base).await;
    wait_for_cover(&base, "").await;
    let state = library_state(&base, |s| s["count"] == 1).await;
    let generation = &state["artMode"]["generation"];
    fake.play("second", "delayed", true);
    repoll(&mut socket, "ready").await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    library_action(&base, generation, json!({"action":"clear"})).await;
    fake.release.notify_waiters();
    assert_eq!(
        command(
            &base,
            "art-library",
            json!({"action":"sync","generation":generation})
        )
        .await
        .status(),
        403
    );
    let cleared = library_state(&base, |s| {
        s["automatic"] == false && s["collectPlaying"] == false && s["count"] == 0
    })
    .await;
    assert!(cleared["artLibrary"]["lastSync"].is_null());
    assert!(!art_root(temp.path()).join("last-play.json").exists());
    assert!(cover_ids(&base).await.is_empty());
    task.abort();
    let _ = task.await;
    let (base, task) = kiosk(temp.path(), false).await;
    let state = library_state(&base, |s| {
        s["automatic"] == false && s["collectPlaying"] == false
    })
    .await;
    let generation = &state["artMode"]["generation"];
    assert!(cover_ids(&base).await.is_empty());
    assert_eq!(
        command(
            &base,
            "art-library",
            json!({"action":"configure","automatic":true,"generation":generation})
        )
        .await
        .status(),
        400
    );
    fake.play("third", "v3", true);
    let _socket = pin_desk(&base).await;
    library_action(
        &base,
        generation,
        json!({"action":"configure","automatic":false,"collectPlaying":true}),
    )
    .await;
    wait_for_cover(&base, "").await;
    assert_eq!(fake.listings.lock().unwrap().len(), 1);
    assert_eq!(fake.playback.load(Ordering::Relaxed), 0);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_pin_wins_and_disable_cancels_delayed_bulk() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    *fake.pages.lock().unwrap() = vec![(0, page(vec![library_album(PICKER_ALBUM, "delayed")], 1))];
    let (base, task) = kiosk(temp.path(), false).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    let state = library_state(&base, |s| s["state"] == "syncing").await;
    let generation = &state["artMode"]["generation"];
    let albums = search(&base, generation, "pinned").await;
    let pinned: Value = pin_art(&base, generation, albums[0]["id"].as_str().unwrap())
        .await
        .json()
        .await
        .unwrap();
    fake.release.notify_one();
    library_state(&base, |s| s["lastSync"].is_u64()).await;
    assert_pinned_cover(&base, &pinned).await;
    library_action(&base, generation, json!({"action":"sync"})).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    library_action(
        &base,
        generation,
        json!({"action":"configure","automatic":false,"collectPlaying":false}),
    )
    .await;
    fake.release.notify_one();
    fake.pages.lock().unwrap().clear();
    library_action(&base, generation, json!({"action":"sync"})).await;
    library_state(&base, |s| {
        s["state"] == "idle" && fake.listings.lock().unwrap().len() >= 3
    })
    .await;
    assert_pinned_cover(&base, &pinned).await;
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_connection_replacement_discards_old_download() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, url, upstream) = library_server(temp.path()).await;
    *fake.pages.lock().unwrap() = vec![(0, page(vec![library_album(PICKER_ALBUM, "delayed")], 1))];
    let (base, task) = kiosk(temp.path(), false).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    fake.pages.lock().unwrap().clear();
    let old_root = art_root(temp.path());
    assert_eq!(
        command(&base, "setup", json!({"action":"start","url":url}))
            .await
            .status(),
        200
    );
    snapshot(&mut websocket(&base).await, Duration::from_secs(5), |s| {
        s["setup"]["state"] == "done"
    })
    .await;
    fake.release.notify_one();
    library_state(&base, |s| s["lastSync"].is_u64()).await;
    assert!(!old_root.exists());
    assert!(cover_ids(&base).await.is_empty());
    assert_eq!(fake.listings.lock().unwrap()[1]["userId"], "other");
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_yields_and_skips_album_collected_after_page_arrived() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    *fake.pages.lock().unwrap() = vec![(
        0,
        page(
            vec![
                library_album("33333333333333333333333333333333", "delayed"),
                library_album(PICKER_ALBUM, "v1"),
            ],
            2,
        ),
    )];
    let (base, task) = kiosk(temp.path(), false).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    let _socket = pin_desk(&base).await;
    wait_for_cover(&base, "").await;
    fake.release.notify_one();
    library_state(&base, |s| s["lastSync"].is_u64()).await;
    assert_eq!(fake.requests.load(Ordering::Relaxed), 2);
    assert_eq!(cover_ids(&base).await.len(), 2);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_interrupted_batch_resumes_and_completed_listing_survives_restart() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    let mut items: Vec<_> = (1..=16)
        .map(|i| library_album(&format!("{i:032x}"), "tiny"))
        .collect();
    items.push(library_album(PICKER_ALBUM, "delayed"));
    items.push(library_album("33333333333333333333333333333333", ""));
    *fake.pages.lock().unwrap() = vec![(0, page(items, 18))];
    let (base, task) = kiosk(temp.path(), false).await;
    timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
    assert_eq!(cover_ids(&base).await.len(), 16);
    let state = library_state(&base, |s| s["state"] == "syncing").await;
    library_action(
        &base,
        &state["artMode"]["generation"],
        json!({"action":"sync"}),
    )
    .await;
    task.abort();
    let _ = task.await;
    fake.pages.lock().unwrap()[0].1["Items"][16]["ImageTags"]["Primary"] = json!("tiny");
    let (base, task) = kiosk(temp.path(), false).await;
    let done = library_state(&base, |s| s["state"] == "partial" && s["lastSync"].is_u64()).await;
    assert_eq!(done["artLibrary"]["failed"], 1);
    assert_eq!(done["artLibrary"]["count"], 17);
    assert_eq!(fake.requests.load(Ordering::Relaxed), 18);
    assert_eq!(fake.listings.lock().unwrap().len(), 2);
    task.abort();
    let _ = task.await;
    let (base, task) = kiosk(temp.path(), false).await;
    let reopened = library_state(&base, |_| true).await;
    assert_eq!(reopened["artLibrary"], done["artLibrary"]);
    assert_eq!(fake.listings.lock().unwrap().len(), 2);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn art_library_failed_refresh_keeps_cover_image_401_revokes_and_clear_cancels_pin() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = library_server(temp.path()).await;
    let prefs = json!({"automatic":true,"intervalSeconds":180,"maxAgeDays":90});
    std::fs::write(temp.path().join("art-mode.json"), prefs.to_string()).unwrap();
    *fake.pages.lock().unwrap() = vec![(0, page(vec![library_album(PICKER_ALBUM, "tiny")], 1))];
    let (base, task) = kiosk(temp.path(), false).await;
    let state = library_state(&base, |s| s["lastSync"].is_u64()).await;
    let generation = &state["artMode"]["generation"];
    let ids = cover_ids(&base).await;
    fake.fail_first.store(true, Ordering::Relaxed);
    fake.pages.lock().unwrap()[0].1["Items"][0]["ImageTags"]["Primary"] = json!("new");
    library_action(&base, generation, json!({"action":"sync"})).await;
    library_state(&base, |s| s["state"] == "partial" && s["failed"] == 1).await;
    assert_eq!(cover_ids(&base).await, ids);
    let offers = search(&base, generation, "delayed").await;
    let (response, ()) = tokio::join!(
        pin_art(&base, generation, offers[0]["id"].as_str().unwrap()),
        async {
            timeout(ART_WAIT, fake.delayed.notified()).await.unwrap();
            library_action(&base, generation, json!({"action":"clear"})).await;
            fake.release.notify_one();
        }
    );
    assert_eq!(response.status(), 403);
    assert!(cover_ids(&base).await.is_empty());
    let state = library_state(&base, |s| s["automatic"] == false).await;
    assert_eq!(state["artMode"]["intervalSeconds"], 180);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("art-mode.json")).unwrap(),
        prefs.to_string()
    );
    fake.pages.lock().unwrap()[0].1["Items"][0]["ImageTags"]["Primary"] = json!("unauthorized");
    library_action(
        &base,
        &state["artMode"]["generation"],
        json!({"action":"sync"}),
    )
    .await;
    snapshot(&mut websocket(&base).await, ART_WAIT, |s| {
        s["artMode"]["available"] == false
    })
    .await;
    assert_eq!(art_get(&base, "").await.status(), 403);
    task.abort();
    upstream.abort();
}

async fn photo_state(base: &str) -> Value {
    snapshot(&mut websocket(base).await, ART_WAIT, |_| true).await
}

fn photo_options(state: &Value, source: &str, library: &str) -> Value {
    json!({"slideshow":true,"source":source,"libraryId":library,"secondHand":false,
        "generation":state["atAGlance"]["generation"]})
}

async fn photo_get(base: &str, state: &Value, suffix: &str, validate: bool) -> reqwest::Response {
    let generation = state["atAGlance"]["generation"].as_str().unwrap();
    let check = if validate { "&validate=1" } else { "" };
    let result = reqwest::get(format!(
        "{base}/api/photos{suffix}?generation={generation}{check}"
    ))
    .await
    .unwrap();
    assert_eq!(result.headers()["cache-control"], "no-store");
    result
}

#[tokio::test]
async fn photos_preferences_migrate_legacy_idle_and_roundtrip_without_jellyfin() {
    let temp = tempfile::tempdir().unwrap();
    let old = json!({"automatic":true,"intervalSeconds":180,"maxAgeDays":123});
    std::fs::write(temp.path().join("art-mode.json"), old.to_string()).unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    let initial = photo_state(&base).await;
    assert_eq!(initial["artMode"]["idleMode"], "art");
    assert_eq!(initial["artMode"]["intervalSeconds"], 180);
    let defaults = &initial["atAGlance"];
    assert_eq!(defaults["source"], "local");
    assert_eq!(defaults["slideshow"], false);
    assert_eq!(defaults["secondHand"], false);
    assert_eq!(defaults["libraryId"], "");
    assert!(
        defaults["folder"]
            .as_str()
            .unwrap()
            .ends_with("Pictures/PeekBead")
    );
    let mut explicit = old.clone();
    explicit["idleMode"] = json!("glance");
    assert_eq!(command(&base, "art-mode", explicit).await.status(), 200);
    let unrelated = json!({"automatic":false,"intervalSeconds":120,"maxAgeDays":123});
    assert_eq!(
        command(&base, "art-mode", unrelated.clone()).await.status(),
        200
    );
    let local = photo_options(&initial, "local", "");
    for (key, invalid) in [
        ("folder", json!("/")),
        ("source", json!("remote")),
        ("secondHand", json!(1)),
        ("libraryId", json!("../private")),
    ] {
        let mut bad = local.clone();
        bad[key] = invalid;
        assert_eq!(command(&base, "at-a-glance", bad).await.status(), 400);
    }
    assert_eq!(
        command(&base, "at-a-glance", local.clone()).await.status(),
        200
    );
    let enabled = photo_state(&base).await;
    assert_ne!(enabled["atAGlance"]["generation"], defaults["generation"]);
    assert_eq!(command(&base, "at-a-glance", local).await.status(), 409);
    let mut seconds = photo_options(&enabled, "local", "");
    seconds["secondHand"] = json!(true);
    assert_eq!(command(&base, "at-a-glance", seconds).await.status(), 200);
    assert_eq!(
        photo_state(&base).await["atAGlance"]["generation"],
        enabled["atAGlance"]["generation"]
    );
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    let restarted = photo_state(&base).await;
    assert_eq!(restarted["artMode"]["idleMode"], "glance");
    assert_eq!(restarted["artMode"]["automatic"], false);
    assert_eq!(restarted["artMode"]["intervalSeconds"], 120);
    assert_eq!(restarted["artMode"]["maxAgeDays"], 123);
    assert_eq!(restarted["atAGlance"]["secondHand"], true);
    assert_eq!(restarted["atAGlance"]["slideshow"], true);
    assert_eq!(restarted["atAGlance"]["source"], "local");
    assert_ne!(
        restarted["atAGlance"]["generation"],
        enabled["atAGlance"]["generation"]
    );
    assert_eq!(photo_get(&base, &enabled, "", false).await.status(), 409);
    assert_eq!(command(&base, "art-mode", old).await.status(), 200);
    assert_eq!(photo_state(&base).await["artMode"]["idleMode"], "art");
    assert_eq!(command(&base, "art-mode", unrelated).await.status(), 200);
    assert_eq!(photo_state(&base).await["artMode"]["idleMode"], "off");
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn photos_local_only_regular_files_opaque_fitted_no_store_and_source_scoped() {
    use std::{fs, os::unix::fs::symlink};
    let temp = tempfile::tempdir().unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    let initial = photo_state(&base).await;
    assert_eq!(
        command(&base, "at-a-glance", photo_options(&initial, "local", ""))
            .await
            .status(),
        200
    );
    let local = photo_state(&base).await;
    let folder = temp.path().join("Pictures/PeekBead");
    assert_eq!(
        Path::new(local["atAGlance"]["folder"].as_str().unwrap()),
        folder
    );
    let absent = photo_get(&base, &local, "", false).await;
    assert_eq!(absent.status(), 404);
    assert!(absent.json::<Value>().await.unwrap()["error"].is_string());
    fs::create_dir_all(folder.join("nested")).unwrap();
    let private = temp.path().join("private.png");
    image::RgbImage::new(600, 300).save(&private).unwrap();
    symlink(&private, folder.join("link.png")).unwrap();
    fs::copy(&private, folder.join("nested/hidden.jpg")).unwrap();
    fs::copy(&private, folder.join("other.gif")).unwrap();
    assert_eq!(
        photo_get(&base, &local, "", false)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!([])
    );
    let file = folder.join("holiday.PNG");
    fs::copy(&private, &file).unwrap();
    let ids: Vec<String> = photo_get(&base, &local, "", false)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ids.len(), 1);
    assert!(!ids[0].contains("holiday"));
    let path = format!("/{}", ids[0]);
    let image = photo_get(&base, &local, &path, false).await;
    assert_eq!(image.headers()["content-type"], "image/jpeg");
    let decoded = image::load_from_memory(&image.bytes().await.unwrap()).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (218, 109));
    assert_eq!(
        photo_get(&base, &local, "/holiday.PNG", false)
            .await
            .status(),
        404
    );
    fs::File::create(&file)
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    assert_eq!(photo_get(&base, &local, &path, false).await.status(), 422);
    fs::write(&file, b"broken").unwrap();
    assert_eq!(photo_get(&base, &local, &path, false).await.status(), 422);
    fs::remove_file(&file).unwrap();
    symlink(&private, &file).unwrap();
    assert_eq!(photo_get(&base, &local, &path, false).await.status(), 404);
    fs::rename(&folder, temp.path().join("moved")).unwrap();
    symlink(temp.path(), &folder).unwrap();
    assert_eq!(photo_get(&base, &local, "", false).await.status(), 404);
    let url = format!(
        "{base}/api/photos?generation={}",
        local["atAGlance"]["generation"].as_str().unwrap()
    );
    assert_eq!(
        reqwest::Client::new()
            .get(url)
            .header("origin", "https://example.org")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        command(&base, "at-a-glance", photo_options(&local, "covers", ""))
            .await
            .status(),
        200
    );
    let covers = photo_state(&base).await;
    assert_eq!(photo_get(&base, &local, &path, false).await.status(), 409);
    assert_eq!(photo_get(&base, &covers, &path, false).await.status(), 404);
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn photos_local_replacement_and_repair_change_only_the_revised_id() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let (base, task) = kiosk(temp.path(), false).await;
    let state = photo_state(&base).await;
    let folder = temp.path().join("Pictures/PeekBead");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join("holiday.png");
    image::RgbImage::new(32, 16).save(&file).unwrap();
    let list = || async {
        photo_get(&base, &state, "", false)
            .await
            .json::<Vec<String>>()
            .await
            .unwrap()
    };
    let original = list().await;
    assert_eq!(original.len(), 1);
    assert_eq!(list().await, original);
    let replacement = temp.path().join("new.png");
    image::RgbImage::new(16, 32).save(&replacement).unwrap();
    fs::rename(&replacement, &file).unwrap();
    let replaced = list().await;
    assert_ne!(replaced, original);
    assert_eq!(
        photo_get(&base, &state, &format!("/{}", original[0]), false)
            .await
            .status(),
        404
    );
    let bytes = photo_get(&base, &state, &format!("/{}", replaced[0]), false)
        .await
        .bytes()
        .await
        .unwrap();
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 16);
    let broken = folder.join("broken.png");
    fs::write(&broken, b"broken").unwrap();
    let damaged = list().await;
    let bad = damaged.iter().find(|id| !replaced.contains(id)).unwrap();
    assert_eq!(
        photo_get(&base, &state, &format!("/{bad}"), false)
            .await
            .status(),
        422
    );
    image::RgbImage::new(2, 2).save(&broken).unwrap();
    let repaired = list().await;
    assert_eq!(repaired.len(), 2);
    assert!(repaired.contains(&replaced[0]));
    assert!(!repaired.contains(bad));
    let fixed = repaired.iter().find(|id| !replaced.contains(id)).unwrap();
    assert_eq!(
        photo_get(&base, &state, &format!("/{fixed}"), false)
            .await
            .status(),
        200
    );
    task.abort();
}

const PHOTO_LIBRARY: &str = "11111111111111111111111111111111";
const PHOTO: &str = "22222222222222222222222222222222";
const OTHER_PHOTO: &str = "33333333333333333333333333333333";

#[derive(Default)]
struct PhotoServer {
    pages: AtomicUsize,
    checks: AtomicUsize,
    missing_primary: AtomicBool,
    delay_page: AtomicBool,
    single: AtomicBool,
    hidden: AtomicBool,
    denied: AtomicBool,
    removed: AtomicBool,
    images: AtomicUsize,
    delay: AtomicBool,
    started: Notify,
    release: Notify,
}

async fn photo_server(temp: &Path) -> (Arc<PhotoServer>, String, JoinHandle<()>) {
    let upstream = listener().await;
    let url = format!("http://{}", upstream.local_addr().unwrap());
    let fake = Arc::new(PhotoServer::default());
    let server = Router::new()
        .route("/UserViews", get(|State(fake):State<Arc<PhotoServer>>, headers:HeaderMap, Query(q):Query<Value>| async move {
            assert!(headers["authorization"].to_str().unwrap().contains("test-token"));
            assert_eq!(q["userId"],"listener");
            if fake.denied.load(Ordering::Relaxed) { return Err(StatusCode::UNAUTHORIZED); }
            let mut items = vec![json!({"Id":OTHER_PHOTO,"Name":"Audio","CollectionType":"music"})];
            if !fake.hidden.load(Ordering::Relaxed) {
                items.push(json!({"Id":PHOTO_LIBRARY,"Name":"Home","CollectionType":"homevideos"}));
            }
            Ok(Json(json!({"Items":items})))
        }))
        .route("/Items",get(|State(fake):State<Arc<PhotoServer>>,Query(q):Query<Value>| async move {
            if q["includeItemTypes"] != "Photo" { return Json(page(vec![],0)); }
            assert_eq!(q["parentId"],PHOTO_LIBRARY);
            assert_eq!(q["userId"],"listener");
            assert_eq!(q["recursive"],"true");
            if q["ids"].is_string() {
                fake.checks.fetch_add(1, Ordering::Relaxed);
            } else {
                fake.pages.fetch_add(1, Ordering::Relaxed);
                if q["startIndex"] == "1" && fake.delay_page.swap(false, Ordering::Relaxed) {
                    fake.started.notify_one();
                    fake.release.notified().await;
                }
            }
            if fake.removed.load(Ordering::Relaxed) { return Json(page(vec![],0)); }
            let (id,total) = if let Some(id) = q["ids"].as_str() {
                (id,1)
            } else if fake.single.load(Ordering::Relaxed) { (PHOTO,1) }
            else if q["startIndex"] == "0" { (PHOTO,2) } else { assert_eq!(q["startIndex"],"1"); (OTHER_PHOTO,2) };
            Json(page(vec![json!({"Id":id,"Type":"Photo"})],total))
        }))
        .route("/Items/{id}/Images/Primary", get(|State(fake):State<Arc<PhotoServer>>,axum::extract::Path(id):axum::extract::Path<String>,Query(q):Query<Value>| async move {
            assert_eq!(q["maxWidth"],"218");
            assert_eq!(q["maxHeight"],"324");
            fake.images.fetch_add(1,Ordering::Relaxed);
            if fake.delay.swap(false,Ordering::Relaxed) { fake.started.notify_one(); fake.release.notified().await; }
            if id == OTHER_PHOTO && fake.missing_primary.load(Ordering::Relaxed) { return Err(StatusCode::NOT_FOUND); }
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(100,400).write_to(&mut png,image::ImageFormat::Png).unwrap();
            Ok(([("content-type","image/png")],png.into_inner()))
        }))
        .route("/QuickConnect/Initiate", post(|| async { Json(json!({"Secret":"secret","Code":"123456"})) }))
        .route("/QuickConnect/Connect", get(|| async { Json(json!({"Authenticated":true})) }))
        .route("/Users/AuthenticateWithQuickConnect", post(|| async {
            Json(json!({"AccessToken":"new-token", "User":{"Id":"other", "Policy":{"IsAdministrator":false}}}))
        }))
        .with_state(fake.clone());
    let task = tokio::spawn(async move { axum::serve(upstream, server).await.unwrap() });
    std::fs::write(
        temp.join("connection.json"),
        json!({"url":url,"device_id":"peekbead","token":"test-token","user_id":"listener"})
            .to_string(),
    )
    .unwrap();
    (fake, url, task)
}

#[tokio::test]
async fn photos_jellyfin_missing_primary_rechecks_before_skipping_or_revoking() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = photo_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let initial = photo_state(&base).await;
    let options = photo_options(&initial, "jellyfin", PHOTO_LIBRARY);
    assert_eq!(command(&base, "at-a-glance", options).await.status(), 200);
    let active = photo_state(&base).await;
    let ids = photo_get(&base, &active, "", false)
        .await
        .json::<Vec<String>>()
        .await
        .unwrap();
    assert_eq!(ids.len(), 2);
    fake.missing_primary.store(true, Ordering::Relaxed);
    let mut missing = None;
    let mut good = None;
    for id in ids {
        let path = format!("/{id}");
        match photo_get(&base, &active, &path, false).await.status() {
            StatusCode::OK => good = Some(path),
            StatusCode::UNPROCESSABLE_ENTITY => missing = Some(path),
            status => panic!("unexpected primary status {status}"),
        }
    }
    let good = good.unwrap();
    let missing = missing.unwrap();
    assert_eq!(fake.checks.load(Ordering::Relaxed), 3);
    assert_eq!(photo_get(&base, &active, &good, true).await.status(), 204);
    assert_eq!(fake.pages.load(Ordering::Relaxed), 2);
    // A removal between the first membership check and the 404 must still revoke.
    fake.delay.store(true, Ordering::Relaxed);
    let pending = photo_get(&base, &active, &missing, false);
    tokio::pin!(pending);
    tokio::select! {
        _ = &mut pending => panic!("expected pending image"),
        started = timeout(ART_WAIT, fake.started.notified()) => started.unwrap(),
    }
    fake.removed.store(true, Ordering::Relaxed);
    fake.release.notify_one();
    assert_eq!(pending.await.status(), 404);
    assert_eq!(photo_get(&base, &active, &good, true).await.status(), 409);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn photos_jellyfin_pages_validate_item_and_library_before_serving() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = photo_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let initial = photo_state(&base).await;
    assert_eq!(
        photo_get(&base, &initial, "/libraries", false)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!([{"id":PHOTO_LIBRARY,"name":"Home"}])
    );
    assert_eq!(
        command(
            &base,
            "at-a-glance",
            photo_options(&initial, "jellyfin", OTHER_PHOTO)
        )
        .await
        .status(),
        403
    );
    assert_eq!(
        command(
            &base,
            "at-a-glance",
            photo_options(&initial, "jellyfin", PHOTO_LIBRARY)
        )
        .await
        .status(),
        200
    );
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    let active = photo_state(&base).await;
    assert_eq!(active["atAGlance"]["libraryId"], PHOTO_LIBRARY);
    let ids: Vec<String> = photo_get(&base, &active, "", false)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert!(!ids.contains(&PHOTO.to_owned()));
    assert_eq!(fake.images.load(Ordering::Relaxed), 0);
    let path = format!("/{}", ids[1]);
    let response = photo_get(&base, &active, &path, false).await;
    let image = image::load_from_memory(&response.bytes().await.unwrap()).unwrap();
    assert_eq!((image.width(), image.height()), (81, 324));
    assert_eq!(photo_get(&base, &active, &path, true).await.status(), 204);
    assert_eq!(fake.images.load(Ordering::Relaxed), 1);
    assert_eq!(fake.pages.load(Ordering::Relaxed), 2);
    fake.delay_page.store(true, Ordering::Relaxed);
    let listing = photo_get(&base, &active, "", false);
    tokio::pin!(listing);
    tokio::select! {
        _ = &mut listing => panic!("expected delayed second page"),
        started = timeout(ART_WAIT, fake.started.notified()) => started.unwrap(),
    }
    let check = timeout(ART_WAIT, photo_get(&base, &active, &path, true))
        .await
        .unwrap();
    assert_eq!(check.status(), 204);
    assert_eq!(fake.pages.load(Ordering::Relaxed), 4);
    fake.release.notify_one();
    assert_eq!(listing.await.status(), 200);
    fake.removed.store(true, Ordering::Relaxed);
    assert_eq!(photo_get(&base, &active, &path, true).await.status(), 404);
    fake.removed.store(false, Ordering::Relaxed);
    assert_eq!(photo_get(&base, &active, &path, false).await.status(), 409);
    let active = photo_state(&base).await;
    let ids: Vec<String> = photo_get(&base, &active, "", false)
        .await
        .json()
        .await
        .unwrap();
    let path = format!("/{}", ids[0]);
    fake.delay.store(true, Ordering::Relaxed);
    let pending = photo_get(&base, &active, &path, false);
    tokio::pin!(pending);
    tokio::select! {
        _ = &mut pending => panic!("expected pending image"),
        started = timeout(ART_WAIT, fake.started.notified()) => started.unwrap(),
    }
    fake.hidden.store(true, Ordering::Relaxed);
    assert_eq!(photo_get(&base, &active, &path, true).await.status(), 403);
    fake.release.notify_one();
    assert_eq!(pending.await.status(), 409);
    let active = photo_state(&base).await;
    assert_eq!(photo_get(&base, &active, "", false).await.status(), 403);
    fake.hidden.store(false, Ordering::Relaxed);
    assert_eq!(photo_get(&base, &active, "", false).await.status(), 200);
    fake.denied.store(true, Ordering::Relaxed);
    assert_eq!(
        photo_get(&base, &active, "/libraries", false)
            .await
            .status(),
        401
    );
    let denied = photo_state(&base).await;
    assert_ne!(
        denied["atAGlance"]["generation"],
        active["atAGlance"]["generation"]
    );
    assert_eq!(denied["artMode"]["available"], false);
    assert_eq!(fake.images.load(Ordering::Relaxed), 2);
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn photos_replacement_forgets_library_and_rejects_inflight_image_and_stale_save() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, url, upstream) = photo_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let initial = photo_state(&base).await;
    assert_eq!(
        command(
            &base,
            "at-a-glance",
            photo_options(&initial, "jellyfin", PHOTO_LIBRARY)
        )
        .await
        .status(),
        200
    );
    let active = photo_state(&base).await;
    let ids: Vec<String> = photo_get(&base, &active, "", false)
        .await
        .json()
        .await
        .unwrap();
    let path = format!("/{}", ids[0]);
    fake.delay.store(true, Ordering::Relaxed);
    let image = photo_get(&base, &active, &path, false);
    tokio::pin!(image);
    tokio::select! {
        _ = &mut image => panic!("expected pending image"),
        started = timeout(ART_WAIT, fake.started.notified()) => started.unwrap(),
    }
    let mut ws = websocket(&base).await;
    assert_eq!(
        command(&base, "setup", json!({"action":"start","url":url}))
            .await
            .status(),
        200
    );
    let changed = snapshot(&mut ws, Duration::from_secs(5), |s| {
        s["setup"]["state"] == "done"
    })
    .await;
    assert_eq!(changed["atAGlance"]["libraryId"], "");
    assert_ne!(
        changed["atAGlance"]["generation"],
        active["atAGlance"]["generation"]
    );
    fake.release.notify_one();
    assert_eq!(image.await.status(), 409);
    assert_eq!(
        command(
            &base,
            "at-a-glance",
            photo_options(&active, "jellyfin", PHOTO_LIBRARY)
        )
        .await
        .status(),
        409
    );
    task.abort();
    let (base, task) = kiosk(temp.path(), false).await;
    assert_eq!(photo_state(&base).await["atAGlance"]["libraryId"], "");
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn photos_successful_relists_revoke_other_viewers_single_photo_hold() {
    let temp = tempfile::tempdir().unwrap();
    let (fake, _, upstream) = photo_server(temp.path()).await;
    let (base, task) = kiosk(temp.path(), false).await;
    let initial = photo_state(&base).await;
    let options = photo_options(&initial, "jellyfin", PHOTO_LIBRARY);
    assert_eq!(command(&base, "at-a-glance", options).await.status(), 200);
    let mut viewer = websocket(&base).await;
    let mut settings = websocket(&base).await;
    let mut active = snapshot(&mut viewer, ART_WAIT, |_| true).await;
    // A partial removal must not return the surviving item's now-stale ID.
    let initial_ids: Vec<String> = photo_get(&base, &active, "", false)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(initial_ids.len(), 2);
    fake.single.store(true, Ordering::Relaxed);
    assert_eq!(photo_get(&base, &active, "", false).await.status(), 409);
    active = snapshot(&mut viewer, ART_WAIT, |s| {
        s["atAGlance"]["generation"] != active["atAGlance"]["generation"]
    })
    .await;
    for suffix in ["", "/libraries"] {
        let generation = &active["atAGlance"]["generation"];
        let second = snapshot(&mut settings, ART_WAIT, |s| {
            s["atAGlance"]["generation"] == *generation
        })
        .await;
        let ids: Vec<String> = photo_get(&base, &active, "", false)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
        let path = format!("/{}", ids[0]);
        assert_eq!(photo_get(&base, &active, &path, false).await.status(), 200);
        // No validation or polling from the first viewer during the hold.
        fake.removed.store(suffix.is_empty(), Ordering::Relaxed);
        fake.hidden.store(!suffix.is_empty(), Ordering::Relaxed);
        let response = photo_get(&base, &second, suffix, false).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.json::<Value>().await.unwrap(), json!([]));
        let revoked = snapshot(&mut viewer, ART_WAIT, |s| {
            s["atAGlance"]["generation"] != *generation
        })
        .await;
        assert_eq!(
            revoked["artMode"]["generation"],
            active["artMode"]["generation"]
        );
        assert_eq!(photo_get(&base, &active, &path, true).await.status(), 409);
        active = revoked;
        fake.removed.store(false, Ordering::Relaxed);
    }
    task.abort();
    upstream.abort();
}
