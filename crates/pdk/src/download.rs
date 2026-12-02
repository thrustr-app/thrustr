use crate::{
    Error,
    http::{self, Body, ErrorCode, Request},
};
use std::{path::Path, time::Duration};
use wasip3::clocks::monotonic_clock;

pub use crate::wit::plugin::thrustr::plugin::download::{
    ArchiveInfo, Installer, Operation, Range, Source,
};

const MAX_ATTEMPTS: u32 = 5;
const RETRY_DELAY: Duration = Duration::from_millis(500);

pub trait Remote {
    /// The request for `volume`. The `Range` header is added to it.
    fn request(&self, volume: u32) -> Request;

    /// Called when the server refuses a request (401 or 403).
    /// Returns whether requests should be retried.
    #[allow(async_fn_in_trait, reason = "plugins are single-threaded")]
    async fn renew(&mut self) -> Result<bool, Error> {
        Ok(false)
    }
}

/// Installs `source` into `dir`. Returns what was extracted, `None` if the
/// source was saved as is.
pub async fn install(
    source: &Source,
    operation: &Operation,
    dir: &Path,
    remote: &mut impl Remote,
) -> Result<Option<ArchiveInfo>, Error> {
    let installer = Installer::install(source, operation, &dir.to_string_lossy())?;
    run(&installer, remote).await
}

/// Finds what [`install`] with `operation` would extract. `None` if it would
/// save the source as is.
pub async fn inspect(
    source: &Source,
    operation: &Operation,
    remote: &mut impl Remote,
) -> Result<Option<ArchiveInfo>, Error> {
    let installer = Installer::inspect(source, operation)?;
    run(&installer, remote).await
}

/// Feeds the installer every range it asks for until it's done. The installer
/// asks again for what it didn't get, which is how failed ranges are retried.
async fn run(
    installer: &Installer,
    remote: &mut impl Remote,
) -> Result<Option<ArchiveInfo>, Error> {
    let mut attempts = Attempts::default();
    while let Some(range) = installer.next().await? {
        attempts.begin(range).await?;
        attempts.last_failure = match fetch(remote.request(range.volume), range).await? {
            Fetched::Body(body) => {
                let (stream, end) = body.into_stream();
                installer.feed(stream).await?;
                match end.result().await {
                    Ok(()) => "the response ended early".into(),
                    Err(error) => error.to_string(),
                }
            }
            Fetched::Failed(failure) => failure,
            Fetched::Refused(status) if remote.renew().await? => {
                format!("the server answered {status}")
            }
            Fetched::Refused(status) => return Err(missing(range, status)),
        };
    }

    Ok(installer.info())
}

enum Fetched {
    Body(Body),
    Failed(String),
    Refused(u16),
}

/// Requests `range`.
async fn fetch(request: Request, range: Range) -> Result<Fetched, Error> {
    let request = request.header("Range", format!("bytes={}", byte_range(range)));
    let response = match request.send().await {
        Ok(response) => response,
        Err(http::Error::Http(code)) if is_transient(&code) => {
            return Ok(Fetched::Failed(format!("{code:?}")));
        }
        Err(error) => return Err(error.into()),
    };

    let status = response.status();
    let start = response
        .header("content-range")
        .as_deref()
        .and_then(|value| value.strip_prefix("bytes "))
        .and_then(|value| value.split_once('-'))
        .and_then(|(start, _)| start.parse::<u64>().ok());

    match (status, start) {
        (206, Some(start)) if start == range.start => Ok(Fetched::Body(response.into_body())),
        (200, _) if range.start == 0 => Ok(Fetched::Body(response.into_body())),
        (408 | 429 | 500 | 502 | 503 | 504, _) => {
            Ok(Fetched::Failed(format!("the server answered {status}")))
        }
        (401 | 403, _) => Ok(Fetched::Refused(status)),
        (412, _) => Err(Error::other("the file changed while it was downloading")),
        _ => Err(missing(range, status)),
    }
}

fn missing(range: Range, status: u16) -> Error {
    Error::other(format!(
        "the server didn't send bytes {} (status {status})",
        byte_range(range)
    ))
}

fn is_transient(code: &ErrorCode) -> bool {
    !matches!(
        code,
        ErrorCode::HttpRequestUriInvalid
            | ErrorCode::HttpRequestMethodInvalid
            | ErrorCode::DestinationIpProhibited
    )
}

/// The attempts at the range starting at `at`.
#[derive(Default)]
struct Attempts {
    at: Option<(u32, u64)>,
    count: u32,
    last_failure: String,
}

impl Attempts {
    /// Starts an attempt at `range`, waiting first if it's a retry. Fails once
    /// it was tried too often.
    async fn begin(&mut self, range: Range) -> Result<(), Error> {
        let at = (range.volume, range.start);
        if self.at != Some(at) {
            *self = Self {
                at: Some(at),
                ..Self::default()
            };
            return Ok(());
        }

        self.count += 1;
        if self.count == MAX_ATTEMPTS {
            return Err(Error::other(format!(
                "downloading bytes {} failed {MAX_ATTEMPTS} times: {}",
                byte_range(range),
                self.last_failure
            )));
        }

        let delay = RETRY_DELAY * self.count;
        monotonic_clock::wait_for(delay.as_nanos().try_into().unwrap_or(u64::MAX)).await;
        Ok(())
    }
}

fn byte_range(range: Range) -> String {
    format!("{}-{}", range.start, range.end - 1)
}
