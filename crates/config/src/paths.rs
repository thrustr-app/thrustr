use directories::{BaseDirs, ProjectDirs};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};
use thiserror::Error;

static PROJECT_DIRS: OnceLock<ProjectDirs> = OnceLock::new();
static BASE_DIRS: OnceLock<BaseDirs> = OnceLock::new();

pub const DOWNLOAD_STATE_DIR: &str = ".thrustr";
pub const DOWNLOAD_SCRATCH_DIR: &str = ".tdownload";

const DB_NAME: &str = "thrustr.db";

pub fn data_dir() -> &'static Path {
    project_dirs().data_dir()
}

pub fn db_path() -> PathBuf {
    data_dir().join(DB_NAME)
}

pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

#[derive(Debug, PartialEq, Error)]
pub enum ArtworkPathError {
    #[error("invalid artwork hash '{0}'")]
    InvalidHash(String),
}

pub fn artwork_dir() -> PathBuf {
    data_dir().join("artwork")
}

pub fn artwork_path(hash: &str, extension: &str) -> Result<PathBuf, ArtworkPathError> {
    artwork_path_in(&artwork_dir(), hash, extension)
}

pub fn artwork_path_in(
    dir: &Path,
    hash: &str,
    extension: &str,
) -> Result<PathBuf, ArtworkPathError> {
    if hash.len() < 4 {
        return Err(ArtworkPathError::InvalidHash(hash.to_owned()));
    }

    let mut path = dir.to_path_buf();
    path.push(&hash[0..2]);
    path.push(&hash[2..4]);
    path.push(hash);
    path.set_extension(extension);
    Ok(path)
}

pub fn plugins_dir() -> PathBuf {
    if cfg!(debug_assertions) {
        workspace_dir().join("target").join("plugins")
    } else {
        data_dir().join("plugins")
    }
}

pub fn plugin_data_dir() -> PathBuf {
    plugins_dir().join("data")
}

pub fn cache_dir() -> PathBuf {
    if cfg!(debug_assertions) {
        workspace_dir().join("target").join("cache")
    } else {
        project_dirs().cache_dir().to_path_buf()
    }
}

pub fn plugins_cache_dir() -> PathBuf {
    cache_dir().join("plugins")
}

pub fn default_install_dir() -> PathBuf {
    base_dirs().home_dir().join("Games").join("Thrustr")
}

fn project_dirs() -> &'static ProjectDirs {
    PROJECT_DIRS.get_or_init(|| {
        ProjectDirs::from("com", "thrustr", "thrustr")
            .expect("platform should provide a home directory")
    })
}

fn base_dirs() -> &'static BaseDirs {
    BASE_DIRS.get_or_init(|| BaseDirs::new().expect("platform should provide a home directory"))
}

fn workspace_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("config crate should live two levels below the workspace root")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check_artwork_path(dir: &str, hash: &str, extension: &str, expected: &str) {
        assert_eq!(
            artwork_path_in(Path::new(dir), hash, extension).expect("artwork path should be valid"),
            PathBuf::from(expected)
        );
    }

    #[test]
    fn stores_artwork_in_hash_prefix_directories() {
        check_artwork_path(
            "/artwork",
            "abcdef123456",
            "webp",
            "/artwork/ab/cd/abcdef123456.webp",
        );
    }

    #[test]
    fn uses_the_requested_extension() {
        check_artwork_path(
            "/artwork",
            "abcdef123456",
            "foo",
            "/artwork/ab/cd/abcdef123456.foo",
        );
    }

    #[test]
    fn preserves_the_base_directory() {
        check_artwork_path(
            "/data/library/artwork",
            "abcdef123456",
            "webp",
            "/data/library/artwork/ab/cd/abcdef123456.webp",
        );
    }

    #[test]
    fn malformed_hash_returns_error() {
        assert_eq!(
            artwork_path_in(Path::new("/artwork"), "abc", "webp"),
            Err(ArtworkPathError::InvalidHash("abc".to_string()))
        );
    }
}
