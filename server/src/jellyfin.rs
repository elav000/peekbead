use std::{sync::Arc, time::Duration};

use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    playback::{self, Artwork},
    settings::{http_url, rows, text},
};

const AUTH_ERROR: &str =
    "Could not start or complete Quick Connect. Check the Jellyfin URL and network.";
const PERMISSIONS_ERROR: &str =
    "Could not verify the account’s permissions with Jellyfin. Try a new code.";
const MAX_ART_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

async fn art_bytes(mut response: reqwest::Response) -> Option<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_ART_RESPONSE_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_ART_RESPONSE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    (!bytes.is_empty()).then_some(bytes)
}

pub struct AlbumPage {
    pub albums: Vec<Artwork>,
    pub total: usize,
}

async fn items_response(response: reqwest::Response) -> Result<Value, ArtworkError> {
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(ArtworkError::Unauthenticated);
        }
        StatusCode::OK => {}
        _ => return Err(ArtworkError::Unavailable),
    }
    let data = art_bytes(response).await.ok_or(ArtworkError::Unavailable)?;
    let result: Value = serde_json::from_slice(&data).map_err(|_| ArtworkError::Unavailable)?;
    Ok(result)
}

pub struct Album {
    pub artwork: Artwork,
    pub title: String,
    pub artist: String,
}

impl Album {
    fn parse(item: &Value) -> Option<Self> {
        let title = text(&item["Name"]);
        let tag = text(&item["ImageTags"]["Primary"]);
        if item["Type"] != "MusicAlbum" || title.is_empty() || tag.is_empty() || tag.len() > 128 {
            return None;
        }
        let id = playback::id(&item["Id"])?;
        let mut artist = text(&item["AlbumArtist"]).to_owned();
        if artist.is_empty() {
            artist = rows(&item["AlbumArtists"])
                .map(|row| text(&row["Name"]))
                .filter(|name| !name.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
        }
        if artist.is_empty() {
            artist = text(&item["Artists"][0]).to_owned();
        }
        Some(Self {
            artwork: vec![(id, Some(tag.to_owned()))],
            title: title.to_owned(),
            artist,
        })
    }
}

pub enum ArtworkError {
    Unauthenticated,
    Unavailable,
}

#[derive(Serialize, Deserialize)]
pub struct Connection {
    pub url: String,
    pub device_id: String,
    pub token: String,
    pub user_id: String,
    #[serde(default)]
    pub shared_sessions: bool,
    #[serde(default)]
    pub is_admin: bool,
}

impl Connection {
    pub fn load(value: Value) -> Option<Arc<Self>> {
        let connection = serde_json::from_value::<Self>(value).ok()?;
        if http_url(&json!(connection.url)).is_err()
            || !safe_auth(&connection.device_id)
            || !safe_auth(&connection.token)
            || connection.user_id.trim().is_empty()
        {
            return None;
        }
        Some(Arc::new(connection))
    }

    pub fn cache_scope(&self) -> String {
        let identity = (
            &self.url,
            &self.user_id,
            &self.device_id,
            &self.token,
            self.shared_sessions,
            self.shared_sessions && self.is_admin,
        );
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&identity).expect("connection identity"))
        )
    }

    pub(crate) fn request(
        &self,
        client: &Client,
        method: reqwest::Method,
        path: &str,
    ) -> RequestBuilder {
        request(
            client,
            method,
            &self.url,
            path,
            &self.device_id,
            Some(&self.token),
        )
    }

    pub async fn sessions(&self, client: &Client) -> (&'static str, Value) {
        let mut request = self.request(client, reqwest::Method::GET, "Sessions");
        if self.shared_sessions && !self.is_admin {
            request = request.query(&[("controllableByUserId", &self.user_id)]);
        }
        if let Ok(response) = request.send().await {
            match response.status() {
                StatusCode::UNAUTHORIZED => return ("unauthenticated", Value::Null),
                StatusCode::FORBIDDEN => return ("forbidden", Value::Null),
                status if status.is_success() => {
                    if let Ok(Value::Array(mut sessions)) = response.json::<Value>().await {
                        if !self.shared_sessions {
                            let id = user_id(&self.user_id);
                            sessions.retain(|row| {
                                let owner = user_id(text(&row["UserId"]));
                                owner.is_empty()
                                    || owner == "0".repeat(32)
                                    || owner == id
                                    || rows(&row["AdditionalUsers"])
                                        .any(|user| user_id(text(&user["UserId"])) == id)
                            });
                        }
                        return ("ready", Value::Array(sessions));
                    }
                }
                _ => {}
            }
        }
        ("unavailable", Value::Null)
    }

    pub async fn playback(
        &self,
        client: &Client,
        id: &str,
        command: &str,
    ) -> Result<(), (StatusCode, &'static str)> {
        let response = self
            .request(
                client,
                reqwest::Method::POST,
                &format!("Sessions/{id}/Playing/{command}"),
            )
            .send()
            .await
            .map_err(|_| {
                (
                    StatusCode::BAD_GATEWAY,
                    "Could not reach Jellyfin. Try again shortly.",
                )
            })?;
        match response.status() {
            status if status.is_success() => Ok(()),
            status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                Err((status, "Jellyfin denied control of this player."))
            }
            StatusCode::NOT_FOUND => Err((StatusCode::CONFLICT, "The playback session has ended.")),
            _ => Err((
                StatusCode::BAD_GATEWAY,
                "Jellyfin could not send the playback command.",
            )),
        }
    }

    pub async fn albums(&self, client: &Client, query: &str) -> Result<Vec<Album>, ArtworkError> {
        let response = self
            .request(client, reqwest::Method::GET, "Items")
            .query(&[
                ("userId", self.user_id.as_str()),
                ("searchTerm", query),
                ("includeItemTypes", "MusicAlbum"),
                ("recursive", "true"),
                ("imageTypes", "Primary"),
                ("enableImageTypes", "Primary"),
                ("limit", "40"),
            ])
            .send()
            .await
            .map_err(|_| ArtworkError::Unavailable)?;
        let result = items_response(response).await?;
        let items = result["Items"]
            .as_array()
            .ok_or(ArtworkError::Unavailable)?;
        Ok(items.iter().filter_map(Album::parse).take(40).collect())
    }

    pub async fn album_page(
        &self,
        client: &Client,
        start: usize,
    ) -> Result<AlbumPage, ArtworkError> {
        const LIMIT: usize = 100;
        // Include albums without a Primary image: membership does not depend on art.
        let response = self
            .request(client, reqwest::Method::GET, "Items")
            .query(&[
                ("userId", self.user_id.as_str()),
                ("includeItemTypes", "MusicAlbum"),
                ("recursive", "true"),
                ("sortBy", "SortName"),
                ("sortOrder", "Ascending"),
                ("enableUserData", "false"),
                ("enableImages", "true"),
                ("enableImageTypes", "Primary"),
                ("enableTotalRecordCount", "true"),
                ("limit", &LIMIT.to_string()),
                ("startIndex", &start.to_string()),
            ])
            .send()
            .await
            .map_err(|_| ArtworkError::Unavailable)?;
        let result = items_response(response).await?;
        let parse = || {
            let items = result["Items"].as_array()?;
            let total = usize::try_from(result["TotalRecordCount"].as_u64()?).ok()?;
            if result
                .get("StartIndex")
                .is_some_and(|offset| offset.as_u64() != Some(start as u64))
                || items.len() > LIMIT
                || start.checked_add(items.len())? > total
                || (items.is_empty() && start < total)
            {
                return None;
            }
            let albums = items
                .iter()
                .map(|item| {
                    if item["Type"] != "MusicAlbum" {
                        return None;
                    }
                    let id = playback::id(&item["Id"])?;
                    let tag = text(&item["ImageTags"]["Primary"]);
                    let tag = (!tag.is_empty() && tag.len() <= 128).then(|| tag.to_owned());
                    Some(vec![(id, tag)])
                })
                .collect::<Option<_>>()?;
            Some(AlbumPage { albums, total })
        };
        parse().ok_or(ArtworkError::Unavailable)
    }

    pub async fn artwork(
        &self,
        client: &Client,
        refs: &Artwork,
    ) -> Result<(Vec<u8>, String), ArtworkError> {
        for (id, tag) in refs {
            let mut request = self
                .request(
                    client,
                    reqwest::Method::GET,
                    &format!("Items/{id}/Images/Primary"),
                )
                .header(reqwest::header::ACCEPT, "image/*")
                .query(&[("maxWidth", "640"), ("maxHeight", "640")]);
            if let Some(tag) = tag {
                request = request.query(&[("tag", tag)]);
            }
            let Ok(response) = request.send().await else {
                continue;
            };
            // A 403 can be specific to this item. A 401 rejects the credentials themselves.
            if response.status() == StatusCode::UNAUTHORIZED {
                return Err(ArtworkError::Unauthenticated);
            }
            let media = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|header| header.to_str().ok())
                .unwrap_or_default()
                .split(';')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if response.status() != StatusCode::OK
                || !matches!(
                    media.as_str(),
                    "image/jpeg" | "image/png" | "image/webp" | "image/gif"
                )
            {
                continue;
            }
            if let Some(data) = art_bytes(response).await {
                return Ok((data, media));
            }
        }
        Err(ArtworkError::Unavailable)
    }

    pub async fn album_year(&self, client: &Client, id: &str) -> Result<u64, ArtworkError> {
        let response = self
            .request(client, reqwest::Method::GET, &format!("Items/{id}"))
            .send()
            .await
            .map_err(|_| ArtworkError::Unavailable)?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(ArtworkError::Unauthenticated);
        }
        let album: Value = response
            .error_for_status()
            .map_err(|_| ArtworkError::Unavailable)?
            .json()
            .await
            .map_err(|_| ArtworkError::Unavailable)?;
        album["ProductionYear"]
            .as_u64()
            .filter(|year| (1000..=9999).contains(year))
            .or_else(|| {
                let value = album["PremiereDate"].as_str()?;
                let (year, _) = value.split_once('-')?;
                year.parse::<u64>()
                    .ok()
                    .filter(|year| (1000..=9999).contains(year))
            })
            .ok_or(ArtworkError::Unavailable)
    }
}

fn user_id(value: &str) -> String {
    value.replace('-', "").to_ascii_lowercase()
}

fn safe_auth(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._~-".contains(&c))
}

fn request(
    client: &Client,
    method: reqwest::Method,
    url: &str,
    path: &str,
    device_id: &str,
    token: Option<&str>,
) -> RequestBuilder {
    let mut auth = format!(
        r#"MediaBrowser Client="PeekBead", Device="Now Playing Display", DeviceId="{device_id}", Version="0.1.0""#
    );
    if let Some(token) = token {
        auth.push_str(&format!(r#", Token="{token}""#));
    }
    client
        .request(method, format!("{}/{path}", url.trim_end_matches('/')))
        .header(reqwest::header::AUTHORIZATION, auth)
        .header(reqwest::header::ACCEPT, "application/json")
}

async fn content(response: reqwest::Response) -> Result<Value, &'static str> {
    response
        .error_for_status()
        .map_err(|_| AUTH_ERROR)?
        .json()
        .await
        .map_err(|_| AUTH_ERROR)
}

pub async fn quick_connect(
    client: &Client,
    url: Url,
    shared: bool,
    allow_admin: bool,
    show_code: impl FnOnce(&str),
) -> Result<Connection, &'static str> {
    let device = format!("peekbead-{}", Uuid::new_v4().simple());
    let url = url.as_str().trim_end_matches('/');
    let send = |method, path| request(client, method, url, path, &device, None);
    let response = send(reqwest::Method::POST, "QuickConnect/Initiate")
        .send()
        .await
        .map_err(|_| AUTH_ERROR)?;
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Err(
            "Enable Quick Connect on Jellyfin and check the server’s remote access settings.",
        );
    }
    let message = content(response).await?;
    let secret = message["Secret"].as_str().ok_or(AUTH_ERROR)?;
    let code = message["Code"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| message["Code"].as_u64().map(|n| n.to_string()))
        .filter(|code| code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or("Jellyfin returned an invalid Quick Connect code.")?;
    show_code(&code);
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let Ok(response) = send(reqwest::Method::GET, "QuickConnect/Connect")
            .query(&[("secret", secret)])
            .send()
            .await
        else {
            continue;
        };
        if response.status() == StatusCode::NOT_FOUND {
            return Err("The Quick Connect code expired. Request a new code.");
        }
        if content(response).await?["Authenticated"] == true {
            break;
        }
    }
    let response = send(reqwest::Method::POST, "Users/AuthenticateWithQuickConnect")
        .json(&json!({"Secret": secret}))
        .send()
        .await
        .map_err(|_| AUTH_ERROR)?;
    let mut message = content(response).await?;
    let token = message["AccessToken"]
        .as_str()
        .filter(|token| safe_auth(token))
        .ok_or(AUTH_ERROR)?
        .to_owned();
    let mut user = message["User"].take();
    let request_with_token =
        |method, path| request(client, method, url, path, &device, Some(&token));
    let verified = async {
        let policy = &user["Policy"];
        if !policy["IsAdministrator"].is_boolean() || shared && policy["IsAdministrator"] == false
            && !policy["EnableRemoteControlOfOtherUsers"].is_boolean()
        {
            user = content(request_with_token(reqwest::Method::GET, "Users/Me").send().await.map_err(|_| PERMISSIONS_ERROR)?)
                .await.map_err(|_| PERMISSIONS_ERROR)?;
        }
        let policy = &user["Policy"];
        let is_admin = policy["IsAdministrator"].as_bool().ok_or("Jellyfin did not report whether this account is an administrator.")?;
        if is_admin && !allow_admin {
            return Err("An administrator approved this code. Enable administrator sign-in and request a new code.");
        }
        if shared && !is_admin && policy["EnableRemoteControlOfOtherUsers"] != true {
            return Err("Enable “Allow remote control of other users” on this account, or turn off shared device discovery.");
        }
        let user_id = user["Id"].as_str().filter(|id| !id.is_empty()).ok_or(PERMISSIONS_ERROR)?.to_owned();
        Ok((is_admin, user_id))
    }.await;
    match verified {
        Ok((is_admin, user_id)) => Ok(Connection {
            url: url.to_owned(),
            device_id: device,
            token,
            user_id,
            shared_sessions: shared,
            is_admin,
        }),
        Err(error) => {
            let _ = request_with_token(reqwest::Method::POST, "Sessions/Logout")
                .send()
                .await;
            Err(error)
        }
    }
}
