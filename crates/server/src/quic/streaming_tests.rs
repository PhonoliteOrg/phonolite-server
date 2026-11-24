use super::super::output::{create_server_uni_stream, peer_cancelled_stream};
use super::super::playback::{cancel_source_ranges, cancel_stream, clamp_position, flush_source_ready, range_bounds, seek_reset_frame};
use super::*;

struct TestIdentity {
    directory: PathBuf,
}

impl TestIdentity {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!("phonolite-quic-lifecycle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let pair = rcgen::generate_simple_self_signed(vec!["quic.tech".into()]).unwrap();
        std::fs::write(directory.join("cert.pem"), pair.cert.pem()).unwrap();
        std::fs::write(directory.join("key.pem"), pair.key_pair.serialize_pem()).unwrap();

        Self { directory }
    }

    fn pipe(&self, streams: u64) -> quiche::test_utils::Pipe {
        self.paced_pipe(streams, None)
    }

    fn paced_pipe(&self, streams: u64, max_pacing_rate: Option<u64>) -> quiche::test_utils::Pipe {
        self.configured_pipe(streams, max_pacing_rate, None)
    }

    fn configured_pipe(&self, streams: u64, max_pacing_rate: Option<u64>, initial_window_packets: Option<usize>) -> quiche::test_utils::Pipe {
        let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        config
            .load_cert_chain_from_pem_file(self.directory.join("cert.pem").to_str().unwrap())
            .unwrap();
        config
            .load_priv_key_from_pem_file(self.directory.join("key.pem").to_str().unwrap())
            .unwrap();
        config.set_application_protos(&[b"phonolite-quic"]).unwrap();
        config.set_initial_max_data(1024 * 1024);
        config.set_initial_max_stream_data_uni(64 * 1024);
        config.set_initial_max_streams_uni(streams);
        config.set_max_send_udp_payload_size(MAX_QUIC_DATAGRAM);
        if let Some(rate) = max_pacing_rate {
            config.set_max_pacing_rate(rate);
        }

        if let Some(packets) = initial_window_packets {
            config.set_initial_congestion_window_packets(packets);
            config.set_initial_max_stream_data_uni(512 * 1024);
            config.enable_pacing(false);
        }

        config.verify_peer(false);
        let mut pipe = quiche::test_utils::Pipe::with_config(&mut config).unwrap();
        pipe.handshake().unwrap();
        pipe
    }
}

#[tokio::test]
async fn paced_datagram_wake_waits_for_socket_readiness_after_would_block() {
    let due = Some(Instant::now() - Duration::from_secs(1));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), datagram_ready(true, due, std::future::pending()))
            .await
            .is_err()
    );
    datagram_ready(true, None, std::future::ready(())).await;
    datagram_ready(false, due, std::future::pending()).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(10), datagram_ready(false, None, std::future::ready(())))
            .await
            .is_err()
    );
}

#[test]
fn paced_datagram_retains_exact_packet_until_due_and_through_socket_backpressure() {
    let identity = TestIdentity::new();
    let mut pipe = identity.pipe(3);
    pipe.advance().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let info = quiche::SendInfo {
        from: "127.0.0.1:443".parse().unwrap(),
        to: "127.0.0.1:444".parse().unwrap(),
        at: deadline,
    };
    let bytes = vec![9; MAX_QUIC_DATAGRAM];
    let mut pending = Some(PendingDatagram { bytes: bytes.clone(), info });
    let mut output = [0; MAX_QUIC_DATAGRAM];
    for _ in 0..8 {
        assert!(!flush_conn_datagrams(
            &mut pipe.server,
            &mut output,
            &mut pending,
            || deadline - Duration::from_nanos(1),
            |_, _| panic!("packet sent before quiche's pacing deadline")
        ));
        assert_eq!(pending.as_ref().unwrap().bytes, bytes);
    }

    for _ in 0..8 {
        assert!(flush_conn_datagrams(
            &mut pipe.server,
            &mut output,
            &mut pending,
            || deadline,
            |packet, send_info| {
                assert_eq!(packet, bytes);
                assert_eq!(send_info, info);
                Err(std::io::ErrorKind::WouldBlock.into())
            }
        ));
        assert_eq!(pending.as_ref().unwrap().bytes.len(), MAX_QUIC_DATAGRAM);
    }

    let mut sent = Vec::new();
    flush_conn_datagrams(
        &mut pipe.server,
        &mut output,
        &mut pending,
        || deadline,
        |packet, send_info| {
            sent.push((packet.to_vec(), send_info));

            Ok(packet.len())
        },
    );
    assert_eq!(sent.first().unwrap(), &(bytes, info));
    assert!(pending.is_none());
}

#[test]
fn paced_peer_does_not_block_another_peer_and_draining_discards_queued_application_bytes() {
    let identity = TestIdentity::new();
    let mut delayed = identity.pipe(3);
    let mut ready = identity.pipe(3);
    delayed.advance().unwrap();
    ready.advance().unwrap();
    let now = Instant::now();
    let packet = |at, value| {
        Some(PendingDatagram {
            bytes: vec![value; MAX_QUIC_DATAGRAM],
            info: quiche::SendInfo {
                from: "127.0.0.1:443".parse().unwrap(),
                to: "127.0.0.1:444".parse().unwrap(),
                at,
            },
        })
    };
    let mut future = packet(now + Duration::from_secs(1), 1);
    let mut due = packet(now, 2);
    let mut output = [0; MAX_QUIC_DATAGRAM];
    assert!(!flush_conn_datagrams(
        &mut delayed.server,
        &mut output,
        &mut future,
        || now,
        |_, _| panic!("delayed peer sent early")
    ));
    let mut other_sent = false;
    flush_conn_datagrams(
        &mut ready.server,
        &mut output,
        &mut due,
        || now,
        |bytes, _| {
            other_sent = true;
            assert_eq!(bytes, vec![2; MAX_QUIC_DATAGRAM]);

            Ok(bytes.len())
        },
    );
    assert!(other_sent);
    assert!(due.is_none());
    assert!(future.is_some());
    delayed.client.close(true, 0, b"cancel source").unwrap();
    delayed.advance().unwrap();
    assert!(delayed.server.is_draining());
    assert!(!flush_conn_datagrams(
        &mut delayed.server,
        &mut output,
        &mut future,
        || now + Duration::from_secs(2),
        |_, _| panic!("retired peer sent queued bytes")
    ));
    assert!(future.is_none());
}

#[test]
fn datagram_burst_yields_with_one_pending_packet_and_preserves_stream_bytes_and_fin() {
    let identity = TestIdentity::new();
    let mut pipe = identity.configured_pipe(3, None, Some(256));
    pipe.advance().unwrap();
    let expected: Vec<_> = (0..256 * 1024).map(|index| (index % 251) as u8).collect();
    assert_eq!(pipe.server.stream_send(3, &expected, true), Ok(expected.len()));
    let mut pending = None;
    let mut output = [0; MAX_QUIC_DATAGRAM];
    let mut received = Vec::new();
    let mut finished = false;
    for iteration in 0..16 {
        let mut flight = Vec::new();
        assert!(!flush_conn_datagrams(
            &mut pipe.server,
            &mut output,
            &mut pending,
            Instant::now,
            |bytes, info| {
                flight.push((bytes.to_vec(), info));
                Ok(bytes.len())
            },
        ));
        assert!(flight.len() <= MAX_DATAGRAMS_PER_FLUSH);
        if iteration == 0 {
            assert_eq!(flight.len(), MAX_DATAGRAMS_PER_FLUSH);
            assert!(pending.as_ref().unwrap().bytes.len() <= MAX_QUIC_DATAGRAM);
        }

        quiche::test_utils::process_flight(&mut pipe.client, flight).unwrap();
        let mut bytes = [0; 64 * 1024];
        loop {
            match pipe.client.stream_recv(3, &mut bytes) {
                Ok((length, fin)) => {
                    received.extend_from_slice(&bytes[..length]);
                    finished |= fin;

                    if fin {
                        break;
                    }
                }
                Err(quiche::Error::Done) => break,
                Err(error) => panic!("{error:?}"),
            }
        }

        if finished {
            break;
        }

        let acknowledgements = quiche::test_utils::emit_flight(&mut pipe.client).unwrap();
        quiche::test_utils::process_flight(&mut pipe.server, acknowledgements).unwrap();
    }

    assert!(finished, "the paced sender must retain final stream FIN");
    assert_eq!(received, expected);
    assert!(pending.is_none());
}

#[test]
fn delayed_quiche_packets_retain_stream_audio_and_fin() {
    let identity = TestIdentity::new();
    let mut pipe = identity.pipe(3);
    pipe.advance().unwrap();
    let audio = b"audio retained until its release deadline";
    assert_eq!(pipe.server.stream_send(3, audio, true), Ok(audio.len()));
    let mut output = [0; MAX_QUIC_DATAGRAM];
    let (length, mut info) = pipe.server.send(&mut output).unwrap();
    // Supply a future release time independently of the congestion
    // controller. Preserve real QUIC bytes to verify audio and FIN too.
    let deadline = Instant::now() + Duration::from_secs(1);
    info.at = deadline;
    let bytes = output[..length].to_vec();
    let mut pending = Some(PendingDatagram { bytes: bytes.clone(), info });
    assert!(!flush_conn_datagrams(
        &mut pipe.server,
        &mut output,
        &mut pending,
        || deadline - Duration::from_nanos(1),
        |_, _| panic!("quiche packet was sent early")
    ));
    assert_eq!(pending.as_ref().unwrap().info.at, deadline);
    assert_eq!(pending.as_ref().unwrap().bytes, bytes);
    let mut flight = Vec::new();
    assert!(!flush_conn_datagrams(
        &mut pipe.server,
        &mut output,
        &mut pending,
        || deadline,
        |bytes, info| {
            flight.push((bytes.to_vec(), info));
            Ok(bytes.len())
        },
    ));
    assert_eq!(flight[0].0, bytes);
    quiche::test_utils::process_flight(&mut pipe.client, flight).unwrap();
    let mut received = [0; 64];
    assert_eq!(pipe.client.stream_recv(3, &mut received), Ok((audio.len(), true)));
    assert_eq!(&received[..audio.len()], audio);
}

impl Drop for TestIdentity {
    fn drop(&mut self) {
        for file in ["cert.pem", "key.pem", "source.flac"] {
            let _ = std::fs::remove_file(self.directory.join(file));
        }

        let _ = std::fs::remove_dir(&self.directory);
    }
}

#[tokio::test]
async fn transport_due_ticks_and_shutdown_are_serviced_before_ready_datagrams() {
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(matches!(
        next_transport_event(std::future::pending(), tick.tick(), std::future::ready(()), std::future::ready(())).await,
        TransportEvent::Tick
    ));
    assert!(matches!(
        next_transport_event(
            std::future::pending(),
            std::future::pending(),
            std::future::pending(),
            std::future::ready(())
        )
        .await,
        TransportEvent::Incoming(())
    ));
    assert!(matches!(
        next_transport_event(
            std::future::ready(()),
            std::future::ready(tokio::time::Instant::now()),
            std::future::ready(()),
            std::future::ready(())
        )
        .await,
        TransportEvent::Shutdown
    ));
    assert!(matches!(
        next_transport_event(
            std::future::pending(),
            std::future::pending(),
            std::future::ready(()),
            std::future::ready(())
        )
        .await,
        TransportEvent::SendReady
    ));
}

#[test]
fn source_announced_streams_return_credit_when_cancelled_before_the_first_byte() {
    let identity = TestIdentity::new();
    let mut pipe = identity.pipe(3);
    let mut session = SessionState::new();
    for _ in 0..64 {
        let stream_id = create_server_uni_stream(&mut session, &mut pipe.server).unwrap();
        assert_eq!(pipe.server.stream_shutdown(stream_id, quiche::Shutdown::Write, 0), Ok(()));
        pipe.advance().unwrap();
        let _ = pipe.client.stream_recv(stream_id, &mut [0; 1]);
        pipe.advance().unwrap();
    }

    assert_eq!(session.next_uni_stream_id, 3 + 64 * 4);
}

#[tokio::test]
async fn source_waiting_for_peer_stream_credit_retains_ownership_and_reuses_the_id() {
    let identity = TestIdentity::new();
    let path = identity.directory.join("source.flac");
    std::fs::write(&path, vec![7; 2 * 1024 * 1024]).unwrap();
    let mut pipe = identity.pipe(1);
    let mut session = SessionState::new();
    let occupied = create_server_uni_stream(&mut session, &mut pipe.server).unwrap();
    let shutdown = crate::shutdown::Shutdown::new();
    let network = crate::network_metrics::NetworkMetrics::default();
    let mut pending = source::prepare_open(&shutdown, "source".into(), path, 42, 0, None).unwrap();
    let transfer = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(result) = pending.take_ready() {
                break result.unwrap();
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(pending);
    session.source_ready = Some(ReadySource {
        request_id: 42,
        track_id: "source".into(),
        transfer,
    });
    flush_source_ready(&mut session, &mut pipe.server, &network);
    assert!(session.source_ready.is_some());
    assert_eq!(session.next_uni_stream_id, 7);
    assert!(session.outgoing.is_empty());
    assert!(session.control_outbox.pending.is_empty());
    pipe.server.stream_shutdown(occupied, quiche::Shutdown::Write, 0).unwrap();
    pipe.advance().unwrap();
    let _ = pipe.client.stream_recv(occupied, &mut [0; 1]);
    pipe.advance().unwrap();
    flush_source_ready(&mut session, &mut pipe.server, &network);
    assert!(session.source_ready.is_none());
    assert!(session.outgoing.contains_key(&7));
    assert!(pipe.server.stream_capacity(7).is_ok());
    assert_eq!(session.next_uni_stream_id, 11);
    let response: serde_json::Value = serde_json::from_slice(session.control_outbox.pending.front().unwrap()).unwrap();

    assert_eq!(response["request_id"], 42);
    assert_eq!(response["stream_id"], 7);
    cancel_source_ranges(&mut session, &mut pipe.server);
    assert!(shutdown.drain(Duration::from_secs(2)).await);
    assert!(shutdown.pending_jobs().is_empty());
    assert_eq!(network.active_streams(), 0);
}

#[tokio::test]
async fn source_peer_close_releases_pending_ready_and_outgoing_resources_before_draining_ends() {
    let identity = TestIdentity::new();
    let path = identity.directory.join("source.flac");
    std::fs::write(&path, vec![9; 2 * 1024 * 1024]).unwrap();
    for stage in ["pending", "ready", "outgoing"] {
        let mut pipe = identity.pipe(3);
        let mut session = SessionState::new();
        let shutdown = crate::shutdown::Shutdown::new();
        let network = crate::network_metrics::NetworkMetrics::default();
        session.authed = true;
        session.user_id = Some("listener".into());
        session.auth_token = Some(zeroize::Zeroizing::new("test token".into()));
        let mut pending = source::prepare_open(&shutdown, "source".into(), path.clone(), 42, 0, None).unwrap();
        if stage == "pending" {
            session.source_pending = Some(pending);
        } else {
            let transfer = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(result) = pending.take_ready() {
                        break result.unwrap();
                    }

                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            drop(pending);
            session.source_ready = Some(ReadySource {
                request_id: 42,
                track_id: "source".into(),
                transfer,
            });
            if stage == "outgoing" {
                flush_source_ready(&mut session, &mut pipe.server, &network);
                assert_eq!(network.active_streams(), 1);
            }
        }

        pipe.client.close(true, 0, b"source cancelled").unwrap();
        pipe.advance().unwrap();
        assert!(pipe.server.peer_error().is_some());
        assert!(pipe.server.is_draining());
        assert!(
            !pipe.server.is_closed(),
            "transport state must remain available through its draining deadline"
        );
        let mut pending_datagram = Some(PendingDatagram {
            bytes: b"retired encrypted application packet".to_vec(),
            info: quiche::SendInfo {
                from: "127.0.0.1:443".parse().unwrap(),
                to: "127.0.0.1:444".parse().unwrap(),
                at: Instant::now() + Duration::from_secs(1),
            },
        });
        assert!(retire_peer_closed_session(&mut session, &pipe.server, &mut pending_datagram));
        assert!(pending_datagram.is_none());
        assert!(session.source_pending.is_none());
        assert!(session.source_ready.is_none());
        assert!(session.outgoing.is_empty());
        assert!(!session.authed);
        assert!(session.auth_token.is_none());
        assert!(session.user_id.is_none());
        assert_eq!(network.active_streams(), 0);
        assert!(shutdown.drain(Duration::from_secs(2)).await);
        assert!(shutdown.pending_jobs().is_empty());
    }
}

#[test]
fn source_open_control_and_response_keep_continuous_lengths_above_u32() {
    let mut parser = ControlParser::new();
    let messages = parser.push(
        br#"{"type":"source_open","request_id":43,"track_id":"original","offset":4294967319,"source_version":"version"}
"#,
    );
    let [ControlMessage::SourceOpen {
        request_id,
        track_id,
        offset,
        source_version,
    }] = messages.as_slice()
    else {
        panic!("source_open control must be recognized");
    };

    assert_eq!(*request_id, 43);
    assert_eq!(track_id, "original");
    assert_eq!(*offset, 4_294_967_319);
    assert_eq!(source_version.as_deref(), Some("version"));
    let response = serde_json::to_value(ControlResponse::Source {
        request_id: 43,
        track_id: "original",
        stream_id: 7,
        offset: 0,
        length: 8_589_934_592,
        total_length: 8_589_934_592,
        source_version: "version",
    })
    .unwrap();
    assert_eq!(response["length"], 8_589_934_592u64);
}

#[test]
fn source_range_control_preserves_large_offsets_and_request_identity() {
    let mut parser = ControlParser::new();
    let messages = parser.push(
        concat!(
            r#"{"type":"source_range","request_id":42,"track_id":"original","#,
            r#""offset":4294967319,"length":262144,"source_version":"version"}"#,
            "\n"
        )
        .as_bytes(),
    );
    let [ControlMessage::SourceRange {
        request_id,
        track_id,
        offset,
        length,
        source_version,
    }] = messages.as_slice()
    else {
        panic!("source_range control must be recognized");
    };

    assert_eq!(*request_id, 42);
    assert_eq!(track_id, "original");
    assert_eq!(*offset, 4_294_967_319);
    assert_eq!(*length, source::MAX_SOURCE_RANGE_BYTES);
    assert_eq!(source_version.as_deref(), Some("version"));
}

#[test]
fn source_range_response_identifies_exact_unframed_payload() {
    let response = ControlResponse::Source {
        request_id: 42,
        track_id: "original",
        stream_id: 11,
        offset: 4_294_967_319,
        length: 262_144,
        total_length: 8_589_934_592,
        source_version: "version",
    };
    let json = serde_json::to_value(response).unwrap();

    assert_eq!(json["type"], "source");
    assert_eq!(json["request_id"], 42);
    assert_eq!(json["stream_id"], 11);
    assert_eq!(json["offset"], 4_294_967_319u64);
    assert_eq!(json["length"], 262_144);
    assert_eq!(json["total_length"], 8_589_934_592u64);
    assert_eq!(json["source_version"], "version");
    assert!(json.get("frame_ms").is_none());
}

#[test]
fn source_range_outgoing_keeps_byte_budget_and_never_adds_opus_framing() {
    let expected: Vec<u8> = (0..source::MAX_SOURCE_RANGE_BYTES).map(|index| (index * 37) as u8).collect();
    let network = crate::network_metrics::NetworkMetrics::default();
    let mut outgoing = OutgoingStream::new(
        3,
        0,
        "original".into(),
        StreamRole::Source,
        20,
        TranscodeMode::Fixed,
        TranscodeQuality::High,
        source::window_receiver(Bytes::copy_from_slice(&expected)),
        None,
        network.stream_started(),
    );
    let mut actual = Vec::new();
    while !outgoing.finished || !outgoing.pending.is_empty() {
        outgoing.drain_incoming();
        assert!(outgoing.buffered_bytes <= MAX_STREAM_BUFFER_BYTES);
        if let Some(bytes) = outgoing.pending.front() {
            // QUIC may accept only part of a source chunk. The next drain
            // must not add another full chunk over the remaining byte cap.
            let end = bytes.len().min(outgoing.offset + 16 * 1024);
            actual.extend_from_slice(&bytes[outgoing.offset..end]);
            outgoing.buffered_bytes -= end - outgoing.offset;
            outgoing.offset = end;
            if outgoing.offset == bytes.len() {
                outgoing.pending.pop_front();
                outgoing.offset = 0;
            }
        }
    }

    assert_eq!(actual, expected);
    assert!(outgoing.producer_failure.is_none());
    assert_eq!(network.active_streams(), 1);
    drop(outgoing);
    assert_eq!(network.active_streams(), 0);
}

#[test]
fn auto_original_is_explicitly_negotiated_and_announces_a_pinned_file() {
    for enabled in [false, true] {
        let message = format!(
            "{{\"type\":\"open\",\"track_id\":\"track\",\"mode\":\"auto\",\
            \"adaptive_ranges\":true,\"adaptive_original\":{enabled}}}"
        );
        let ControlMessage::Open { adaptive_original, .. } = serde_json::from_str(&message).unwrap() else {
            panic!("open");
        };

        assert_eq!(adaptive_original, enabled);
    }

    let response = ControlResponse::Stream {
        request_id: Some(1),
        track_id: "track",
        stream_id: 3,
        role: "active",
        frame_ms: 20,
        seek_id: None,
        position_ms: 0,
        range_end_ms: 5000,
        end_of_track: false,
        source_version: "opus-presentation-version",
        adaptive_ranges: true,
        original: Some(source::OriginalDescriptor {
            source_version: "original-file-version".into(),
            total_length: 123456,
            duration_ms: 20000,
        }),
    };
    let json = serde_json::to_value(response).unwrap();

    assert_eq!(json["original"]["source_version"], "original-file-version");
    assert_eq!(json["original"]["total_length"], 123456);
    assert_eq!(json["source_version"], "opus-presentation-version");
}

#[test]
fn request_generation_and_seek_range_are_announced_out_of_band() {
    let response = ControlResponse::Stream {
        request_id: Some(42),
        track_id: "track",
        stream_id: 11,
        role: "active",
        frame_ms: 20,
        seek_id: Some(9),
        position_ms: 35005,
        range_end_ms: 60000,
        end_of_track: false,
        source_version: "version",
        adaptive_ranges: false,
        original: None,
    };
    let json = serde_json::to_value(response).unwrap();

    assert_eq!(json["request_id"], 42);
    assert_eq!(json["seek_id"], 9);
    assert_eq!(json["position_ms"], 35005);
    assert_eq!(json["range_end_ms"], 60000);
    assert_eq!(json["end_of_track"], false);
    assert_eq!(json["source_version"], "version");
    let error = serde_json::to_value(ControlResponse::Error {
        message: "failed",
        request_id: Some(42),
    })
    .unwrap();
    assert_eq!(error["request_id"], 42);
}

#[test]
fn buffer_telemetry_accepts_measured_delivery_and_legacy_reports() {
    for (extra, expected_metrics, expected_rate) in [
        ("", false, None),
        (",\"delivery_metrics\":true", true, None),
        (",\"delivery_metrics\":true,\"delivery_bps\":75000", true, Some(75_000)),
        (",\"delivery_metrics\":true,\"delivery_bps\":0", true, Some(0)),
    ] {
        let mut parser = ControlParser::new();
        let json = format!("{{\"type\":\"buffer\",\"request_id\":7,\"buffer_ms\":9000,\"target_ms\":12000{extra}}}\n");
        let messages = parser.push(json.as_bytes());
        let [ControlMessage::Buffer {
            request_id,
            delivery_metrics,
            delivery_bps,
            ..
        }] = messages.as_slice()
        else {
            panic!("buffer report must preserve connection measurements");
        };

        assert_eq!(*request_id, Some(7));
        assert_eq!(*delivery_metrics, expected_metrics);
        assert_eq!(*delivery_bps, expected_rate);
    }
}

#[test]
fn reconnect_open_target_and_seek_generation_are_parsed() {
    let open: ControlMessage = serde_json::from_str(r#"{"type":"open","request_id":7,"track_id":"track","start_ms":35005}"#).unwrap();
    assert!(matches!(
        open,
        ControlMessage::Open {
            request_id: Some(7),
            start_ms: Some(35005),
            ..
        }
    ));
    let seek: ControlMessage = serde_json::from_str(r#"{"type":"seek","request_id":8,"track_id":"track","position_ms":200,"seek_id":9}"#).unwrap();
    assert!(matches!(
        seek,
        ControlMessage::Seek {
            request_id: Some(8),
            seek_id: 9,
            ..
        }
    ));
    let legacy: ControlMessage = serde_json::from_str(r#"{"type":"seek","track_id":"track","position_ms":200}"#).unwrap();
    assert!(matches!(
        legacy,
        ControlMessage::Seek {
            request_id: None,
            seek_id: 0,
            ..
        }
    ));
}

#[test]
fn range_bounds_handle_boundaries_clamping_and_track_end() {
    assert_eq!(range_bounds(35005, 95000), (35000, 40000));
    assert_eq!(range_bounds(60000, 95000), (60000, 65000));
    assert_eq!(range_bounds(100000, 95000), (90000, 95000));
    assert_eq!(range_bounds(60000, 60000), (55000, 60000));
    assert_eq!(range_bounds(0, 0), (0, 0));
}

#[test]
fn exact_end_and_past_end_targets_clamp_to_a_playable_position() {
    assert_eq!(clamp_position(30000, 30000).unwrap(), 29999);
    assert_eq!(clamp_position(u32::MAX, 30000).unwrap(), 29999);
    assert_eq!(clamp_position(0, 1).unwrap(), 0);
    assert!(clamp_position(0, 0).is_err());
    assert_eq!(range_bounds(clamp_position(30000, 30000).unwrap(), 30000), (25000, 30000));
}

#[test]
fn outgoing_pcm_independent_staging_is_bounded_by_media_time() {
    let (tx, rx) = tokio::sync::mpsc::channel(40);
    for _ in 0..40 {
        tx.try_send(Ok(Bytes::from_static(&[1, 0, 2]))).unwrap();
    }

    let mut stream = OutgoingStream::new(
        3,
        1,
        "track".into(),
        StreamRole::Active,
        20,
        TranscodeMode::Fixed,
        TranscodeQuality::High,
        rx,
        None,
        crate::network_metrics::NetworkMetrics::default().stream_started(),
    );
    stream.drain_incoming();
    assert_eq!(stream.pending.len(), 20);
    assert_eq!(stream.rx.len(), 20);
    assert_eq!(stream.pending.len() as u32 * stream.frame_ms, STREAM_QUEUE_MS);
}

#[test]
fn consecutive_seeks_allocate_distinct_stream_ids_and_marker_is_prefix() {
    let mut session = SessionState::new();
    assert_eq!((session.next_server_uni_stream(), session.next_server_uni_stream()), (3, 7));
    assert_eq!(seek_reset_frame(9).as_ref(), &[255, 255, 9, 0, 0, 0]);
}

#[test]
fn cancelled_audio_returns_credit_even_after_the_producer_has_finished() {
    let identity = TestIdentity::new();
    let mut pipe = identity.pipe(3);
    let mut session = SessionState::new();
    let audio = [7; 8 * 1024];
    for _ in 0..64 {
        let stream_id = create_server_uni_stream(&mut session, &mut pipe.server).unwrap();
        assert_eq!(pipe.server.stream_send(stream_id, &audio, false), Ok(audio.len()));
        pipe.advance().unwrap();
        // The application can remove a finished producer before QUIC has
        // delivered its buffered bytes. Cancellation must still reset it.
        assert!(session.outgoing.is_empty());
        cancel_stream(&mut session, &mut pipe.server, stream_id);
        pipe.advance().unwrap();
        assert_eq!(pipe.client.stream_discard(stream_id, usize::MAX), Err(quiche::Error::StreamReset(0)));
        pipe.advance().unwrap();
    }
}

#[test]
fn cancelled_stream_releases_paused_reader_and_preserves_current_replacement() {
    let identity = TestIdentity::new();
    let mut pipe = identity.pipe(3);
    let network = crate::network_metrics::NetworkMetrics::default();
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let mut session = SessionState::new();
    session.next_uni_stream_id = 11;
    session.client_buffer_ms = 10000;
    session.track_streams.insert("track".into(), 7);
    session.outgoing.insert(
        3,
        OutgoingStream::new(
            3,
            1,
            "track".into(),
            StreamRole::Active,
            20,
            TranscodeMode::Fixed,
            TranscodeQuality::High,
            rx,
            None,
            network.stream_started(),
        ),
    );
    assert_eq!(network.active_streams(), 1);
    tx.try_send(Ok(Bytes::from_static(&[1, 0, 2]))).unwrap();
    assert!(peer_cancelled_stream(&quiche::Error::StreamStopped(0)));
    assert!(peer_cancelled_stream(&quiche::Error::StreamReset(0)));
    assert!(!peer_cancelled_stream(&quiche::Error::Done));
    cancel_stream(&mut session, &mut pipe.server, 3);
    assert!(tx.is_closed());
    assert!(session.outgoing.is_empty());
    assert_eq!(network.active_streams(), 0);
    assert_eq!(session.track_streams.get("track"), Some(&7));
    cancel_stream(&mut session, &mut pipe.server, 7);
    assert_eq!(session.track_streams.get("track"), Some(&7));
    cancel_stream(&mut session, &mut pipe.server, 0);
    cancel_stream(&mut session, &mut pipe.server, 11);
    assert_eq!(session.next_uni_stream_id, 11);
    let message: ControlMessage = serde_json::from_str(r#"{"type":"cancel","stream_id":3}"#).unwrap();
    assert!(matches!(message, ControlMessage::Cancel { stream_id: 3 }));
}

#[test]
fn stopping_a_session_closes_all_paused_output_channels_and_drops_buffers() {
    let network = crate::network_metrics::NetworkMetrics::default();
    let mut session = SessionState::new();
    let mut senders = Vec::new();
    for stream_id in [3, 7] {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(Ok(Bytes::from_static(&[1]))).unwrap();
        let track_id = format!("track-{stream_id}");
        session.track_streams.insert(track_id.clone(), stream_id);
        let mut outgoing = OutgoingStream::new(
            stream_id,
            1,
            track_id,
            StreamRole::Active,
            20,
            TranscodeMode::Fixed,
            TranscodeQuality::High,
            rx,
            None,
            network.stream_started(),
        );
        outgoing.pending.push_back(Bytes::from_static(&[2]));
        session.outgoing.insert(stream_id, outgoing);
        senders.push(tx);
    }

    session.queue.push_back("next".into());
    session.control_outbox.enqueue(Bytes::from_static(b"pending control"));
    session.control_parser.buffer.extend_from_slice(b"partial control");
    session.auth_token = Some(zeroize::Zeroizing::new("session-secret".into()));
    assert_eq!(network.active_streams(), 2);
    session.stop_streams();
    assert_eq!(network.active_streams(), 0);
    assert!(senders.iter().all(|tx| tx.is_closed()));
    assert!(session.outgoing.is_empty());
    assert!(session.track_streams.is_empty());
    assert!(session.queue.is_empty());
    assert!(session.control_outbox.pending.is_empty());
    assert!(session.control_parser.buffer.is_empty());
    assert!(session.auth_token.is_none());
}
