use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::error::DownloadError;
use super::{
    BlobCacheEntry, FILE_READ_CHUNK_BYTES, MAX_BLOB_BYTES, ProgressSink, ProgressTicker,
    blob_cache_dir, cache_entry, cache_exists, cache_lock, forget_cache_lock_if_idle,
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// Time only individual network waits. A healthy transfer can take many minutes.
pub(crate) async fn network<T, E: std::fmt::Display>(
    operation: impl Future<Output = Result<T, E>>,
) -> Result<T, DownloadError> {
    tokio::time::timeout(IDLE_TIMEOUT, operation)
        .await
        .map_err(|_| DownloadError::Interrupted("download timed out".into()))?
        .map_err(|e| DownloadError::Interrupted(e.to_string()))
}

pub(crate) async fn ensure_cached(
    blob_id: &str,
    progress: ProgressSink,
    attempt: impl AsyncFnMut(&mut Download) -> Result<(), DownloadError>,
) -> Result<BlobCacheEntry, String> {
    let entry = cache_entry(blob_id).await?;
    if !cache_exists(&entry).await {
        let lock = cache_lock(&entry);
        let guard = lock.lock().await;
        let result = if cache_exists(&entry).await {
            Ok(())
        } else {
            download(&entry, progress, attempt).await
        };
        if result.is_err()
            && tokio::fs::metadata(entry.part_path())
                .await
                .is_ok_and(|m| m.len() == 0)
        {
            let _ = tokio::fs::remove_file(entry.part_path()).await;
        }
        drop(guard);
        forget_cache_lock_if_idle(&entry, &lock);
        result?;
    }
    Ok(entry)
}

async fn download(
    entry: &BlobCacheEntry,
    progress: ProgressSink,
    mut attempt: impl AsyncFnMut(&mut Download) -> Result<(), DownloadError>,
) -> Result<(), String> {
    let mut part = Download::open(entry, progress).await?;
    let mut delays = RETRY_DELAYS.into_iter();
    let mut restarted = false;
    loop {
        if entry.path().parent() != Some(blob_cache_dir().as_path()) {
            return Err("gateway changed during download".into());
        }
        let resumed = part.offset() > 0;
        if resumed && part.matches(entry) {
            return part.publish(entry).await;
        }
        let result = attempt(&mut part).await;
        // Tokio may still have a write in flight when the socket fails. Never
        // release the digest lock or send another Range until it has landed.
        part.file
            .flush()
            .await
            .map_err(|e| format!("flush part: {e}"))?;
        match result {
            Err(DownloadError::Interrupted(reason)) => {
                let Some(delay) = delays.next() else {
                    return Err(reason);
                };
                tokio::time::sleep(delay).await;
                continue;
            }
            Err(DownloadError::Restart) if resumed && !restarted => {}
            Err(e) => return Err(e.to_string()),
            Ok(()) => {
                if part.ticker.total.is_some_and(|n| n != part.offset()) {
                    return Err("download length mismatch".into());
                }
                if part.matches(entry) {
                    return part.publish(entry).await;
                }
                if !resumed || restarted {
                    drop(part.file);
                    let _ = tokio::fs::remove_file(entry.part_path()).await;
                    return Err("content digest mismatch".into());
                }
            }
        }
        // A stale prefix can only be detected once the suffix has arrived.
        // Recover within this tap, with at most one clean download.
        part.reset().await?;
        restarted = true;
    }
}

pub(crate) struct Download {
    file: tokio::fs::File,
    hasher: Sha256,
    ticker: ProgressTicker,
}

impl Download {
    async fn open(entry: &BlobCacheEntry, progress: ProgressSink) -> Result<Self, String> {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(entry.part_path())
            .await
            .map_err(|e| format!("open part: {e}"))?;
        let mut hasher = Sha256::new();
        let mut offset = 0;
        let mut buf = vec![0u8; FILE_READ_CHUNK_BYTES];
        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| format!("read part for resume: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            offset += n as u64;
        }
        Ok(Self {
            file,
            hasher,
            ticker: ProgressTicker::pending(progress, offset),
        })
    }

    async fn reset(&mut self) -> Result<(), String> {
        self.file
            .set_len(0)
            .await
            .map_err(|e| format!("truncate part: {e}"))?;
        self.hasher = Sha256::new();
        self.ticker.downloaded = 0;
        self.ticker.total = None;
        Ok(())
    }

    fn offset(&self) -> u64 {
        self.ticker.downloaded
    }

    fn matches(&self, entry: &BlobCacheEntry) -> bool {
        hex::encode(self.hasher.clone().finalize()) == entry.expected_hex()
    }

    async fn publish(self, entry: &BlobCacheEntry) -> Result<(), String> {
        drop(self.file);
        tokio::fs::rename(entry.part_path(), entry.path())
            .await
            .map_err(|e| format!("rename part -> dest: {e}"))?;
        self.ticker.finish();
        Ok(())
    }

    pub(crate) fn range(&self) -> Option<String> {
        (self.offset() > 0).then(|| format!("bytes={}-", self.offset()))
    }

    pub(crate) async fn begin(
        &mut self,
        status: u16,
        body_len: Option<u64>,
        content_range: Option<&str>,
    ) -> Result<(), DownloadError> {
        let start = match status {
            200 => 0,
            206 if self.offset() > 0 => {
                if let Some(range) = content_range {
                    let valid = body_len
                        .and_then(|n| self.offset().checked_add(n))
                        .is_some_and(|total| {
                            range == format!("bytes {}-{}/{total}", self.offset(), total - 1)
                        });
                    if !valid {
                        return Err(DownloadError::Failed("invalid download range".into()));
                    }
                }
                self.offset()
            }
            416 if self.offset() > 0 => return Err(DownloadError::Restart),
            _ => {
                return Err(DownloadError::Failed(format!(
                    "download failed: HTTP {status}"
                )));
            }
        };
        let total = body_len.map(|len| start.saturating_add(len));
        if total.is_some_and(|n| n > MAX_BLOB_BYTES) {
            return Err(DownloadError::Failed("download too large".into()));
        }
        if start != self.offset() {
            self.reset().await?;
        }
        self.ticker.total = total;
        self.ticker.last_emit = std::time::Instant::now();
        self.ticker.emit();
        Ok(())
    }

    pub(crate) async fn write(&mut self, data: &[u8]) -> Result<(), DownloadError> {
        if self.offset().saturating_add(data.len() as u64)
            > self.ticker.total.unwrap_or(MAX_BLOB_BYTES)
        {
            return Err(DownloadError::Failed(
                "download exceeds expected length".into(),
            ));
        }
        self.file
            .write_all(data)
            .await
            .map_err(|e| format!("write part: {e}"))?;
        self.hasher.update(data);
        self.ticker.advance(data.len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob_helper::{bytes_sha256_hex, read_cached};

    async fn seed(bytes: &[u8], prefix: &[u8]) -> String {
        let id = format!("sha256:{}.ab", bytes_sha256_hex(bytes));
        let entry = cache_entry(&id).await.unwrap();
        tokio::fs::write(entry.part_path(), prefix).await.unwrap();
        id
    }

    #[tokio::test]
    async fn a_full_response_replaces_the_prefix_without_another_get() {
        let id = seed(b"replacement", b"rep").await;
        let entry = ensure_cached(&id, None, async |part| {
            assert_eq!(part.range().as_deref(), Some("bytes=3-"));
            part.begin(200, Some(11), None).await?;
            part.write(b"replacement").await
        })
        .await
        .unwrap();
        assert_eq!(read_cached(&entry).await.unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn a_rejected_range_or_corrupt_prefix_gets_one_clean_attempt() {
        for status in [416, 206] {
            let bytes = format!("file-{status}");
            let id = seed(bytes.as_bytes(), b"old").await;
            let mut requests = Vec::new();
            let entry = ensure_cached(&id, None, async |part| {
                requests.push(part.range());
                match requests.len() {
                    1 => {
                        part.begin(status, Some(5), Some("bytes 3-7/8")).await?;
                        part.write(&bytes.as_bytes()[3..]).await
                    }
                    2 => {
                        part.begin(200, Some(8), None).await?;
                        part.write(bytes.as_bytes()).await
                    }
                    _ => panic!("unexpected extra download"),
                }
            })
            .await
            .unwrap();
            assert_eq!(requests, [Some("bytes=3-".to_string()), None]);
            assert_eq!(read_cached(&entry).await.unwrap(), bytes.as_bytes());
        }
    }

    #[tokio::test]
    async fn a_completed_part_after_a_kill_needs_no_network() {
        let id = seed(b"already here", b"already here").await;
        let entry = ensure_cached(&id, None, async |_| panic!("unexpected network call"))
            .await
            .unwrap();
        assert_eq!(read_cached(&entry).await.unwrap(), b"already here");
    }

    #[tokio::test]
    async fn invalid_metadata_never_retries_or_discards_the_prefix() {
        let id = seed(b"partial", b"par").await;
        for (status, len, range) in [
            (403, 0, None),
            (206, 4, Some("bytes 2-5/6")),
            (200, u64::MAX, None),
        ] {
            let mut calls = 0;
            let result = ensure_cached(&id, None, async |part| {
                calls += 1;
                part.begin(status, Some(len), range).await
            })
            .await;
            assert!(result.is_err());
            assert_eq!(calls, 1);
            let entry = cache_entry(&id).await.unwrap();
            assert_eq!(tokio::fs::read(entry.part_path()).await.unwrap(), b"par");
            assert!(!cache_exists(&entry).await);
        }
    }
}
