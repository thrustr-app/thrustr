use cap_std::{ambient_authority, fs::Dir};
use config::paths::DOWNLOAD_SCRATCH_DIR;
use input::Input;
use layout::resolve;
use output::{Checkpoints, Linking, Links, Output, Writer};
use pipe::Pipe;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
    time::Duration,
};
use tracing::warn;

mod input;
mod layout;
mod output;
mod pipe;
mod sevenz;
#[cfg(test)]
mod testing;
mod zip;

pub use pipe::{Feeder, Pushed};

const SNIFF_LEN: u64 = 64 * 1024;
const STORE_BUFFER_LEN: usize = 1024 * 1024;
const PARTIAL_EXTENSION: &str = "tdownload";
const MAX_ARCHIVE_DEPTH: usize = 3;
const MAX_DECODER_MEMORY: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Source {
    /// Ordered byte lengths of the volumes.
    pub volumes: Vec<u64>,
    /// Identifies a specific version of the source.
    pub identity: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operation {
    Extract,
    Store(String),
    Auto(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub volume: u32,
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveInfo {
    pub extracted_size: Option<u64>,
}

impl ArchiveInfo {
    fn from_sizes(mut sizes: impl Iterator<Item = u64>) -> Self {
        Self {
            extracted_size: sizes.try_fold(0, u64::checked_add),
        }
    }
}

pub trait Observer: Send + Sync {
    fn progress(&self, processed: u64);
    fn written(&self, bytes: u64);
}

pub struct Installer {
    stopper: Stopper,
    volumes: Volumes,
    info: Arc<OnceLock<ArchiveInfo>>,
    // Held only to keep the id claimed until the installer is dropped.
    _claim: Option<Claim>,
}

impl Installer {
    pub fn install(
        source: &Source,
        operation: Operation,
        target: Target,
        observer: Arc<dyn Observer>,
        checkpoint_interval: Duration,
    ) -> io::Result<Self> {
        let id = install_id(&target.path, source, &operation);
        let (claim, job_lock) = target.root.claim(&id)?;

        let job = InstallJob {
            root: target.root,
            dir: target.dir,
            id,
            job_lock,
            identity: source.identity.clone(),
            operation,
            observer,
            checkpoint_interval,
        };

        Ok(Self::new(source, Job::Install(job), Some(claim)))
    }

    pub fn inspect(source: &Source, operation: Operation) -> Self {
        Self::new(source, Job::Inspect(operation), None)
    }

    fn new(source: &Source, job: Job, claim: Option<Claim>) -> Self {
        Self {
            stopper: Stopper {
                pipe: Arc::default(),
                job: Arc::new(Mutex::new(Some(job))),
            },
            volumes: Volumes::new(&source.volumes),
            info: Arc::default(),
            _claim: claim,
        }
    }

    pub fn next(&self) -> impl Future<Output = io::Result<Option<Range>>> + Send + use<> {
        // The install starts on the first call.
        self.start();
        let pipe = self.stopper.pipe.clone();
        let volumes = self.volumes.clone();
        async move { next_range(&pipe, &volumes).await }
    }

    fn start(&self) {
        let Some(job) = self.stopper.take_job() else {
            return;
        };

        let pipe = self.stopper.pipe.clone();
        let (volumes, info) = (self.volumes.clone(), self.info.clone());
        let spawned = std::thread::Builder::new()
            .name("install".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| job.run(&pipe, volumes)))
                    .unwrap_or_else(|_| Err(io::Error::other("the install panicked")));
                pipe.finish(result.map(|extracted| {
                    if let Some(extracted) = extracted {
                        let _ = info.set(extracted);
                    }
                }));
            });
        if let Err(error) = spawned {
            self.stopper.pipe.finish(Err(error));
        }
    }

    pub fn feed(&self) -> io::Result<Feeder> {
        self.stopper
            .pipe
            .start_feed()
            .ok_or_else(|| io::Error::other("no range was asked for"))
    }

    pub fn info(&self) -> Option<ArchiveInfo> {
        self.info.get().copied()
    }

    pub fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }

    fn stop(&self) -> impl Future<Output = ()> + Send + use<> {
        self.stopper.stop()
    }
}

impl Drop for Installer {
    fn drop(&mut self) {
        // Stopping starts as soon as `stop` is called. Dropping its future
        // only skips waiting for it.
        drop(self.stop());
    }
}

async fn next_range(pipe: &Pipe, volumes: &Volumes) -> io::Result<Option<Range>> {
    let want = std::future::poll_fn(|cx| pipe.poll_next(cx)).await?;
    Ok(want.map(|(at, end)| volumes.range(at, end)))
}

#[derive(Clone)]
pub struct Stopper {
    pipe: Arc<Pipe>,
    job: Arc<Mutex<Option<Job>>>,
}

impl Stopper {
    pub fn stop(&self) -> impl Future<Output = ()> + Send + use<> {
        // A job that never started is finished here, there's nothing to
        // wait for.
        if self.take_job().is_some() {
            self.pipe.finish(Err(stopped()));
        }

        self.pipe.close();
        let pipe = self.pipe.clone();
        std::future::poll_fn(move |cx| pipe.poll_finished(cx))
    }

    fn take_job(&self) -> Option<Job> {
        lock(&self.job).take()
    }
}

enum Job {
    Inspect(Operation),
    Install(InstallJob),
}

impl Job {
    fn run(self, pipe: &Arc<Pipe>, volumes: Volumes) -> io::Result<Option<ArchiveInfo>> {
        match self {
            Job::Inspect(operation) => {
                let mut input = Input::new(pipe.clone(), volumes, None, None);
                Ok(operation_archive(&mut input, &operation)?.map(|archive| archive.info()))
            }
            Job::Install(job) => job.run(pipe, volumes),
        }
    }
}

struct InstallJob {
    root: Root,
    dir: Dir,
    id: String,
    job_lock: Arc<Mutex<()>>,
    identity: String,
    operation: Operation,
    observer: Arc<dyn Observer>,
    checkpoint_interval: Duration,
}

impl InstallJob {
    fn run(self, pipe: &Arc<Pipe>, volumes: Volumes) -> io::Result<Option<ArchiveInfo>> {
        let _job_lock = lock(&self.job_lock);
        let scratch = Arc::new(self.root.open_scratch_dir()?);
        let writer = Arc::new(Writer::new());

        let id = &self.id;
        let mut extraction = Extraction {
            input: Input::new(
                pipe.clone(),
                volumes,
                Some((scratch.clone(), format!("{id}.spool").into())),
                Some(self.observer.clone()),
            ),
            output: Output::new(
                Arc::new(self.dir),
                writer.clone(),
                self.observer,
                pipe.clone(),
            ),
            checkpoints: Checkpoints::new(
                scratch.clone(),
                format!("{id}.state").into(),
                self.identity,
                self.checkpoint_interval,
                writer.clone(),
            ),
            stash: Stash {
                dir: scratch,
                path: format!("{id}.nested").into(),
                writer: writer.clone(),
            },
            pipe: pipe.clone(),
        };

        // Writes can still be queued and fail after the install returns.
        let installed = extraction.install(&self.operation);
        writer.shut_down();
        let installed = installed?;
        writer.check()?;
        Ok(installed)
    }
}

struct Extraction {
    input: Input,
    output: Output,
    checkpoints: Checkpoints,
    stash: Stash,
    pipe: Arc<Pipe>,
}

impl Extraction {
    fn install(&mut self, operation: &Operation) -> io::Result<Option<ArchiveInfo>> {
        let extracted = match self.checkpoints.completed() {
            Some(extracted) => extracted,
            None => {
                let extracted = match self.checkpoints.linking() {
                    Some(Linking { extracted, links }) => {
                        self.output.create_links(links)?;
                        Some(extracted)
                    }
                    None => self.extract_or_store(operation)?,
                };
                self.checkpoints.complete(extracted)?;
                extracted
            }
        };

        self.stash.discard()?;
        self.input.progress_to(self.input.len());
        Ok(extracted)
    }

    fn extract_or_store(&mut self, operation: &Operation) -> io::Result<Option<ArchiveInfo>> {
        if self.checkpoints.level() > 0 {
            if let Some(extracted) = self.resume_nested()? {
                return Ok(Some(extracted));
            }
            self.checkpoints.start_over();
        }

        match (operation_archive(&mut self.input, operation)?, operation) {
            (Some(archive), _) => self.unpack(archive, None).map(Some),
            (None, Operation::Extract) => Err(unsupported(
                "the file isn't an archive that can be extracted",
            )),
            (None, Operation::Store(name) | Operation::Auto(name)) => {
                self.store(name)?;
                self.input.end_unit()?;
                Ok(None)
            }
        }
    }

    fn store(&mut self, name: &str) -> io::Result<()> {
        let Self {
            input,
            output,
            checkpoints,
            ..
        } = self;
        checkpoints.set_format("file");
        let file_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        let path = resolve(file_name)
            .ok_or_else(|| unsupported(format!("`{}` can't be saved", name.escape_debug())))?;
        // Written under a temporary name and renamed once complete.
        let partial = path.with_added_extension(PARTIAL_EXTENSION);
        let len = input.len();

        // TODO: a crash can leave zeros in what the OS hadn't finished writing,
        // which this trusts. Saving the CRC and verifying it on resume costs around
        // 3ms per MB on a SATA SSD. Flushing at each checkpoint is another option,
        // but slower. Measure both on an HDD and investigate alternatives.
        let done = checkpoints.load::<u64>().filter(|&done| done > 0);
        let mut file = match done.and_then(|done| output.reopen(&partial, done, None)) {
            Some(file) => file,
            None => output.create(&partial, false)?,
        };
        input.seek(SeekFrom::Start(file.written()))?;

        let mut buffer = vec![0; STORE_BUFFER_LEN];
        while input.position() < len {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the download ended early",
                ));
            }
            file.write_all(&buffer[..read])?;
            if checkpoints.is_due() {
                file.flush()?;
                checkpoints.save(&file.written())?;
            }
        }

        file.finish()?;
        output.rename(partial, path)
    }

    fn unpack(
        &mut self,
        mut archive: Box<dyn Archive>,
        mut nested: Option<Input>,
    ) -> io::Result<ArchiveInfo> {
        // An archive holding a single archive is unwrapped up to
        // `MAX_ARCHIVE_DEPTH` deep.
        loop {
            let info = archive.info();
            let Extracted { links, lone_file } = self.extract(archive, nested)?;

            let deeper = self.checkpoints.level() + 1 < MAX_ARCHIVE_DEPTH;
            let next = match lone_file {
                Some(path) if deeper => self.open_nested(&path)?,
                _ => None,
            };
            let Some((next_archive, next_input)) = next else {
                if !links.is_empty() {
                    self.checkpoints.save_linking(info, &links)?;
                    self.output.create_links(links)?;
                }
                return Ok(info);
            };
            (archive, nested) = (next_archive, Some(next_input));
        }
    }

    fn extract(
        &mut self,
        archive: Box<dyn Archive>,
        mut nested: Option<Input>,
    ) -> io::Result<Extracted> {
        let input = nested.as_mut().unwrap_or(&mut self.input);
        let extracted = archive.extract(input, &mut self.output, &mut self.checkpoints)?;
        input.end_unit()?;
        Ok(extracted)
    }

    fn open_nested(&mut self, path: &Path) -> io::Result<Option<(Box<dyn Archive>, Input)>> {
        let mut lone = self.file_input(self.output.open(path)?)?;
        let Some(archive) = auto_archive(&mut lone, &path.to_string_lossy())? else {
            return Ok(None);
        };
        drop(lone);

        self.input.progress_to(self.input.len());
        self.checkpoints.nest(path)?;
        // The nested archive moves to scratch so it isn't left in the target
        // and a resume can still find it.
        self.stash.fill(&self.output, path)?;
        let stashed = self.file_input(self.stash.open()?)?;
        Ok(Some((archive, stashed)))
    }

    fn resume_nested(&mut self) -> io::Result<Option<ArchiveInfo>> {
        if let Some(path) = self.checkpoints.nested() {
            self.stash.fill(&self.output, &path)?;
        }

        let stashed = match self.stash.open() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            stashed => stashed?,
        };
        let mut stashed = self.file_input(stashed)?;
        match open_archive(&mut stashed)? {
            Some(archive) => self.unpack(archive, Some(stashed)).map(Some),
            None => Ok(None),
        }
    }

    fn file_input(&self, file: File) -> io::Result<Input> {
        Input::from_file(file, self.pipe.clone())
    }
}

struct Extracted {
    links: Links,
    lone_file: Option<PathBuf>,
}

struct Stash {
    dir: Arc<Dir>,
    path: PathBuf,
    writer: Arc<Writer>,
}

impl Stash {
    fn fill(&self, output: &Output, path: &Path) -> io::Result<()> {
        output.move_out(path, self.dir.clone(), self.path.clone())
    }

    fn open(&self) -> io::Result<File> {
        Ok(self.dir.open(&self.path)?.into_std())
    }

    fn discard(&self) -> io::Result<()> {
        let (dir, path) = (self.dir.clone(), self.path.clone());
        self.writer
            .after_writes(move || ignore_not_found(dir.remove_file(path)))
    }
}

static FORMATS: [&Format; 2] = [&zip::FORMAT, &sevenz::FORMAT];

struct Format {
    /// Lowercase file name endings `Operation::Auto` extracts.
    extensions: &'static [&'static str],
    /// Whether an archive starting with these bytes is in this format.
    sniff: fn(&[u8]) -> bool,
    /// Reads the index, failing as `Unsupported` if the archive can't be
    /// extracted.
    open: fn(&mut Input) -> io::Result<Box<dyn Archive>>,
}

trait Archive {
    fn info(&self) -> ArchiveInfo;

    fn extract(
        self: Box<Self>,
        input: &mut Input,
        output: &mut Output,
        checkpoints: &mut Checkpoints,
    ) -> io::Result<Extracted>;
}

fn operation_archive(
    input: &mut Input,
    operation: &Operation,
) -> io::Result<Option<Box<dyn Archive>>> {
    match operation {
        Operation::Extract => open_archive(input),
        Operation::Store(_) => Ok(None),
        Operation::Auto(name) => auto_archive(input, name),
    }
}

fn auto_archive(input: &mut Input, name: &str) -> io::Result<Option<Box<dyn Archive>>> {
    let lowercase = name.to_ascii_lowercase();
    let named = FORMATS
        .iter()
        .flat_map(|format| format.extensions)
        .any(|extension| lowercase.ends_with(extension));
    if !named {
        return Ok(None);
    }
    match open_archive(input) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            warn!("keeping `{}` as is: {error}", name.escape_debug());
            Ok(None)
        }
        opened => opened,
    }
}

fn open_archive(input: &mut Input) -> io::Result<Option<Box<dyn Archive>>> {
    let mut head = vec![0; SNIFF_LEN.min(input.len()) as usize];
    input.read_quietly(0, &mut head)?;
    input.seek(SeekFrom::Start(0))?;
    FORMATS
        .into_iter()
        .find(|format| (format.sniff)(&head))
        .map(|format| (format.open)(input))
        .transpose()
}

/// Where each volume starts in the source plus where the last one ends.
#[derive(Clone)]
struct Volumes(Arc<[u64]>);

impl Volumes {
    fn new(lens: &[u64]) -> Self {
        let ends = lens.iter().scan(0, |end, len| {
            *end += len;
            Some(*end)
        });
        Self(std::iter::once(0).chain(ends).collect())
    }

    fn len(&self) -> u64 {
        *self
            .0
            .last()
            .expect("the first volume's start is always there")
    }

    /// The volume holding `at`, and where it starts and ends in the source.
    /// Empty volumes are skipped.
    fn locate(&self, at: u64) -> (usize, u64, u64) {
        // The end of the source belongs to the last volume.
        let volume = (self.0.partition_point(|&start| start <= at) - 1).min(self.0.len() - 2);
        (volume, self.0[volume], self.0[volume + 1])
    }

    /// Converts the source range `at..end` to a range within the volume that
    /// holds `at`, stopping at that volume's end.
    fn range(&self, at: u64, end: u64) -> Range {
        let (volume, start, volume_end) = self.locate(at);
        Range {
            volume: volume as u32,
            start: at - start,
            end: end.min(volume_end) - start,
        }
    }
}

/// A download's dir that's opened once for all the installs into it.
#[derive(Clone)]
pub struct Root(Arc<RootDir>);

struct RootDir {
    dir: Dir,
    claims: Mutex<Claims>,
}

impl Root {
    pub fn open(path: &Path) -> io::Result<Self> {
        let dir = Dir::open_ambient_dir(path, ambient_authority())?;
        Ok(Self(Arc::new(RootDir {
            dir,
            claims: Mutex::default(),
        })))
    }

    pub fn open_target(&self, dir: &Path) -> io::Result<Target> {
        Ok(Target {
            root: self.clone(),
            path: dir.to_path_buf(),
            dir: platform::fs::create_dir_beneath(&self.0.dir, dir)?,
        })
    }

    /// Reserves `id` for a new installer. Fails if one with that id
    /// already exists. Also returns the lock its job holds while it runs.
    fn claim(&self, id: &str) -> io::Result<(Claim, Arc<Mutex<()>>)> {
        let mut claims = lock(&self.0.claims);
        if !claims.claimed.insert(id.to_owned()) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the source is already being installed there",
            ));
        }

        claims
            .job_locks
            .retain(|_, job_lock| job_lock.strong_count() > 0);
        let job_lock = claims
            .job_locks
            .get(id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let job_lock = Arc::default();
                claims
                    .job_locks
                    .insert(id.to_owned(), Arc::downgrade(&job_lock));
                job_lock
            });

        let claim = Claim {
            root: self.clone(),
            id: id.to_owned(),
        };
        Ok((claim, job_lock))
    }

    fn open_scratch_dir(&self) -> io::Result<Dir> {
        platform::fs::create_dir_beneath(&self.0.dir, Path::new(DOWNLOAD_SCRATCH_DIR))
    }
}

/// A dir under a [`Root`] opened to install into.
pub struct Target {
    root: Root,
    path: PathBuf,
    dir: Dir,
}

#[derive(Default)]
struct Claims {
    /// The ids of the installers that exist.
    claimed: HashSet<String>,
    /// A lock per id, held by an install's job while it runs, so a new job
    /// with the same id waits for one that's still stopping to finish.
    job_locks: HashMap<String, Weak<Mutex<()>>>,
}

/// Frees its installer's id once dropped.
struct Claim {
    root: Root,
    id: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        lock(&self.root.0.claims).claimed.remove(&self.id);
    }
}

fn install_id(target: &Path, source: &Source, operation: &Operation) -> String {
    let target: Vec<_> = target.iter().map(OsStr::to_string_lossy).collect();
    let volumes: Vec<_> = source.volumes.iter().map(u64::to_string).collect();
    let operation = match operation {
        Operation::Extract => "extract",
        Operation::Store(name) => &format!("store\0{name}"),
        Operation::Auto(name) => &format!("auto\0{name}"),
    };
    let key = format!(
        "{}\0{}\0{}\0{operation}",
        target.join("/"),
        source.identity,
        volumes.join(","),
    );

    // FNV-1a, since `DefaultHasher` may change between Rust releases.
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn ignore_not_found(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "the install stopped")
}

fn corrupt(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn unsupported(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message.into())
}

fn encrypted() -> io::Error {
    unsupported("the archive is password-protected")
}

fn is_retryable(error: &io::Error) -> bool {
    !matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::Unsupported
    )
}

fn entry_error(name: &str) -> impl Fn(io::Error) -> io::Error + '_ {
    move |error| {
        let message = format!("`{}` can't be extracted: {error}", name.escape_debug());
        io::Error::new(error.kind(), message)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Installer, Operation, Target,
        testing::{
            Install, Remote, Tree, check_auto, check_extracts, check_extracts_once,
            check_extracts_split, check_only_state_is_kept, everything_in, installer, link_dir,
            mixed_data, sevenz_of, tree, zip_of,
        },
    };
    use config::paths::{DOWNLOAD_SCRATCH_DIR, DOWNLOAD_STATE_DIR};
    use futures::executor::block_on;
    use std::{
        fs, io,
        path::{Path, PathBuf},
    };
    use tempfile::TempDir;

    fn store(remote: &Remote, name: &str, target: Target) -> io::Result<Installer> {
        installer(&remote.source("v1"), Operation::Store(name.into()), target)
    }

    fn save_to(target: Target, name: &str, data: &[u8], budget: u64) -> (io::Result<()>, u64) {
        let remote = Remote::new(data, budget);
        let result = store(&remote, name, target).and_then(|installer| remote.serve(&installer));
        (result, remote.fed())
    }

    fn save(install: &Install, name: &str, data: &[u8], budget: u64) -> (io::Result<()>, u64) {
        save_to(install.target(), name, data, budget)
    }

    #[track_caller]
    fn check_saves(name: &str, saved_as: &str) {
        let data = mixed_data(300_000);
        let install = Install::new();

        let (result, fed) = save(&install, name, &data, u64::MAX);

        result.unwrap_or_else(|error| panic!("saving {name:?}: {error}"));
        assert_eq!(fed, data.len() as u64, "{name:?}");
        assert_eq!(
            install.tree(),
            Tree::from([(saved_as.into(), data)]),
            "{name:?}"
        );
    }

    #[track_caller]
    fn check_refuses_to_save(name: &str) {
        let install = Install::new();

        let (result, fed) = save(&install, name, b"data", u64::MAX);

        let error = result.expect_err(&format!("{name:?} was saved"));
        assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{name:?}");
        assert_eq!(fed, 0, "{name:?}");
        let names = install.names();
        assert!(
            names.iter().all(|name| name == DOWNLOAD_SCRATCH_DIR),
            "{name:?} left {names:?}"
        );
    }

    #[test]
    fn saves_under_last_path_part() {
        for (name, saved_as) in [
            ("game.exe", "game.exe"),
            ("uploads/Game Setup.exe", "Game Setup.exe"),
            ("uploads\\v2\\game.exe", "game.exe"),
        ] {
            check_saves(name, saved_as);
        }
    }

    #[test]
    fn sanitizes_invalid_names() {
        let name = "Game: Deluxe.exe ";
        let saved_as = if cfg!(windows) {
            "Game_ Deluxe.exe_"
        } else {
            name
        };
        check_saves(name, saved_as);
    }

    #[test]
    fn refuses_names_without_file_name() {
        for name in ["", ".", "..", "uploads/", "uploads/..", "uploads\\.."] {
            check_refuses_to_save(name);
        }
    }

    #[test]
    fn refuses_names_clashing_with_download_dirs() {
        for name in [
            DOWNLOAD_STATE_DIR,
            DOWNLOAD_SCRATCH_DIR,
            ".THRUSTR",
            ".TDownload",
            "uploads/.thrustr",
        ] {
            check_refuses_to_save(name);
        }
    }

    #[test]
    fn resumes_a_stopped_file() {
        let data = mixed_data(300_000);
        for budget in [0, 1, 100_000, 299_999] {
            let install = Install::new();
            save(&install, "game.exe", &data, budget).0.unwrap_err();

            let (result, fed) = save(&install, "game.exe", &data, u64::MAX);

            result.unwrap_or_else(|error| panic!("stopped after {budget} bytes: {error}"));
            assert_eq!(
                fed,
                data.len() as u64 - budget,
                "stopped after {budget} bytes"
            );
            assert_eq!(
                install.tree(),
                Tree::from([("game.exe".into(), data.clone())])
            );
        }
    }

    #[test]
    fn skips_download_once_saved() {
        let data = mixed_data(1000);
        let install = Install::new();
        save(&install, "game.exe", &data, u64::MAX).0.unwrap();

        let (result, fed) = save(&install, "game.exe", &data, u64::MAX);

        result.unwrap();
        assert_eq!(fed, 0);
    }

    #[test]
    fn keeps_resume_state_in_scratch_dir() {
        let data = mixed_data(300_000);
        let install = Install::new();

        save(&install, "game.exe", &data, 100_000).0.unwrap_err();
        assert_eq!(
            install.names(),
            [DOWNLOAD_SCRATCH_DIR, "game.exe.tdownload"]
        );
        let states = install.scratch_names();
        assert!(
            matches!(&states[..], [state] if state.ends_with(".state")),
            "stopped with {states:?}"
        );

        save(&install, "game.exe", &data, u64::MAX).0.unwrap();
        assert_eq!(install.names(), [DOWNLOAD_SCRATCH_DIR, "game.exe"]);
        assert_eq!(install.scratch_names(), states, "the state was replaced");
    }

    #[test]
    fn stop_before_start_writes_nothing() {
        let install = Install::new();
        let remote = Remote::new(&[0; 1000], u64::MAX);
        let installer = store(&remote, "game.exe", install.target()).unwrap();

        block_on(installer.stop());

        let error = block_on(installer.next()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(install.names(), Vec::<String>::new());
    }

    #[test]
    fn refuses_to_feed_after_stopping() {
        let install = Install::new();
        let remote = Remote::new(&[0; 1000], u64::MAX);
        let installer = store(&remote, "game.exe", install.target()).unwrap();
        block_on(installer.next())
            .unwrap()
            .expect("a range was asked for");

        let stopped = installer.stop();

        assert!(installer.feed().is_err(), "a feed started after stopping");
        block_on(stopped);
    }

    #[test]
    fn shares_scratch_dir_across_target_dirs() {
        let (install, data) = (Install::new(), mixed_data(10));
        let dirs = [PathBuf::new(), PathBuf::from("a"), Path::new("a").join("b")];
        for dir in &dirs {
            let target = install.target_in(dir).unwrap();
            save_to(target, "game.exe", &data, u64::MAX).0.unwrap();
        }

        let states: Vec<_> = everything_in(install.path())
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "state"))
            .collect();
        assert_eq!(states.len(), dirs.len(), "{states:?}");
        let scratch = install.scratch();
        assert!(states.iter().all(|state| state.parent() == Some(&scratch)));

        for dir in &dirs {
            let saved = install.path().join(dir).join("game.exe");
            assert_eq!(fs::read(saved).unwrap(), data, "into {}", dir.display());
        }
    }

    #[test]
    fn installs_into_each_dir_separately() {
        let (install, data) = (Install::new(), mixed_data(1000));
        for dir in ["a", "b"] {
            let target = install.target_in(dir).unwrap();

            let (result, fed) = save_to(target, "game.exe", &data, u64::MAX);

            result.unwrap();
            assert_eq!(fed, data.len() as u64, "into {dir}");
            let saved = install.path().join(dir).join("game.exe");
            assert_eq!(fs::read(saved).unwrap(), data, "into {dir}");
        }
    }

    #[test]
    fn refuses_concurrent_installs_into_one_dir() {
        let (install, data) = (Install::new(), mixed_data(1000));
        let remote = Remote::new(&data, u64::MAX);
        let installer_in = |dir: &str| store(&remote, "game.exe", install.target_in(dir).unwrap());
        let first = installer_in("a").unwrap();

        let error = installer_in("a")
            .err()
            .expect("a second installer was made");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        let elsewhere = installer_in("b").unwrap();

        drop(first);
        let again = installer_in("a").unwrap();
        remote.serve(&again).unwrap();
        drop(elsewhere);
        assert_eq!(fs::read(install.path().join("a/game.exe")).unwrap(), data);
    }

    #[test]
    fn refuses_dirs_outside_root() {
        let (install, outside) = (Install::new(), TempDir::new().unwrap());
        assert!(link_dir(outside.path(), &install.path().join("link")));

        let relative = Path::new("..").join(outside.path().file_name().unwrap());
        for dir in [Path::new("link"), Path::new("link/game"), &relative] {
            assert!(install.target_in(dir).is_err(), "{} opened", dir.display());
        }

        assert_eq!(everything_in(outside.path()), Vec::<PathBuf>::new());
        assert!(install.target_in("real/game").is_ok());
    }

    #[test]
    fn ignores_symlink_swapped_for_target_dir() {
        let (install, outside) = (Install::new(), TempDir::new().unwrap());
        let target = install.target_in("game").unwrap();
        assert!(link_dir(outside.path(), &install.path().join("link")));

        let moved = fs::rename(install.path().join("game"), install.path().join("moved"));
        // Windows doesn't let anyone move a dir an install holds open.
        if cfg!(windows) && moved.is_err() {
            return;
        }
        moved.unwrap();
        fs::rename(install.path().join("link"), install.path().join("game")).unwrap();

        let data = mixed_data(1000);
        save_to(target, "game.exe", &data, u64::MAX).0.unwrap();

        assert_eq!(everything_in(outside.path()), Vec::<PathBuf>::new());
        assert_eq!(
            fs::read(install.path().join("moved/game.exe")).unwrap(),
            data
        );
    }

    fn game() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("game.exe", mixed_data(300_000)),
            ("data/level.pak", mixed_data(100_000)),
            ("readme.txt", b"hello".to_vec()),
        ]
    }

    fn inside(dir: &str, files: &[(&str, Vec<u8>)]) -> Vec<(String, Vec<u8>)> {
        files
            .iter()
            .map(|(name, data)| (format!("{dir}/{name}"), data.clone()))
            .collect()
    }

    #[test]
    fn extracts_split_archives() {
        let files = game();
        for file in [zip_of(&files), sevenz_of(&files)] {
            check_extracts_split(&file, &tree(&files));
        }
    }

    #[test]
    fn auto_extracts_by_name() {
        let files = game();
        let tree = tree(&files);
        for (name, file, extracted) in [
            ("game.zip", zip_of(&files), Some(&tree)),
            ("game.7z", sevenz_of(&files), Some(&tree)),
            ("Game.7Z", sevenz_of(&files), Some(&tree)),
            ("game.zip", sevenz_of(&files), Some(&tree)),
            ("game.7z", zip_of(&files), Some(&tree)),
            ("game.7z.exe", sevenz_of(&files), None),
        ] {
            check_auto(name, &file, extracted);
        }
    }

    #[test]
    fn skips_download_once_extracted() {
        check_extracts_once(&zip_of(&game()));
    }

    #[test]
    fn restarts_when_remote_changes() {
        let files = game();
        let file = zip_of(&files);
        let install = Install::new();
        install
            .extract(&file, "v1", file.len() as u64 / 2)
            .0
            .unwrap_err();

        let (result, fed) = install.extract(&file, "v2", u64::MAX);

        result.unwrap();
        assert_eq!(fed, file.len() as u64);
        assert_eq!(install.tree(), tree(&files));
    }

    #[test]
    fn never_extracts_through_a_symlinked_dir() {
        let file = zip_of(&game());
        let install = Install::new();
        let outside = TempDir::new().unwrap();
        assert!(link_dir(outside.path(), &install.path().join("data")));

        let (result, _) = install.extract(&file, "v1", u64::MAX);

        assert!(result.is_err(), "extracted through the symlink");
        assert_eq!(everything_in(outside.path()), Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    #[test]
    fn replaces_symlink_with_file() {
        let files = game();
        let (file, mut expected) = (zip_of(&files), tree(&files));
        let install = Install::new();
        fs::write(install.path().join("other.txt"), "kept").unwrap();
        std::os::unix::fs::symlink("other.txt", install.path().join("game.exe")).unwrap();

        install.extract(&file, "v1", u64::MAX).0.unwrap();

        expected.insert("other.txt".into(), b"kept".to_vec());
        assert_eq!(install.tree(), expected);
        assert!(install.links().is_empty());
    }

    #[test]
    fn extracts_lone_nested_archive() {
        let files = game();
        for file in [
            zip_of(&[("game.7z", sevenz_of(&files))]),
            sevenz_of(&[("game.zip", zip_of(&files))]),
            zip_of(&[("Game.ZIP", zip_of(&files))]),
        ] {
            check_extracts(&file, &tree(&files));
        }
    }

    #[test]
    fn extracts_at_most_three_deep() {
        let files = game();
        let fourth = sevenz_of(&files);
        let third = zip_of(&[("game.7z", &fourth)]);
        let second = sevenz_of(&[("game.zip", &third)]);
        let first = zip_of(&[("game.7z", &second)]);

        check_extracts(&second, &tree(&files));
        check_extracts(&first, &tree(&[("game.7z", &fourth)]));
    }

    #[test]
    fn keeps_nested_archive_with_siblings() {
        let inner = zip_of(&game());
        for files in [
            vec![("game.zip", inner.clone()), ("readme.txt", b"hi".to_vec())],
            vec![("game.zip", inner.clone()), ("saves/", Vec::new())],
        ] {
            check_extracts(&sevenz_of(&files), &tree(&files));
        }
    }

    #[test]
    fn keeps_lone_non_archives() {
        let inner = zip_of(&game());
        let mut unknown_method = inner.clone();
        let entry = inner.windows(4).position(|bytes| bytes == b"PK\x01\x02");
        unknown_method[entry.unwrap() + 10] = 99;
        for (name, data, extracted_as) in [
            ("setup.exe", &inner[..], "setup.exe"),
            ("game.zip", b"MZ not a zip", "game.zip"),
            ("game.zip", &unknown_method, "game.zip"),
            ("Game/Data/game.zip", &inner, "Data/game.zip"),
        ] {
            check_extracts(&sevenz_of(&[(name, data)]), &tree(&[(extracted_as, data)]));
        }
    }

    #[test]
    fn unwraps_nested_archives() {
        let files = game();
        let inner = zip_of(&inside("Inner", &files));
        let outer = sevenz_of(&[("Outer/", Vec::new()), ("Outer/game.zip", inner)]);

        check_extracts(&outer, &tree(&files));
    }

    #[test]
    fn reports_innermost_extracted_size() {
        let files = game();
        let size = files.iter().map(|(_, data)| data.len() as u64).sum();
        let file = zip_of(&[("game.7z", sevenz_of(&files))]);

        let info = Install::new().install(&file, Operation::Extract);

        assert_eq!(info.and_then(|info| info.extracted_size), Some(size));
    }

    fn stop_inside_a_nested_archive(
        files: &[(&str, Vec<u8>)],
        format: &str,
        state: serde_json::Value,
        stash: Option<&[u8]>,
    ) -> (Install, Vec<u8>) {
        let file = zip_of(&[("game.7z", sevenz_of(files))]);
        let install = Install::extracted(&file);
        for (name, _) in files {
            fs::remove_file(install.path().join(name)).unwrap();
        }

        install.edit_state(|saved| {
            assert_eq!(saved["level"], 1);
            saved["format"] = format.into();
            saved["state"] = state;
        });
        if let Some(stash) = stash {
            let state_path = install.scratch_file("state").unwrap();
            fs::write(state_path.with_extension("nested"), stash).unwrap();
        }
        (install, file)
    }

    #[track_caller]
    fn check_resumes_without_downloading(install: &Install, file: &[u8], expected: &Tree) {
        let (result, fed) = install.extract(file, "v1", 0);

        result.unwrap();
        assert_eq!(fed, 0);
        assert_eq!(&install.tree(), expected);
        check_only_state_is_kept(install);
    }

    #[test]
    fn resumes_nested_from_stash() {
        let files = game();
        let state = serde_json::json!({ "done": 0, "links": {} });
        let stash = sevenz_of(&files);
        let (install, file) = stop_inside_a_nested_archive(&files, "7z", state, Some(&stash));

        check_resumes_without_downloading(&install, &file, &tree(&files));
    }

    #[test]
    fn resumes_nested_before_stash() {
        let files = game();
        let (install, file) =
            stop_inside_a_nested_archive(&files, "nested", "game.7z".into(), None);
        fs::write(install.path().join("game.7z"), sevenz_of(&files)).unwrap();

        check_resumes_without_downloading(&install, &file, &tree(&files));
    }

    #[test]
    fn restarts_without_stash() {
        let files = game();
        let state = serde_json::json!({ "done": 0, "links": {} });
        let (install, file) = stop_inside_a_nested_archive(&files, "7z", state, None);

        let (result, fed) = install.extract(&file, "v1", u64::MAX);

        result.unwrap();
        assert_eq!(fed, file.len() as u64);
        assert_eq!(install.tree(), tree(&files));
        check_only_state_is_kept(&install);
    }
}
