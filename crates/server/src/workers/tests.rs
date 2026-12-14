use super::*;

#[tokio::test]
async fn audio_worker_protocol_roundtrips_a_real_range_without_a_process() {
    use crate::stream_cache::{CacheKey, StreamCache};
    use crate::transcode::{TranscodeMode, TranscodeQuality};

    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.flac");
    let cache = StreamCache::new(PathBuf::new(), true);
    let key = CacheKey::new("worker-range", 20, TranscodeMode::Fixed, TranscodeQuality::High)
        .with_source(&source)
        .unwrap();
    let writer = cache.writer(key.clone()).unwrap().unwrap();
    let capacity = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let permit = capacity.clone().acquire_owned().await.unwrap();
    transcode(
        &Shutdown::new(),
        &source,
        TranscodeQuality::High,
        20,
        RawOpusMeta {
            track_id: "worker-range".into(),
            title: "tone".into(),
            artist: "fixture".into(),
            album: "tests".into(),
            duration_ms: 400,
            codec: "opus".into(),
            container: "raw".into(),
        },
        0,
        200,
        writer,
        permit,
    )
    .await
    .unwrap();
    assert_eq!(capacity.available_permits(), 1);
    let reader = cache.reader(&key).unwrap().unwrap();
    let (send, mut receive) = tokio::sync::mpsc::channel(64);
    reader.stream_to(0, &send).unwrap();
    drop(send);
    let header = receive.try_recv().unwrap().unwrap();
    assert_eq!(&header[..8], b"OPUSR01\0");
    let mut audio = 0;
    let mut eos = 0;
    while let Ok(packet) = receive.try_recv() {
        let packet = packet.unwrap();
        if packet.as_ref() == [0, 0] {
            eos += 1;
        } else {
            audio += 1;
        }
    }

    assert!(audio >= 10);
    assert_eq!(eos, 1);
}

#[tokio::test]
async fn embedding_worker_returns_both_vectors_without_a_process() {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.flac");
    let capacity = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let permit = capacity.clone().acquire_owned().await.unwrap();

    let embedding = embed(&Shutdown::new(), &source, permit).await.unwrap();

    assert_eq!(capacity.available_permits(), 1);
    // A track this short has one excerpt, so its body is its opening.
    assert_eq!(embedding.opening, embedding.body);
    for facet in embedding.opening.chunks_exact(8) {
        let length = facet.iter().map(|value| value * value).sum::<f32>().sqrt();
        assert!((length - 1.0).abs() < 1e-4, "facet length {length}");
    }
}

#[test]
fn malformed_or_oversized_frames_are_rejected_before_allocation() {
    assert!(frame_length(&[9, META, 0, 0, 0, 0]).is_err());
    let mut header = [VERSION, META, 0, 0, 0, 0];
    header[2..].copy_from_slice(&((MAX_FRAME + 1) as u32).to_le_bytes());
    assert!(frame_length(&header).is_err());
    let prefix = ((MAX_REQUEST + 1) as u32).to_le_bytes();
    assert!(read_request(&mut &prefix[..]).is_err());
}

#[tokio::test]
async fn protocol_reads_fragmented_results_without_an_application_or_process() {
    let mut wire = Vec::new();
    send_metadata(&mut wire, &Metadata::Thumbnail).unwrap();
    send_data(&mut wire, b"image-result").unwrap();
    write_frame(&mut wire, DONE, &[]).unwrap();
    let (mut input, mut output) = tokio::io::duplex(7);
    let producer = tokio::spawn(async move {
        output.write_all(&wire).await.unwrap();
    });
    let mut collector = Collector::plain();
    receive(&mut input, &mut collector).await.unwrap();
    producer.await.unwrap();
    assert!(matches!(collector.finish().unwrap(), Output::Thumbnail(bytes) if bytes == b"image-result"));
}

#[test]
fn incomplete_and_unexpected_results_cannot_be_published() {
    let mut collector = Collector::plain();
    assert!(collector.accept(DATA, b"late".to_vec()).is_err());
    assert!(Collector::plain().finish().is_err());
}

#[test]
fn a_source_changed_while_returning_a_result_cannot_complete() {
    struct MutatingOutput {
        source: PathBuf,
        bytes: Vec<u8>,
        changed: bool,
    }

    impl Write for MutatingOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !self.changed {
                std::fs::OpenOptions::new().append(true).open(&self.source)?.write_all(b"changed")?;
                self.changed = true;
            }

            self.bytes.extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let source = std::env::temp_dir().join(format!("phonolite-source-{}.png", uuid::Uuid::new_v4()));
    image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255])).save(&source).unwrap();
    let request = Request {
        version: VERSION,
        job: Job::Thumbnail {
            source: source.clone(),
            size: 128,
            expected_hash: None,
            limits: Default::default(),
        },
    };
    let mut output = MutatingOutput {
        source: source.clone(),
        bytes: Vec::new(),
        changed: false,
    };
    let result = perform(request, &mut output);
    std::fs::remove_file(source).unwrap();
    assert!(result.unwrap_err().contains("source changed"));
    assert!(output.changed);
    // perform deliberately does not emit DONE. Dispatch emits an ERROR,
    // so the parent never accepts the partially returned rendition.
}

struct FakeProcess {
    input: Option<tokio::io::DuplexStream>,
    output: Option<tokio::io::DuplexStream>,
    terminated: std::sync::Arc<AtomicBool>,
    reaped: std::sync::Arc<AtomicBool>,
    reap_permission: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl WorkerProcess for FakeProcess {
    type Input = tokio::io::DuplexStream;
    type Output = tokio::io::DuplexStream;

    fn take_input(&mut self) -> Option<Self::Input> {
        self.input.take()
    }

    fn take_output(&mut self) -> Option<Self::Output> {
        self.output.take()
    }

    fn wait(&mut self) -> ProcessFuture<'_, bool> {
        Box::pin(std::future::pending())
    }

    fn terminate(&mut self) -> ProcessFuture<'_, ()> {
        Box::pin(async {
            self.terminated.store(true, Ordering::Release);
            if let Some(permission) = self.reap_permission.take() {
                let _ = permission.await;
            }

            self.reaped.store(true, Ordering::Release);

            Ok(())
        })
    }
}

#[tokio::test]
async fn cancellation_kills_and_reaps_before_releasing_worker_capacity() {
    let shutdown = Shutdown::new();
    let abandoned = CancellationToken::new();
    let capacity = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let permit = capacity.clone().acquire_owned().await.unwrap();
    let mut collector = Collector::plain();
    collector._permit = Some(permit);
    let terminated = std::sync::Arc::new(AtomicBool::new(false));
    let reaped = std::sync::Arc::new(AtomicBool::new(false));
    let (permission, wait_permission) = tokio::sync::oneshot::channel();
    let (input, _fake_stdin) = tokio::io::duplex(64);
    let (output, _fake_stdout) = tokio::io::duplex(64);
    let process = FakeProcess {
        input: Some(input),
        output: Some(output),
        terminated: terminated.clone(),
        reaped: reaped.clone(),
        reap_permission: Some(wait_permission),
    };
    let task = tokio::spawn(run_process(shutdown.clone(), abandoned, b"request".to_vec(), collector, process));
    // The output stays open and never responds. No application is launched.
    tokio::task::yield_now().await;
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !terminated.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert!(!reaped.load(Ordering::Acquire));
    assert_eq!(capacity.available_permits(), 0);
    permission.send(()).unwrap();
    assert!(task.await.unwrap().is_err());
    assert!(reaped.load(Ordering::Acquire));
    assert_eq!(capacity.available_permits(), 1);
}

#[tokio::test]
async fn dropping_the_caller_stops_a_worker_even_without_global_shutdown() {
    let shutdown = Shutdown::new();
    let abandoned = CancellationToken::new();
    let owner = CancelOnDrop(abandoned.clone());
    let terminated = std::sync::Arc::new(AtomicBool::new(false));
    let reaped = std::sync::Arc::new(AtomicBool::new(false));
    let (input, _fake_stdin) = tokio::io::duplex(64);
    let (output, _fake_stdout) = tokio::io::duplex(64);
    let process = FakeProcess {
        input: Some(input),
        output: Some(output),
        terminated: terminated.clone(),
        reaped: reaped.clone(),
        reap_permission: None,
    };
    let task = tokio::spawn(run_process(shutdown.clone(), abandoned, Vec::new(), Collector::plain(), process));
    drop(owner);
    assert!(tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap().is_err());
    assert!(terminated.load(Ordering::Acquire));
    assert!(reaped.load(Ordering::Acquire));
    assert!(!shutdown.is_cancelled());
}

#[tokio::test]
async fn a_completed_response_still_waits_for_exit_and_is_rejected_on_cancel() {
    let shutdown = Shutdown::new();
    let terminated = std::sync::Arc::new(AtomicBool::new(false));
    let reaped = std::sync::Arc::new(AtomicBool::new(false));
    let (input, _fake_stdin) = tokio::io::duplex(64);
    let (output, mut fake_stdout) = tokio::io::duplex(128);
    let mut response = Vec::new();
    send_metadata(&mut response, &Metadata::Thumbnail).unwrap();
    send_data(&mut response, b"late-result").unwrap();
    write_frame(&mut response, DONE, &[]).unwrap();
    fake_stdout.write_all(&response).await.unwrap();
    let process = FakeProcess {
        input: Some(input),
        output: Some(output),
        terminated: terminated.clone(),
        reaped: reaped.clone(),
        reap_permission: None,
    };
    let task = tokio::spawn(run_process(
        shutdown.clone(),
        CancellationToken::new(),
        Vec::new(),
        Collector::plain(),
        process,
    ));
    tokio::task::yield_now().await;
    shutdown.cancel();
    assert!(task.await.unwrap().is_err());
    assert!(terminated.load(Ordering::Acquire));
    assert!(reaped.load(Ordering::Acquire));
}
