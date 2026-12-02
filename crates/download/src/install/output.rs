use super::{
    ArchiveInfo, Observer, ignore_not_found, layout::is_reserved, lock, pipe::Pipe, stopped,
};
use cap_std::fs::{Dir, OpenOptions};
use crc32fast::Hasher;
use platform::fs::{
    Linked, create_dir_beneath, create_file_beneath, create_symlink_beneath,
    is_contained_symlink_target, make_executable,
};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, IgnoredAny},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    mem,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tracing::warn;

const BUFFER_LEN: usize = 256 * 1024;
/// Wait for this many tracked dirs before pruning.
const MIN_PRUNE_AT: usize = 64;
const MAX_QUEUED: usize = 8 * 1024 * 1024;
const MAX_THREADS: usize = 4;
const MAX_OPEN_FILES: usize = 64;
const COMPLETE: &str = "complete";
const LINKING: &str = "links";
const NESTED: &str = "nested";
// TODO(macos): check that a 1023-byte target works, `PATH_MAX` being 1024
// with the NUL.
pub const MAX_LINK_TARGET_LEN: u64 = 1023;
const MAX_LINKS_LEN: usize = 1024 * 1024;

static OPEN_FILES: Budget = Budget::new(MAX_OPEN_FILES);

pub struct Output {
    root: Arc<Dir>,
    last_dir: Option<(PathBuf, Arc<Dir>)>,
    open_dirs: HashMap<PathBuf, Weak<Dir>>,
    prune_at: usize,
    opened: HashSet<String>,
    writer: Arc<Writer>,
    observer: Arc<dyn Observer>,
    pipe: Arc<Pipe>,
}

impl Output {
    pub fn new(
        root: Arc<Dir>,
        writer: Arc<Writer>,
        observer: Arc<dyn Observer>,
        pipe: Arc<Pipe>,
    ) -> Self {
        Self {
            root,
            last_dir: None,
            open_dirs: HashMap::new(),
            prune_at: MIN_PRUNE_AT,
            opened: HashSet::new(),
            writer,
            observer,
            pipe,
        }
    }

    pub fn create_dir(&self, path: &Path) -> io::Result<()> {
        create_dir_beneath(&self.root, path).map(drop)
    }

    pub fn create(&mut self, path: &Path, executable: bool) -> io::Result<OutFile> {
        // An earlier entry with this name may still be writing, so wait for it.
        if !self.opened.insert(file_key(path)) {
            self.writer.drain()?;
        }

        let dir = self.create_parent(path)?;
        let name = path.file_name().expect("resolved paths end in a name");
        let id = self.writer.create(dir, name.into(), executable)?;
        Ok(self.out_file(id, 0, Hasher::new()))
    }

    /// Continues a file from a checkpoint if what's on disk still hashes to
    /// `crc32`. Without `crc32` it trusts what's on disk.
    pub fn reopen(&mut self, path: &Path, written: u64, crc32: Option<u32>) -> Option<OutFile> {
        self.writer.drain().ok()?;
        self.opened.insert(file_key(path));
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        let mut file = self.root.open_with(path, &options).ok()?.into_std();
        if file.metadata().ok()?.len() < written {
            return None;
        }
        // Drop what was written after the checkpoint.
        file.set_len(written).ok()?;

        let mut hasher = Hasher::new();
        match crc32 {
            Some(crc32) => {
                let mut buffer = vec![0; BUFFER_LEN];
                loop {
                    match file.read(&mut buffer).ok()? {
                        0 => break,
                        len => hasher.update(&buffer[..len]),
                    }
                }
                if hasher.clone().finalize() != crc32 {
                    return None;
                }
            }
            None => {
                file.seek(SeekFrom::Start(written)).ok()?;
            }
        }

        let id = self.writer.open(Open::Adopt(file)).ok()?;
        Some(self.out_file(id, written, hasher))
    }

    pub fn open(&self, path: &Path) -> io::Result<File> {
        self.writer.drain()?;
        Ok(self.root.open(path)?.into_std())
    }

    pub fn create_links(&self, links: Links) -> io::Result<()> {
        let root = self.root.clone();
        self.writer.after_writes(move || links.create(&root))
    }

    pub fn rename(&self, from: PathBuf, to: PathBuf) -> io::Result<()> {
        let root = self.root.clone();
        self.writer
            .after_writes(move || root.rename(from, &root, to))
    }

    pub fn move_out(&self, path: &Path, dir: Arc<Dir>, to: PathBuf) -> io::Result<()> {
        let (root, path) = (self.root.clone(), path.to_owned());
        self.writer
            .after_writes(move || ignore_not_found(root.rename(path, &dir, to)))?;
        self.writer.drain()
    }

    pub fn read_tail(&self, path: &Path, len: u64) -> io::Result<Vec<u8>> {
        self.writer.drain()?;
        let mut file = self.root.open(path)?.into_std();
        let size = file.metadata()?.len();
        let len = len.min(size);
        file.seek(SeekFrom::Start(size - len))?;
        let mut tail = vec![0; len as usize];
        file.read_exact(&mut tail)?;
        Ok(tail)
    }

    fn create_parent(&mut self, path: &Path) -> io::Result<Arc<Dir>> {
        let parent = path.parent().unwrap_or(Path::new(""));
        if let Some((last, dir)) = &self.last_dir
            && last == parent
        {
            return Ok(dir.clone());
        }

        let open = self.open_dirs.get(parent).and_then(Weak::upgrade);
        let dir = match open {
            Some(dir) => dir,
            None if parent.as_os_str().is_empty() => self.root.clone(),
            None => {
                let dir = Arc::new(create_dir_beneath(&self.root, parent)?);
                if self.open_dirs.len() >= self.prune_at {
                    self.open_dirs.retain(|_, dir| dir.strong_count() > 0);
                    self.prune_at = MIN_PRUNE_AT.max(2 * self.open_dirs.len());
                }
                self.open_dirs
                    .insert(parent.to_path_buf(), Arc::downgrade(&dir));
                dir
            }
        };

        self.last_dir = Some((parent.to_path_buf(), dir.clone()));
        Ok(dir)
    }

    #[cfg(test)]
    fn open_dirs(&self) -> usize {
        let open = self.open_dirs.values().filter(|dir| dir.strong_count() > 0);
        open.count()
    }

    fn out_file(&self, id: FileId, written: u64, hasher: Hasher) -> OutFile {
        OutFile {
            id,
            writer: self.writer.clone(),
            buffer: Vec::new(),
            hasher,
            written,
            observer: self.observer.clone(),
            pipe: self.pipe.clone(),
        }
    }
}

pub struct OutFile {
    id: FileId,
    writer: Arc<Writer>,
    buffer: Vec<u8>,
    hasher: Hasher,
    written: u64,
    observer: Arc<dyn Observer>,
    pipe: Arc<Pipe>,
}

impl OutFile {
    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn crc32(&self) -> u32 {
        self.hasher.clone().finalize()
    }

    pub fn finish(mut self) -> io::Result<(u64, u32)> {
        self.flush()?;
        Ok((self.written, self.crc32()))
    }
}

impl Drop for OutFile {
    fn drop(&mut self) {
        let _ = self.writer.close(self.id);
    }
}

impl Write for OutFile {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buffer.len() == BUFFER_LEN {
            self.flush()?;
        }
        if self.buffer.capacity() == 0 {
            self.buffer = self.writer.buffer();
        }

        let len = data.len().min(BUFFER_LEN - self.buffer.len());
        self.buffer.extend_from_slice(&data[..len]);
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pipe.is_closed() {
            return Err(stopped());
        }
        if self.buffer.is_empty() {
            return Ok(());
        }

        let buffer = mem::take(&mut self.buffer);
        let len = buffer.len() as u64;
        self.hasher.update(&buffer);
        self.writer.write(self.id, buffer)?;
        self.written += len;
        self.observer.written(len);
        Ok(())
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Links {
    targets: BTreeMap<PathBuf, String>,
    len: usize,
}

impl Links {
    pub fn add(&mut self, name: &str, path: PathBuf, target: &[u8]) -> io::Result<()> {
        let Some(target) = str::from_utf8(target)
            .ok()
            .filter(|target| is_allowed_link_target(target))
        else {
            warn_skipped_link(name, "it could point outside the install");
            return Ok(());
        };
        if target.len() as u64 > MAX_LINK_TARGET_LEN {
            warn_skipped_link(name, "its target is too long");
            return Ok(());
        }

        let len = path.as_os_str().len() + target.len();
        let replaced = self
            .targets
            .get(&path)
            .map_or(0, |old| path.as_os_str().len() + old.len());
        let total = self.len - replaced + len;
        if total > MAX_LINKS_LEN {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the archive has too many symlinks",
            ));
        }
        self.targets.insert(path, target.to_owned());
        self.len = total;
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    fn create(&self, root: &Dir) -> io::Result<()> {
        let mut unsupported = 0;
        for (path, target) in &self.targets {
            let linked = create_symlink_beneath(root, path, target).map_err(|error| {
                let message = format!("creating the symlink {} failed: {error}", path.display());
                io::Error::new(error.kind(), message)
            })?;
            match linked {
                Linked::Created => {}
                Linked::Blocked => warn!(
                    "skipped the symlink {}: something else is at its path or on the way",
                    path.display()
                ),
                Linked::Unsupported => unsupported += 1,
            }
        }

        if unsupported > 0 {
            warn!("skipped {unsupported} symlinks: the file system can't hold them");
        }
        Ok(())
    }
}

// Lowercased so names that differ only in case count as one file.
fn file_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn is_allowed_link_target(target: &str) -> bool {
    // Also refuse targets through the state and scratch dirs.
    is_contained_symlink_target(target) && !target.split(['/', '\\']).any(is_reserved)
}

pub fn warn_skipped_link(name: &str, reason: &str) {
    warn!("skipped the symlink `{}`: {reason}", name.escape_debug());
}

impl Serialize for Links {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.targets.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Links {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let targets = BTreeMap::<PathBuf, String>::deserialize(deserializer)?;
        let len = targets
            .iter()
            .map(|(path, target)| path.as_os_str().len() + target.len())
            .sum();
        Ok(Self { targets, len })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Linking<L = Links> {
    pub extracted: ArchiveInfo,
    pub links: L,
}

pub struct Checkpoints {
    dir: Arc<Dir>,
    path: PathBuf,
    identity: String,
    /// How many archives deep the install is. A saved state only applies at
    /// its own level.
    level: usize,
    format: &'static str,
    interval: Duration,
    last_saved: Instant,
    writer: Arc<Writer>,
}

#[derive(Serialize, Deserialize)]
struct SavedState<S, T> {
    identity: S,
    level: usize,
    format: S,
    state: T,
}

impl Checkpoints {
    pub fn new(
        dir: Arc<Dir>,
        path: PathBuf,
        identity: String,
        interval: Duration,
        writer: Arc<Writer>,
    ) -> Self {
        let mut checkpoints = Self {
            dir,
            path,
            identity,
            level: 0,
            format: "",
            interval,
            last_saved: Instant::now(),
            writer,
        };

        checkpoints.level = checkpoints
            .read_saved::<IgnoredAny>()
            .map_or(0, |saved| saved.level);
        checkpoints
    }

    pub fn level(&self) -> usize {
        self.level
    }

    pub fn start_over(&mut self) {
        self.level = 0;
    }

    pub fn set_format(&mut self, format: &'static str) {
        self.format = format;
    }

    pub fn load<T: DeserializeOwned>(&self) -> Option<T> {
        self.read(self.format)
    }

    pub fn completed(&self) -> Option<Option<ArchiveInfo>> {
        self.read(COMPLETE)
    }

    pub fn linking(&self) -> Option<Linking> {
        self.read(LINKING)
    }

    pub fn nested(&self) -> Option<PathBuf> {
        self.read(NESTED)
    }

    pub fn save_linking(&mut self, extracted: ArchiveInfo, links: &Links) -> io::Result<()> {
        self.format = LINKING;
        self.save(&Linking { extracted, links })
    }

    pub fn complete(&mut self, extracted: Option<ArchiveInfo>) -> io::Result<()> {
        self.format = COMPLETE;
        self.save(&extracted)
    }

    pub fn nest(&mut self, archive: &Path) -> io::Result<()> {
        self.level += 1;
        self.format = NESTED;
        self.save(&archive)
    }

    pub fn is_due(&self) -> bool {
        self.last_saved.elapsed() >= self.interval
    }

    pub fn save<T: Serialize>(&mut self, state: &T) -> io::Result<()> {
        let saved = SavedState {
            identity: self.identity.as_str(),
            level: self.level,
            format: self.format,
            state,
        };
        let saved = serde_json::to_vec(&saved)?;
        let dir = self.dir.clone();
        let path = self.path.clone();
        let temporary = path.with_added_extension("tmp");
        // Saved after the writes it describes and renamed into place so a
        // crash can't leave a partial state.
        self.writer.after_writes(move || {
            dir.write(&temporary, saved)?;
            dir.rename(temporary, &dir, path)
        })?;

        self.last_saved = Instant::now();
        Ok(())
    }

    fn read<T: DeserializeOwned>(&self, format: &str) -> Option<T> {
        let saved = self.read_saved::<T>()?;
        (saved.level == self.level && saved.format == format).then_some(saved.state)
    }

    fn read_saved<T: DeserializeOwned>(&self) -> Option<SavedState<String, T>> {
        let saved = self.dir.read(&self.path).ok()?;
        let saved: SavedState<String, T> = serde_json::from_slice(&saved).ok()?;
        (saved.identity == self.identity).then_some(saved)
    }
}

pub struct Writer {
    shards: Mutex<Vec<Shard>>,
    shared: Arc<Shared>,
    next_id: AtomicUsize,
    budget: &'static Budget,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FileId(usize);

impl Writer {
    pub fn new() -> Self {
        Self::with_budget(&OPEN_FILES)
    }

    fn with_budget(budget: &'static Budget) -> Self {
        let threads = thread::available_parallelism().map_or(1, |n| n.get().min(MAX_THREADS));
        let shared = Arc::<Shared>::default();
        let shards = (0..threads)
            .map(|index| {
                let (ops, receiver) = mpsc::channel();
                let shared = shared.clone();
                let thread = thread::Builder::new()
                    .name(format!("install-writer-{index}"))
                    .spawn(move || run_shard(&shared, &receiver))
                    .expect("spawning a thread failed");
                Shard { ops, thread }
            })
            .collect();

        Self {
            shards: Mutex::new(shards),
            shared,
            next_id: AtomicUsize::new(0),
            budget,
        }
    }

    fn create(&self, dir: Arc<Dir>, name: PathBuf, executable: bool) -> io::Result<FileId> {
        self.open(Open::Create {
            dir,
            name,
            executable,
        })
    }

    fn open(&self, open: Open) -> io::Result<FileId> {
        let permit = self.budget.take();
        self.check()?;
        let id = FileId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.send(id, Op::Open(id, open, permit))?;
        Ok(id)
    }

    fn write(&self, id: FileId, data: Vec<u8>) -> io::Result<()> {
        let len = data.len();
        {
            let mut state = self.shared.state();
            while state.queued > 0 && state.queued + len > MAX_QUEUED && state.error.is_none() {
                state = self
                    .shared
                    .room
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.check()?;
            state.queued += len;
        }

        self.send(id, Op::Write(id, data))
    }

    fn close(&self, id: FileId) -> io::Result<()> {
        self.send(id, Op::Close(id))
    }

    fn buffer(&self) -> Vec<u8> {
        let reused = self.shared.state().buffers.pop();
        reused.unwrap_or_else(|| Vec::with_capacity(BUFFER_LEN))
    }

    /// Runs `action` once everything queued so far is written.
    pub fn after_writes(
        &self,
        action: impl FnOnce() -> io::Result<()> + Send + Sync + 'static,
    ) -> io::Result<()> {
        self.check()?;
        let shards = self.shards();
        // Each shard gets the barrier. The last one to reach it runs the
        // action once.
        let action: Arc<Action> = Arc::new(Box::new(action));
        if let Some((last, rest)) = shards.split_last() {
            for shard in rest {
                let _ = shard.ops.send(Op::Barrier(action.clone()));
            }
            let _ = last.ops.send(Op::Barrier(action));
        }
        Ok(())
    }

    /// The first error writing hit, if any.
    pub fn check(&self) -> io::Result<()> {
        self.shared.state().check()
    }

    /// Waits for everything queued so far to be written.
    fn drain(&self) -> io::Result<()> {
        let (sender, receiver) = mpsc::channel();
        self.after_writes(move || {
            let _ = sender.send(());
            Ok(())
        })?;
        let _ = receiver.recv();
        self.check()
    }

    /// Waits for the threads to finish what's queued.
    pub fn shut_down(&self) {
        let shards = mem::take(&mut *self.shards());
        for Shard { ops, thread } in shards {
            drop(ops);
            let _ = thread.join();
        }
    }

    fn shards(&self) -> MutexGuard<'_, Vec<Shard>> {
        lock(&self.shards)
    }

    fn send(&self, id: FileId, op: Op) -> io::Result<()> {
        let shards = self.shards();
        // A file always goes to the same shard, so its operations stay in order.
        let sent = shards
            .get(id.0 % shards.len().max(1))
            .is_some_and(|shard| shard.ops.send(op).is_ok());
        if sent {
            Ok(())
        } else {
            Err(io::Error::other("the writer is closed"))
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.shut_down();
    }
}

struct Shard {
    ops: Sender<Op>,
    thread: JoinHandle<()>,
}

enum Op {
    Open(FileId, Open, Permit),
    Write(FileId, Vec<u8>),
    Close(FileId),
    Barrier(Arc<Action>),
}

enum Open {
    Create {
        dir: Arc<Dir>,
        name: PathBuf,
        executable: bool,
    },
    Adopt(File),
}

impl Open {
    fn into_file(self) -> io::Result<File> {
        match self {
            Self::Adopt(file) => Ok(file),
            Self::Create {
                dir,
                name,
                executable,
            } => {
                let file = create_file_beneath(&dir, &name).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("creating {} failed: {error}", name.display()),
                    )
                })?;
                if executable {
                    make_executable(&file)?;
                }
                Ok(file)
            }
        }
    }
}

type Action = Box<dyn FnOnce() -> io::Result<()> + Send + Sync>;

fn run_shard(shared: &Shared, ops: &Receiver<Op>) {
    let mut files = HashMap::new();
    let failed = || shared.state().error.is_some();
    for op in ops {
        let result = match op {
            Op::Open(..) if failed() => Ok(()),
            Op::Open(id, open, permit) => open.into_file().map(|file| {
                files.insert(id, (file, permit));
            }),
            Op::Write(id, data) => {
                let written = match files.get_mut(&id) {
                    Some((file, _)) if !failed() => file.write_all(&data),
                    _ => Ok(()),
                };
                shared.release(data);
                written
            }
            Op::Close(id) => {
                files.remove(&id);
                Ok(())
            }
            Op::Barrier(action) => match Arc::into_inner(action) {
                Some(action) if !failed() => action(),
                _ => Ok(()),
            },
        };

        if let Err(error) = result {
            shared.fail(error);
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    room: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn fail(&self, error: io::Error) {
        self.state().error.get_or_insert(error);
        self.room.notify_all();
    }

    fn release(&self, mut data: Vec<u8>) {
        let mut state = self.state();
        state.queued -= data.len();
        if data.capacity() == BUFFER_LEN {
            data.clear();
            state.buffers.push(data);
        }
        drop(state);
        self.room.notify_all();
    }
}

#[derive(Default)]
struct State {
    queued: usize,
    error: Option<io::Error>,
    buffers: Vec<Vec<u8>>,
}

impl State {
    fn check(&self) -> io::Result<()> {
        match &self.error {
            Some(error) => Err(io::Error::new(error.kind(), error.to_string())),
            None => Ok(()),
        }
    }
}

struct Budget {
    counts: Mutex<Counts>,
    room: Condvar,
    limit: usize,
}

struct Counts {
    open: usize,
    waiting: usize,
}

impl Budget {
    const fn new(limit: usize) -> Self {
        Self {
            counts: Mutex::new(Counts {
                open: 0,
                waiting: 0,
            }),
            room: Condvar::new(),
            limit,
        }
    }

    fn take(&'static self) -> Permit {
        let mut counts = self.counts();
        counts.waiting += 1;
        while counts.open >= self.limit {
            counts = self
                .room
                .wait(counts)
                .unwrap_or_else(PoisonError::into_inner);
        }
        counts.waiting -= 1;
        counts.open += 1;
        Permit(self)
    }

    fn counts(&self) -> MutexGuard<'_, Counts> {
        lock(&self.counts)
    }
}

struct Permit(&'static Budget);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.counts().open -= 1;
        self.0.room.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::testing::{Install, NoObserver};
    use std::fs;

    fn output(install: &Install) -> Output {
        let root = Arc::new(install.dir());
        Output::new(
            root,
            Arc::new(Writer::new()),
            Arc::new(NoObserver),
            Arc::default(),
        )
    }

    #[test]
    fn closes_dirs_once_their_files_are_created() {
        let install = Install::new();
        let mut output = output(&install);

        for dir in 0..100 {
            let path = Path::new("dirs").join(dir.to_string()).join("file");
            output.create(&path, false).unwrap();
        }
        output.writer.drain().unwrap();

        let open = output.open_dirs();
        assert!(open <= 1, "{open} dirs stayed open");
        assert!(install.path().join("dirs/99/file").is_file());
    }

    struct Budgeted {
        writer: Writer,
        budget: &'static Budget,
        root: Arc<Dir>,
        install: Install,
    }

    impl Budgeted {
        fn new(limit: usize) -> Arc<Self> {
            let budget = Box::leak(Box::new(Budget::new(limit)));
            let install = Install::new();
            Arc::new(Self {
                writer: Writer::with_budget(budget),
                budget,
                root: Arc::new(install.dir()),
                install,
            })
        }

        fn create(&self, name: &str) -> io::Result<FileId> {
            self.writer.create(self.root.clone(), name.into(), false)
        }

        fn open(&self) -> usize {
            self.budget.counts().open
        }

        fn waiting(&self) -> usize {
            self.budget.counts().waiting
        }
    }

    #[track_caller]
    fn finishes<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, finished) = mpsc::channel();
        thread::spawn(move || done.send(work()));
        match finished.recv_timeout(Duration::from_secs(20)) {
            Ok(done) => done,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("waited for room that never came"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the work panicked"),
        }
    }

    #[test]
    fn closing_a_file_frees_its_room() {
        let out = Budgeted::new(2);

        let writing = out.clone();
        finishes(move || {
            for i in 0..10 {
                let id = writing.create(&i.to_string()).unwrap();
                writing.writer.write(id, b"data".to_vec()).unwrap();
                writing.writer.close(id).unwrap();
            }
            writing.writer.drain().unwrap();
        });

        assert_eq!(out.open(), 0);
        assert_eq!(fs::read(out.install.path().join("9")).unwrap(), b"data");
    }

    #[test]
    fn creating_waits_for_room() {
        let out = Budgeted::new(1);
        let held = out.create("held").unwrap();

        let creating = out.clone();
        let next = thread::spawn(move || creating.create("next").map(drop));
        let watching = out.clone();
        let next = finishes(move || {
            while watching.waiting() == 0 {
                assert!(!next.is_finished(), "created without room");
                thread::yield_now();
            }
            next
        });

        out.writer.close(held).unwrap();
        finishes(move || next.join().unwrap()).unwrap();
        out.writer.drain().unwrap();
        assert_eq!(out.open(), 1, "only `next` is open");
    }

    #[test]
    fn a_failed_writer_frees_its_room() {
        let out = Budgeted::new(2);
        fs::create_dir(out.install.path().join("dir")).unwrap();

        let writing = out.clone();
        let drained = finishes(move || {
            let _ = writing.create("dir");
            for i in 0..10 {
                let _ = writing.create(&i.to_string());
            }
            let drained = writing.writer.drain();
            writing.writer.shut_down();
            drained
        });

        drained.unwrap_err();
        assert_eq!(out.open(), 0);
    }

    #[test]
    fn closing_after_a_failure_still_frees_room() {
        let out = Budgeted::new(1);

        let writing = out.clone();
        let created = finishes(move || {
            let held = writing.create("held").unwrap();
            let failing = || Err(io::Error::other("failed"));
            writing.writer.after_writes(failing).unwrap();
            writing.writer.drain().unwrap_err();
            writing.writer.close(held).unwrap();
            writing.create("next").map(drop)
        });

        created.unwrap_err();
    }

    #[test]
    fn shutting_down_frees_all_room() {
        let out = Budgeted::new(4);
        for i in 0..4 {
            out.create(&i.to_string()).unwrap();
        }

        out.writer.shut_down();

        assert_eq!(out.open(), 0);
    }
}
