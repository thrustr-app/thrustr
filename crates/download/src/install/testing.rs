use super::{
    ArchiveInfo, Installer, Observer, Operation, Pushed, Range, Root, Source, Target, Volumes,
    layout::is_reserved, next_range, pipe::Pipe,
};
use ::zip::{ZipWriter, write::SimpleFileOptions};
use cap_std::fs::Dir;
use config::paths::DOWNLOAD_SCRATCH_DIR;
use futures::executor::block_on;
pub use platform::testing::link_dir;
use sevenz_turbo::{ArchiveEntry, ArchiveWriter};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs,
    future::poll_fn,
    io::{self, Cursor, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;

pub type Tree = BTreeMap<String, Vec<u8>>;
pub type Links = BTreeMap<String, String>;

pub fn made_links(links: &[(&str, &str)]) -> Links {
    let links = links
        .iter()
        .map(|&(name, target)| (name.into(), target.into()));
    if cfg!(unix) {
        links.collect()
    } else {
        Links::new()
    }
}

#[track_caller]
pub fn check_extracts(file: &[u8], expected: &Tree) {
    check_extracts_with_links(file, expected, &[]);
}

#[track_caller]
pub fn check_extracts_with_links(file: &[u8], expected: &Tree, links: &[(&str, &str)]) -> Install {
    check_extracts_from(&Remote::new(file, u64::MAX), expected, links)
}

/// Like [`check_extracts`], with `file` split into volumes.
#[track_caller]
pub fn check_extracts_split(file: &[u8], expected: &Tree) {
    let volumes = file.chunks(100_000).collect();
    check_extracts_from(&Remote::with_volumes(volumes, u64::MAX), expected, &[]);
}

#[track_caller]
fn check_extracts_from(remote: &Remote, expected: &Tree, links: &[(&str, &str)]) -> Install {
    let install = Install::new();

    install.run(remote, Operation::Extract).unwrap();

    assert_eq!(&install.tree(), expected);
    assert_eq!(install.links(), made_links(links));
    let next_to_it = names_in(install.parent.path());
    assert_eq!(next_to_it, [DIR_NAME], "written next to the download's dir");
    let len: usize = remote.volumes.iter().map(|volume| volume.len()).sum();
    assert!(
        remote.fed() <= len as u64,
        "{} bytes downloaded",
        remote.fed()
    );
    check_only_state_is_kept(&install);
    install
}

/// Extracts `file` twice, checking that the second run downloads nothing.
#[track_caller]
pub fn check_extracts_once(file: &[u8]) {
    let install = Install::extracted(file);
    let extracted = install.tree();

    let (result, fed) = install.extract(file, "v1", u64::MAX);

    result.unwrap();
    assert_eq!(fed, 0);
    assert_eq!(install.tree(), extracted);
}

#[track_caller]
pub fn check_fails(file: &[u8], kind: io::ErrorKind) -> io::Error {
    let (result, _) = Install::new().extract(file, "v1", u64::MAX);
    let error = result.expect_err("the extraction succeeded");
    assert_eq!(error.kind(), kind, "{error}");
    error
}

#[track_caller]
pub fn check_auto(name: &str, file: &[u8], extracted: Option<&Tree>) {
    let install = Install::new();

    let info = install.install(file, Operation::Auto(name.into()));

    let inspected = inspect(file, Operation::Auto(name.into())).unwrap();
    assert_eq!(inspected, info, "{name}");
    let saved = Tree::from([(name.into(), file.to_vec())]);
    assert_eq!(&install.tree(), extracted.unwrap_or(&saved), "{name}");
    let size = extracted.map(|tree| tree.values().map(|data| data.len() as u64).sum());
    let reported = info.map(|info| info.extracted_size.expect("the size is known"));
    assert_eq!(reported, size, "{name}");
}

/// Interrupts an install after every `step` bytes fed, then resumes it,
/// checking that what was already downloaded mostly isn't again.
#[track_caller]
pub fn check_resumes(file: &[u8], expected: &Tree, step: usize, slack: u64) {
    check_resumes_with_links(file, expected, &[], step, slack);
}

/// Like [`check_resumes`], with the symlinks it leaves by name and target.
#[track_caller]
pub fn check_resumes_with_links(
    file: &[u8],
    expected: &Tree,
    links: &[(&str, &str)],
    step: usize,
    slack: u64,
) {
    let links = &made_links(links);
    for budget in (0..file.len() as u64).step_by(step) {
        let install = Install::new();
        let (stopped, first) = install.extract(file, "v1", budget);
        assert!(stopped.is_err(), "stopping after {budget} bytes");

        let (resumed, second) = install.extract(file, "v1", u64::MAX);
        resumed.unwrap_or_else(|error| panic!("resuming after {budget} bytes: {error}"));
        assert_eq!(&install.tree(), expected, "stopping after {budget} bytes");
        assert_eq!(&install.links(), links, "stopping after {budget} bytes");
        let again = (first + second).saturating_sub(file.len() as u64);
        assert!(
            again <= slack,
            "stopped after {budget} bytes, {again} were downloaded again"
        );
        check_only_state_is_kept(&install);
    }
}

#[track_caller]
pub fn check_only_state_is_kept(install: &Install) {
    let kept = install.scratch_names();
    assert!(
        matches!(&kept[..], [state] if state.ends_with(".state")),
        "kept {kept:?}"
    );
    let mut reserved = install.names();
    reserved.retain(|name| is_reserved(name) && name != DOWNLOAD_SCRATCH_DIR);
    assert_eq!(reserved, Vec::<String>::new());
}

pub fn inspect(file: &[u8], operation: Operation) -> io::Result<Option<ArchiveInfo>> {
    let remote = Remote::new(file, u64::MAX);
    let installer = Installer::inspect(&remote.source("v1"), operation);
    remote.serve(&installer)?;
    Ok(installer.info())
}

pub fn extracted_size(file: &[u8]) -> Option<u64> {
    let info = inspect(file, Operation::Extract)
        .unwrap()
        .expect("the file is an archive");
    info.extracted_size
}

/// What extracting an archive of `files` leaves. Names ending in `/`
/// are empty dirs.
pub fn tree<N: AsRef<str>, D: AsRef<[u8]>>(files: &[(N, D)]) -> Tree {
    files
        .iter()
        .map(|(name, data)| (name.as_ref().to_owned(), data.as_ref().to_vec()))
        .collect()
}

pub fn zip_of<N: AsRef<str>, D: AsRef<[u8]>>(files: &[(N, D)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();

    for (name, data) in files {
        let name = name.as_ref();
        if name.ends_with('/') {
            writer.add_directory(name, options).unwrap();
        } else {
            writer.start_file(name, options).unwrap();
            writer.write_all(data.as_ref()).unwrap();
        }
    }

    writer.finish().unwrap().into_inner()
}

pub fn sevenz_of<N: AsRef<str>, D: AsRef<[u8]>>(files: &[(N, D)]) -> Vec<u8> {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    for (name, data) in files {
        let (name, data) = (name.as_ref(), data.as_ref());
        let entry = match name.strip_suffix('/') {
            Some(dir) => ArchiveEntry::new_directory(dir),
            None => ArchiveEntry::new_file(name),
        };
        let stream = (!entry.is_directory && !data.is_empty()).then_some(data);
        writer.push_archive_entry(entry, stream).unwrap();
    }

    writer.finish().unwrap().into_inner()
}

/// Compresses into many deflate blocks of every kind.
pub fn mixed_data(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        let run = (random() % 20_000) as usize + 1;
        match random() % 3 {
            0 => data.extend((0..run).map(|_| random() as u8)),
            1 => data.extend((0..run).map(|_| b"thrustr "[(random() % 8) as usize])),
            _ => data.extend(std::iter::repeat_n(random() as u8, run)),
        }
    }

    data.truncate(len);
    data
}

/// Zeroes a page of the file, similar to a power loss.
pub fn lose_a_page(path: &Path) {
    let mut data = fs::read(path).unwrap();
    data[1000..][..4096].fill(0);
    fs::write(path, data).unwrap();
}

const DIR_NAME: &str = "download";

pub struct Install {
    // Closed before the dir is deleted.
    root: Root,
    path: PathBuf,
    parent: TempDir,
}

impl Install {
    pub fn new() -> Self {
        let parent = TempDir::new().unwrap();
        let path = parent.path().join(DIR_NAME);
        fs::create_dir(&path).unwrap();
        let root = Root::open(&path).unwrap();
        Self { root, path, parent }
    }

    pub fn extracted(file: &[u8]) -> Self {
        let install = Self::new();
        install.extract(file, "v1", u64::MAX).0.unwrap();
        install
    }

    pub fn state(&self) -> serde_json::Value {
        let path = self.scratch_file("state").expect("a state was saved");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    pub fn edit_state(&self, edit: impl FnOnce(&mut serde_json::Value)) {
        let mut saved = self.state();
        edit(&mut saved);
        let path = self.scratch_file("state").unwrap();
        fs::write(path, serde_json::to_vec(&saved).unwrap()).unwrap();
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn target(&self) -> Target {
        self.target_in("").unwrap()
    }

    pub fn target_in(&self, dir: impl AsRef<Path>) -> io::Result<Target> {
        self.root.open_target(dir.as_ref())
    }

    pub fn dir(&self) -> Dir {
        self.target().dir
    }

    pub fn names(&self) -> Vec<String> {
        names_in(&self.path)
    }

    pub fn scratch(&self) -> PathBuf {
        self.path.join(DOWNLOAD_SCRATCH_DIR)
    }

    pub fn scratch_names(&self) -> Vec<String> {
        let scratch = self.scratch();
        if scratch.exists() {
            names_in(&scratch)
        } else {
            Vec::new()
        }
    }

    pub fn scratch_file(&self, extension: &str) -> Option<PathBuf> {
        let suffix = format!(".{extension}");
        let name = self
            .scratch_names()
            .into_iter()
            .find(|name| name.ends_with(&suffix))?;
        Some(self.scratch().join(name))
    }

    /// The files and empty dirs, without symlinks. See [`Install::links`].
    pub fn tree(&self) -> Tree {
        let mut tree = Tree::new();
        for path in everything_in(&self.path) {
            let name = self.name_of(&path);
            if is_reserved(name.split('/').next().unwrap()) || path.is_symlink() {
                continue;
            }
            if !path.is_dir() {
                tree.insert(name, fs::read(&path).unwrap());
            } else if fs::read_dir(&path).unwrap().next().is_none() {
                tree.insert(name + "/", Vec::new());
            }
        }
        tree
    }

    pub fn links(&self) -> Links {
        everything_in(&self.path)
            .into_iter()
            .filter(|path| path.is_symlink())
            .map(|path| {
                let target = fs::read_link(&path).unwrap();
                (self.name_of(&path), target.to_str().unwrap().to_owned())
            })
            .collect()
    }

    fn name_of(&self, path: &Path) -> String {
        let relative = path.strip_prefix(&self.path).unwrap();
        relative.to_str().unwrap().replace('\\', "/")
    }

    pub fn run(&self, remote: &Remote, operation: Operation) -> io::Result<Option<ArchiveInfo>> {
        let installer = installer(&remote.source("v1"), operation, self.target())?;
        remote.serve(&installer)?;
        Ok(installer.info())
    }

    pub fn install(&self, file: &[u8], operation: Operation) -> Option<ArchiveInfo> {
        self.run(&Remote::new(file, u64::MAX), operation).unwrap()
    }

    pub fn extract(&self, file: &[u8], identity: &str, budget: u64) -> (io::Result<()>, u64) {
        self.extract_checkpointing_every(file, identity, budget, Duration::ZERO)
    }

    pub fn extract_checkpointing_every(
        &self,
        file: &[u8],
        identity: &str,
        budget: u64,
        interval: Duration,
    ) -> (io::Result<()>, u64) {
        let remote = Remote::new(file, budget);
        let result = Installer::install(
            &remote.source(identity),
            Operation::Extract,
            self.target(),
            Arc::new(NoObserver),
            interval,
        )
        .and_then(|installer| remote.serve(&installer));
        (result, remote.fed())
    }
}

pub fn installer(source: &Source, operation: Operation, target: Target) -> io::Result<Installer> {
    Installer::install(
        source,
        operation,
        target,
        Arc::new(NoObserver),
        Duration::ZERO,
    )
}

pub struct NoObserver;

impl Observer for NoObserver {
    fn progress(&self, _: u64) {}
    fn written(&self, _: u64) {}
}

/// Odd sizes so every boundary lands inside a chunk somewhere.
const CHUNK_LENS: [usize; 5] = [1, 13, 4096, 29, 70_000];

/// A remote file that stops being served after `budget` bytes.
pub struct Remote<'a> {
    volumes: Vec<&'a [u8]>,
    budget: u64,
    fed: Cell<u64>,
    requests: RefCell<Vec<Range>>,
}

impl<'a> Remote<'a> {
    pub fn new(file: &'a [u8], budget: u64) -> Self {
        Self::with_volumes(vec![file], budget)
    }

    pub fn with_volumes(volumes: Vec<&'a [u8]>, budget: u64) -> Self {
        Self {
            volumes,
            budget,
            fed: Cell::default(),
            requests: RefCell::default(),
        }
    }

    pub fn source(&self, identity: &str) -> Source {
        Source {
            volumes: self
                .volumes
                .iter()
                .map(|volume| volume.len() as u64)
                .collect(),
            identity: identity.into(),
        }
    }

    pub fn fed(&self) -> u64 {
        self.fed.get()
    }

    pub fn requests(&self) -> Vec<Range> {
        self.requests.borrow().clone()
    }

    pub fn serve(&self, installer: &Installer) -> io::Result<()> {
        installer.start();
        let result = self.serve_pipe(&installer.stopper.pipe, &installer.volumes);
        block_on(installer.stop());
        result
    }

    pub fn serve_pipe(&self, pipe: &Arc<Pipe>, volumes: &Volumes) -> io::Result<()> {
        block_on(async {
            while let Some(range) = next_range(pipe, volumes).await? {
                self.requests.borrow_mut().push(range);
                let feeder = pipe.start_feed().expect("a range was asked for");
                let volume = self.volumes[range.volume as usize];
                let mut data = &volume[range.start as usize..range.end as usize];
                let mut lens = CHUNK_LENS.into_iter().cycle();
                while !data.is_empty() {
                    let left = self.budget - self.fed.get();
                    if left == 0 {
                        // What arrived before the connection dropped still gets decoded.
                        drop(feeder);
                        next_range(pipe, volumes).await?;
                        return Err(io::Error::other("connection lost"));
                    }
                    let len = lens.next().unwrap().min(data.len()).min(left as usize);
                    match poll_fn(|cx| feeder.poll_push(cx, &data[..len])).await {
                        Pushed::Taken(taken) => {
                            data = &data[taken..];
                            self.fed.set(self.fed.get() + taken as u64);
                        }
                        Pushed::Stop => break,
                    }
                }
            }
            Ok(())
        })
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

pub fn everything_in(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(everything_in(&path));
        }
        found.push(path);
    }
    found
}
