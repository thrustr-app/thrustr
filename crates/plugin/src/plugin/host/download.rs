use crate::{
    plugin::{
        PluginState,
        state::{DATA_MOUNT, DOWNLOAD_MOUNT},
    },
    wit::thrustr::plugin::{
        download::{
            ArchiveInfo, DownloadPhase as PluginPhase, Host as DownloadHost, HostInstaller,
            HostInstallerWithStore, HostReporter, Operation as PluginOperation,
            PhaseProgress as PluginProgress, Range as PluginRange, Source as PluginSource,
        },
        types::Error as PluginError,
    },
};
use ::download::install::{
    self, Feeder, Observer, Operation, Pushed, Root, Source, Stopper, Target,
};
use domain::download::{DownloadPhase, DownloadReporter, PhaseProgress};
use futures::future::join_all;
use platform::fs::is_windows_plain_name;
use std::{
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use wasmtime::{
    StoreContextMut,
    component::{
        Accessor, Resource, Source as StreamSource, StreamConsumer, StreamReader, StreamResult,
    },
};
use wasmtime_wasi::{ResourceTableError, WasiView};

const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const MAX_LIVE_INSTALLERS: usize = 8;

pub struct Reporter;

pub struct Installer {
    inner: install::Installer,
    /// Held while the plugin keeps the installer.
    _slot: OwnedSemaphorePermit,
}

impl PluginState {
    pub fn reporter(&mut self) -> wasmtime::Result<Resource<Reporter>> {
        let reporter = self.ctx().table.push(Reporter)?;
        Ok(Resource::new_borrow(reporter.rep()))
    }

    fn installer(
        &mut self,
        installer: &Resource<Installer>,
    ) -> Result<&install::Installer, ResourceTableError> {
        Ok(&self.ctx().table.get(installer)?.inner)
    }

    fn push_installer(
        &mut self,
        installer: Result<Installer, PluginError>,
    ) -> wasmtime::Result<Result<Resource<Installer>, PluginError>> {
        match installer {
            Ok(installer) => Ok(Ok(self.ctx().table.push(installer)?)),
            Err(error) => Ok(Err(error)),
        }
    }
}

impl DownloadHost for PluginState {}

impl HostReporter for PluginState {
    fn report(&mut self, _reporter: Resource<Reporter>, phase: PluginPhase) {
        if let Some(download) = &self.download {
            download.progress.report(phase.into());
        }
    }

    fn drop(&mut self, reporter: Resource<Reporter>) -> wasmtime::Result<()> {
        self.ctx().table.delete(reporter)?;
        Ok(())
    }
}

impl HostInstaller for PluginState {
    fn install(
        &mut self,
        source: PluginSource,
        operation: PluginOperation,
        dir: String,
    ) -> wasmtime::Result<Result<Resource<Installer>, PluginError>> {
        let installer = self
            .installers
            .install(self.download.as_ref(), source, operation, &dir);
        self.push_installer(installer)
    }

    fn inspect(
        &mut self,
        source: PluginSource,
        operation: PluginOperation,
    ) -> wasmtime::Result<Result<Resource<Installer>, PluginError>> {
        let installer = self.installers.inspect(source, operation);
        self.push_installer(installer)
    }

    fn info(&mut self, installer: Resource<Installer>) -> wasmtime::Result<Option<ArchiveInfo>> {
        Ok(self.installer(&installer)?.info().map(Into::into))
    }

    fn drop(&mut self, installer: Resource<Installer>) -> wasmtime::Result<()> {
        self.ctx().table.delete(installer)?;
        Ok(())
    }
}

impl HostInstallerWithStore<PluginState> for PluginState {
    async fn next(
        accessor: &Accessor<PluginState, Self>,
        installer: Resource<Installer>,
    ) -> wasmtime::Result<Result<Option<PluginRange>, PluginError>> {
        let next =
            accessor.with(|mut access| access.get().installer(&installer).map(|i| i.next()))?;
        Ok(next.await.map(|range| range.map(Into::into)).map_err(other))
    }

    async fn feed(
        accessor: &Accessor<PluginState, Self>,
        installer: Resource<Installer>,
        data: StreamReader<u8>,
    ) -> wasmtime::Result<Result<(), PluginError>> {
        // Closes the stream unless it's piped.
        let data = data.guard(accessor);

        let feeder =
            accessor.with(|mut access| access.get().installer(&installer).map(|i| i.feed()))?;
        let feeder = match feeder {
            Ok(feeder) => feeder,
            Err(error) => return Ok(Err(other(error))),
        };

        let (done, consumed) = oneshot::channel();
        let consumer = FeedConsumer {
            feeder,
            _done: done,
        };

        accessor.with(|access| data.into_stream().pipe(access, consumer))?;
        let _ = consumed.await;
        Ok(Ok(()))
    }
}

struct FeedConsumer {
    feeder: Feeder,
    /// Closes once the consumer is dropped.
    _done: oneshot::Sender<()>,
}

impl<D> StreamConsumer<D> for FeedConsumer {
    type Item = u8;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        source: StreamSource<'_, u8>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut source = source.as_direct(store);
        match self.feeder.poll_push(cx, source.remaining()) {
            Poll::Ready(Pushed::Taken(len)) => {
                source.mark_read(len);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Pushed::Stop) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// The installers a call started.
#[derive(Clone)]
pub struct Installers {
    stoppers: Arc<Mutex<Vec<Stopper>>>,
    slots: Arc<Semaphore>,
}

impl Default for Installers {
    fn default() -> Self {
        Self {
            stoppers: Arc::default(),
            slots: Arc::new(Semaphore::new(MAX_LIVE_INSTALLERS)),
        }
    }
}

impl Installers {
    fn install(
        &self,
        download: Option<&DownloadMount>,
        source: PluginSource,
        operation: PluginOperation,
        dir: &str,
    ) -> Result<Installer, PluginError> {
        self.start(|| {
            let (download, dir) = open_dir(dir, download).map_err(other)?;
            let source = Source::try_from(source)?;
            let observer = download.progress.observer(source.volumes.iter().sum());

            install::Installer::install(
                &source,
                operation.into(),
                dir,
                Arc::new(observer),
                CHECKPOINT_INTERVAL,
            )
            .map_err(other)
        })
    }

    fn inspect(
        &self,
        source: PluginSource,
        operation: PluginOperation,
    ) -> Result<Installer, PluginError> {
        self.start(|| {
            let source = Source::try_from(source)?;
            Ok(install::Installer::inspect(&source, operation.into()))
        })
    }

    fn start(
        &self,
        start: impl FnOnce() -> Result<install::Installer, PluginError>,
    ) -> Result<Installer, PluginError> {
        let slot = self.slots.clone().try_acquire_owned().map_err(|_| {
            other(format!(
                "a call can have at most {MAX_LIVE_INSTALLERS} installers at once"
            ))
        })?;

        let installer = start()?;
        lock(&self.stoppers).push(installer.stopper());
        Ok(Installer {
            inner: installer,
            _slot: slot,
        })
    }

    pub async fn stop(&self) {
        let stopped: Vec<_> = lock(&self.stoppers).iter().map(Stopper::stop).collect();
        join_all(stopped).await;
    }
}

pub struct DownloadMount {
    root: Root,
    progress: Arc<Progress>,
}

impl DownloadMount {
    pub fn new(root: Root, reporter: Arc<dyn DownloadReporter>) -> Self {
        Self {
            root,
            progress: Progress::new(reporter),
        }
    }
}

struct Progress {
    reporter: Arc<dyn DownloadReporter>,
    counts: Mutex<Counts>,
}

impl Progress {
    fn new(reporter: Arc<dyn DownloadReporter>) -> Arc<Self> {
        Arc::new(Self {
            reporter,
            counts: Mutex::default(),
        })
    }

    fn observer(self: &Arc<Self>, total: u64) -> InstallProgress {
        let mut counts = lock(&self.counts);
        counts.processed.push(0);
        counts.total = counts.total.saturating_add(total);
        InstallProgress {
            progress: self.clone(),
            index: counts.processed.len() - 1,
        }
    }

    fn report(&self, phase: DownloadPhase) {
        match phase {
            DownloadPhase::Downloading(own) => {
                let mut counts = lock(&self.counts);
                counts.own = Some(own);
                counts.report(self.reporter.as_ref());
            }
            phase => self.reporter.report(phase),
        }
    }
}

#[derive(Default)]
struct Counts {
    own: Option<PhaseProgress>,
    processed: Vec<u64>,
    total: u64,
}

impl Counts {
    fn report(&self, reporter: &dyn DownloadReporter) {
        let own = self.own.unwrap_or(PhaseProgress {
            processed: 0,
            total: Some(0),
        });

        let processed = self
            .processed
            .iter()
            .fold(own.processed, |sum, &processed| {
                sum.saturating_add(processed)
            });

        reporter.report(DownloadPhase::Downloading(PhaseProgress {
            processed,
            total: own.total.map(|total| total.saturating_add(self.total)),
        }));
    }
}

struct InstallProgress {
    progress: Arc<Progress>,
    index: usize,
}

impl Observer for InstallProgress {
    fn progress(&self, processed: u64) {
        let mut counts = lock(&self.progress.counts);
        counts.processed[self.index] = processed;
        counts.report(self.progress.reporter.as_ref());
    }

    fn written(&self, bytes: u64) {
        self.progress.reporter.written(bytes);
    }
}

fn open_dir<'a>(
    path: &str,
    download: Option<&'a DownloadMount>,
) -> Result<(&'a DownloadMount, Target), String> {
    let dir = download_dir(path)?;
    let download =
        download.ok_or_else(|| format!("{DOWNLOAD_MOUNT} only exists in download calls"))?;
    let target = download
        .root
        .open_target(&dir)
        .map_err(|error| format!("opening `{path}` failed: {error}"))?;
    Ok((download, target))
}

fn download_dir(path: &str) -> Result<PathBuf, String> {
    let invalid = || format!("`{path}` isn't a dir in {DOWNLOAD_MOUNT}");

    let mut parts = path
        .strip_prefix('/')
        .ok_or_else(invalid)?
        .split('/')
        .filter(|part| !matches!(*part, "" | "."));
    match format!("/{}", parts.next().unwrap_or_default()).as_str() {
        DOWNLOAD_MOUNT => {}
        DATA_MOUNT => {
            return Err(format!(
                "installers can only write to {DOWNLOAD_MOUNT}, not {DATA_MOUNT}"
            ));
        }
        _ => return Err(invalid()),
    }

    let mut dir = PathBuf::new();
    for part in parts {
        if !is_windows_plain_name(part) {
            return Err(invalid());
        }
        dir.push(part);
    }

    Ok(dir)
}

fn other(error: impl ToString) -> PluginError {
    PluginError::Other(error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TryFrom<PluginSource> for Source {
    type Error = PluginError;

    fn try_from(value: PluginSource) -> Result<Self, PluginError> {
        value
            .volumes
            .iter()
            .try_fold(0u64, |len, &volume| len.checked_add(volume))
            .ok_or_else(|| other("the source's volumes add up to more than 2^64 bytes"))?;

        Ok(Self {
            volumes: value.volumes,
            identity: value.identity,
        })
    }
}

impl From<PluginOperation> for Operation {
    fn from(value: PluginOperation) -> Self {
        match value {
            PluginOperation::Extract => Self::Extract,
            PluginOperation::Store(name) => Self::Store(name),
            PluginOperation::Auto(name) => Self::Auto(name),
        }
    }
}

impl From<install::Range> for PluginRange {
    fn from(value: install::Range) -> Self {
        Self {
            volume: value.volume,
            start: value.start,
            end: value.end,
        }
    }
}

impl From<install::ArchiveInfo> for ArchiveInfo {
    fn from(value: install::ArchiveInfo) -> Self {
        Self {
            extracted_size: value.extracted_size,
        }
    }
}

impl From<PluginPhase> for DownloadPhase {
    fn from(value: PluginPhase) -> Self {
        match value {
            PluginPhase::Downloading(progress) => Self::Downloading(progress.into()),
            PluginPhase::Verifying(progress) => Self::Verifying(progress.into()),
            PluginPhase::Finalizing => Self::Finalizing,
        }
    }
}

impl From<PluginProgress> for PhaseProgress {
    fn from(value: PluginProgress) -> Self {
        Self {
            processed: value.processed,
            total: value.total,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform::testing::link_dir;
    use std::{fs, path::Path};
    use tempfile::TempDir;

    #[derive(Default)]
    struct Reports {
        phases: Mutex<Vec<DownloadPhase>>,
        written: Mutex<u64>,
    }

    impl DownloadReporter for Reports {
        fn report(&self, phase: DownloadPhase) {
            self.phases.lock().unwrap().push(phase);
        }

        fn received(&self, _bytes: u64) {}

        fn written(&self, bytes: u64) {
            *self.written.lock().unwrap() += bytes;
        }
    }

    struct Call {
        download_dir: TempDir,
        download: Option<DownloadMount>,
        installers: Installers,
    }

    impl Call {
        fn download() -> Self {
            let download_dir = TempDir::new().unwrap();
            let root = Root::open(download_dir.path()).unwrap();
            Self {
                download: Some(DownloadMount::new(root, Arc::new(Reports::default()))),
                download_dir,
                installers: Installers::default(),
            }
        }

        fn other() -> Self {
            Self {
                download: None,
                ..Self::download()
            }
        }

        fn install(&self, dir: &str) -> Result<Installer, PluginError> {
            self.install_volumes(&[10], dir)
        }

        fn install_volumes(&self, volumes: &[u64], dir: &str) -> Result<Installer, PluginError> {
            let operation = PluginOperation::Extract;
            self.installers
                .install(self.download.as_ref(), source(volumes), operation, dir)
        }

        fn inspect(&self, volumes: &[u64]) -> Result<Installer, PluginError> {
            self.installers
                .inspect(source(volumes), PluginOperation::Extract)
        }

        fn dirs(&self) -> Vec<String> {
            fn walk(dir: &Path, prefix: &str, dirs: &mut Vec<String>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_dir() {
                        let name = format!("{prefix}{}", entry.file_name().to_str().unwrap());
                        walk(&entry.path(), &format!("{name}/"), dirs);
                        dirs.push(name);
                    }
                }
            }

            let mut dirs = Vec::new();
            walk(self.download_dir.path(), "", &mut dirs);
            dirs.sort();
            dirs
        }

        fn progress_holders(&self) -> usize {
            Arc::strong_count(&self.download.as_ref().unwrap().progress)
        }
    }

    fn source(volumes: &[u64]) -> PluginSource {
        PluginSource {
            volumes: volumes.to_vec(),
            identity: "v1".into(),
        }
    }

    #[track_caller]
    fn started(result: Result<Installer, PluginError>) -> Installer {
        result.unwrap_or_else(|error| panic!("the installer didn't start: {error:?}"))
    }

    #[track_caller]
    fn error_message(result: Result<Installer, PluginError>) -> String {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(PluginError::Other(message)) => message,
            Err(error) => panic!("expected an `other` error, got {error:?}"),
        }
    }

    /// Installs into `path` in a new download call and checks the dirs the
    /// download then has or that it fails with an error.
    #[track_caller]
    fn check_dir(path: &str, expected: Result<&[&str], &str>) {
        let call = Call::download();
        let result = call.install(path);
        match expected {
            Ok(dirs) => {
                assert!(result.is_ok(), "{path}: {:?}", result.err());
                assert_eq!(call.dirs(), dirs, "{path}");
            }
            Err(message) => {
                let error = error_message(result);
                assert!(error.contains(message), "{path}: {error}");
                assert_eq!(call.dirs(), [""; 0], "{path} created dirs");
            }
        }
    }

    #[test]
    fn creates_the_installation_dir() {
        check_dir("/download", Ok(&[]));
        check_dir("/download/tools", Ok(&["tools"]));
        check_dir("/download/tools/bin", Ok(&["tools", "tools/bin"]));
        check_dir("/download/./tools//", Ok(&["tools"]));
    }

    #[test]
    fn refuses_dirs_outside_the_download() {
        for path in [
            "",
            "download",
            "/",
            "/other",
            "/downloads",
            "/download/../escape",
            "/download/tools/../../escape",
            "/download/a\\b",
            "/download/c:",
        ] {
            check_dir(path, Err("isn't a dir in /download"));
        }
    }

    #[test]
    fn refuses_to_install_into_data() {
        check_dir("/data", Err("can only write to /download"));
        check_dir("/data/tools", Err("can only write to /download"));
    }

    #[test]
    fn refuses_names_windows_cant_use() {
        for path in [
            "/download/CON",
            "/download/a.",
            "/download/a ",
            "/download/a*b",
            "/download/x/NUL.txt",
        ] {
            check_dir(path, Err("isn't a dir in /download"));
        }
    }

    #[test]
    fn refuses_symlinks_out_of_the_download() {
        let call = Call::download();
        let outside = TempDir::new().unwrap();
        // Absolute, like the host could make, and relative, like a plugin can.
        let relative = Path::new("..").join(outside.path().file_name().unwrap());
        let mut linked = 0;
        for (name, target) in [("absolute", outside.path()), ("relative", &relative)] {
            // Windows outside Developer Mode only links to absolute targets.
            if !link_dir(target, &call.download_dir.path().join(name)) {
                continue;
            }
            linked += 1;
            for path in [
                format!("/download/{name}"),
                format!("/download/{name}/tools"),
            ] {
                let error = error_message(call.install(&path));
                assert!(error.contains("opening"), "{path}: {error}");
            }
        }

        assert!(linked > 0, "no link could be made");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn only_download_calls_can_install_but_any_can_inspect() {
        let call = Call::other();

        let error = error_message(call.install("/download"));
        assert!(error.contains("only exists in download calls"), "{error}");
        assert!(call.inspect(&[10]).is_ok());
    }

    #[test]
    fn a_call_has_a_limited_number_of_installers_at_once() {
        let call = Call::download();
        let mut live = Vec::new();
        for i in 0..MAX_LIVE_INSTALLERS {
            let installer = match i % 2 {
                0 => call.inspect(&[10]),
                _ => call.install(&format!("/download/{i}")),
            };
            live.push(started(installer));
        }

        assert!(call.inspect(&[10]).is_err());
        assert!(call.install("/download/more").is_err());

        drop(live.pop());

        live.push(started(call.install("/download/more")));
        assert!(call.inspect(&[10]).is_err());
    }

    #[test]
    fn refuses_sources_too_large_to_count() {
        let call = Call::download();

        assert!(call.install_volumes(&[u64::MAX, 1], "/download").is_err());
        assert!(call.inspect(&[u64::MAX, 1]).is_err());
        assert!(
            call.install_volumes(&[u64::MAX - 1, 1], "/download")
                .is_ok()
        );
    }

    #[test]
    fn dropping_an_unstarted_installer_frees_it() {
        let call = Call::download();
        let unused = call.progress_holders();

        let installer = started(call.install("/download"));
        assert!(
            call.progress_holders() > unused,
            "the installer holds nothing"
        );

        drop(installer);
        assert_eq!(call.progress_holders(), unused);
    }

    #[derive(Clone, Copy)]
    enum Event {
        Plugin(DownloadPhase),
        Starts(u64),
        Processed(usize, u64),
        Wrote(usize, u64),
    }
    use Event::*;

    fn downloading(processed: u64, total: Option<u64>) -> DownloadPhase {
        DownloadPhase::Downloading(PhaseProgress { processed, total })
    }

    #[track_caller]
    fn check_progress(events: &[Event], expected: &[DownloadPhase], expected_written: u64) {
        let reports = Arc::new(Reports::default());
        let progress = Progress::new(reports.clone());
        let mut installs = Vec::new();
        for &event in events {
            match event {
                Plugin(phase) => progress.report(phase),
                Starts(total) => installs.push(progress.observer(total)),
                Processed(install, bytes) => installs[install].progress(bytes),
                Wrote(install, bytes) => installs[install].written(bytes),
            }
        }

        assert_eq!(*reports.phases.lock().unwrap(), expected);
        assert_eq!(*reports.written.lock().unwrap(), expected_written);
    }

    #[test]
    fn installs_are_reported_as_one_download() {
        check_progress(
            &[
                Starts(100),
                Starts(300),
                Processed(0, 50),
                Processed(1, 30),
                Processed(0, 100),
                Processed(1, 300),
            ],
            &[
                downloading(50, Some(400)),
                downloading(80, Some(400)),
                downloading(130, Some(400)),
                downloading(400, Some(400)),
            ],
            0,
        );
    }

    #[test]
    fn what_the_plugin_downloads_itself_is_added() {
        check_progress(
            &[
                Plugin(downloading(10, Some(100))),
                Starts(300),
                Processed(0, 30),
                Plugin(downloading(100, Some(100))),
                Processed(0, 300),
                Plugin(downloading(150, None)),
            ],
            &[
                downloading(10, Some(100)),
                downloading(40, Some(400)),
                downloading(130, Some(400)),
                downloading(400, Some(400)),
                downloading(450, None),
            ],
            0,
        );
    }

    #[test]
    fn other_phases_are_reported_as_the_plugin_reports_them() {
        let verifying = DownloadPhase::Verifying(PhaseProgress {
            processed: 5,
            total: Some(10),
        });
        check_progress(
            &[
                Starts(100),
                Processed(0, 50),
                Plugin(verifying),
                Plugin(DownloadPhase::Finalizing),
            ],
            &[
                downloading(50, Some(100)),
                verifying,
                DownloadPhase::Finalizing,
            ],
            0,
        );
    }

    #[test]
    fn progress_saturates_at_any_size_the_plugin_reports() {
        let max = downloading(u64::MAX, Some(u64::MAX));
        check_progress(
            &[Plugin(max), Starts(u64::MAX), Processed(0, 1)],
            &[max, max],
            0,
        );
    }

    #[test]
    fn the_bytes_installs_write_are_reported() {
        check_progress(
            &[Starts(100), Starts(100), Wrote(0, 5), Wrote(1, 7)],
            &[],
            12,
        );
    }
}
