use super::{Observer, Volumes, ignore_not_found, lock, pipe::Pipe, stopped};
use cap_std::fs::{Dir, OpenOptions};
use platform::fs::{At, read_at, write_at};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// Units smaller than this restart from the network rather than being spooled.
const MIN_SPOOLED: u64 = if cfg!(test) { 1024 } else { 4 * 1024 * 1024 };
const MAX_CACHED: usize = 16 * 1024 * 1024;
const PROGRESS_STEP: u64 = 512 * 1024;
const SPOOL_HEADER_LEN: u64 = 8;

/// Clones share the cache and spool, but each has its own position.
#[derive(Clone)]
pub struct Input {
    shared: Arc<Shared>,
    position: u64,
}

impl Input {
    pub fn new(
        pipe: Arc<Pipe>,
        volumes: Volumes,
        spool: Option<(Arc<Dir>, PathBuf)>,
        observer: Option<Arc<dyn Observer>>,
    ) -> Self {
        let spool = spool.map(|(dir, path)| Spool::open(dir, path));
        Self {
            shared: Arc::new(Shared {
                pipe,
                file: None,
                volumes,
                observer,
                state: Mutex::new(State {
                    spool,
                    ..State::default()
                }),
            }),
            position: 0,
        }
    }

    pub fn from_file(file: File, pipe: Arc<Pipe>) -> io::Result<Self> {
        let volumes = Volumes::new(&[file.metadata()?.len()]);
        Ok(Self {
            shared: Arc::new(Shared {
                pipe,
                file: Some(file),
                volumes,
                observer: None,
                state: Mutex::default(),
            }),
            position: 0,
        })
    }

    pub fn len(&self) -> u64 {
        self.shared.volumes.len()
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    /// Reads after this don't count as progress and are kept in memory until
    /// `set_limit` drops them.
    pub fn set_quiet(&self, quiet: bool) {
        lock(&self.shared.state).quiet = quiet;
    }

    /// Like `read_exact` at `at`, without counting as progress. The bytes stay
    /// cached.
    pub fn read_quietly(&mut self, at: u64, buf: &mut [u8]) -> io::Result<()> {
        let (quiet, limit) = {
            let mut state = lock(&self.shared.state);
            let previous = (state.quiet, state.limit);
            state.quiet = true;
            state.limit = Some(at + buf.len() as u64);
            previous
        };

        self.position = at;
        let read = self.read_exact(buf);

        let mut state = lock(&self.shared.state);
        state.quiet = quiet;
        state.limit = limit;
        read
    }

    pub fn set_limit(&self, limit: Option<u64>) {
        let mut state = lock(&self.shared.state);
        state.limit = limit;
        if let Some(limit) = limit {
            state.cache.retain(|(start, _)| *start < limit);
        }
    }

    /// Starts a unit that decodes from `start`, keeping its bytes until
    /// `end_unit` so a later run can decode it again without downloading them.
    /// Only units of `MIN_SPOOLED` or more are kept and returns whether this one is.
    pub fn begin_unit(&self, start: u64, len: u64) -> io::Result<bool> {
        lock(&self.shared.state)
            .spool
            .as_mut()
            .map_or(Ok(false), |spool| spool.begin(start, len))
    }

    pub fn end_unit(&self) -> io::Result<()> {
        lock(&self.shared.state)
            .spool
            .as_mut()
            .map_or(Ok(()), Spool::discard)
    }

    pub fn progress_to(&self, at: u64) {
        self.shared.progress_to(at);
    }
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let at = self.position;
        if at >= self.len() || buf.is_empty() {
            return Ok(0);
        }

        // A read never crosses a volume.
        let (_, _, volume_end) = self.shared.volumes.locate(at);
        let len = buf.len().min((volume_end - at) as usize);
        let read = self.shared.read_at(at, volume_end, &mut buf[..len])?;
        self.position += read as u64;
        self.shared.progress_to(self.position);
        Ok(read)
    }
}

impl Seek for Input {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.len().checked_add_signed(offset),
        };
        self.position = position
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.position)
    }
}

struct Shared {
    pipe: Arc<Pipe>,
    /// Set when reading a local file instead of the pipe.
    file: Option<File>,
    volumes: Volumes,
    observer: Option<Arc<dyn Observer>>,
    state: Mutex<State>,
}

impl Shared {
    /// Reads from the file, the spool or the cache if they hold `at`,
    /// otherwise from the pipe. What a spooled unit reads from elsewhere is
    /// spooled.
    fn read_at(&self, at: u64, volume_end: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.pipe.is_closed() {
            return Err(stopped());
        }
        if let Some(file) = &self.file {
            return read_at(file, buf, at);
        }

        let mut state = lock(&self.state);
        if let Some(read) = state.spool.as_ref().and_then(|spool| spool.read(at, buf)) {
            return read;
        }

        let cached = state.cached_at(at).map(|cached| {
            let len = cached.len().min(buf.len());
            buf[..len].copy_from_slice(&cached[..len]);
            len
        });
        let len = match cached {
            Some(len) => len,
            None => {
                let next_cached = state.cache.iter().map(|(start, _)| *start);
                let end = state
                    .limit
                    .into_iter()
                    .chain(next_cached)
                    .filter(|&end| end > at)
                    .fold(volume_end, u64::min);
                // Don't hold the lock while waiting for the download.
                drop(state);
                let len = self.pipe.read(at, end, buf)?;
                state = lock(&self.state);
                if state.quiet {
                    state.cache(at, &buf[..len]);
                }
                len
            }
        };

        if let Some(spool) = &mut state.spool {
            spool.append(at, &buf[..len])?;
        }
        Ok(len)
    }

    fn progress_to(&self, at: u64) {
        let mut state = lock(&self.state);
        if state.quiet {
            return;
        }

        // Seeking back doesn't undo progress.
        state.processed = state.processed.max(at);
        if state.processed >= state.reported + PROGRESS_STEP
            || state.processed == self.volumes.len()
        {
            state.reported = state.processed;
            let processed = state.processed;
            // Notify without holding the lock.
            drop(state);
            if let Some(observer) = &self.observer {
                observer.progress(processed);
            }
        }
    }
}

#[derive(Default)]
struct State {
    cache: Vec<(u64, Vec<u8>)>,
    spool: Option<Spool>,
    quiet: bool,
    limit: Option<u64>,
    processed: u64,
    reported: u64,
}

impl State {
    fn cached_at(&self, at: u64) -> Option<&[u8]> {
        self.cache.iter().find_map(|(start, bytes)| {
            let offset = at.checked_sub(*start)?;
            bytes.get(offset as usize..).filter(|rest| !rest.is_empty())
        })
    }

    fn cache(&mut self, at: u64, bytes: &[u8]) {
        let cached: usize = self.cache.iter().map(|(_, cached)| cached.len()).sum();
        if cached + bytes.len() > MAX_CACHED {
            return;
        }

        match self.cache.last_mut() {
            Some((start, cached)) if *start + cached.len() as u64 == at => {
                cached.extend_from_slice(bytes);
            }
            _ => self.cache.push((at, bytes.to_vec())),
        }
    }
}

struct Spool {
    dir: Arc<Dir>,
    path: PathBuf,
    /// Whether there might be a file to remove. Saves a call when there isn't.
    file_may_exist: bool,
    unit: Option<SpooledUnit>,
}

impl Spool {
    fn open(dir: Arc<Dir>, path: PathBuf) -> Self {
        let opened = dir.open_with(&path, OpenOptions::new().read(true).write(true));
        let file_may_exist =
            !matches!(&opened, Err(error) if error.kind() == io::ErrorKind::NotFound);
        // A spool left by an earlier run continues if `begin` asks for the
        // same start.
        let unit = opened.ok().and_then(|file| {
            let file = file.into_std();
            let mut header = [0; SPOOL_HEADER_LEN as usize];
            (&file).read_exact(&mut header).ok()?;
            let len = file.metadata().ok()?.len() - SPOOL_HEADER_LEN;
            Some(SpooledUnit {
                file,
                start: u64::from_le_bytes(header),
                len,
                appending: false,
            })
        });

        Self {
            dir,
            path,
            file_may_exist,
            unit,
        }
    }

    fn begin(&mut self, start: u64, len: u64) -> io::Result<bool> {
        if let Some(unit) = &mut self.unit
            && unit.start == start
        {
            unit.appending = true;
            return Ok(true);
        }
        self.discard()?;
        if len < MIN_SPOOLED {
            return Ok(false);
        }

        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(true);
        let file = self.dir.open_with(&self.path, &options)?.into_std();
        self.file_may_exist = true;
        write_at(&file, At::Offset(0), &start.to_le_bytes())?;
        self.unit = Some(SpooledUnit {
            file,
            start,
            len: 0,
            appending: true,
        });
        Ok(true)
    }

    fn discard(&mut self) -> io::Result<()> {
        self.unit = None;
        if self.file_may_exist {
            ignore_not_found(self.dir.remove_file(&self.path))?;
            self.file_may_exist = false;
        }
        Ok(())
    }

    fn read(&self, at: u64, buf: &mut [u8]) -> Option<io::Result<usize>> {
        let unit = self.unit.as_ref()?;
        let offset = at
            .checked_sub(unit.start)
            .filter(|&offset| offset < unit.len)?;
        let len = buf.len().min((unit.len - offset) as usize);
        Some(read_at(
            &unit.file,
            &mut buf[..len],
            SPOOL_HEADER_LEN + offset,
        ))
    }

    fn append(&mut self, at: u64, data: &[u8]) -> io::Result<()> {
        // Only add data that continues right where the spool ends to avoid
        // gaps in the spool.
        let Some(unit) = self
            .unit
            .as_mut()
            .filter(|unit| unit.appending && unit.start + unit.len == at)
        else {
            return Ok(());
        };

        write_at(&unit.file, At::Offset(SPOOL_HEADER_LEN + unit.len), data)?;
        unit.len += data.len() as u64;
        Ok(())
    }
}

struct SpooledUnit {
    file: File,
    /// Where the unit starts in the source.
    start: u64,
    len: u64,
    /// Whether new reads are added to the unit.
    appending: bool,
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            Range, Volumes,
            testing::{Remote, mixed_data},
        },
        Input, Pipe,
    };
    use std::{
        io::{self, Read, Seek, SeekFrom, Write},
        ops,
        panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
        sync::Arc,
    };

    fn reading(file: &[u8], read: impl FnOnce(&mut Input) + Send) -> (Vec<Range>, Input) {
        let remote = Remote::new(file, u64::MAX);
        let pipe = Arc::new(Pipe::default());
        let volumes = Volumes::new(&[file.len() as u64]);
        let mut input = Input::new(pipe.clone(), volumes.clone(), None, None);

        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let read = catch_unwind(AssertUnwindSafe(|| read(&mut input)));
                pipe.finish(Ok(()));
                read
            });
            remote.serve_pipe(&pipe, &volumes).unwrap();
            reader
                .join()
                .unwrap()
                .unwrap_or_else(|panic| resume_unwind(panic));
        });
        (remote.requests(), input)
    }

    #[track_caller]
    fn check_reads_quietly(input: &mut Input, file: &[u8], range: ops::Range<usize>) {
        let mut buf = vec![0; range.len()];
        input.read_quietly(range.start as u64, &mut buf).unwrap();
        assert_eq!(buf, file[range]);
    }

    fn asked(start: u64, end: u64) -> Range {
        Range {
            volume: 0,
            start,
            end,
        }
    }

    #[test]
    fn the_limit_drops_quiet_reads_past_it() {
        let file = mixed_data(1000);

        let (requests, _) = reading(&file, |input| {
            check_reads_quietly(input, &file, 0..10);
            check_reads_quietly(input, &file, 900..1000);
            input.set_limit(Some(500));
            check_reads_quietly(input, &file, 0..10);
            check_reads_quietly(input, &file, 900..1000);
        });

        assert_eq!(requests, [asked(0, 10), asked(900, 1000), asked(900, 1000)]);
    }

    fn from_file(data: &[u8]) -> Input {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(data).unwrap();
        Input::from_file(file, Arc::default()).unwrap()
    }

    #[test]
    fn reads_a_file_without_the_pipe() {
        let data = mixed_data(1000);
        let mut input = from_file(&data);

        check_reads_quietly(&mut input, &data, 900..1000);
        input.seek(SeekFrom::Start(0)).unwrap();
        let mut read = Vec::new();
        input.read_to_end(&mut read).unwrap();

        assert_eq!(input.len(), 1000);
        assert_eq!(read, data);
    }

    #[track_caller]
    fn check_stops_once_the_pipe_closes(mut input: Input) {
        input.shared.pipe.close();

        input.seek(SeekFrom::Start(0)).unwrap();
        let error = input.read(&mut [0; 10]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn stops_reading_a_file_once_the_pipe_closes() {
        check_stops_once_the_pipe_closes(from_file(&mixed_data(1000)));
    }

    #[test]
    fn stops_reading_cached_bytes_once_the_pipe_closes() {
        let file = mixed_data(1000);
        let (_, input) = reading(&file, |input| check_reads_quietly(input, &file, 0..100));

        check_stops_once_the_pipe_closes(input);
    }
}
