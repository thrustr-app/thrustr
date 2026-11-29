use crate::Result;
use pdk::{
    Error, dirs,
    download::{self, ArchiveInfo, Operation, Remote, Source},
    http::{self, Request},
};

pub struct RemoteFile<R> {
    resolve: R,
    url: String,
    len: u64,
    /// Only valid for the host that sent it, which may change when renewing
    /// the URL. Not all hosts enforce it.
    etag: Option<String>,
}

impl<R: AsyncFn() -> Result<String>> RemoteFile<R> {
    pub async fn open(resolve: R) -> Result<Self> {
        let url = resolve().await?;
        let (len, etag) = probe(&url).await?;
        Ok(Self {
            resolve,
            url,
            len,
            etag,
        })
    }

    pub async fn install(&mut self, revision: &str, operation: &Operation) -> Result<()> {
        download::install(&self.source(revision), operation, dirs::download(), self).await?;
        Ok(())
    }

    pub async fn inspect(&mut self, operation: &Operation) -> Result<Option<ArchiveInfo>> {
        download::inspect(&self.source(""), operation, self).await
    }

    fn source(&self, revision: &str) -> Source {
        Source {
            volumes: vec![self.len],
            identity: format!("{revision} {}", self.len),
        }
    }
}

impl<R: AsyncFn() -> Result<String>> Remote for RemoteFile<R> {
    fn request(&self, _: u32) -> Request {
        let request = http::get(&self.url);
        match &self.etag {
            Some(etag) => request.header("If-Match", etag.as_str()),
            None => request,
        }
    }

    async fn renew(&mut self) -> Result<bool> {
        let url = (self.resolve)().await?;
        let (len, etag) = probe(&url).await?;
        if len != self.len {
            return Err(Error::other("the file changed while it was downloading"));
        }

        self.url = url;
        self.etag = etag;
        Ok(true)
    }
}

async fn probe(url: &str) -> Result<(u64, Option<String>)> {
    let response = http::get(url).header("Range", "bytes=-1").send().await?;
    if response.status() != 206 {
        return Err(Error::other(format!(
            "range request failed ({})",
            response.status()
        )));
    }

    let len = response
        .header("content-range")
        .as_deref()
        .and_then(|range| range.rsplit_once('/'))
        .and_then(|(_, len)| len.parse().ok())
        .ok_or_else(|| Error::other("missing content range"))?;
    Ok((len, response.header("etag")))
}
