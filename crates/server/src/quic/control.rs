//! Decode client control messages and apply them to the connection's playback session.

use std::time::Instant;

use super::output::{send_control, send_playback_error};
use super::playback::{
    active_frame_ms, cancel_source_ranges, cancel_stream, ensure_active_in_queue, next_track_in_queue, prebuffer_next_tracks, prune_streams,
    remove_track_stream, start_source_request, start_track_stream,
};
use super::transport::{is_bidi_stream, ClientConn, ControlMessage, ControlResponse, StreamRole, SEEK_RECOVERY_TARGET_MS};
use super::*;
use crate::performance::OperationTiming;
use crate::state::AppState;
use crate::streaming::{transcode_mode_label, transcode_quality_label};
use crate::transcode::TranscodeMode;

pub(super) fn handle_readable(state: &AppState, client: &mut ClientConn, history: &mut quality_history::QualityHistory) {
    let mut buf = [0u8; 65535];
    let readable: Vec<u64> = client.conn.readable().collect();
    for stream_id in readable {
        loop {
            match client.conn.stream_recv(stream_id, &mut buf) {
                Ok((len, _fin)) => {
                    if client.session.control_stream.is_none() && is_bidi_stream(stream_id) {
                        client.session.control_stream = Some(stream_id);
                    }

                    if client.session.control_stream == Some(stream_id) {
                        let messages = client.session.control_parser.push(&buf[..len]);
                        for msg in messages {
                            handle_control_message(state, client, msg, history);
                        }
                    }
                }
                Err(quiche::Error::Done) => break,
                Err(err) => {
                    tracing::debug!("stream recv error: {:?}", err);
                    break;
                }
            }
        }
    }
}

fn listener_path(client: &ClientConn) -> Option<quality_history::ListenerPath> {
    Some(quality_history::ListenerPath::new(
        client.session.user_id.as_deref()?,
        client.session.auth_token.as_deref()?,
        client.conn.path_stats().find(|path| path.active)?.peer_addr.ip(),
    ))
}

fn handle_control_message(state: &AppState, client: &mut ClientConn, msg: ControlMessage, history: &mut quality_history::QualityHistory) {
    if let Some(presence) = &client.session.presence {
        presence.touch();
    }

    match msg {
        ControlMessage::Auth { token } => {
            tracing::info!("QUIC auth attempt");

            if !state.auth.has_any_user().unwrap_or(false) {
                tracing::warn!("QUIC auth failed: server not initialized");
                send_control(
                    client,
                    ControlResponse::Error {
                        message: "server not initialized",
                        request_id: None,
                    },
                );
                return;
            }

            match state.auth.user_from_token(&token) {
                Ok(Some(user)) => {
                    client.session.presence = Some(state.auth.connect_session(&token));
                    client.session.authed = true;
                    client.session.auth_token = Some(zeroize::Zeroizing::new(token));
                    client.session.auth_checked = Instant::now();
                    client.session.user_id = Some(user.id);
                    tracing::info!("QUIC auth ok");
                    if let Some(tp) = client.conn.peer_transport_params() {
                        tracing::info!(
                            "QUIC peer transport params: max_idle_timeout={} max_udp_payload_size={} \
                                initial_max_data={} initial_max_stream_data_uni={} \
                                initial_max_stream_data_bidi_local={} initial_max_stream_data_bidi_remote={} \
                                initial_max_streams_uni={} initial_max_streams_bidi={}",
                            tp.max_idle_timeout,
                            tp.max_udp_payload_size,
                            tp.initial_max_data,
                            tp.initial_max_stream_data_uni,
                            tp.initial_max_stream_data_bidi_local,
                            tp.initial_max_stream_data_bidi_remote,
                            tp.initial_max_streams_uni,
                            tp.initial_max_streams_bidi,
                        );
                    } else {
                        tracing::info!("QUIC peer transport params not available yet");
                    }

                    send_control(client, ControlResponse::AuthOk);
                }
                Ok(None) => {
                    tracing::warn!("QUIC auth failed: unauthorized");
                    send_control(
                        client,
                        ControlResponse::Error {
                            message: "unauthorized",
                            request_id: client.session.open_request_id,
                        },
                    );
                }
                Err(_) => {
                    tracing::warn!("QUIC auth failed: auth error");
                    send_control(
                        client,
                        ControlResponse::Error {
                            message: "auth error",
                            request_id: None,
                        },
                    );
                }
            }
        }
        ControlMessage::SourceRange {
            request_id,
            track_id,
            offset,
            length,
            source_version,
        } => {
            if !client.session.authed {
                send_control(
                    client,
                    ControlResponse::Error {
                        message: "unauthorized",
                        request_id: Some(request_id),
                    },
                );
                return;
            }

            cancel_source_ranges(&mut client.session, &mut client.conn);
            if let Err(error) = start_source_request(state, &mut client.session, track_id, request_id, offset, Some(length), source_version) {
                send_control(
                    client,
                    ControlResponse::Error {
                        message: &error,
                        request_id: Some(request_id),
                    },
                );
            }
        }
        ControlMessage::SourceOpen {
            request_id,
            track_id,
            offset,
            source_version,
        } => {
            if !client.session.authed {
                send_control(
                    client,
                    ControlResponse::Error {
                        message: "unauthorized",
                        request_id: Some(request_id),
                    },
                );
                return;
            }

            cancel_source_ranges(&mut client.session, &mut client.conn);
            if let Err(error) = start_source_request(state, &mut client.session, track_id, request_id, offset, None, source_version) {
                send_control(
                    client,
                    ControlResponse::Error {
                        message: &error,
                        request_id: Some(request_id),
                    },
                );
            }
        }
        ControlMessage::Cancel { stream_id } => {
            if client.session.authed {
                cancel_stream(&mut client.session, &mut client.conn, stream_id);
            }
        }
        ControlMessage::Open {
            request_id,
            track_id,
            mode,
            adaptive_ranges,
            adaptive_original,
            quality,
            frame_ms,
            queue,
            start_ms,
        } => {
            tracing::info!(
                "QUIC open track={} mode={:?} quality={:?} frame_ms={:?}",
                track_id,
                mode,
                quality,
                frame_ms
            );

            if !client.session.authed {
                tracing::warn!("QUIC open rejected: unauthorized");
                send_control(
                    client,
                    ControlResponse::Error {
                        message: "unauthorized",
                        request_id,
                    },
                );
                return;
            }

            client.session.adaptive_quality = adaptive::AdaptiveQuality::negotiate(mode.as_deref(), adaptive_ranges, Instant::now());
            let key = listener_path(client);
            if let Some(auto) = client.session.adaptive_quality.as_mut() {
                let remembered = key.as_ref().and_then(|key| history.quality(key, Instant::now()));
                if let Some(quality) = remembered {
                    auto.resume(quality);
                }

                tracing::info!(
                    policy_revision = 3,
                    history_hit = remembered.is_some(),
                    quality = ?auto.quality(),
                    "QUIC Auto starting quality"
                );
            }

            client.session.adaptive_original = adaptive_original && client.session.adaptive_quality.is_some();
            client.session.open_request_id = request_id;
            cancel_source_ranges(&mut client.session, &mut client.conn);
            client.session.pending_seek_id = None;
            client.session.pending_operation = OperationTiming::new(client.session.profile_id, "open", request_id, None);
            client.session.bump_stream_generation();
            client.session.client_buffer_ms = 0;
            client.session.buffer_target_ms = 8000;
            client.session.active_track = Some(track_id.clone());
            if let Some(queue) = queue {
                client.session.queue = queue.into();
            } else if client.session.queue.is_empty() {
                client.session.queue.push_back(track_id.clone());
            }

            ensure_active_in_queue(&mut client.session);
            remove_track_stream(&mut client.session, &mut client.conn, &track_id);
            prune_streams(&mut client.session, &mut client.conn);
            let frame_ms = frame_ms.unwrap_or(20);
            if let Err(err) = start_track_stream(
                state,
                client,
                track_id.clone(),
                StreamRole::Active,
                frame_ms,
                start_ms.unwrap_or(0),
                mode.as_deref(),
                quality.as_deref(),
            ) {
                send_playback_error(client, request_id, err);
                return;
            }

            send_control(client, ControlResponse::OpenOk { track_id: &track_id });
            prebuffer_next_tracks(state, client, mode.as_deref(), quality.as_deref(), frame_ms);
        }
        ControlMessage::Advance => {
            if let Some(next) = next_track_in_queue(&client.session) {
                client.session.pending_seek_id = None;
                client.session.pending_operation = OperationTiming::new(client.session.profile_id, "advance", client.session.open_request_id, None);
                client.session.bump_stream_generation();
                let frame_ms = client.session.playback_frame_ms;
                let quality = client.session.playback_quality;
                client.session.client_buffer_ms = 0;
                client.session.buffer_target_ms = 8000;
                client.session.last_buffer_report = Instant::now();
                client.session.active_track = Some(next.clone());
                remove_track_stream(&mut client.session, &mut client.conn, &next);
                prune_streams(&mut client.session, &mut client.conn);
                if let Err(error) = start_track_stream(
                    state,
                    client,
                    next,
                    StreamRole::Active,
                    frame_ms,
                    0,
                    Some("fixed"),
                    Some(transcode_quality_label(quality)),
                ) {
                    send_playback_error(client, client.session.open_request_id, error);
                }
            }
        }
        ControlMessage::Buffer {
            request_id,
            buffer_ms,
            target_ms,
            delivery_metrics,
            delivery_bps,
        } => {
            if request_id.is_some() && request_id != client.session.open_request_id {
                return;
            }

            let key = listener_path(client);
            if let Some(auto) = client.session.adaptive_quality.as_mut() {
                let target = target_ms.unwrap_or(client.session.buffer_target_ms);
                let now = Instant::now();
                if let Some(quality) = key.as_ref().and_then(|key| history.quality(key, now)) {
                    auto.resume_first_active(quality, target);
                }

                if let Some(sample) = auto.observe(buffer_ms, target, delivery_metrics, delivery_bps, now) {
                    tracing::info!(
                        policy_revision = 3,
                        request_id,
                        quality = ?sample.quality,
                        reason = sample.reason,
                        buffer_ms,
                        target_ms = target,
                        delivery_metrics,
                        delivery_bps,
                        upgrade_buffer_ms = sample.upgrade_buffer_ms,
                        upgrade_bps = sample.upgrade_bps,
                        healthy_ms = sample.healthy_ms as u64,
                        report_gap = sample.report_gap,
                        window_resets = sample.window_resets,
                        last_reset_reason = sample.last_reset_reason,
                        "QUIC Auto quality sample"
                    );
                }

                if let (Some(key), Some(quality)) = (key, auto.remembered_quality(target)) {
                    history.remember(key, quality, now);
                }
            }

            client.session.client_buffer_ms = buffer_ms;
            client.session.last_buffer_report = Instant::now();
            if let Some(target) = target_ms {
                client.session.buffer_target_ms = target;
            }

            prune_streams(&mut client.session, &mut client.conn);
            let frame_ms = active_frame_ms(&client.session);
            prebuffer_next_tracks(state, client, None, None, frame_ms);
        }
        ControlMessage::Seek {
            request_id,
            track_id,
            position_ms,
            seek_id,
        } => {
            if !client.session.authed {
                send_control(
                    client,
                    ControlResponse::Error {
                        message: "unauthorized",
                        request_id,
                    },
                );
                return;
            }

            client.session.open_request_id = request_id;
            cancel_source_ranges(&mut client.session, &mut client.conn);
            client.session.pending_seek_id = Some(seek_id);
            client.session.pending_operation = OperationTiming::new(client.session.profile_id, "seek", request_id, Some(seek_id));
            client.session.bump_stream_generation();
            client.session.client_buffer_ms = 0;
            client.session.buffer_target_ms = SEEK_RECOVERY_TARGET_MS;
            client.session.last_buffer_report = Instant::now();
            let (frame_ms, mode, quality) = client
                .session
                .track_streams
                .get(&track_id)
                .and_then(|stream_id| client.session.outgoing.get(stream_id))
                .map(|stream| (stream.frame_ms, stream.mode, stream.quality))
                .unwrap_or((client.session.playback_frame_ms, TranscodeMode::Fixed, client.session.playback_quality));
            remove_track_stream(&mut client.session, &mut client.conn, &track_id);
            client.session.active_track = Some(track_id.clone());
            ensure_active_in_queue(&mut client.session);
            prune_streams(&mut client.session, &mut client.conn);
            if let Err(err) = start_track_stream(
                state,
                client,
                track_id,
                StreamRole::Active,
                frame_ms,
                position_ms,
                Some(transcode_mode_label(mode)),
                Some(transcode_quality_label(quality)),
            ) {
                send_playback_error(client, request_id, err);
            }
        }
        // Legacy playback reports remain accepted for transport compatibility.
        // Only durable, consent-gated /stats/events ingestion records listening.
        ControlMessage::Playback { .. } => {}
        ControlMessage::Ping { ts } => {
            send_control(client, ControlResponse::Pong { ts });
        }
    }
}
