use api::{Build, BuildState, Classification, Client, Storage, Upload, UploadTrait};
use futures::future;
use pdk::{
    Auth, ComboboxOption, Config, Error, Game, GameVersion, GameVersionDetails, LoginFlow,
    LoginRequest, Platform, Plugin, Reporter, Storefront, config::Config as ConfigStore,
    download::Operation, kv_store::KvStore,
};
use remote_file::RemoteFile;
use std::collections::HashSet;

mod api;
mod oauth;
mod remote_file;

type Result<T, E = Error> = std::result::Result<T, E>;

const API_KEY: &str = "api_key";
const CLASSIFICATIONS: &str = "classifications";
const COLLECTIONS: &str = "collections";
const DOWNLOAD_KEY_ID: &str = "download_key_id";

pub struct Itchio;

#[pdk::export]
impl Plugin for Itchio {
    async fn init() -> Result<()> {
        client()?.profile().await
    }
}

#[pdk::export]
impl Auth for Itchio {
    async fn login_flow() -> Result<Option<LoginFlow>> {
        oauth::authorization_flow().map(Some)
    }

    async fn login(request: LoginRequest) -> Result<()> {
        let LoginRequest::Flow(callback) = request else {
            return Err(Error::auth("expected an OAuth redirect"));
        };

        let api_key = oauth::complete(&callback.url).await?;
        Client::new(api_key.clone()).profile().await?;

        KvStore::set(API_KEY, &api_key)
    }

    async fn logout() -> Result<()> {
        KvStore::delete(API_KEY)
    }
}

#[pdk::export]
impl Config for Itchio {
    #[options("collections")]
    async fn collections() -> Result<Vec<ComboboxOption>> {
        let collections = client()?.collections().await?;
        Ok(collections
            .into_iter()
            .map(|collection| ComboboxOption {
                value: collection.id.to_string(),
                label: collection.title,
            })
            .collect())
    }
}

#[pdk::export]
impl Storefront for Itchio {
    async fn games() -> Result<Vec<Game>> {
        let client = client()?;
        let classifications: HashSet<_> = ConfigStore::get_list(CLASSIFICATIONS)?
            .iter()
            .map(|value| Classification::parse(value))
            .collect();
        let collection_ids = ConfigStore::get_list(COLLECTIONS)?;

        let (keys, collections) = futures::try_join!(
            client.owned_keys(),
            future::try_join_all(collection_ids.iter().map(|id| client.collection_games(id))),
        )?;

        let owned = keys
            .into_iter()
            .filter_map(|key| Some((key.game?, Some(key.id))));
        let collected = collections.into_iter().flatten().map(|game| (game, None));

        let mut seen = HashSet::new();
        Ok(owned
            .chain(collected)
            .filter(|(game, _)| classifications.contains(&game.classification))
            .filter(|(game, _)| seen.insert(game.id))
            .map(|(game, download_key_id)| to_game(game, download_key_id))
            .collect())
    }

    async fn game_versions(game: Game, version_path: Vec<String>) -> Result<Vec<GameVersion>> {
        let client = game_client(&game)?;

        match version_path.as_slice() {
            [] => {
                let uploads = client.uploads(&game.lookup_id).await?;
                Ok(uploads
                    .into_iter()
                    .filter(is_installable)
                    .flat_map(upload_versions)
                    .collect())
            }
            [upload_id] => {
                let builds = client.builds(upload_id).await?;
                Ok(builds
                    .into_iter()
                    .filter(|build| build.state == BuildState::Completed)
                    .map(build_version)
                    .collect())
            }
            _ => Err(invalid_version_path(&version_path)),
        }
    }

    async fn game_version_details(
        game: Game,
        version_path: Vec<String>,
    ) -> Result<GameVersionDetails> {
        let client = game_client(&game)?;
        let (upload_id, build_id) = parse_version_path(&version_path)?;

        let build = async {
            match build_id {
                Some(id) => client.build(id).await.map(Some),
                None => Ok(None),
            }
        };
        let (upload, build) = futures::try_join!(client.upload(upload_id), build)?;

        let latest = build
            .as_ref()
            .is_none_or(|build| upload.build_id == Some(build.id));

        let download_size = build
            .as_ref()
            .and_then(Build::archive_size)
            .or(upload.size.filter(|_| latest));

        let install_size = match upload
            .launch_targets_extracted_size
            .filter(|&size| size > 0 && latest)
        {
            Some(size) => Some(size),
            None => extracted_size(&client, upload_id, build_id, &operation(&upload))
                .await
                .ok()
                .flatten(),
        };

        Ok(GameVersionDetails {
            install_size,
            download_size,
        })
    }

    async fn download(game: Game, version_path: Vec<String>, _reporter: &Reporter) -> Result<()> {
        let client = game_client(&game)?;
        let (upload_id, build_id) = parse_version_path(&version_path)?;
        let (upload, mut file) = futures::try_join!(
            client.upload(upload_id),
            RemoteFile::open(async || client.download_url(upload_id, build_id).await),
        )?;

        file.install(&revision(&upload, build_id), &operation(&upload))
            .await
    }
}

fn revision(upload: &Upload, build_id: Option<&str>) -> String {
    let build_id = build_id
        .map(str::to_owned)
        .or(upload.build_id.map(|id| id.to_string()));
    match build_id {
        Some(build_id) => format!("build:{build_id}"),
        None => {
            let md5 = upload.md5_hash.as_deref().filter(|md5| !md5.is_empty());
            format!("upload:{}:{}", upload.id, md5.unwrap_or("-"))
        }
    }
}

fn client() -> Result<Client> {
    let api_key = KvStore::get(API_KEY)?.ok_or_else(|| Error::auth("not logged in"))?;
    Ok(Client::new(api_key))
}

fn game_client(game: &Game) -> Result<Client> {
    let download_key_id = game.external_ids.get(DOWNLOAD_KEY_ID).cloned();
    Ok(client()?.with_download_key(download_key_id))
}

fn to_game(game: api::Game, download_key_id: Option<u64>) -> Game {
    Game {
        name: game.title,
        lookup_id: game.id.to_string(),
        external_ids: download_key_id
            .map(|id| (DOWNLOAD_KEY_ID.to_string(), id.to_string()))
            .into_iter()
            .collect(),
        cover_url: non_empty(game.still_cover_url).or_else(|| non_empty(game.cover_url)),
        summary: non_empty(game.short_text),
        description: None,
    }
}

fn is_installable(upload: &Upload) -> bool {
    upload.storage != Storage::External && !upload.traits.contains(&UploadTrait::Preorder)
}

fn upload_versions(upload: Upload) -> impl Iterator<Item = GameVersion> {
    let id = upload.id.to_string();
    let name = non_empty(upload.display_name).unwrap_or(upload.filename);
    let children_label = (upload.storage == Storage::Build).then(|| "Build".to_string());

    let mut platforms: Vec<_> = upload.traits.into_iter().filter_map(platform).collect();
    if platforms.is_empty() {
        platforms.push(Platform::Other);
    }

    platforms.into_iter().map(move |platform| GameVersion {
        id: id.clone(),
        pretty_name: Some(name.clone()),
        platform,
        children_label: children_label.clone(),
    })
}

fn platform(upload_trait: UploadTrait) -> Option<Platform> {
    match upload_trait {
        UploadTrait::PWindows => Some(Platform::Windows),
        UploadTrait::PLinux => Some(Platform::Linux),
        UploadTrait::POsx => Some(Platform::Macos),
        UploadTrait::PAndroid => Some(Platform::Android),
        UploadTrait::Preorder | UploadTrait::Other => None,
    }
}

fn build_version(build: Build) -> GameVersion {
    let version =
        non_empty(build.user_version).unwrap_or_else(|| format!("Build {}", build.version));
    let pretty_name = match build.created_at.as_deref().and_then(|date| date.get(..10)) {
        Some(date) => format!("{version} ({date})"),
        None => version,
    };

    GameVersion {
        id: build.id.to_string(),
        pretty_name: Some(pretty_name),
        platform: Platform::Other,
        children_label: None,
    }
}

fn parse_version_path(version_path: &[String]) -> Result<(&str, Option<&str>)> {
    match version_path {
        [upload_id] => Ok((upload_id, None)),
        [upload_id, build_id] => Ok((upload_id, Some(build_id))),
        _ => Err(invalid_version_path(version_path)),
    }
}

fn invalid_version_path(version_path: &[String]) -> Error {
    Error::other(format!("unexpected version path {version_path:?}"))
}

fn operation(upload: &Upload) -> Operation {
    match upload.storage {
        Storage::Build => Operation::Extract,
        _ => Operation::Auto(upload.filename.clone()),
    }
}

async fn extracted_size(
    client: &Client,
    upload_id: &str,
    build_id: Option<&str>,
    operation: &Operation,
) -> Result<Option<u64>> {
    let mut file =
        RemoteFile::open(async || client.download_url(upload_id, build_id).await).await?;
    let info = file.inspect(operation).await?;
    Ok(info.and_then(|info| info.extracted_size))
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}
