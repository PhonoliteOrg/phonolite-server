//! Schedule tracks and byte ranges, and manage the lifetime of playback streams.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use bytes::Bytes;

use super::output::{create_server_uni_stream, enqueue_control, send_control};
use super::playback_error::PlaybackError;
use super::transport::{
    ClientConn, ControlResponse, OutgoingStream, ReadySource, SessionState, StreamRole, BUFFER_REPORT_STALE_AFTER, MAX_RANGE_PRODUCERS,
    PREFETCH_ENABLED, PREFETCH_TRACK_LIMIT, SEEK_RESET_MARKER, STREAM_QUEUE_MS,
};
use super::*;
use crate::performance::{OperationTiming, StreamProfile};
use crate::state::AppState;
use crate::stream_cache::{CacheGuard, CacheKey, RangeAccess, CACHE_RANGE_MS};
use crate::streaming::{build_raw_opus_meta, parse_frame_ms, parse_transcode_mode, parse_transcode_quality};
use crate::transcode::{TranscodeMode, TranscodeQuality};

pub(super) fn next_track_in_queue(session: &SessionState) -> Option<String> {
    let mut iter = session.queue.iter();
    let active = session.active_track.as_ref()?;
    while let Some(track) = iter.next() {
        if track == active {
            return iter.next().cloned();
        }
    }

    session.queue.front().cloned()
}

pub(super) fn active_frame_ms(session: &SessionState) -> u32 {
    let Some(track_id) = session.active_track.as_ref() else {
        return session.playback_frame_ms;
    };
    let Some(stream_id) = session.track_streams.get(track_id) else {
        return session.playback_frame_ms;
    };

    session
        .outgoing
        .get(stream_id)
        .map(|outgoing| outgoing.frame_ms)
        .unwrap_or(session.playback_frame_ms)
}

pub(super) fn ensure_active_in_queue(session: &mut SessionState) {
    let Some(active) = session.active_track.as_ref() else {
        return;
    };

    if session.queue.iter().any(|id| id == active) {
        return;
    }

    session.queue.push_front(active.clone());
}

fn allowed_prefetch_tracks(session: &SessionState) -> Vec<String> {
    let active = match session.active_track.as_ref() {
        Some(value) => value,
        None => return Vec::new(),
    };

    let mut remaining = Vec::new();
    let mut seen_active = false;
    for id in session.queue.iter() {
        if !seen_active {
            if id == active {
                seen_active = true;
            }

            continue;
        }

        remaining.push(id.clone());

        if remaining.len() >= PREFETCH_TRACK_LIMIT {
            break;
        }
    }

    remaining
}

pub(super) fn should_prefetch(session: &SessionState) -> bool {
    PREFETCH_ENABLED && session.buffer_target_ms > 0 && session.client_buffer_ms >= session.buffer_target_ms
}

pub(super) fn active_backpressure_paused(session: &SessionState, now: Instant) -> bool {
    session.buffer_target_ms > 0
        && session.client_buffer_ms >= session.buffer_target_ms
        && now.duration_since(session.last_buffer_report) <= BUFFER_REPORT_STALE_AFTER
}

pub(super) fn prune_streams(session: &mut SessionState, conn: &mut quiche::Connection) {
    let mut allowed: HashSet<String> = HashSet::new();
    if let Some(active) = session.active_track.as_ref() {
        allowed.insert(active.clone());
    }

    if should_prefetch(session) {
        for id in allowed_prefetch_tracks(session) {
            allowed.insert(id.clone());
        }
    }

    let mut remove_ids = Vec::new();
    for (stream_id, outgoing) in session.outgoing.iter() {
        if outgoing.role == StreamRole::Source {
            continue;
        }

        if outgoing.generation != session.stream_generation || !allowed.contains(&outgoing.track_id) {
            remove_ids.push((*stream_id, outgoing.track_id.clone()));
        }
    }

    for (stream_id, track_id) in remove_ids {
        let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Write, 0);
        session.outgoing.remove(&stream_id);
        session.track_streams.remove(&track_id);
    }
}

pub(super) fn prebuffer_next_tracks(state: &AppState, client: &mut ClientConn, mode: Option<&str>, quality: Option<&str>, frame_ms: u32) {
    if !should_prefetch(&client.session) {
        return;
    }

    for track_id in allowed_prefetch_tracks(&client.session) {
        let _ = start_track_stream(state, client, track_id, StreamRole::Prefetch, frame_ms, 0, mode, quality);
    }
}

struct PreparedRangeStream {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
    guard: CacheGuard,
    position_ms: u32,
    range_end_ms: u32,
    end_of_track: bool,
    source_version: String,
    original: Option<source::OriginalDescriptor>,
}

fn spawn_track_transcode(
    state: &AppState,
    track_id: &str,
    frame_ms: u32,
    _mode: TranscodeMode,
    quality: TranscodeQuality,
    start_ms: u32,
    operation: Option<OperationTiming>,
    adaptive_original: bool,
) -> Result<PreparedRangeStream, PlaybackError> {
    if state.shutdown.is_cancelled() {
        return Err(PlaybackError::ShuttingDown);
    }

    let library = state.library_state.read().library.clone().ok_or(PlaybackError::LibraryNotReady)?;
    let track = library.get_track(track_id)?.ok_or(PlaybackError::TrackNotFound)?;
    let path = library
        .resolve_relpath(&track.file_relpath)
        .ok_or(PlaybackError::MusicRootNotConfigured)?;
    let meta = build_raw_opus_meta(&library, &track);
    let position_ms = clamp_position(start_ms, meta.duration_ms)?;
    let (range_start_ms, range_end_ms) = range_bounds(position_ms, meta.duration_ms);
    let key = CacheKey::new(track_id, frame_ms, TranscodeMode::Fixed, quality)
        .with_range(range_start_ms)
        .with_source(&path)?;
    let source_version = key.source_version().to_owned();
    let original = if adaptive_original {
        let descriptor = source::describe(&path, track_id, meta.duration_ms)?;
        let current = key.clone().with_source(&path)?;
        if current.source_version() != source_version {
            return Err(PlaybackError::SourceChanged);
        }

        Some(descriptor)
    } else {
        None
    };
    let end_of_track = range_end_ms >= meta.duration_ms;
    let RangeAccess { reader, writer } = state.stream_cache.open_range(&key)?;

    if let Some(timing) = operation {
        timing.stage(if reader.can_start(position_ms) {
            "range_cache_hit"
        } else if writer.is_some() {
            "range_producer_reserved"
        } else {
            "range_producer_shared"
        });
    }

    let guard = reader.guard();
    if let Some(mut writer) = writer {
        static PRODUCERS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
        let permits = Arc::clone(PRODUCERS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_RANGE_PRODUCERS))));
        let shutdown = state.shutdown.clone();
        state.shutdown.spawn(async move {
            let permit = tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    writer.fail("server shutting down");
                    return;
                }
                permit = permits.acquire_owned() => permit,
            };
            let Ok(permit) = permit else {
                writer.fail("range producer unavailable");
                return;
            };

            if !writer.has_readers() {
                writer.fail("range request superseded before production");
                return;
            }

            if let Err(error) =
                crate::workers::transcode(&shutdown, &path, quality, frame_ms, meta, range_start_ms, range_end_ms, writer, permit).await
            {
                if !shutdown.is_cancelled() {
                    tracing::warn!("range transcode worker failed: {}", error);
                }
            }
        });
    }

    let queue_frames = (STREAM_QUEUE_MS / frame_ms).max(1) as usize;
    let (tx, rx) = tokio::sync::mpsc::channel(queue_frames);
    state.shutdown.spawn_blocking(move || {
        if let Some(timing) = operation {
            timing.stage("source_prepared");
        }

        if let Err(error) = reader.stream_to(position_ms, &tx) {
            if !tx.is_closed() {
                let _ = reader.send_error(&tx, error);
            }
        }
    });

    Ok(PreparedRangeStream {
        rx,
        guard,
        position_ms,
        range_end_ms,
        end_of_track,
        source_version,
        original,
    })
}

pub(super) fn clamp_position(position_ms: u32, duration_ms: u32) -> Result<u32, PlaybackError> {
    if duration_ms == 0 {
        return Err(PlaybackError::NoPlayableDuration);
    }

    Ok(position_ms.min(duration_ms.saturating_sub(1)))
}

pub(super) fn range_bounds(position_ms: u32, duration_ms: u32) -> (u32, u32) {
    let position = position_ms.min(duration_ms.saturating_sub(1));
    let start = position / CACHE_RANGE_MS * CACHE_RANGE_MS;
    (start, start.saturating_add(CACHE_RANGE_MS).min(duration_ms))
}

pub(super) fn remove_track_stream(session: &mut SessionState, conn: &mut quiche::Connection, track_id: &str) {
    if let Some(stream_id) = session.track_streams.remove(track_id) {
        cancel_stream(session, conn, stream_id);
    }
}

pub(super) fn cancel_stream(session: &mut SessionState, conn: &mut quiche::Connection, stream_id: u64) {
    // Stream IDs are scoped to this connection. Never let a stale cancellation
    // remove its replacement, a control stream, or a stream not yet allocated.
    if stream_id % 4 != 3 || stream_id >= session.next_uni_stream_id {
        return;
    }

    if let Some(outgoing) = session.outgoing.remove(&stream_id) {
        if session.track_streams.get(&outgoing.track_id) == Some(&stream_id) {
            session.track_streams.remove(&outgoing.track_id);
        }
    }

    // A finished producer may already be absent while QUIC still owns its
    // buffered audio. Reset that stream too, so the client can collect it.
    let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Write, 0);
}

pub(super) fn start_track_stream(
    state: &AppState,
    client: &mut ClientConn,
    track_id: String,
    role: StreamRole,
    frame_ms: u32,
    start_ms: u32,
    mode: Option<&str>,
    quality: Option<&str>,
) -> Result<(), PlaybackError> {
    tracing::info!(
        "QUIC start stream track={} role={:?} frame_ms={} mode={:?} quality={:?}",
        track_id,
        role,
        frame_ms,
        mode,
        quality
    );

    if client.session.track_streams.contains_key(&track_id) {
        return Ok(());
    }

    let _requested_mode = parse_transcode_mode(mode).unwrap_or(TranscodeMode::Auto);
    let mode = TranscodeMode::Fixed;
    let quality = client
        .session
        .adaptive_quality
        .as_ref()
        .map(|auto| auto.quality())
        .unwrap_or_else(|| parse_transcode_quality(quality).unwrap_or(TranscodeQuality::High));
    if client.session.adaptive_quality.is_some() && quality != client.session.playback_quality {
        tracing::info!(?quality, track_id, start_ms, "QUIC Auto selected rendition");
    }

    let frame_ms = parse_frame_ms(Some(frame_ms)).unwrap_or(20);
    if role == StreamRole::Active {
        client.session.playback_frame_ms = frame_ms;
        client.session.playback_quality = quality;
    }

    let generation = client.session.stream_generation;
    let operation = if role == StreamRole::Active {
        client.session.pending_operation.take()
    } else {
        None
    };
    let prepared = spawn_track_transcode(
        state,
        &track_id,
        frame_ms,
        mode,
        quality,
        start_ms,
        operation,
        client.session.adaptive_original,
    )?;

    let stream_id = create_server_uni_stream(&mut client.session, &mut client.conn).map_err(PlaybackError::StreamCapacity)?;
    client.session.track_streams.insert(track_id.clone(), stream_id);
    client.session.outgoing.insert(
        stream_id,
        OutgoingStream::new(
            stream_id,
            generation,
            track_id.clone(),
            role,
            frame_ms,
            mode,
            quality,
            prepared.rx,
            Some(prepared.guard),
            state.process_metrics.network().stream_started(),
        ),
    );
    if let Some(outgoing) = client.session.outgoing.get_mut(&stream_id) {
        outgoing.request_id = client.session.open_request_id;
        if let Some(seek_id) = client.session.pending_seek_id {
            let marker = seek_reset_frame(seek_id);
            outgoing.buffered_bytes += marker.len();
            outgoing.pending.push_back(marker);
        }
    }

    if let Some(timing) = operation {
        timing.stage("stream_registered");
        if let Some(outgoing) = client.session.outgoing.get_mut(&stream_id) {
            outgoing.profile = Some(StreamProfile::new(timing));
        }
    }

    let role_label = match role {
        StreamRole::Active => "active",
        StreamRole::Prefetch => "prefetch",
        StreamRole::Source => "source",
    };
    send_control(
        client,
        ControlResponse::Stream {
            request_id: client.session.open_request_id,
            track_id: &track_id,
            stream_id,
            role: role_label,
            frame_ms,
            seek_id: client.session.pending_seek_id,
            position_ms: prepared.position_ms,
            range_end_ms: prepared.range_end_ms,
            end_of_track: prepared.end_of_track,
            source_version: &prepared.source_version,
            adaptive_ranges: client.session.adaptive_quality.is_some(),
            original: prepared.original,
        },
    );

    Ok(())
}

pub(super) fn seek_reset_frame(seek_id: u32) -> Bytes {
    let mut marker = Vec::with_capacity(6);
    marker.extend_from_slice(&SEEK_RESET_MARKER.to_le_bytes());
    marker.extend_from_slice(&seek_id.to_le_bytes());
    Bytes::from(marker)
}

pub(super) fn cancel_source_ranges(session: &mut SessionState, conn: &mut quiche::Connection) {
    // Dropping pending demand cancels its tracked read. Any late result owns
    // only its old one-shot receiver and cannot be attached to a new request.
    session.source_pending = None;
    session.source_ready = None;
    let streams: Vec<u64> = session
        .outgoing
        .iter()
        .filter(|(_, outgoing)| outgoing.role == StreamRole::Source)
        .map(|(stream_id, _)| *stream_id)
        .collect();
    for stream_id in streams {
        session.outgoing.remove(&stream_id);
        let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Write, 0);
    }
}

pub(super) fn start_source_request(
    state: &AppState,
    session: &mut SessionState,
    track_id: String,
    request_id: u64,
    offset: u64,
    length: Option<u32>,
    source_version: Option<String>,
) -> Result<(), String> {
    let library = state.library_state.read().library.clone().ok_or("library not ready")?;
    let track = library
        .get_track(&track_id)
        .map_err(|error| error.to_string())?
        .ok_or("track not found")?;
    let path = library.resolve_relpath(&track.file_relpath).ok_or("music root not configured")?;
    session.source_pending = Some(match length {
        Some(length) => source::prepare(&state.shutdown, track_id, path, request_id, offset, length, source_version)?,
        None => source::prepare_open(&state.shutdown, track_id, path, request_id, offset, source_version)?,
    });

    Ok(())
}

pub(super) fn flush_source_requests(state: &AppState, client: &mut ClientConn) {
    if !client.session.authed || state.shutdown.is_cancelled() {
        client.session.source_pending = None;
        client.session.source_ready = None;
        return;
    }

    if client.session.source_ready.is_none() {
        let ready = client.session.source_pending.as_mut().and_then(|pending| pending.take_ready());
        let Some(ready) = ready else {
            return;
        };

        let pending = client.session.source_pending.take().expect("ready source request");
        match ready {
            Ok(transfer) => {
                client.session.source_ready = Some(ReadySource {
                    request_id: pending.request_id,
                    track_id: pending.track_id.clone(),
                    transfer,
                })
            }
            Err(error) => {
                send_control(
                    client,
                    ControlResponse::Error {
                        message: &error,
                        request_id: Some(pending.request_id),
                    },
                );
                return;
            }
        }
    }

    flush_source_ready(&mut client.session, &mut client.conn, &state.process_metrics.network());
}

pub(super) fn flush_source_ready(session: &mut SessionState, conn: &mut quiche::Connection, network: &crate::network_metrics::NetworkMetrics) {
    if session.source_ready.is_none() {
        return;
    }

    let stream_id = match create_server_uni_stream(session, conn) {
        Ok(stream_id) => stream_id,
        // The peer can be returning credit for a superseded stream. Retain
        // ownership and retry without consuming another ID or announcing a
        // stream that transport cancellation could not subsequently reset.
        Err(quiche::Error::StreamLimit) => return,
        Err(error) => {
            let ready = session.source_ready.take().expect("ready source transfer");
            let message = format!("source stream unavailable: {error:?}");
            enqueue_control(
                &mut session.control_outbox,
                ControlResponse::Error {
                    message: &message,
                    request_id: Some(ready.request_id),
                },
            );
            return;
        }
    };

    let ReadySource {
        request_id,
        track_id,
        transfer,
    } = session.source_ready.take().expect("ready source transfer");
    let source::SourceTransfer {
        offset,
        length,
        total_length,
        source_version,
        rx,
        guard,
    } = transfer;
    let mut outgoing = OutgoingStream::new(
        stream_id,
        session.stream_generation,
        track_id.clone(),
        StreamRole::Source,
        20,
        TranscodeMode::Fixed,
        TranscodeQuality::High,
        rx,
        None,
        network.stream_started(),
    );
    outgoing.request_id = Some(request_id);
    outgoing._source_guard = Some(guard);
    session.outgoing.insert(stream_id, outgoing);
    enqueue_control(
        &mut session.control_outbox,
        ControlResponse::Source {
            request_id,
            track_id: &track_id,
            stream_id,
            offset,
            length,
            total_length,
            source_version: &source_version,
        },
    );
}
