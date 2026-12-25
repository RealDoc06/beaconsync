//! Materializes tree entries on disk: from the local object store, the entry's download
//! source, or a hub. Every download is SHA-512 verified before it lands.

use crate::{hash, model::Entry, store::ObjectStore};
use anyhow::{Context, Result, bail};
use futures::{StreamExt, TryStreamExt, stream};
use rayon::prelude::*;
use serde::Serialize;
use sha2::{Digest, Sha512};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};
use tokio::io::AsyncWriteExt;

#[derive(Serialize, Clone, Debug)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub label: String,
}

/// Progress callback shared by long running operations.
pub type OnProgress<'a> = &'a (dyn Fn(Progress) + Send + Sync);

pub fn no_progress(_: Progress) {}

/// Files up to this many bytes are copied on all cores at once: most of their time goes to flushing
/// them to disk. Bigger ones are held in memory whole, so they aren't.
pub(crate) const SMALL_FILE: u64 = 256 * 1024;

#[derive(Clone, Debug, Default)]
pub struct Fetcher {
    pub store: Option<ObjectStore>,
    /// Hub base url used for blobs that have no download source.
    pub hub: Option<String>,
}

impl Fetcher {
    pub fn new(store: Option<ObjectStore>, hub: Option<String>) -> Self {
        Self { store, hub }
    }

    /// Writes `entry` to `dest` (atomically) if the store has it. False means it has to be downloaded.
    fn copy_stored(&self, entry: &Entry, dest: &Path) -> Result<bool> {
        let Some(store) = self.store.as_ref().filter(|s| s.has(&entry.hash)) else { return Ok(false) };
        crate::store::write_atomic(dest, &store.get(&entry.hash)?)?;
        Ok(true)
    }

    /// Writes `entry` to `dest` (atomically).
    pub async fn fetch_to(&self, entry: &Entry, dest: &Path) -> Result<()> {
        if self.copy_stored(entry, dest)? {
            return Ok(());
        }
        if let Some(src) = &entry.source {
            match download(src.url(), &entry.hash, dest).await {
                Ok(()) => return Ok(()),
                Err(e) if self.hub.is_none() => return Err(e),
                Err(e) => tracing::warn!("source download failed, trying hub: {e:#}"),
            }
        }
        let Some(hub) = &self.hub else {
            bail!("object {} is not available locally and no hub is configured", hash::short(&entry.hash));
        };
        download(&format!("{hub}/api/objects/{}", entry.hash), &entry.hash, dest).await?;
        if entry.source.is_none()
            && let Some(store) = &self.store
        {
            store.put_file(&entry.hash, dest).ok();
        }
        Ok(())
    }

    /// Fetches many entries with bounded parallelism.
    pub async fn fetch_many(&self, items: Vec<(Entry, PathBuf)>, on: OnProgress<'_>) -> Result<()> {
        let total = items.len();
        let done = Mutex::new(0);
        let finished = &|entry: &Entry, dest: &Path| {
            let file = || dest.file_name().map(|f| f.to_string_lossy().into_owned());
            let label = entry.name.clone().or_else(file).unwrap_or_default();
            // Reported under the lock, so that the numbers arrive in order.
            let mut done = done.lock().unwrap();
            *done += 1;
            on(Progress { done: *done, total, label });
        };
        let (small, big): (Vec<_>, Vec<_>) = items.into_iter().partition(|(e, _)| e.size <= SMALL_FILE);
        let missing: Vec<_> = small
            .into_par_iter()
            .filter_map(|(entry, dest)| match self.copy_stored(&entry, &dest) {
                Ok(true) => {
                    finished(&entry, &dest);
                    None
                }
                Ok(false) => Some(Ok((entry, dest))),
                Err(e) => Some(Err(e.context(format!("writing {}", dest.display())))),
            })
            .collect::<Result<_>>()?;
        stream::iter(missing.into_iter().chain(big))
            .map(|(entry, dest)| async move {
                self.fetch_to(&entry, &dest).await.with_context(|| format!("downloading {}", dest.display()))?;
                finished(&entry, &dest);
                anyhow::Ok(())
            })
            .buffer_unordered(8)
            .try_collect::<()>()
            .await
    }
}

/// Streams `url` to `dest`, verifying the SHA-512 matches `expected`.
pub async fn download(url: &str, expected: &str, dest: &Path) -> Result<()> {
    let resp = crate::http().get(url).send().await?.error_for_status()?;
    let dir = dest.parent().context("no parent")?;
    tokio::fs::create_dir_all(dir).await?;
    let tmp = dir.join(format!(".{}.part", dest.file_name().unwrap_or_default().to_string_lossy()));
    let mut file = tokio::fs::File::create(&tmp).await?;
    let mut hasher = Sha512::new();
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    let got = hex::encode(hasher.finalize());
    if got != expected {
        tokio::fs::remove_file(&tmp).await.ok();
        bail!("hash mismatch downloading {url}");
    }
    tokio::fs::rename(&tmp, dest).await?;
    Ok(())
}

/// Downloads `url` to `dest` without a known hash and returns the SHA-512.
pub async fn download_unverified(url: &str, dest: &Path) -> Result<String> {
    let bytes = crate::http().get(url).send().await?.error_for_status()?.bytes().await?;
    let dest = dest.to_path_buf();
    // Off the async task, so that parallel downloads don't wait for each other's disk writes.
    tokio::task::spawn_blocking(move || {
        crate::store::write_atomic(&dest, &bytes)?;
        Ok(hash::sha512(&bytes))
    })
    .await?
}
