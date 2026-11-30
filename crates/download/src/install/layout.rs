use config::paths::{DOWNLOAD_SCRATCH_DIR, DOWNLOAD_STATE_DIR};
use platform::fs::to_windows_plain_name;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug)]
pub struct Layout {
    /// The top dir that holds every entry. It's left out of the extracted paths.
    wrapper: Option<String>,
    /// The only file, if it ends up at the top.
    lone_file: Option<PathBuf>,
}

impl Layout {
    pub fn new<'a>(entries: impl Iterator<Item = (&'a str, EntryKind)> + Clone) -> Self {
        let mut layout = Self {
            wrapper: wrapper(entries.clone()).map(str::to_owned),
            lone_file: None,
        };
        layout.lone_file = layout.find_lone_file(entries);
        layout
    }

    pub fn resolve(&self, name: &str) -> Option<PathBuf> {
        let mut parts = parts(name);
        if let Some(wrapper) = &self.wrapper
            && parts.next() != Some(wrapper.as_str())
        {
            return None;
        }
        resolve_parts(parts)
    }

    pub fn into_lone_file(self) -> Option<PathBuf> {
        self.lone_file
    }

    fn find_lone_file<'a>(
        &self,
        entries: impl Iterator<Item = (&'a str, EntryKind)>,
    ) -> Option<PathBuf> {
        // Skipped entries don't count.
        let mut placed = entries.filter_map(|(name, kind)| Some((self.resolve(name)?, kind)));
        match (placed.next(), placed.next()) {
            (Some((path, EntryKind::File)), None) if path.components().count() == 1 => Some(path),
            _ => None,
        }
    }
}

/// The one dir that holds every entry, if there is one. Entries that get
/// skipped don't count.
fn wrapper<'a>(entries: impl Iterator<Item = (&'a str, EntryKind)>) -> Option<&'a str> {
    let mut wrapper = None;
    let mut holds_any = false;
    for (name, kind) in entries.filter(|(name, _)| resolve(name).is_some()) {
        let mut parts = parts(name);
        let top = parts.next().expect("resolved names have a part");
        if *wrapper.get_or_insert(top) != top {
            return None;
        }

        let mut inner = parts.peekable();
        if inner.peek().is_none() {
            if kind != EntryKind::Dir {
                return None;
            }
        } else {
            resolve_parts(inner)?;
            holds_any = true;
        }
    }
    // App bundles are dirs that have to stay whole.
    wrapper.filter(|wrapper| holds_any && !is_app_bundle(wrapper))
}

fn is_app_bundle(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("app"))
}

pub fn resolve(name: &str) -> Option<PathBuf> {
    resolve_parts(parts(name))
}

fn parts(name: &str) -> impl Iterator<Item = &str> + Clone {
    // Archives made on Windows use backslashes.
    name.split(['/', '\\'])
        .filter(|part| !matches!(*part, "" | "."))
}

fn resolve_parts<'a>(parts: impl Iterator<Item = &'a str>) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    let mut depth = 0;
    for part in parts {
        let part = match part {
            // `Icon\r` is Finder's custom icon file.
            ".." | "Icon\r" => return None,
            // Metadata a Mac adds to zips.
            "__MACOSX" if depth == 0 => return None,
            _ if part.contains('\0') => return None,
            // Invalid names on Windows are rewritten.
            _ if cfg!(windows) => to_windows_plain_name(part),
            _ => Cow::Borrowed(part),
        };
        // Only the top level can clash with the install's own dirs.
        if depth == 0 && is_reserved(&part) {
            return None;
        }
        path.push(&*part);
        depth += 1;
    }

    (depth > 0).then_some(path)
}

pub fn is_reserved(name: &str) -> bool {
    [DOWNLOAD_STATE_DIR, DOWNLOAD_SCRATCH_DIR]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

#[cfg(test)]
mod tests {
    use super::{EntryKind, Layout, resolve};
    use std::path::PathBuf;

    /// Entries ending in `/` are dirs, in `@` symlinks, the rest files.
    fn layout(entries: &[&str]) -> Layout {
        Layout::new(entries.iter().map(|entry| {
            if let Some(name) = entry.strip_suffix('@') {
                (name, EntryKind::Symlink)
            } else if entry.ends_with('/') {
                (*entry, EntryKind::Dir)
            } else {
                (*entry, EntryKind::File)
            }
        }))
    }

    fn resolved(
        entries: &[&str],
        resolve: impl Fn(&str) -> Option<PathBuf>,
    ) -> Vec<Option<PathBuf>> {
        entries
            .iter()
            .map(|entry| resolve(entry.trim_end_matches('@')))
            .collect()
    }

    #[track_caller]
    fn check_unwraps(entries: &[&str], expected: &[Option<&str>]) {
        let expected: Vec<_> = expected
            .iter()
            .map(|path| path.map(PathBuf::from))
            .collect();
        let layout = layout(entries);
        assert_eq!(
            resolved(entries, |name| layout.resolve(name)),
            expected,
            "{entries:?}"
        );
    }

    #[track_caller]
    fn check_keeps(entries: &[&str]) {
        let layout = layout(entries);
        assert_eq!(
            resolved(entries, |name| layout.resolve(name)),
            resolved(entries, resolve),
            "{entries:?}"
        );
    }

    #[track_caller]
    fn check_lone_file(entries: &[&str], expected: Option<&str>) {
        let lone_file = layout(entries).into_lone_file();
        assert_eq!(lone_file, expected.map(PathBuf::from), "{entries:?}");
    }

    #[test]
    fn unwraps_dir_holding_every_entry() {
        check_unwraps(
            &[
                "Game/",
                "Game/game.exe",
                "Game/data/level.pak",
                "Game/saves/",
            ],
            &[
                None,
                Some("game.exe"),
                Some("data/level.pak"),
                Some("saves"),
            ],
        );
        check_unwraps(
            &["Game\\game.exe", "./Game/data/level.pak"],
            &[Some("game.exe"), Some("data/level.pak")],
        );
    }

    #[test]
    fn unwraps_past_skipped_entries() {
        check_unwraps(
            &[
                "Game/game.exe",
                "__MACOSX/Game/._game.exe",
                "../outside.exe",
            ],
            &[Some("game.exe"), None, None],
        );
    }

    #[test]
    fn unwraps_one_dir_only() {
        check_unwraps(&["Game/Data/level.pak"], &[Some("Data/level.pak")]);
    }

    #[test]
    fn keeps_entries_not_in_a_single_dir() {
        for entries in [
            &["Game/game.exe", "readme.txt"][..],
            &["Game/game.exe", "Other/game.exe"],
            &["game.exe"],
            &["Game/"],
            &["Game", "Game/game.exe"],
            &["Game@", "Game/game.exe"],
            &[],
        ] {
            check_keeps(entries);
        }
    }

    #[test]
    fn keeps_dir_whose_entries_would_be_skipped() {
        for entries in [
            &["Game/.thrustr/state.json", "Game/game.exe"][..],
            &["Game/__MACOSX/game.exe", "Game/game.exe"],
        ] {
            check_keeps(entries);
        }
    }

    #[test]
    fn keeps_app_bundles() {
        for entries in [
            &[
                "Game.app/Contents/MacOS/game",
                "Game.app/Contents/Info.plist",
            ][..],
            &["Game.APP/Contents/MacOS/game"],
        ] {
            check_keeps(entries);
        }
    }

    #[test]
    fn finds_lone_file_at_top() {
        for (entries, lone) in [
            (&["game.7z"][..], "game.7z"),
            (&["Game/game.7z"], "game.7z"),
            (&["Game/", "Game/game.7z"], "game.7z"),
            (&["game.7z", "__MACOSX/._game.7z"], "game.7z"),
        ] {
            check_lone_file(entries, Some(lone));
        }
    }

    #[test]
    fn finds_no_lone_file_otherwise() {
        for entries in [
            &["game.7z", "readme.txt"][..],
            &["game.7z", "game.7z"],
            &["game.7z", "saves/"],
            &["Game/Data/game.7z"],
            &["Game.app/game.7z"],
            &["game.7z@"],
            &["data/"],
            &[],
        ] {
            check_lone_file(entries, None);
        }
    }
}
