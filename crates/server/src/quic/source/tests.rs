use std::io::Cursor;

use super::*;

struct SourceFile(PathBuf);

impl SourceFile {
    fn new(bytes: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("phonolite-quic-source-{}.flac", uuid::Uuid::new_v4()));
        std::fs::write(&path, bytes).unwrap();
        Self(path)
    }
}

impl Drop for SourceFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn window(path: &Path, offset: u64, length: u32, version: Option<&str>) -> Result<SourceWindow, String> {
    read_window(
        path,
        "original",
        offset,
        length,
        version,
        &AtomicBool::new(false),
        &AtomicBool::new(false),
    )
}

async fn ready(pending: &mut PendingSource) -> Result<SourceTransfer, String> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let Some(result) = pending.take_ready() {
                break result;
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("source metadata must complete")
}

#[tokio::test]
async fn original_open_streams_many_megabytes_and_reopens_exact_seek_offsets() {
    let bytes: Vec<u8> = (0..4 * 1024 * 1024 + 23).map(|index| (index * 37) as u8).collect();
    let source = SourceFile::new(&bytes);
    let slots = Arc::new(Semaphore::new(1));
    let shutdown = Shutdown::new();
    let mut version = None;
    for offset in [0, 3 * 1024 * 1024 + 7, bytes.len() as u64] {
        let mut pending = prepare_open_with_slots(
            &slots,
            &shutdown,
            "original".into(),
            source.0.clone(),
            offset + 1,
            offset,
            version.clone(),
        )
        .unwrap();
        let mut transfer = ready(&mut pending).await.unwrap();
        drop(pending);
        assert!(
            !transfer.guard.cancellation.flag.load(Ordering::Acquire),
            "metadata handoff must not cancel the live producer"
        );
        assert_eq!(transfer.offset, offset);
        assert_eq!(transfer.total_length, bytes.len() as u64);
        assert_eq!(transfer.length, bytes.len() as u64 - offset);
        if let Some(version) = &version {
            assert_eq!(transfer.source_version, *version);
        }

        version = Some(transfer.source_version.clone());
        let mut actual = Vec::new();
        while let Some(chunk) = transfer.rx.recv().await {
            let chunk = chunk.unwrap();
            assert!(chunk.len() <= SOURCE_CHUNK_BYTES);
            actual.extend_from_slice(&chunk);
        }

        assert_eq!(actual, bytes[offset as usize..]);
        assert_eq!(
            slots.available_permits(),
            1,
            "a completed producer releases I/O even while its transfer is retained"
        );
        drop(transfer);
        assert_eq!(slots.available_permits(), 1);
    }

    assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
}

#[tokio::test]
async fn original_stream_queue_bounds_read_ahead_and_cancel_or_shutdown_unblocks_a_full_receiver() {
    struct CountingReader {
        input: Cursor<Vec<u8>>,
        read_bytes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let count = self.input.read(bytes)?;
            self.read_bytes.fetch_add(count, Ordering::Release);

            Ok(count)
        }
    }

    for shutdown_requested in [false, true] {
        let read_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let input = CountingReader {
            input: Cursor::new(vec![7; 4 * 1024 * 1024]),
            read_bytes: read_bytes.clone(),
        };
        let (tx, rx) = mpsc::channel(SOURCE_QUEUE_CHUNKS);
        let cancelled = SourceCancellation::new();
        let worker_cancelled = cancelled.clone();
        let shutdown = Shutdown::new();
        let worker_shutdown = shutdown.clone();
        let slots = Arc::new(Semaphore::new(1));
        let worker_slots = slots.clone();
        let worker = tokio::spawn(async move {
            produce_stream(
                input,
                4 * 1024 * 1024,
                &tx,
                &worker_cancelled,
                &worker_shutdown,
                &worker_slots,
                |_| Ok(()),
            )
            .await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let maximum_read = SOURCE_QUEUE_CHUNKS * SOURCE_CHUNK_BYTES;
        while rx.len() < SOURCE_QUEUE_CHUNKS {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::task::yield_now().await;
        }

        assert_eq!(read_bytes.load(Ordering::Acquire), maximum_read);
        assert_eq!(slots.available_permits(), 1, "backpressure holds no I/O permit");
        if shutdown_requested {
            shutdown.cancel();
        } else {
            cancelled.cancel();
        }

        let result = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await.unwrap().unwrap();
        let error = result.unwrap_err();

        assert!(error.contains(if shutdown_requested { "shutting down" } else { "cancelled" }));
        assert_eq!(
            rx.len(),
            SOURCE_QUEUE_CHUNKS,
            "the receiver stays alive and full until the worker has stopped"
        );
        assert_eq!(read_bytes.load(Ordering::Acquire), maximum_read);
        drop(rx);
        assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
    }
}

#[tokio::test]
async fn original_open_detects_truncation_and_rejects_stale_versions_without_successful_eof() {
    let source = SourceFile::new(&vec![11; 2 * 1024 * 1024]);
    let slots = Arc::new(Semaphore::new(1));
    let shutdown = Shutdown::new();
    let mut pending = prepare_open_with_slots(&slots, &shutdown, "original".into(), source.0.clone(), 1, 0, None).unwrap();
    let mut transfer = ready(&mut pending).await.unwrap();
    drop(pending);
    let version = transfer.source_version.clone();
    assert!(transfer.rx.recv().await.unwrap().is_ok());
    // The bounded channel prevents the producer from finishing this source
    // before the replacement is observed, regardless of filesystem speed.
    std::fs::write(&source.0, b"replaced").unwrap();
    let mut error = None;
    while let Some(chunk) = transfer.rx.recv().await {
        if let Err(failure) = chunk {
            error = Some(failure.to_string());
            break;
        }
    }

    let error = error.expect("source mutation must be an error rather than successful EOF");
    assert!(error.contains("source changed") || error.contains("source ended"));
    drop(transfer);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while slots.available_permits() == 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::task::yield_now().await;
    }

    let mut pending = prepare_open_with_slots(&slots, &shutdown, "original".into(), source.0.clone(), 2, 0, Some(version)).unwrap();
    let failure = ready(&mut pending).await.err().expect("a stale source cannot be reopened");
    assert!(failure.contains("source changed"));
    drop(pending);
    assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
}

#[tokio::test]
async fn original_open_cancelled_while_backpressured_releases_the_slot_and_source() {
    let source = SourceFile::new(&vec![13; 2 * 1024 * 1024]);
    let slots = Arc::new(Semaphore::new(1));
    let shutdown = Shutdown::new();
    let mut pending = prepare_open_with_slots(&slots, &shutdown, "original".into(), source.0.clone(), 1, 0, None).unwrap();
    let transfer = ready(&mut pending).await.unwrap();
    drop(pending);
    drop(transfer);
    assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
    assert_eq!(slots.available_permits(), 1);
    assert!(shutdown.pending_jobs().is_empty());
}

#[tokio::test]
async fn original_stream_short_reads_fail_the_announced_continuous_length() {
    let (tx, mut rx) = mpsc::channel(SOURCE_QUEUE_CHUNKS);
    let shutdown = Shutdown::new();
    let result = produce_stream(
        Cursor::new(vec![1; SOURCE_CHUNK_BYTES]),
        SOURCE_CHUNK_BYTES as u64 + 1,
        &tx,
        &SourceCancellation::new(),
        &shutdown,
        &Arc::new(Semaphore::new(1)),
        |_| Ok(()),
    )
    .await;

    assert!(result.unwrap_err().contains("source ended"));
    assert_eq!(rx.try_recv().unwrap().unwrap().len(), SOURCE_CHUNK_BYTES);
    assert!(rx.try_recv().is_err());
    assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
}

#[test]
fn auto_descriptor_pins_the_same_identity_as_original_reads() {
    let source = SourceFile::new(b"exact original bytes");
    let descriptor = describe(&source.0, "original", 20_000).unwrap();
    let read = window(&source.0, 0, 20, Some(&descriptor.source_version)).unwrap();
    assert_eq!(descriptor.source_version, read.source_version);
    assert_eq!(descriptor.total_length, read.total_length);
    assert_eq!(descriptor.duration_ms, 20_000);
    std::fs::write(&source.0, b"replacement file content").unwrap();
    assert!(window(&source.0, 0, 20, Some(&descriptor.source_version)).is_err());
}

#[test]
fn original_windows_keep_source_bytes_and_validate_eof_and_versions() {
    let bytes: Vec<u8> = (0..MAX_SOURCE_RANGE_BYTES as usize + 23).map(|index| (index * 37) as u8).collect();
    let source = SourceFile::new(&bytes);
    let first = window(&source.0, 0, MAX_SOURCE_RANGE_BYTES, None).unwrap();
    assert_eq!(first.bytes.as_ref(), &bytes[..MAX_SOURCE_RANGE_BYTES as usize]);
    assert_eq!(first.total_length, bytes.len() as u64);
    let tail = window(
        &source.0,
        u64::from(MAX_SOURCE_RANGE_BYTES),
        MAX_SOURCE_RANGE_BYTES,
        Some(&first.source_version),
    )
    .unwrap();
    assert_eq!(tail.bytes.as_ref(), &bytes[MAX_SOURCE_RANGE_BYTES as usize..]);
    assert_eq!(tail.source_version, first.source_version);
    let eof = window(&source.0, bytes.len() as u64, 1, Some(&first.source_version)).unwrap();
    assert!(eof.bytes.is_empty());
    assert!(window(&source.0, bytes.len() as u64 + 1, 1, None).is_err());
    assert!(window(&source.0, u64::MAX, 1, None).is_err());
    assert!(window(&source.0, 0, 0, None).is_err());
    assert!(window(&source.0, 0, MAX_SOURCE_RANGE_BYTES + 1, None).is_err());
    std::fs::write(&source.0, b"replacement").unwrap();
    assert!(window(&source.0, 0, 1, Some(&first.source_version))
        .unwrap_err()
        .contains("source changed"));
}

#[test]
fn original_reads_reject_short_files_and_cancel_between_chunks() {
    let cancelled = AtomicBool::new(false);
    let stopping = AtomicBool::new(false);
    assert!(read_bytes(&mut Cursor::new(b"short"), 0, 8, &cancelled, &stopping).is_err());
    struct CancellingReader<'a> {
        input: Cursor<Vec<u8>>,
        cancelled: &'a AtomicBool,
    }

    impl Read for CancellingReader<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let count = self.input.read(bytes)?;
            self.cancelled.store(true, Ordering::Release);

            Ok(count)
        }
    }

    impl Seek for CancellingReader<'_> {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.input.seek(position)
        }
    }

    let mut input = CancellingReader {
        input: Cursor::new(vec![1; READ_CHUNK_BYTES * 2]),
        cancelled: &cancelled,
    };
    assert!(read_bytes(&mut input, 0, READ_CHUNK_BYTES * 2, &cancelled, &stopping)
        .unwrap_err()
        .contains("cancelled"));
    assert_eq!(input.input.position(), READ_CHUNK_BYTES as u64);
}

#[tokio::test]
async fn original_window_releases_io_before_transfer_drop_and_shutdown_rejects_new_work() {
    let source = SourceFile::new(b"source bytes");
    let slots = Arc::new(Semaphore::new(1));
    let shutdown = Shutdown::new();
    let mut pending = prepare_with_slots(&slots, &shutdown, "original".into(), source.0.clone(), 1, 0, 256, None).unwrap();
    let window = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let Some(result) = pending.take_ready() {
                break result.unwrap();
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(slots.available_permits(), 1);
    let mut next = prepare_with_slots(&slots, &shutdown, "original".into(), source.0.clone(), 2, 0, 256, None).unwrap();
    let next_window = ready(&mut next).await.unwrap();
    assert_eq!(next_window.length, window.length);
    drop(pending);
    drop(next);
    assert_eq!(slots.available_permits(), 1);
    drop(window);
    drop(next_window);
    assert_eq!(slots.available_permits(), 1);
    shutdown.cancel();
    assert!(prepare_with_slots(&slots, &shutdown, "original".into(), source.0.clone(), 3, 0, 256, None).is_err());
    assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
}

#[tokio::test]
async fn twenty_four_backpressured_sources_leave_io_available_for_new_playback() {
    let source = SourceFile::new(&vec![17; 2 * 1024 * 1024]);
    let slots = Arc::new(Semaphore::new(MAX_SOURCE_IO));
    let shutdown = Shutdown::new();
    let mut paused = Vec::new();
    for request_id in 0..24 {
        let mut pending = prepare_open_with_slots(&slots, &shutdown, "prepared".into(), source.0.clone(), request_id, 0, None).unwrap();
        paused.push(ready(&mut pending).await.unwrap());
    }

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while paused.iter().any(|stream| stream.rx.len() < SOURCE_QUEUE_CHUNKS) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert_eq!(
        slots.available_permits(),
        MAX_SOURCE_IO,
        "paused streams retain neither I/O capacity nor a blocking reader"
    );
    assert!(shutdown.pending_jobs().iter().all(|job| job.name != "original QUIC source I/O"));
    let mut pending = prepare_open_with_slots(&slots, &shutdown, "foreground".into(), source.0.clone(), 25, 0, None).unwrap();
    let mut foreground = ready(&mut pending).await.unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), foreground.rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first.len(), SOURCE_CHUNK_BYTES);
    drop(foreground);
    drop(pending);
    drop(paused);
    assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
    assert_eq!(slots.available_permits(), MAX_SOURCE_IO);
    assert!(shutdown.pending_jobs().is_empty());
}

#[tokio::test]
async fn cancelled_io_keeps_its_permit_until_the_blocked_read_really_finishes() {
    let slots = Arc::new(Semaphore::new(1));
    let shutdown = Shutdown::new();
    let cancelled = SourceCancellation::new();
    let worker_slots = slots.clone();
    let worker_shutdown = shutdown.clone();
    let worker_cancelled = cancelled.clone();
    let (release, blocked) = std::sync::mpsc::channel();
    let (started, running) = oneshot::channel();
    let owner = tokio::spawn(async move {
        source_io(&worker_slots, &worker_shutdown, &worker_cancelled, move || {
            started.send(()).unwrap();
            blocked.recv_timeout(std::time::Duration::from_secs(2)).unwrap();

            Ok(())
        })
        .await
    });
    running.await.unwrap();
    cancelled.cancel();
    assert!(owner.await.unwrap().unwrap_err().contains("cancelled"));
    assert_eq!(
        slots.available_permits(),
        0,
        "a cancelled response must not admit another physical read yet"
    );
    release.send(()).unwrap();
    assert!(shutdown.drain(std::time::Duration::from_secs(2)).await);
    assert_eq!(slots.available_permits(), 1);
}
