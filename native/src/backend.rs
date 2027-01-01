use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use image::RgbaImage;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{
    connect_async, tungstenite::Message, tungstenite::client::IntoClientRequest,
};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Snapshot {
    pub status: String,
    pub updates_paused: bool,
    pub selected: Option<String>,
    pub pinned: Option<String>,
    pub devices: Vec<Device>,
    pub shared: bool,
    pub demo: bool,
    pub theme: String,
    pub themes: Vec<(String, String)>,
    pub cover_style: CoverStyle,
    pub art_mode: crate::art_mode::Settings,
    pub art_library: crate::touch_settings::Library,
    pub brightness: Option<crate::touch_settings::Brightness>,
    pub title_scroll: TitleScroll,
    pub playback_layout: String,
    pub glance: Glance,
    pub services: Vec<Service>,
    pub setup: Setup,
}

impl Snapshot {
    pub fn selected(&self) -> Option<&Device> {
        let id = self.selected.as_ref()?;
        self.devices.iter().find(|device| &device.id == id)
    }

    pub fn playback(&self) -> Option<&Playback> {
        if self.status != "ready" || self.updates_paused {
            return None;
        }
        self.selected()?.playback.as_ref()
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    pub state: String,
    pub can_control_playback: bool,
    pub client: String,
    pub user: Option<String>,
    pub title: Option<String>,
    pub jellyfin_name: String,
    pub nickname: Option<String>,
    playback: Option<Playback>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CoverStyle {
    pub fit: String,
    pub radius: i32,
    pub edge: i32,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TitleScroll {
    pub repeat: String,
    pub speed: i32,
    pub reduce_motion: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Setup {
    pub state: String,
    pub code: String,
    pub message: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Glance {
    pub clock: String,
    pub unit: String,
    pub location: Option<City>,
    pub observation: Option<Weather>,
    pub status: String,
}

#[derive(Clone, Default, Deserialize, serde::Serialize)]
#[serde(default)]
pub struct City {
    pub label: String,
    pub latitude: f64,
    pub longitude: f64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Weather {
    pub temperature: f32,
    pub code: u8,
    pub day: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Service {
    pub id: String,
    pub name: String,
    pub status: String,
    pub code: Option<u16>,
    pub ms: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Playback {
    pub title: String,
    pub artist: Option<String>,
    pub subtitle: Option<String>,
    pub album: Option<String>,
    pub album_year: Option<u16>,
    pub artwork_url: Option<String>,
    pub audio_codec: Option<String>,
    pub bit_depth: Option<u32>,
    pub sample_rate: Option<u32>,
    pub diagnostics: Option<String>,
    pub live: bool,
    pub position: Option<f64>,
    pub runtime: Option<f64>,
    pub advance_for: f64,
}

impl Playback {
    pub fn artwork_path(&self) -> Option<&str> {
        self.artwork_url
            .as_deref()
            .filter(|path| path.starts_with("/api/artwork/") || path.starts_with("/static/"))
    }
}

pub enum Update {
    Snapshot(Box<Snapshot>, Instant),
    Artwork(String, RgbaImage),
    CommandFinished(Command, Result<Value, String>),
    Art(u64, Result<ArtReply, ArtError>),
    Offline,
}

pub struct Command {
    pub endpoint: &'static str,
    pub payload: Value,
}

#[derive(Clone, Copy, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub screen: Option<&'static str>,
    pub art_visible: bool,
}

pub async fn run(
    port: u16,
    updates: Sender<Update>,
    mut commands: mpsc::Receiver<Command>,
    mut viewing: watch::Receiver<View>,
    mut art: watch::Receiver<Option<ArtJob>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let origin = format!("http://127.0.0.1:{port}");
    let ws_url = format!("ws://127.0.0.1:{port}/ws");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    loop {
        let mut request = ws_url.as_str().into_client_request()?;
        request.headers_mut().insert("Origin", origin.parse()?);
        if let Ok(Ok((mut socket, _))) =
            timeout(Duration::from_secs(4), connect_async(request)).await
        {
            let mut showing = *viewing.borrow_and_update();
            if socket.send(view_message(showing)).await.is_ok() {
                let mut last_artwork = None::<(String, Instant, bool)>;
                let mut art_tasks = tokio::task::JoinSet::new();
                let mut requests = tokio::task::JoinSet::new();
                let mut artwork_task = tokio::task::JoinSet::<(String, Option<RgbaImage>)>::new();
                loop {
                    tokio::select! {
                        changed = art.changed() => {
                            if changed.is_err() { return Ok(()) }
                            art_tasks.abort_all();
                            if let Some(job) = art.borrow_and_update().clone() {
                                let client = client.clone();
                                let origin = origin.clone();
                                art_tasks.spawn(async move {
                                    Update::Art(job.serial, fetch_art(&client, &origin, job).await)
                                });
                            }
                        }
                        Some(Ok(update)) = art_tasks.join_next(), if !art_tasks.is_empty() => {
                            if updates.send(update).is_err() { return Ok(()) }
                        }
                        changed = viewing.changed() => {
                            if changed.is_err() { return Ok(()) }
                            showing = *viewing.borrow_and_update();
                            if socket.send(view_message(showing)).await.is_err() { break }
                            if showing.screen != Some("jellyfin") {
                                artwork_task.abort_all();
                                if last_artwork.as_ref().is_some_and(|(_, _, loaded)| !loaded) {
                                    last_artwork = None;
                                }
                            }
                        }
                        command = commands.recv(), if requests.is_empty() => {
                            let Some(command) = command else { return Ok(()) };
                            let client = client.clone();
                            let origin = origin.clone();
                            requests.spawn(async move {
                                let result = send_command(&client, &origin, &command).await;
                                (command, result)
                            });
                        }
                        Some(Ok((command, result))) = requests.join_next(), if !requests.is_empty() => {
                            if updates.send(Update::CommandFinished(command, result)).is_err() { return Ok(()) }
                        }
                        Some(Ok((path, image))) = artwork_task.join_next(), if !artwork_task.is_empty() => {
                            last_artwork = Some((path.clone(), Instant::now(), image.is_some()));
                            if let Some(image) = image {
                                let _ = updates.send(Update::Artwork(path, image));
                            }
                        }
                        frame = socket.next() => {
                            match frame {
                                Some(Ok(Message::Text(raw))) => {
                                    let Ok(snapshot) = serde_json::from_str::<Snapshot>(&raw) else { continue };
                                    let artwork = snapshot.playback().and_then(Playback::artwork_path).map(str::to_owned);
                                    if updates.send(Update::Snapshot(Box::new(snapshot), Instant::now())).is_err() { return Ok(()) }
                                    let Some(path) = artwork else { artwork_task.abort_all(); last_artwork = None; continue };
                                    let needs_artwork = last_artwork.as_ref().is_none_or(|(old, at, loaded)| {
                                        old != &path || (!loaded && at.elapsed() >= Duration::from_secs(12))
                                    });
                                    if showing.screen == Some("jellyfin") && needs_artwork {
                                        artwork_task.abort_all();
                                        last_artwork = Some((path.clone(), Instant::now(), false));
                                        let client = client.clone();
                                        let origin = origin.clone();
                                        artwork_task.spawn(async move {
                                            let image = fetch_artwork(&client, &origin, &path).await;
                                            (path, image)
                                        });
                                    }
                                }
                                Some(Ok(Message::Ping(_))) => {
                                    if socket.flush().await.is_err() { break }
                                }
                                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        if updates.send(Update::Offline).is_err() {
            return Ok(());
        }
        sleep(Duration::from_millis(1500)).await;
        while let Ok(command) = commands.try_recv() {
            let _ = updates.send(Update::CommandFinished(
                command,
                Err("PeekBead is reconnecting.".into()),
            ));
        }
    }
}

fn view_message(view: View) -> Message {
    Message::text(json!(view).to_string())
}

async fn fetch_artwork(client: &reqwest::Client, origin: &str, path: &str) -> Option<RgbaImage> {
    let response = client.get(format!("{origin}{path}")).send().await.ok()?;
    let bytes = response.error_for_status().ok()?.bytes().await.ok()?;
    Some(image::load_from_memory(&bytes).ok()?.into_rgba8())
}

async fn send_command(
    client: &reqwest::Client,
    origin: &str,
    command: &Command,
) -> Result<Value, String> {
    let response = client
        .post(format!("{origin}/api/{}", command.endpoint))
        .header("Origin", origin)
        .json(&command.payload)
        .send()
        .await
        .map_err(|_| "Could not reach PeekBead.")?;
    let success = response.status().is_success();
    let result = response.json::<Value>().await.unwrap_or_default();
    if success {
        return Ok(result);
    }
    Err(result["error"]
        .as_str()
        .unwrap_or("Could not send the command.")
        .to_owned())
}

#[derive(Clone)]
pub enum ArtRequest {
    Manifest,
    Thumbnails(Vec<String>),
    Search(String),
    Pin(String),
    Slide { id: String, preload: bool },
}

#[derive(Clone)]
pub struct ArtJob {
    pub serial: u64,
    pub generation: String,
    pub request: ArtRequest,
}

#[derive(Deserialize)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artist: String,
}

pub enum ArtReply {
    Manifest(Vec<String>),
    Thumbnails(Vec<Option<RgbaImage>>),
    Albums(Vec<Album>),
    Pinned(String),
    Slide {
        id: String,
        preload: bool,
        pixels: Option<crate::cover::Slide>,
    },
}

pub enum ArtError {
    Denied,
    Failed(String),
}

impl From<reqwest::Error> for ArtError {
    fn from(_: reqwest::Error) -> Self {
        Self::Failed("Could not load album covers. Try again.".into())
    }
}

fn cover_request(
    client: &reqwest::Client,
    origin: &str,
    generation: &str,
    id: Option<&str>,
    thumbnail: bool,
) -> reqwest::RequestBuilder {
    let mut url = reqwest::Url::parse(origin).expect("local service origin");
    {
        let mut path = url.path_segments_mut().expect("local HTTP URL");
        path.extend(["api", "art-mode", "covers"]);
        if let Some(id) = id {
            path.push(id);
        }
        if thumbnail {
            path.push("thumbnail");
        }
    }
    client.get(url).query(&[("generation", generation)])
}

async fn art_response(request: reqwest::RequestBuilder) -> Result<reqwest::Response, ArtError> {
    let response = request.send().await?;
    if response.status() == reqwest::StatusCode::FORBIDDEN {
        return Err(ArtError::Denied);
    }
    Ok(response)
}

async fn fetch_art(
    client: &reqwest::Client,
    origin: &str,
    job: ArtJob,
) -> Result<ArtReply, ArtError> {
    let generation = &job.generation;
    let read = |id: Option<&str>, thumb| cover_request(client, origin, generation, id, thumb);
    match job.request {
        ArtRequest::Manifest => Ok(ArtReply::Manifest(art_json(read(None, false)).await?)),
        ArtRequest::Thumbnails(ids) => {
            use futures_util::{TryStreamExt, stream};
            let page = stream::iter(ids)
                .map(|id| async move {
                    let response = art_response(read(Some(&id), true)).await?;
                    if !response.status().is_success() {
                        return Ok(None);
                    }
                    let bytes = response.bytes().await?;
                    Ok::<_, ArtError>(
                        tokio::task::spawn_blocking(move || {
                            Some(image::load_from_memory(&bytes).ok()?.into_rgba8())
                        })
                        .await
                        .ok()
                        .flatten(),
                    )
                })
                .buffered(3)
                .try_collect()
                .await?;
            Ok(ArtReply::Thumbnails(page))
        }
        ArtRequest::Slide { id, preload } => {
            let response = art_response(read(Some(&id), false)).await?;
            let pixels = if response.status() == reqwest::StatusCode::NOT_FOUND {
                None
            } else {
                let bytes = response.error_for_status()?.bytes().await?;
                tokio::task::spawn_blocking(move || crate::cover::Slide::decode(&bytes))
                    .await
                    .ok()
                    .flatten()
            };
            Ok(ArtReply::Slide {
                id,
                preload,
                pixels,
            })
        }
        ArtRequest::Search(query) => {
            #[derive(Deserialize)]
            struct Search {
                albums: Vec<Album>,
            }
            let body = json!({"query": query, "generation": generation});
            let result: Search = art_post(client, origin, "art-search", body).await?;
            Ok(ArtReply::Albums(result.albums))
        }
        ArtRequest::Pin(id) => {
            #[derive(Deserialize)]
            struct Pin {
                id: String,
            }
            let body = json!({"id": id, "generation": generation});
            let result: Pin = art_post(client, origin, "art-pin", body).await?;
            Ok(ArtReply::Pinned(result.id))
        }
    }
}

async fn art_post<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    origin: &str,
    endpoint: &str,
    payload: Value,
) -> Result<T, ArtError> {
    art_json(
        client
            .post(format!("{origin}/api/{endpoint}"))
            .header("Origin", origin)
            .timeout(Duration::from_secs(20))
            .json(&payload),
    )
    .await
}

async fn art_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, ArtError> {
    let response = art_response(request).await?;
    if response.status().is_success() {
        return Ok(response.json().await?);
    }
    let value = response.json::<Value>().await?;
    Err(ArtError::Failed(
        value["error"]
            .as_str()
            .unwrap_or("Could not load the album.")
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc as sync;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn manifest_reports_the_cover_storage_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\n{\"error\":\"Check display storage.\"}").await.unwrap();
        });
        let result = fetch_art(
            &reqwest::Client::new(),
            &origin,
            ArtJob {
                serial: 1,
                generation: "a".into(),
                request: ArtRequest::Manifest,
            },
        )
        .await;
        server.await.unwrap();
        assert!(
            matches!(result, Err(ArtError::Failed(message)) if message == "Check display storage.")
        );
    }

    #[tokio::test]
    async fn art_visibility_survives_socket_reconnect_until_exit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (updates, _received) = sync::channel();
        let (_commands, pending) = mpsc::channel(1);
        let visible = View {
            screen: Some("services"),
            art_visible: true,
        };
        let (view, visibility) = watch::channel(visible);
        let (_art, jobs) = watch::channel(None);
        let client =
            tokio::spawn(
                async move { run(port, updates, pending, visibility, jobs).await.unwrap() },
            );
        timeout(Duration::from_secs(6), async {
            for reconnect in [false, true] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let received = socket.next().await.unwrap().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(received.to_text().unwrap()).unwrap(),
                    json!({"screen":"services","artVisible":true})
                );
                if reconnect {
                    view.send(View {
                        art_visible: false,
                        ..visible
                    })
                    .unwrap();
                    let received = socket.next().await.unwrap().unwrap();
                    assert_eq!(
                        serde_json::from_str::<Value>(received.to_text().unwrap()).unwrap(),
                        json!({"screen":"services","artVisible":false})
                    );
                }
            }
        })
        .await
        .unwrap();
        client.abort();
    }

    #[tokio::test]
    async fn follows_the_selected_device_and_sends_playback_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let view = socket.next().await.unwrap().unwrap();
            assert_eq!(
                view.to_text().unwrap(),
                r#"{"artVisible":false,"screen":"jellyfin"}"#
            );
            socket
                .send(Message::text(
                    r#"{
                "status":"ready", "selected":"desk", "devices":[{
                    "id":"desk", "name":"Desk", "canControlPlayback":true,
                    "playback":{"title":"A Quiet Orbit", "runtime":480}
                }]
            }"#,
                ))
                .await
                .unwrap();

            for expected in ["PreviousTrack", "PlayPause", "NextTrack"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line, "POST /api/playback HTTP/1.1\r\n");
                let mut content_length = 0;
                let mut origin = String::new();
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((header, value)) = line.split_once(':') {
                        if header.eq_ignore_ascii_case("origin") {
                            origin = value.trim().to_owned();
                        }
                        if header.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse().unwrap();
                        }
                    }
                }
                assert_eq!(origin, format!("http://127.0.0.1:{port}"));
                let mut body = vec![0; content_length];
                stream.read_exact(&mut body).await.unwrap();
                let command: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    command,
                    serde_json::json!({"id":"desk", "command":expected})
                );
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }

            let hidden = socket.next().await.unwrap().unwrap();
            assert_eq!(
                hidden.to_text().unwrap(),
                r#"{"artVisible":false,"screen":null}"#
            );
        });
        let (updates, received) = sync::channel();
        let (commands, pending) = mpsc::channel(1);
        let (view, visibility) = watch::channel(View {
            screen: Some("jellyfin"),
            art_visible: false,
        });
        let (_art, jobs) = watch::channel(None);
        let client =
            tokio::spawn(
                async move { run(port, updates, pending, visibility, jobs).await.unwrap() },
            );
        let next = || async {
            loop {
                if let Ok(update) = received.try_recv() {
                    return update;
                }
                sleep(Duration::from_millis(5)).await;
            }
        };

        timeout(Duration::from_secs(5), async {
            let Update::Snapshot(snapshot, _) = next().await else { panic!("expected playback") };
            assert_eq!(snapshot.playback().unwrap().title, "A Quiet Orbit");
            for name in ["PreviousTrack", "PlayPause", "NextTrack"] {
                commands.send(Command {endpoint: "playback", payload: json!({"id": snapshot.selected().unwrap().id, "command": name})}).await.unwrap();
                assert!(matches!(next().await, Update::CommandFinished(command, Ok(_)) if command.payload["id"] == "desk"));
            }
            view.send(View::default()).unwrap();
            server.await.unwrap();
        }).await.unwrap();
        client.abort();
    }
}

#[cfg(test)]
mod art_mode_native {
    use super::*;

    #[test]
    fn every_read_escapes_the_expected_generation() {
        let client = reqwest::Client::new();
        for (id, thumb, path) in [
            (None, false, ""),
            (Some("x/y"), false, "/x%2Fy"),
            (Some("x/y"), true, "/x%2Fy/thumbnail"),
        ] {
            let read = cover_request(&client, "http://localhost", "a +/&", id, thumb)
                .build()
                .unwrap();
            assert_eq!(
                read.url().as_str(),
                format!("http://localhost/api/art-mode/covers{path}?generation=a+%2B%2F%26")
            );
        }
    }
}
