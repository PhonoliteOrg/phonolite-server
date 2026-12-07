use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use bytes::Bytes;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::shutdown::Shutdown;

pub(in super::super) const MAX_SOURCE_RANGE_BYTES: u32 = 256 * 1024;
const MAX_SOURCE_IO: usize = 16;
const READ_CHUNK_BYTES: usize = 16 * 1024;
pub(in super::super) const SOURCE_CHUNK_BYTES: usize = 64 * 1024;
const SOURCE_QUEUE_CHUNKS: usize = 4;

#[derive(Clone, Debug)]
struct SourceCancellation {
    flag: Arc<AtomicBool>,
    token: CancellationToken,
}

impl SourceCancellation {
    fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            token: CancellationToken::new(),
        }
    }

    fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.token.cancel();
    }
}

#[derive(Debug)]
pub(in super::super) struct SourceGuard {
    cancellation: SourceCancellation,
}

impl Drop for SourceGuard {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

pub(in super::super) struct SourceTransfer {
    pub offset: u64,
    pub length: u64,
    pub total_length: u64,
    pub source_version: String,
    pub rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    pub guard: SourceGuard,
}

#[derive(Debug)]
pub(in super::super) struct SourceWindow {
    pub offset: u64,
    pub total_length: u64,
    pub source_version: String,
    pub bytes: Bytes,
}

/// A pinned source identity shared with the client's parallel Auto decoder.
#[derive(Clone, Debug, serde::Serialize)]
pub(in super::super) struct OriginalDescriptor {
    pub source_version: String,
    pub total_length: u64,
    pub duration_ms: u32,
}

#[derive(Debug, Error)]
pub(in super::super) enum SourceFileError {
    #[error("source open failed: {0}")]
    Open(#[source] std::io::Error),
    #[error("{0}")]
    Metadata(#[from] std::io::Error),
    #[error("source is not a regular file")]
    NotRegularFile,
    #[error("source changed during range request")]
    Changed,
}

// Original-range workers send textual errors over their reply channel.
impl From<SourceFileError> for String {
    fn from(error: SourceFileError) -> Self {
        error.to_string()
    }
}

pub(in super::super) fn describe(path: &Path, track_id: &str, duration_ms: u32) -> Result<OriginalDescriptor, SourceFileError> {
    let (_file, identity) = SourceIdentity::open(path)?;
    Ok(OriginalDescriptor {
        source_version: identity.version(path, track_id),
        total_length: identity.length,
        duration_ms,
    })
}

pub(in super::super) struct PendingSource {
    pub request_id: u64,
    pub track_id: String,
    cancelled: Option<SourceCancellation>,
    ready: oneshot::Receiver<Result<SourceTransfer, String>>,
}

impl PendingSource {
    pub fn take_ready(&mut self) -> Option<Result<SourceTransfer, String>> {
        match self.ready.try_recv() {
            Ok(result) => {
                // The returned transfer now owns cancellation. Dropping this
                // pending record must not stop a successfully handed-off stream.
                if result.is_ok() {
                    self.cancelled = None;
                }

                Some(result)
            }
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err("source range worker stopped".into())),
        }
    }
}

impl Drop for PendingSource {
    fn drop(&mut self) {
        if let Some(cancelled) = &self.cancelled {
            cancelled.cancel();
        }
    }
}

fn slots() -> &'static Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(Semaphore::new(MAX_SOURCE_IO)))
}

pub(in super::super) fn prepare(
    shutdown: &Shutdown,
    track_id: String,
    path: PathBuf,
    request_id: u64,
    offset: u64,
    length: u32,
    source_version: Option<String>,
) -> Result<PendingSource, String> {
    prepare_with_slots(slots(), shutdown, track_id, path, request_id, offset, length, source_version)
}

fn prepare_with_slots(
    slots: &Arc<Semaphore>,
    shutdown: &Shutdown,
    track_id: String,
    path: PathBuf,
    request_id: u64,
    offset: u64,
    length: u32,
    source_version: Option<String>,
) -> Result<PendingSource, String> {
    validate_length(length)?;

    if shutdown.is_cancelled() {
        return Err("server shutting down".into());
    }

    let (reply, ready) = oneshot::channel();
    let cancelled = SourceCancellation::new();
    let worker_cancelled = cancelled.clone();
    let worker_track = track_id.clone();
    let stopping = shutdown.flag();
    let lifecycle = shutdown.clone();
    let io_slots = slots.clone();
    shutdown.spawn_graceful_named("original QUIC source range", async move {
        let read_cancelled = worker_cancelled.clone();
        let result = source_io(&io_slots, &lifecycle, &worker_cancelled, move || {
            read_window(
                &path,
                &worker_track,
                offset,
                length,
                source_version.as_deref(),
                &read_cancelled.flag,
                &stopping,
            )
        })
        .await
        .map(|window| SourceTransfer {
            offset: window.offset,
            length: window.bytes.len() as u64,
            total_length: window.total_length,
            source_version: window.source_version,
            rx: window_receiver(window.bytes),
            guard: SourceGuard {
                cancellation: worker_cancelled.clone(),
            },
        });
        let _ = reply.send(result);
    });

    Ok(PendingSource {
        request_id,
        track_id,
        cancelled: Some(cancelled),
        ready,
    })
}

pub(in super::super) fn prepare_open(
    shutdown: &Shutdown,
    track_id: String,
    path: PathBuf,
    request_id: u64,
    offset: u64,
    source_version: Option<String>,
) -> Result<PendingSource, String> {
    prepare_open_with_slots(slots(), shutdown, track_id, path, request_id, offset, source_version)
}

fn prepare_open_with_slots(
    slots: &Arc<Semaphore>,
    shutdown: &Shutdown,
    track_id: String,
    path: PathBuf,
    request_id: u64,
    offset: u64,
    source_version: Option<String>,
) -> Result<PendingSource, String> {
    if shutdown.is_cancelled() {
        return Err("server shutting down".into());
    }

    let (reply, ready) = oneshot::channel();
    let cancelled = SourceCancellation::new();
    let worker_cancelled = cancelled.clone();
    let worker_track = track_id.clone();
    let stopping = shutdown.flag();
    let lifecycle = shutdown.clone();
    let io_slots = slots.clone();
    shutdown.spawn_graceful_named("original QUIC source stream", async move {
        let read_cancelled = worker_cancelled.clone();
        let opened = source_io(&io_slots, &lifecycle, &worker_cancelled, move || {
            let (mut file, identity, source_version) =
                open_source(&path, &worker_track, offset, source_version.as_deref(), &read_cancelled.flag, &stopping)?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|error| format!("source seek failed: {error}"))?;

            Ok((file, identity, source_version, path))
        })
        .await;
        let (file, identity, source_version, path) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let length = identity.length - offset;
        let (tx, rx) = mpsc::channel(SOURCE_QUEUE_CHUNKS);
        let transfer = SourceTransfer {
            offset,
            length,
            total_length: identity.length,
            source_version,
            rx,
            guard: SourceGuard {
                cancellation: worker_cancelled.clone(),
            },
        };
        if reply.send(Ok(transfer)).is_err() {
            return;
        }

        let result = produce_stream(file, length, &tx, &worker_cancelled, &lifecycle, &io_slots, move |file| {
            if SourceIdentity::read(file, &path)? != identity {
                return Err("source changed during stream".into());
            }

            Ok(())
        })
        .await;
        if let Err(error) = result {
            if !worker_cancelled.flag.load(Ordering::Acquire) && !lifecycle.is_cancelled() {
                let _ = send_cancellable(&tx, Err(std::io::Error::other(error)), &worker_cancelled, &lifecycle).await;
            }
        }
    });

    Ok(PendingSource {
        request_id,
        track_id,
        cancelled: Some(cancelled),
        ready,
    })
}

pub(in super::super) fn window_receiver(bytes: Bytes) -> mpsc::Receiver<Result<Bytes, std::io::Error>> {
    let (tx, rx) = mpsc::channel(bytes.len().div_ceil(SOURCE_CHUNK_BYTES).max(1));
    for start in (0..bytes.len()).step_by(SOURCE_CHUNK_BYTES) {
        tx.try_send(Ok(bytes.slice(start..bytes.len().min(start + SOURCE_CHUNK_BYTES))))
            .expect("bounded source window channel");
    }

    rx
}

async fn produce_stream<R, V>(
    mut input: R,
    mut remaining: u64,
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    cancelled: &SourceCancellation,
    shutdown: &Shutdown,
    io_slots: &Arc<Semaphore>,
    mut verify_identity: V,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    V: FnMut(&R) -> Result<(), String> + Send + 'static,
{
    while remaining > 0 {
        // Reserve consumer capacity before joining the fair I/O queue. Paused
        // and prepared streams retain only their bounded buffers and file;
        // they occupy neither a blocking thread nor a scarce read permit.
        let destination = reserve_send(tx, cancelled, shutdown).await?;
        let length = remaining.min(SOURCE_CHUNK_BYTES as u64) as usize;
        let read_cancelled = cancelled.clone();
        let stopping = shutdown.flag();
        (input, verify_identity, remaining) = source_io(io_slots, shutdown, cancelled, move || {
            verify_identity(&input)?;
            let bytes = read_next_bytes(&mut input, length, &read_cancelled.flag, &stopping)?;
            verify_identity(&input)?;

            Ok((input, verify_identity, (bytes, remaining - length as u64)))
        })
        .await
        .map(|(input, verify_identity, (bytes, remaining))| {
            destination.send(Ok(bytes));
            (input, verify_identity, remaining)
        })?;
    }

    source_io(io_slots, shutdown, cancelled, move || verify_identity(&input)).await
}

async fn reserve_send<'a>(
    tx: &'a mpsc::Sender<Result<Bytes, std::io::Error>>,
    cancelled: &SourceCancellation,
    shutdown: &Shutdown,
) -> Result<mpsc::Permit<'a, Result<Bytes, std::io::Error>>, String> {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err("server shutting down".into()),
        _ = cancelled.token.cancelled() => Err("source stream cancelled".into()),
        permit = tx.reserve() => permit.map_err(|_| "source stream cancelled".into()),
    }
}

async fn send_cancellable(
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    message: Result<Bytes, std::io::Error>,
    cancelled: &SourceCancellation,
    shutdown: &Shutdown,
) -> Result<(), String> {
    reserve_send(tx, cancelled, shutdown).await?.send(message);

    Ok(())
}

async fn source_io<T, F>(slots: &Arc<Semaphore>, shutdown: &Shutdown, cancelled: &SourceCancellation, work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    crate::workers::note_playback();
    let permit = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Err("server shutting down".into()),
        _ = cancelled.token.cancelled() => return Err("source stream cancelled".into()),
        permit = slots.clone().acquire_owned() => permit.map_err(|_| "source I/O unavailable".to_owned())?,
    };
    let work_cancelled = cancelled.clone();
    let stopping = shutdown.flag();
    let worker = shutdown.spawn_blocking_named("original QUIC source I/O", move || {
        // A cancelled owner cannot release capacity while native I/O still
        // runs. The detached, tracked worker owns both its file and permit.
        let _permit = permit;
        check_cancelled(&work_cancelled.flag, &stopping)?;
        work()
    });
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err("server shutting down".into()),
        _ = cancelled.token.cancelled() => Err("source stream cancelled".into()),
        result = worker => result.map_err(|_| "source I/O worker stopped".to_owned())?,
    }
}

fn validate_length(length: u32) -> Result<(), String> {
    if length == 0 || length > MAX_SOURCE_RANGE_BYTES {
        return Err(format!("source range length must be between 1 and {MAX_SOURCE_RANGE_BYTES} bytes"));
    }

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct SourceIdentity {
    length: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl SourceIdentity {
    fn open(path: &Path) -> Result<(File, Self), SourceFileError> {
        let file = File::open(path).map_err(SourceFileError::Open)?;
        let identity = Self::read(&file, path)?;

        Ok((file, identity))
    }

    fn from_metadata(metadata: &Metadata) -> Result<Self, SourceFileError> {
        if !metadata.is_file() {
            return Err(SourceFileError::NotRegularFile);
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            length: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }

    fn read(file: &File, path: &Path) -> Result<Self, SourceFileError> {
        let opened = Self::from_metadata(&file.metadata()?)?;
        let current = Self::from_metadata(&path.metadata()?)?;
        if opened != current {
            return Err(SourceFileError::Changed);
        }

        Ok(opened)
    }

    fn version(&self, path: &Path, track_id: &str) -> String {
        blake3::hash(format!("{track_id}:{}:{self:?}", path.display()).as_bytes())
            .to_hex()
            .to_string()
    }
}

fn check_cancelled(cancelled: &AtomicBool, stopping: &AtomicBool) -> Result<(), String> {
    if stopping.load(Ordering::Acquire) {
        return Err("server shutting down".into());
    }

    if cancelled.load(Ordering::Acquire) {
        return Err("source range cancelled".into());
    }

    Ok(())
}

fn read_window(
    path: &Path,
    track_id: &str,
    offset: u64,
    length: u32,
    expected_version: Option<&str>,
    cancelled: &AtomicBool,
    stopping: &AtomicBool,
) -> Result<SourceWindow, String> {
    validate_length(length)?;
    let (mut file, identity, source_version) = open_source(path, track_id, offset, expected_version, cancelled, stopping)?;
    let actual_length = u64::from(length).min(identity.length - offset) as usize;
    let bytes = read_bytes(&mut file, offset, actual_length, cancelled, stopping)?;

    // Publish only a fully read and validated window. A replacement/truncation
    // cannot race a successful FIN containing stale or incomplete bytes.
    if SourceIdentity::read(&file, path)? != identity {
        return Err("source changed during range request".into());
    }

    check_cancelled(cancelled, stopping)?;

    Ok(SourceWindow {
        offset,
        total_length: identity.length,
        source_version,
        bytes,
    })
}

fn open_source(
    path: &Path,
    track_id: &str,
    offset: u64,
    expected_version: Option<&str>,
    cancelled: &AtomicBool,
    stopping: &AtomicBool,
) -> Result<(File, SourceIdentity, String), String> {
    check_cancelled(cancelled, stopping)?;
    let (file, identity) = SourceIdentity::open(path)?;
    let source_version = identity.version(path, track_id);
    if expected_version.is_some_and(|expected| expected != source_version) {
        return Err("source changed; reopen original playback".into());
    }

    if offset > identity.length {
        return Err("source range offset exceeds file length".into());
    }

    Ok((file, identity, source_version))
}

fn read_bytes(input: &mut (impl Read + Seek), offset: u64, length: usize, cancelled: &AtomicBool, stopping: &AtomicBool) -> Result<Bytes, String> {
    check_cancelled(cancelled, stopping)?;
    input
        .seek(SeekFrom::Start(offset))
        .map_err(|error| format!("source seek failed: {error}"))?;
    read_next_bytes(input, length, cancelled, stopping)
}

fn read_next_bytes(input: &mut impl Read, length: usize, cancelled: &AtomicBool, stopping: &AtomicBool) -> Result<Bytes, String> {
    let mut bytes = vec![0; length];
    let mut read = 0;
    while read < length {
        check_cancelled(cancelled, stopping)?;
        let end = length.min(read + READ_CHUNK_BYTES);
        let count = input
            .read(&mut bytes[read..end])
            .map_err(|error| format!("source read failed: {error}"))?;
        if count == 0 {
            return Err("source ended before requested range was complete".into());
        }

        read += count;
    }

    check_cancelled(cancelled, stopping)?;

    Ok(Bytes::from(bytes))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
