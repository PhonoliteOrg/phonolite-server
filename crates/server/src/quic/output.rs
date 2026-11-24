//! Write queued control messages and audio bytes to QUIC streams.

use std::time::{Duration, Instant};

use bytes::Bytes;

use super::playback::{active_backpressure_paused, should_prefetch};
use super::playback_error::PlaybackError;
use super::transport::{ClientConn, ControlOutbox, ControlResponse, SessionState, StreamRole};
use crate::performance;

pub(super) fn create_server_uni_stream(session: &mut SessionState, conn: &mut quiche::Connection) -> Result<u64, quiche::Error> {
    let stream_id = session.next_uni_stream_id;
    // Creating an empty, unfinished stream emits no source bytes but gives
    // RESET_STREAM a transport state to retire if preparation is superseded.
    conn.stream_send(stream_id, &[], false)?;

    Ok(session.next_server_uni_stream())
}

pub(super) fn enqueue_control(outbox: &mut ControlOutbox, message: ControlResponse<'_>) {
    let payload = match serde_json::to_string(&message) {
        Ok(value) => value,
        Err(_) => return,
    };

    let mut line = payload;
    line.push('\n');

    outbox.enqueue(Bytes::from(line));
}

pub(super) fn send_playback_error(client: &mut ClientConn, request_id: Option<u64>, error: PlaybackError) {
    send_control(
        client,
        ControlResponse::Error {
            message: &error.to_string(),
            request_id,
        },
    );
}

pub(super) fn send_control(client: &mut ClientConn, message: ControlResponse<'_>) {
    enqueue_control(&mut client.session.control_outbox, message);
}

pub(super) fn flush_control(session: &mut SessionState, conn: &mut quiche::Connection) {
    let stream_id = match session.control_stream {
        Some(value) => value,
        None => return,
    };

    loop {
        let Some(front) = session.control_outbox.pending.front() else {
            break;
        };

        let data = &front[session.control_outbox.offset..];
        match conn.stream_send(stream_id, data, false) {
            Ok(sent) => {
                if sent == data.len() {
                    session.control_outbox.pending.pop_front();
                    session.control_outbox.offset = 0;
                } else {
                    session.control_outbox.offset = session.control_outbox.offset.saturating_add(sent);
                    break;
                }
            }
            Err(quiche::Error::Done) => break,
            Err(_) => {
                session.control_outbox.pending.pop_front();
                session.control_outbox.offset = 0;
            }
        }
    }
}

pub(super) fn flush_streams(session: &mut SessionState, conn: &mut quiche::Connection) {
    let now = Instant::now();
    let mut finished = Vec::new();
    let mut active_failures = Vec::new();
    let mut active_ids = Vec::new();
    let mut prefetch_ids = Vec::new();
    let prefetch_allowed = should_prefetch(session);
    let active_paused = active_backpressure_paused(session, now);
    let active_track = session.active_track.clone();
    for (stream_id, outgoing) in session.outgoing.iter() {
        if outgoing.role != StreamRole::Prefetch {
            active_ids.push(*stream_id);
        } else {
            prefetch_ids.push(*stream_id);
        }
    }

    for stream_id in active_ids.into_iter().chain(prefetch_ids.into_iter()) {
        let Some(outgoing) = session.outgoing.get_mut(&stream_id) else {
            continue;
        };

        // Check before playback backpressure: a paused/cached client can cancel
        // this stream without ever sending another Open or Seek.
        let capacity = conn.stream_capacity(stream_id);
        if matches!(capacity, Err(quiche::Error::StreamStopped(_) | quiche::Error::StreamReset(_)))
            || (outgoing.sent_bytes > 0 && matches!(capacity, Err(quiche::Error::InvalidStreamState(_))))
        {
            finished.push((stream_id, outgoing.track_id.clone()));
            continue;
        }

        let force_send = outgoing
            .pending
            .front()
            .map(|front| front.len() >= 2 && front[0] == 0xFF && front[1] == 0xFF)
            .unwrap_or(false);
        if !force_send && outgoing.role == StreamRole::Prefetch && !prefetch_allowed {
            continue;
        }

        if !force_send && outgoing.role == StreamRole::Active && active_paused {
            continue;
        }

        outgoing.drain_incoming();
        if let Some(failure) = outgoing.producer_failure.take() {
            if outgoing.role == StreamRole::Source {
                // A source error must never become successful EOF, even when
                // all announced bytes preceded a final identity-check failure.
                active_failures.push((outgoing.track_id.clone(), failure, outgoing.request_id));
                let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Write, 1);
                finished.push((stream_id, outgoing.track_id.clone()));
                continue;
            }

            if outgoing.role == StreamRole::Active && active_track.as_deref() == Some(outgoing.track_id.as_str()) {
                active_failures.push((outgoing.track_id.clone(), failure, outgoing.request_id));
            }
        }

        let mut terminal_error = false;
        loop {
            let (send_result, data_len, audio_frame) = match outgoing.pending.front() {
                Some(front) => {
                    let data = &front[outgoing.offset..];
                    (
                        conn.stream_send(stream_id, data, false),
                        data.len(),
                        outgoing.profile.is_some() && performance::is_audio_frame(front),
                    )
                }
                None => break,
            };
            match send_result {
                Ok(sent) => {
                    if sent == 0 && data_len > 0 {
                        if let Some(profile) = &mut outgoing.profile {
                            profile.blocked();
                        }
                    }

                    if sent > 0 {
                        if let Some(profile) = &mut outgoing.profile {
                            profile.submitted(sent, audio_frame && sent == data_len);
                        }

                        outgoing.sent_bytes = outgoing.sent_bytes.saturating_add(sent as u64);
                        outgoing.buffered_bytes = outgoing.buffered_bytes.saturating_sub(sent);
                        outgoing.last_send = Instant::now();
                    }

                    if sent == data_len {
                        outgoing.pending.pop_front();
                        outgoing.offset = 0;
                    } else {
                        outgoing.offset = outgoing.offset.saturating_add(sent);
                        break;
                    }
                }
                Err(quiche::Error::Done) => {
                    if let Some(profile) = &mut outgoing.profile {
                        profile.blocked();
                    }

                    break;
                }
                Err(err) => {
                    terminal_error = true;
                    if !peer_cancelled_stream(&err) {
                        tracing::warn!(
                            "QUIC stream send failed track={} stream_id={} err={:?}",
                            outgoing.track_id,
                            stream_id,
                            err
                        );
                        if outgoing.role != StreamRole::Prefetch {
                            active_failures.push((outgoing.track_id.clone(), err.to_string(), outgoing.request_id));
                        }
                    }

                    break;
                }
            }
        }

        if terminal_error {
            finished.push((stream_id, outgoing.track_id.clone()));
            continue;
        }

        if outgoing.finished && outgoing.pending.is_empty() {
            match conn.stream_send(stream_id, &[], true) {
                Ok(_) => {}
                Err(quiche::Error::Done) => continue,
                Err(error) => {
                    if !peer_cancelled_stream(&error) && outgoing.role != StreamRole::Prefetch {
                        active_failures.push((outgoing.track_id.clone(), error.to_string(), outgoing.request_id));
                    }
                }
            }

            finished.push((stream_id, outgoing.track_id.clone()));
        }
    }

    remove_finished_streams(session, finished);
    for (track_id, failure, request_id) in active_failures {
        let message = format!("stream failed for {}: {}", track_id, failure);
        enqueue_control(
            &mut session.control_outbox,
            ControlResponse::Error {
                message: &message,
                request_id,
            },
        );
    }
}

pub(super) fn peer_cancelled_stream(error: &quiche::Error) -> bool {
    matches!(error, quiche::Error::StreamStopped(_) | quiche::Error::StreamReset(_))
}

fn remove_finished_streams(session: &mut SessionState, streams: Vec<(u64, String)>) {
    for (stream_id, track_id) in streams {
        // Drop the receiver and cache guard immediately; a stopped peer cannot
        // consume queued data or FIN and must not pin a range reservation.
        session.outgoing.remove(&stream_id);
        if session.track_streams.get(&track_id) == Some(&stream_id) {
            session.track_streams.remove(&track_id);
        }
    }
}

pub(super) fn maybe_log_streams(session: &mut SessionState, conn: &mut quiche::Connection) {
    let now = Instant::now();
    if now.duration_since(session.last_debug) < Duration::from_secs(5) {
        return;
    }

    session.last_debug = now;
    let path = conn.path_stats().next();
    let buffer_report_age_ms = now.duration_since(session.last_buffer_report).as_millis();
    let active_paused = active_backpressure_paused(session, now);
    if performance::enabled() {
        let stats = conn.stats();
        let active_path = conn.path_stats().find(|path| path.active);
        tracing::info!(
            target: "performance",
            event = "quic_transport_sample",
            session_id = session.profile_id,
            transport_sent_bytes = stats.sent_bytes,
            transport_received_bytes = stats.recv_bytes,
            transport_lost_bytes = stats.lost_bytes,
            retransmitted_stream_bytes = stats.stream_retrans_bytes,
            sent_packets = stats.sent,
            lost_packets = stats.lost,
            rtt_ms = active_path.as_ref().map(|path| performance::milliseconds(path.rtt)),
            congestion_window_bytes = active_path.as_ref().map(|path| path.cwnd),
        );
    }

    for outgoing in session.outgoing.values_mut() {
        let capacity = conn.stream_capacity(outgoing.stream_id).ok();
        let paused = outgoing.role == StreamRole::Active && active_paused;
        if let Some(profile) = &mut outgoing.profile {
            profile.sample(outgoing.stream_id, outgoing.buffered_bytes, session.client_buffer_ms, paused);
        }

        tracing::info!(
            "QUIC stream debug track={} role={:?} pending_chunks={} buffered_bytes={} finished={} sent_bytes={} \
                since_last_send_ms={} since_last_drain_ms={} client_buffer_ms={} target_ms={} \
                buffer_report_age_ms={} paused={} capacity={:?} established={} stats_sent={} stats_recv={} path={:?}",
            outgoing.track_id,
            outgoing.role,
            outgoing.pending.len(),
            outgoing.buffered_bytes,
            outgoing.finished,
            outgoing.sent_bytes,
            now.duration_since(outgoing.last_send).as_millis(),
            now.duration_since(outgoing.last_drain).as_millis(),
            session.client_buffer_ms,
            session.buffer_target_ms,
            buffer_report_age_ms,
            paused,
            capacity,
            conn.is_established(),
            conn.stats().sent_bytes,
            conn.stats().recv_bytes,
            path,
        );
    }
}
