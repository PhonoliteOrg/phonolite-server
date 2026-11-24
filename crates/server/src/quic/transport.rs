use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use super::control::handle_readable;
use super::output::{flush_control, flush_streams, maybe_log_streams};
use super::playback::flush_source_requests;
use super::udp::DatagramSocket;
use super::*;
use crate::config::{bind_target, ServerConfig};
use crate::performance::{self, OperationTiming, StreamProfile};
use crate::state::AppState;
use crate::stream_cache::CacheGuard;
use crate::transcode::{TranscodeMode, TranscodeQuality};

const ALPN_QUIC: &[&[u8]] = &[b"phonolite-quic"];
pub(super) const SERVER_CONN_ID_LEN: usize = 16;
pub(super) const MIGRATION_CONNECTION_ID_LIMIT: u64 = 4;
const MAX_QUIC_DATAGRAM: usize = 1350;
const MAX_DATAGRAMS_PER_FLUSH: usize = 64;
const CONTROL_STREAM_MAX_LINE: usize = 64 * 1024;
const MAX_STREAM_BUFFER_BYTES: usize = 64 * 1024;
pub(super) const STREAM_QUEUE_MS: u32 = 400;
pub(super) const MAX_RANGE_PRODUCERS: usize = 4;
pub(super) const SEEK_RESET_MARKER: u16 = 0xFFFF;
pub(super) const SEEK_RECOVERY_TARGET_MS: u32 = 400;
pub(super) const PREFETCH_TRACK_LIMIT: usize = 1;
// Current clients discard inactive streams. Enable only with negotiated support.
pub(super) const PREFETCH_ENABLED: bool = false;
pub(super) const BUFFER_REPORT_STALE_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub(super) enum ControlMessage {
    #[serde(rename = "auth")]
    Auth { token: String },
    #[serde(rename = "open")]
    Open {
        request_id: Option<u64>,
        track_id: String,
        mode: Option<String>,
        #[serde(default)]
        adaptive_ranges: bool,
        #[serde(default)]
        adaptive_original: bool,
        quality: Option<String>,
        frame_ms: Option<u32>,
        queue: Option<Vec<String>>,
        start_ms: Option<u32>,
    },
    #[serde(rename = "source_range")]
    SourceRange {
        request_id: u64,
        track_id: String,
        offset: u64,
        length: u32,
        source_version: Option<String>,
    },
    #[serde(rename = "source_open")]
    SourceOpen {
        request_id: u64,
        track_id: String,
        offset: u64,
        source_version: Option<String>,
    },
    #[serde(rename = "advance")]
    Advance,
    #[serde(rename = "cancel")]
    Cancel { stream_id: u64 },
    #[serde(rename = "buffer")]
    Buffer {
        request_id: Option<u64>,
        buffer_ms: u32,
        target_ms: Option<u32>,
        #[serde(default)]
        delivery_metrics: bool,
        delivery_bps: Option<u64>,
    },
    #[serde(rename = "seek")]
    Seek {
        request_id: Option<u64>,
        track_id: String,
        position_ms: u32,
        #[serde(default)]
        seek_id: u32,
    },
    #[serde(rename = "playback")]
    Playback {
        track_id: String,
        position_ms: u32,
        playing: Option<bool>,
    },
    #[serde(rename = "ping")]
    Ping { ts: Option<i64> },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub(super) enum ControlResponse<'a> {
    #[serde(rename = "auth_ok")]
    AuthOk,
    #[serde(rename = "error")]
    Error { message: &'a str, request_id: Option<u64> },
    #[serde(rename = "pong")]
    Pong { ts: Option<i64> },
    #[serde(rename = "stream")]
    Stream {
        request_id: Option<u64>,
        track_id: &'a str,
        stream_id: u64,
        role: &'a str,
        frame_ms: u32,
        seek_id: Option<u32>,
        position_ms: u32,
        range_end_ms: u32,
        end_of_track: bool,
        source_version: &'a str,
        adaptive_ranges: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        original: Option<source::OriginalDescriptor>,
    },
    #[serde(rename = "open_ok")]
    OpenOk { track_id: &'a str },
    #[serde(rename = "source")]
    Source {
        request_id: u64,
        track_id: &'a str,
        stream_id: u64,
        offset: u64,
        length: u64,
        total_length: u64,
        source_version: &'a str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamRole {
    Active,
    Prefetch,
    Source,
}

pub(super) struct ControlParser {
    buffer: Vec<u8>,
}

impl ControlParser {
    fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    pub(super) fn push(&mut self, data: &[u8]) -> Vec<ControlMessage> {
        self.buffer.extend_from_slice(data);

        if self.buffer.len() > CONTROL_STREAM_MAX_LINE {
            self.buffer.clear();
            return Vec::new();
        }

        let mut out = Vec::new();
        loop {
            let newline = self.buffer.iter().position(|b| *b == b'\n');
            let Some(pos) = newline else { break };

            let mut line = self.buffer.drain(..=pos).collect::<Vec<u8>>();
            if let Some(b'\n') = line.last() {
                line.pop();
            }

            if line.is_empty() {
                continue;
            }

            if line.len() > CONTROL_STREAM_MAX_LINE {
                self.buffer.clear();
                break;
            }

            if let Ok(text) = std::str::from_utf8(&line) {
                if let Ok(msg) = serde_json::from_str::<ControlMessage>(text) {
                    out.push(msg);
                }
            }
        }

        out
    }
}

pub(super) struct ControlOutbox {
    pub(super) pending: VecDeque<Bytes>,
    pub(super) offset: usize,
}

impl ControlOutbox {
    fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            offset: 0,
        }
    }

    pub(super) fn enqueue(&mut self, payload: Bytes) {
        self.pending.push_back(payload);
    }
}

pub(super) struct OutgoingStream {
    pub(super) stream_id: u64,
    pub(super) generation: u64,
    pub(super) request_id: Option<u64>,
    pub(super) track_id: String,
    pub(super) role: StreamRole,
    pub(super) frame_ms: u32,
    pub(super) mode: TranscodeMode,
    pub(super) quality: TranscodeQuality,
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
    _cache_guard: Option<CacheGuard>,
    pub(super) _source_guard: Option<source::SourceGuard>,
    pub(super) pending: VecDeque<Bytes>,
    pub(super) offset: usize,
    pub(super) finished: bool,
    pub(super) buffered_bytes: usize,
    pub(super) sent_bytes: u64,
    pub(super) last_send: Instant,
    pub(super) last_drain: Instant,
    pub(super) producer_failure: Option<String>,
    pub(super) profile: Option<StreamProfile>,
    _active_stream: crate::network_metrics::ActiveStreamGuard,
}

impl OutgoingStream {
    pub(super) fn new(
        stream_id: u64,
        generation: u64,
        track_id: String,
        role: StreamRole,
        frame_ms: u32,
        mode: TranscodeMode,
        quality: TranscodeQuality,
        rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
        _cache_guard: Option<CacheGuard>,
        active_stream: crate::network_metrics::ActiveStreamGuard,
    ) -> Self {
        let now = Instant::now();
        Self {
            stream_id,
            generation,
            request_id: None,
            track_id,
            role,
            frame_ms,
            mode,
            quality,
            rx,
            _cache_guard,
            _source_guard: None,
            pending: VecDeque::new(),
            offset: 0,
            finished: false,
            buffered_bytes: 0,
            sent_bytes: 0,
            last_send: now,
            last_drain: now,
            producer_failure: None,
            profile: None,
            _active_stream: active_stream,
        }
    }

    pub(super) fn drain_incoming(&mut self) {
        if self.finished {
            return;
        }

        while self.buffered_bytes < MAX_STREAM_BUFFER_BYTES
            && (self.role != StreamRole::Source || self.buffered_bytes == 0)
            && self.pending.len() < (STREAM_QUEUE_MS / self.frame_ms).max(1) as usize
        {
            match self.rx.try_recv() {
                Ok(Ok(bytes)) => {
                    if let Some(profile) = &mut self.profile {
                        profile.observed(&bytes);
                    }

                    self.buffered_bytes = self.buffered_bytes.saturating_add(bytes.len());
                    self.pending.push_back(bytes);
                    self.last_drain = Instant::now();
                }
                Ok(Err(err)) => {
                    if let Some(profile) = &self.profile {
                        profile.timing.stage("producer_failed");
                    }

                    let message = err.to_string();
                    tracing::warn!(
                        "QUIC stream producer failed track={} role={:?} stream_id={} err={}",
                        self.track_id,
                        self.role,
                        self.stream_id,
                        message
                    );
                    self.producer_failure = Some(message);
                    self.finished = true;
                    break;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    self.finished = true;
                    break;
                }
            }
        }
    }
}

pub(super) struct SessionState {
    pub(super) profile_id: u64,
    pub(super) pending_operation: Option<OperationTiming>,
    pub(super) authed: bool,
    pub(super) auth_token: Option<zeroize::Zeroizing<String>>,
    pub(super) presence: Option<crate::presence::SessionConnection>,
    pub(super) auth_checked: Instant,
    pub(super) user_id: Option<String>,
    pub(super) control_stream: Option<u64>,
    pub(super) control_outbox: ControlOutbox,
    pub(super) control_parser: ControlParser,
    pub(super) source_pending: Option<source::PendingSource>,
    pub(super) source_ready: Option<ReadySource>,
    pub(super) next_uni_stream_id: u64,
    pub(super) stream_generation: u64,
    pub(super) open_request_id: Option<u64>,
    pub(super) pending_seek_id: Option<u32>,
    pub(super) active_track: Option<String>,
    pub(super) queue: VecDeque<String>,
    pub(super) outgoing: HashMap<u64, OutgoingStream>,
    pub(super) track_streams: HashMap<String, u64>,
    pub(super) playback_frame_ms: u32,
    pub(super) playback_quality: TranscodeQuality,
    pub(super) adaptive_quality: Option<adaptive::AdaptiveQuality>,
    pub(super) adaptive_original: bool,
    pub(super) buffer_target_ms: u32,
    pub(super) client_buffer_ms: u32,
    pub(super) last_buffer_report: Instant,
    pub(super) last_debug: Instant,
}

impl SessionState {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            profile_id: if performance::enabled() { performance::next_id() } else { 0 },
            pending_operation: None,
            authed: false,
            auth_token: None,
            presence: None,
            auth_checked: now,
            user_id: None,
            control_stream: None,
            control_outbox: ControlOutbox::new(),
            control_parser: ControlParser::new(),
            source_pending: None,
            source_ready: None,
            next_uni_stream_id: 3,
            stream_generation: 0,
            open_request_id: None,
            pending_seek_id: None,
            active_track: None,
            queue: VecDeque::new(),
            outgoing: HashMap::new(),
            track_streams: HashMap::new(),
            playback_frame_ms: 20,
            playback_quality: TranscodeQuality::High,
            adaptive_quality: None,
            adaptive_original: false,
            buffer_target_ms: 8000,
            client_buffer_ms: 0,
            last_buffer_report: now,
            last_debug: now,
        }
    }

    pub(super) fn next_server_uni_stream(&mut self) -> u64 {
        let id = self.next_uni_stream_id;
        self.next_uni_stream_id = self.next_uni_stream_id.saturating_add(4);
        id
    }

    pub(super) fn bump_stream_generation(&mut self) -> u64 {
        self.stream_generation = self.stream_generation.saturating_add(1);
        self.stream_generation
    }

    fn stop_streams(&mut self) {
        // Drop channel receivers and pinned ranges before waiting for workers.
        self.outgoing.clear();
        self.source_pending = None;
        self.source_ready = None;
        self.track_streams.clear();
        self.queue.clear();
        self.control_outbox.pending.clear();
        self.control_parser.buffer.clear();
        self.auth_token = None;
        self.presence = None;
        self.authed = false;
        self.user_id = None;
    }
}

pub(super) struct ClientConn {
    pub(super) conn: quiche::Connection,
    pub(super) session: SessionState,
    pub(super) timeout_at: Option<Instant>,
    pub(super) pending_datagram: Option<PendingDatagram>,
}

pub(super) struct PendingDatagram {
    bytes: Vec<u8>,
    info: quiche::SendInfo,
}

pub(super) struct ReadySource {
    pub(super) request_id: u64,
    pub(super) track_id: String,
    pub(super) transfer: source::SourceTransfer,
}

enum TransportEvent<T> {
    Shutdown,
    Tick,
    SendReady,
    Incoming(T),
}

async fn next_transport_event<T>(
    shutdown: impl std::future::Future<Output = ()>,
    tick: impl std::future::Future<Output = tokio::time::Instant>,
    send_ready: impl std::future::Future<Output = ()>,
    receive: impl std::future::Future<Output = T>,
) -> TransportEvent<T> {
    tokio::select! {
        biased;
        _ = shutdown => TransportEvent::Shutdown,
        _ = tick => TransportEvent::Tick,
        _ = send_ready => TransportEvent::SendReady,
        incoming = receive => TransportEvent::Incoming(incoming),
    }
}

async fn datagram_ready(socket_blocked: bool, deadline: Option<Instant>, writable: impl std::future::Future<Output = ()>) {
    if socket_blocked {
        // Tokio clears writable readiness when packet send returns WouldBlock.
        // An already-due pacing deadline must not spin while the socket is full.
        writable.await;
    } else if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline.into()).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn retire_peer_closed_session(session: &mut SessionState, conn: &quiche::Connection, pending_datagram: &mut Option<PendingDatagram>) -> bool {
    if !conn.is_draining() && !conn.is_closed() && conn.peer_error().is_none() {
        return false;
    }

    // The transport tombstone remains until QUIC's draining deadline, but no
    // authenticated playback, file or producer should survive the peer close.
    session.stop_streams();
    *pending_datagram = None;
    true
}

pub async fn run(state: AppState) -> Result<(), String> {
    if state.shutdown.is_cancelled() {
        return Ok(());
    }

    let config = state.config.read().clone();
    if !config.quic_enabled {
        tracing::info!("QUIC disabled in config.");
        return Ok(());
    }

    let (cert_path, key_path) = ensure_quic_certs(&state, &config)?;
    let bind_addr = resolve_quic_bind_addr(&config)?;

    let mut quic_config = build_quic_config(&cert_path, &key_path, config.quic_allow_client_migration)?;
    let network = state.process_metrics.network();
    let socket = DatagramSocket::bind(&bind_addr)
        .await
        .map_err(|err| format!("quic bind error: {}", err))?;
    let local_addr = socket.local_addr();

    tracing::info!("QUIC listening on {}", local_addr);

    let mut connections: HashMap<Vec<u8>, ClientConn> = HashMap::new();
    let mut quality_history = quality_history::QualityHistory::default();
    let mut conn_id_map: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut recv_buf = vec![0u8; socket.receive_capacity(MAX_QUIC_DATAGRAM)];
    let mut send_buf = vec![0u8; MAX_QUIC_DATAGRAM];
    let mut socket_blocked = false;

    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let send_deadline = connections
            .values()
            .filter_map(|client| client.pending_datagram.as_ref().map(|packet| packet.info.at))
            .min();
        match next_transport_event(
            state.shutdown.cancelled(),
            tick.tick(),
            datagram_ready(socket_blocked, send_deadline, async {
                let _ = socket.writable().await;
            }),
            socket.recv(&mut recv_buf),
        )
        .await
        {
            TransportEvent::Shutdown => break,
            TransportEvent::SendReady => {
                socket_blocked = false;
                for client in connections.values_mut() {
                    let blocked = flush_conn(&mut client.conn, &socket, &mut send_buf, &mut client.pending_datagram, &network);
                    client.timeout_at = client.conn.timeout().map(|t| Instant::now() + t);

                    if blocked {
                        socket_blocked = true;
                        break;
                    }
                }
            }
            TransportEvent::Incoming(result) => {
                let (len, from, received_to) = match result {
                    Ok(value) => value,
                    Err(err) => {
                        if err.kind() == std::io::ErrorKind::ConnectionReset || err.raw_os_error() == Some(10054) {
                            tracing::debug!("quic recv reset by peer: {}", err);
                        } else {
                            tracing::error!("quic recv error: {}", err);
                        }

                        continue;
                    }
                };
                network.record_received(len);
                let packet = &mut recv_buf[..len];
                let hdr = match quiche::Header::from_slice(packet, SERVER_CONN_ID_LEN) {
                    Ok(hdr) => hdr,
                    Err(err) => {
                        tracing::debug!("quic header parse failed: {:?}", err);
                        continue;
                    }
                };
                let conn_id = hdr.dcid.to_vec();
                let mut lookup_id = conn_id_map.get(&conn_id).cloned().unwrap_or_else(|| conn_id.clone());
                if !connections.contains_key(&lookup_id) {
                    // Unknown/retired short-header IDs must not create a new
                    // application session or trigger version negotiation.
                    if hdr.ty != quiche::Type::Initial {
                        continue;
                    }

                    if !quiche::version_is_supported(hdr.version) {
                        match quiche::negotiate_version(&hdr.scid, &hdr.dcid, &mut send_buf) {
                            Ok(len) => {
                                if let Ok(sent) = socket.try_send(&send_buf[..len], received_to, from) {
                                    network.record_sent(sent);
                                }
                            }
                            Err(err) => {
                                tracing::debug!("quic version negotiation failed: {:?}", err);
                            }
                        }

                        continue;
                    }

                    let scid = unused_cid(&conn_id_map);
                    let scid_conn_id = quiche::ConnectionId::from_ref(&scid);
                    let conn = quiche::accept(&scid_conn_id, Some(&hdr.dcid), received_to, from, &mut quic_config)
                        .map_err(|err| format!("quic accept error: {:?}", err))?;
                    let timeout_at = conn.timeout().map(|t| Instant::now() + t);
                    let primary_id = scid.to_vec();
                    connections.insert(
                        primary_id.clone(),
                        ClientConn {
                            conn,
                            session: SessionState::new(),
                            timeout_at,
                            pending_datagram: None,
                        },
                    );
                    conn_id_map.insert(primary_id.clone(), primary_id.clone());
                    conn_id_map.insert(conn_id.clone(), primary_id.clone());
                    lookup_id = primary_id;
                }

                let client = match connections.get_mut(&lookup_id) {
                    Some(client) => client,
                    None => continue,
                };

                let recv_info = quiche::RecvInfo { from, to: received_to };
                if let Err(err) = client.conn.recv(packet, recv_info) {
                    if err != quiche::Error::Done {
                        tracing::debug!("quic recv failed: {:?}", err);
                    }

                    continue;
                }

                if retire_peer_closed_session(&mut client.session, &client.conn, &mut client.pending_datagram) {
                    continue;
                }

                refresh_conn_ids(&mut conn_id_map, &mut client.conn, &lookup_id, config.quic_allow_client_migration);
                handle_readable(&state, client, &mut quality_history);
                flush_source_requests(&state, client);
                flush_control(&mut client.session, &mut client.conn);
                flush_streams(&mut client.session, &mut client.conn);

                if !socket_blocked {
                    socket_blocked = flush_conn(&mut client.conn, &socket, &mut send_buf, &mut client.pending_datagram, &network);
                }

                client.timeout_at = client.conn.timeout().map(|t| Instant::now() + t);
            }
            TransportEvent::Tick => {
                let now = Instant::now();
                let mut closed = Vec::new();
                for (id, client) in connections.iter_mut() {
                    retire_peer_closed_session(&mut client.session, &client.conn, &mut client.pending_datagram);
                    if client.session.authed && client.session.auth_checked.elapsed() >= Duration::from_secs(1) {
                        client.session.auth_checked = now;
                        let valid = client
                            .session
                            .auth_token
                            .as_ref()
                            .is_some_and(|token| state.auth.user_from_token(token).is_ok_and(|user| user.is_some()));
                        if !valid {
                            client.session.authed = false;
                            client.session.auth_token = None;
                            client.session.presence = None;
                            client.session.outgoing.clear();
                            client.session.source_pending = None;
                            client.session.source_ready = None;
                            client.pending_datagram = None;
                            let _ = client.conn.close(true, 401, b"session expired or revoked");
                        }
                    }

                    if let Some(deadline) = client.timeout_at {
                        if now >= deadline {
                            client.conn.on_timeout();
                        }
                    }

                    client.timeout_at = client.conn.timeout().map(|t| Instant::now() + t);

                    if client.conn.is_closed() {
                        if let Some(err) = client.conn.peer_error() {
                            tracing::warn!(
                                "QUIC closed by peer: code={} app={} reason={}",
                                err.error_code,
                                err.is_app,
                                String::from_utf8_lossy(&err.reason),
                            );
                        }

                        if let Some(err) = client.conn.local_error() {
                            tracing::warn!(
                                "QUIC closed locally: code={} app={} reason={}",
                                err.error_code,
                                err.is_app,
                                String::from_utf8_lossy(&err.reason),
                            );
                        }

                        if client.conn.is_timed_out() {
                            tracing::warn!("QUIC closed: idle timeout");
                        }

                        closed.push(id.clone());
                        continue;
                    }

                    if client.conn.is_draining() || client.conn.peer_error().is_some() {
                        continue;
                    }

                    refresh_conn_ids(&mut conn_id_map, &mut client.conn, id, config.quic_allow_client_migration);
                    handle_readable(&state, client, &mut quality_history);
                    flush_source_requests(&state, client);
                    flush_control(&mut client.session, &mut client.conn);
                    flush_streams(&mut client.session, &mut client.conn);
                    if !socket_blocked {
                        socket_blocked = flush_conn(&mut client.conn, &socket, &mut send_buf, &mut client.pending_datagram, &network);
                    }

                    client.timeout_at = client.conn.timeout().map(|t| Instant::now() + t);
                    maybe_log_streams(&mut client.session, &mut client.conn);
                }

                for id in closed {
                    // This also removes the original destination CID alias,
                    // which isn't one of the server's source IDs.
                    conn_id_map.retain(|_, owner| owner != &id);
                    connections.remove(&id);
                }
            }
        }
    }

    for client in connections.values_mut() {
        client.session.stop_streams();
        client.pending_datagram = None;
        let _ = client.conn.close(true, 0, b"server shutting down");
    }

    connections.clear();
    conn_id_map.clear();

    Ok(())
}

pub(super) fn refresh_conn_ids(
    conn_id_map: &mut HashMap<Vec<u8>, Vec<u8>>,
    conn: &mut quiche::Connection,
    primary_id: &Vec<u8>,
    allow_migration: bool,
) {
    for scid in conn.source_ids() {
        conn_id_map.entry(scid.as_ref().to_vec()).or_insert_with(|| primary_id.clone());
    }

    while let Some(retired) = conn.retired_scid_next() {
        conn_id_map.remove(retired.as_ref());
    }

    if allow_migration && conn.is_established() && !conn.is_draining() && !conn.is_closed() {
        // quiche queues NEW_CONNECTION_ID inside new_scid. Install dispatch
        // before the caller can drain conn.send and announce the new ID.
        for _ in 0..conn.scids_left() {
            let cid = unused_cid(conn_id_map);
            let mut reset_token = [0; 16];
            rand::rng().fill_bytes(&mut reset_token);
            match conn.new_scid(&quiche::ConnectionId::from_ref(&cid), u128::from_be_bytes(reset_token), false) {
                Ok(_) => {
                    conn_id_map.insert(cid, primary_id.clone());
                }
                Err(error) => {
                    tracing::debug!("QUIC spare connection ID unavailable: {:?}", error);
                    break;
                }
            }
        }
    }

    while let Some(event) = conn.path_event_next() {
        // quiche validates new peer paths. Observing a path never recreates
        // SessionState, authentication, source producers or stream owners.
        tracing::debug!("QUIC path event: {:?}", event);
    }
}

fn unused_cid(routes: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    loop {
        let cid = generate_cid();
        if !routes.contains_key(&cid) {
            return cid;
        }
    }
}

fn resolve_quic_bind_addr(config: &ServerConfig) -> Result<String, String> {
    Ok(bind_target(config.bind_addr.as_deref(), config.quic_port))
}

fn ensure_quic_certs(state: &AppState, config: &ServerConfig) -> Result<(PathBuf, PathBuf), String> {
    // HTTPS and QUIC must share the authenticated identity. Never create an
    // independent identity or replace a missing key after accounts are enrolled.
    crate::tls::identity(config, &state.config_path, true).map_err(|error| error.to_string())
}

pub(super) fn build_quic_config(cert_path: &PathBuf, key_path: &PathBuf, allow_migration: bool) -> Result<quiche::Config, String> {
    let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).map_err(|e| format!("{:?}", e))?;
    config.set_application_protos(ALPN_QUIC).map_err(|err| format!("alpn error: {:?}", err))?;
    config
        .load_cert_chain_from_pem_file(cert_path.to_str().ok_or_else(|| "invalid cert path".to_string())?)
        .map_err(|err| format!("cert load error: {:?}", err))?;
    config
        .load_priv_key_from_pem_file(key_path.to_str().ok_or_else(|| "invalid key path".to_string())?)
        .map_err(|err| format!("key load error: {:?}", err))?;
    config.verify_peer(false);
    config.set_max_idle_timeout(90_000);
    config.set_max_recv_udp_payload_size(MAX_QUIC_DATAGRAM);
    config.set_max_send_udp_payload_size(MAX_QUIC_DATAGRAM);
    config.set_initial_max_data(20_000_000);
    config.set_initial_max_stream_data_bidi_local(10_000_000);
    config.set_initial_max_stream_data_bidi_remote(10_000_000);
    config.set_initial_max_stream_data_uni(10_000_000);
    config.set_initial_max_streams_bidi(16);
    config.set_initial_max_streams_uni(32);
    config.set_disable_active_migration(!allow_migration);
    if allow_migration {
        config.set_active_connection_id_limit(MIGRATION_CONNECTION_ID_LIMIT);
    }

    Ok(config)
}

pub(super) fn generate_cid() -> Vec<u8> {
    let mut scid = [0u8; 16];
    rand::rng().fill_bytes(&mut scid);
    scid.to_vec()
}

fn flush_conn(
    conn: &mut quiche::Connection,
    socket: &DatagramSocket,
    out: &mut [u8],
    pending: &mut Option<PendingDatagram>,
    network: &crate::network_metrics::NetworkMetrics,
) -> bool {
    flush_conn_datagrams(conn, out, pending, Instant::now, |bytes, info| {
        let sent = socket.try_send(bytes, info.from, info.to)?;
        network.record_sent(sent);

        Ok(sent)
    })
}

// Returns true only when socket writable readiness must be awaited. Each peer
// owns at most one encoded datagram; its future pacing deadline cannot block
// another peer, and transport buffers retain all other unsent payload.
fn flush_conn_datagrams(
    conn: &mut quiche::Connection,
    out: &mut [u8],
    pending: &mut Option<PendingDatagram>,
    mut now: impl FnMut() -> Instant,
    mut send: impl FnMut(&[u8], quiche::SendInfo) -> std::io::Result<usize>,
) -> bool {
    if conn.is_draining() || conn.is_closed() || conn.peer_error().is_some() {
        *pending = None;
        return false;
    }

    let mut sent_packets = 0;
    loop {
        if pending.is_none() {
            match conn.send(out) {
                Ok((len, info)) => {
                    *pending = Some(PendingDatagram {
                        bytes: out[..len].to_vec(),
                        info,
                    });
                }
                Err(quiche::Error::Done) => return false,
                Err(err) => {
                    tracing::debug!("quic send error: {:?}", err);
                    return false;
                }
            }
        }

        let packet = pending.as_ref().unwrap();
        if packet.info.at > now() || sent_packets == MAX_DATAGRAMS_PER_FLUSH {
            // The due packet also schedules a new event when the burst budget
            // is reached, yielding to shutdown and transport ticks first.
            return false;
        }

        match send(&packet.bytes, packet.info) {
            Ok(_) => {
                *pending = None;
                sent_packets += 1;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return true,
            Err(err) => {
                *pending = None;
                tracing::debug!("quic send error: {:?}", err);
                return false;
            }
        }
    }
}

pub(super) fn is_bidi_stream(stream_id: u64) -> bool {
    stream_id % 4 == 0 || stream_id % 4 == 1
}

#[cfg(test)]
#[path = "streaming_tests.rs"]
mod streaming_tests;
