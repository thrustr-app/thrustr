use crate::Result;
use pdk::{
    Error,
    http::{Method, Request},
};
use serde::{
    Deserialize, Deserializer,
    de::{
        self, DeserializeOwned, IgnoredAny, IntoDeserializer, MapAccess, SeqAccess, Visitor,
        value::{SeqAccessDeserializer, StrDeserializer},
    },
};
use std::{fmt, marker::PhantomData};

const BASE_URL: &str = "https://api.itch.io";
const MAX_PER_PAGE: u32 = 500;

pub struct Client {
    api_key: String,
    download_key_id: Option<String>,
}

impl Client {
    pub fn new(api_key: String) -> Self {
        Self {
            api_key,
            download_key_id: None,
        }
    }

    pub fn with_download_key(self, download_key_id: Option<String>) -> Self {
        Self {
            download_key_id,
            ..self
        }
    }

    pub async fn profile(&self) -> Result<()> {
        send::<IgnoredAny>(self.get("/profile")).await.map(drop)
    }

    pub async fn owned_keys(&self) -> Result<Vec<OwnedKey>> {
        let mut keys = Vec::new();

        for page in 1.. {
            let request = self
                .get("/profile/owned-keys")
                .query([("page", page), ("per_page", MAX_PER_PAGE)]);
            let response: OwnedKeysPage = send(request).await?;

            let count = response.owned_keys.len();
            keys.extend(response.owned_keys);

            if count == 0 || count < response.per_page {
                break;
            }
        }

        Ok(keys)
    }

    pub async fn collections(&self) -> Result<Vec<Collection>> {
        let response: CollectionsResponse = send(self.get("/profile/collections")).await?;
        Ok(response.collections)
    }

    pub async fn collection_games(&self, collection_id: &str) -> Result<Vec<Game>> {
        let path = format!("/collections/{collection_id}/collection-games");
        let mut games = Vec::new();

        for page in 1.. {
            let request = self
                .get(&path)
                .query([("page", page), ("per_page", MAX_PER_PAGE)]);
            let response: CollectionGamesPage = send(request).await?;

            if response.collection_games.is_empty() {
                break;
            }

            games.extend(
                response
                    .collection_games
                    .into_iter()
                    .filter_map(|entry| entry.game),
            );
        }

        Ok(games)
    }

    pub async fn uploads(&self, game_id: &str) -> Result<Vec<Upload>> {
        let response: UploadsResponse =
            send(self.get(&format!("/games/{game_id}/uploads"))).await?;
        Ok(response.uploads)
    }

    pub async fn upload(&self, upload_id: &str) -> Result<Upload> {
        let response: UploadResponse = send(self.get(&format!("/uploads/{upload_id}"))).await?;
        Ok(response.upload)
    }

    pub async fn builds(&self, upload_id: &str) -> Result<Vec<Build>> {
        let response: BuildsResponse =
            send(self.get(&format!("/uploads/{upload_id}/builds"))).await?;
        Ok(response.builds)
    }

    pub async fn build(&self, build_id: &str) -> Result<Build> {
        let response: BuildResponse = send(self.get(&format!("/builds/{build_id}"))).await?;
        Ok(response.build)
    }

    pub async fn download_url(&self, upload_id: &str, build_id: Option<&str>) -> Result<String> {
        let path = match build_id {
            Some(build_id) => format!("/builds/{build_id}/download/archive/default"),
            None => format!("/uploads/{upload_id}/download"),
        };
        let response = self.get(&path).send().await?;
        if let Some(location) = response.header("location") {
            return Ok(location);
        }

        let status = response.status();
        let body = response.bytes().await?;
        Err(api_error(status, &body)
            .unwrap_or_else(|| Error::other(format!("`{path}` didn't redirect ({status})"))))
    }

    fn get(&self, path: &str) -> Request {
        let download_key = self
            .download_key_id
            .as_deref()
            .map(|id| ("download_key_id", id));
        request(Method::Get, path)
            .header("Authorization", self.api_key.as_str())
            .query(download_key)
    }
}

pub fn post(path: &str) -> Request {
    request(Method::Post, path)
}

fn request(method: Method, path: &str) -> Request {
    Request::new(method, format!("{BASE_URL}{path}")).header("Accept", "application/vnd.itch.v2")
}

pub async fn send<T: DeserializeOwned>(request: Request) -> Result<T> {
    let response = request.send().await?;
    let status = response.status();
    let body = response.bytes().await?;

    if let Some(error) = api_error(status, &body) {
        return Err(error);
    }

    serde_json::from_slice(&body)
        .map_err(|e| Error::other(format!("unexpected response ({status}): {e}")))
}

fn api_error(status: u16, body: &[u8]) -> Option<Error> {
    let ApiErrors { errors } = serde_json::from_slice(body).ok()?;
    let message = errors.join(", ");
    Some(match status {
        401 | 403 => Error::auth(message),
        _ => Error::other(message),
    })
}

#[derive(Deserialize)]
struct ApiErrors {
    errors: Vec<String>,
}

#[derive(Deserialize)]
struct OwnedKeysPage {
    per_page: usize,
    #[serde(deserialize_with = "list_or_empty_object")]
    owned_keys: Vec<OwnedKey>,
}

#[derive(Deserialize)]
pub struct OwnedKey {
    pub id: u64,
    pub game: Option<Game>,
}

#[derive(Deserialize)]
struct CollectionsResponse {
    #[serde(deserialize_with = "list_or_empty_object")]
    collections: Vec<Collection>,
}

#[derive(Deserialize)]
pub struct Collection {
    pub id: u64,
    pub title: String,
}

#[derive(Deserialize)]
struct CollectionGamesPage {
    #[serde(deserialize_with = "list_or_empty_object")]
    collection_games: Vec<CollectionGame>,
}

#[derive(Deserialize)]
struct CollectionGame {
    game: Option<Game>,
}

#[derive(Deserialize)]
pub struct Game {
    pub id: u64,
    pub title: String,
    #[serde(default)]
    pub classification: Classification,
    pub short_text: Option<String>,
    pub cover_url: Option<String>,
    pub still_cover_url: Option<String>,
}

#[derive(Deserialize, Default, PartialEq, Eq, Hash, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    #[default]
    Game,
    Tool,
    Assets,
    GameMod,
    PhysicalGame,
    Soundtrack,
    Comic,
    Book,
    #[serde(other)]
    Other,
}

impl Classification {
    pub fn parse(value: &str) -> Self {
        let deserializer: StrDeserializer<'_, de::value::Error> = value.into_deserializer();
        Self::deserialize(deserializer).unwrap_or(Self::Other)
    }
}

#[derive(Deserialize)]
struct UploadsResponse {
    #[serde(deserialize_with = "list_or_empty_object")]
    uploads: Vec<Upload>,
}

#[derive(Deserialize)]
struct UploadResponse {
    upload: Upload,
}

#[derive(Deserialize)]
pub struct Upload {
    pub id: u64,
    #[serde(default)]
    pub filename: String,
    pub display_name: Option<String>,
    pub storage: Storage,
    #[serde(default, deserialize_with = "list_or_empty_object")]
    pub traits: Vec<UploadTrait>,
    pub size: Option<u64>,
    pub md5_hash: Option<String>,
    pub build_id: Option<u64>,
    pub launch_targets_extracted_size: Option<u64>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Storage {
    Build,
    External,
    #[serde(other)]
    Other,
}

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum UploadTrait {
    PWindows,
    PLinux,
    POsx,
    PAndroid,
    Preorder,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct BuildsResponse {
    #[serde(deserialize_with = "list_or_empty_object")]
    builds: Vec<Build>,
}

#[derive(Deserialize)]
struct BuildResponse {
    build: Build,
}

#[derive(Deserialize)]
pub struct Build {
    pub id: u64,
    pub version: u64,
    pub user_version: Option<String>,
    pub state: BuildState,
    #[serde(default, deserialize_with = "list_or_empty_object")]
    files: Vec<BuildFile>,
    pub created_at: Option<String>,
}

impl Build {
    pub fn archive_size(&self) -> Option<u64> {
        self.files
            .iter()
            .find(|file| {
                file.kind == "archive" && file.sub_type == "default" && file.state == "uploaded"
            })
            .map(|file| file.size)
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuildState {
    Completed,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct BuildFile {
    size: u64,
    #[serde(rename = "type")]
    kind: String,
    sub_type: String,
    state: String,
}

fn list_or_empty_object<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ListVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for ListVisitor<T> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a list or an empty object")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Vec<T>, A::Error> {
            Vec::deserialize(SeqAccessDeserializer::new(seq))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<T>, A::Error> {
            match map.next_key::<IgnoredAny>()? {
                None => Ok(Vec::new()),
                Some(_) => Err(de::Error::invalid_value(de::Unexpected::Map, &self)),
            }
        }
    }

    deserializer.deserialize_any(ListVisitor(PhantomData))
}
