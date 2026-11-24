use std::path::PathBuf;

use bytes::Bytes;
use codecs_ffi::OpusDecoderWrapper;
use symphonia::core::audio::{AsAudioBufferRef, AudioBuffer, Channels, Signal, SignalSpec};

use super::*;
use crate::stream_cache::{CacheKey, StreamCache};

#[test]
fn independently_encoded_auto_renditions_preserve_exact_range_frames() {
    auto_range_fixture(false);
}

#[test]
fn auto_original_resampling_retains_the_shared_presentation_clock() {
    auto_range_fixture(true);
}

fn auto_range_fixture(original: bool) {
    let rate = if original { 44100u32 } else { 48000u32 };
    let duration_ms = if original { 20000u32 } else { 1200u32 };
    let frames = rate * duration_ms / 1000;
    let path = std::env::temp_dir().join(format!("phonolite-auto-{}.wav", uuid::Uuid::new_v4()));
    let mut wave = Vec::new();
    wave.extend_from_slice(b"RIFF");
    wave.extend_from_slice(&(36 + frames * 2).to_le_bytes());
    wave.extend_from_slice(b"WAVEfmt ");
    wave.extend_from_slice(&16u32.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&rate.to_le_bytes());
    wave.extend_from_slice(&(rate * 2).to_le_bytes());
    wave.extend_from_slice(&2u16.to_le_bytes());
    wave.extend_from_slice(&16u16.to_le_bytes());
    wave.extend_from_slice(b"data");
    wave.extend_from_slice(&(frames * 2).to_le_bytes());
    for frame in 0..frames {
        let sample = ((f64::from(frame) * 0.0576 * 48000.0 / f64::from(rate)).sin() * 10000.0) as i16;
        wave.extend_from_slice(&sample.to_le_bytes());
    }

    std::fs::write(&path, wave).unwrap();
    let cache = StreamCache::new(PathBuf::new(), true);
    let mut rendered = 0u64;
    let mut version = None;
    let mut fixture_ranges = Vec::new();
    let mut joined = Vec::new();
    let ranges = if original {
        vec![
            (0, 5000, TranscodeQuality::Medium),
            (5000, 10000, TranscodeQuality::High),
            (10000, 15000, TranscodeQuality::High),
            (15000, 20000, TranscodeQuality::High),
        ]
    } else {
        vec![
            (0, 240, TranscodeQuality::Medium),
            (240, 480, TranscodeQuality::Low),
            (480, 720, TranscodeQuality::Medium),
            (720, 960, TranscodeQuality::High),
            (960, 1200, TranscodeQuality::Low),
        ]
    };
    for (start, end, quality) in ranges {
        let key = CacheKey::new("auto", 20, TranscodeMode::Fixed, quality)
            .with_range(start)
            .with_source(&path)
            .unwrap();
        if let Some(previous) = &version {
            assert_eq!(&key.source_version(), previous);
        }

        version = Some(key.source_version());
        let mut writer = cache.writer(key.clone()).unwrap().unwrap();
        transcode_raw_opus_range_cache(
            &path,
            BitrateSelector {
                quality,
                fixed_bitrate_bps: None,
            },
            20,
            RawOpusMeta {
                track_id: "track".into(),
                title: "tone".into(),
                artist: String::new(),
                album: String::new(),
                duration_ms,
                codec: "pcm".into(),
                container: "wav".into(),
            },
            start,
            end,
            &mut writer,
        )
        .unwrap();
        writer.finalize().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
        cache.reader(&key).unwrap().unwrap().stream_to(start, &tx).unwrap();
        let header = rx.try_recv().unwrap().unwrap();
        assert_eq!(u32::from_le_bytes(header[18..22].try_into().unwrap()), quality_bitrate(quality));
        assert_eq!(header[9] & 1, 1);
        let audible = u64::from_le_bytes(header[header.len() - 8..].try_into().unwrap());
        let skip = u16::from_le_bytes(header[26..28].try_into().unwrap()) as usize;
        assert_eq!(audible, u64::from(end - start) * 48);
        let mut decoder = OpusDecoderWrapper::new(48000, 1).unwrap();
        let mut samples = Vec::new();
        let mut payload = header.to_vec();
        while let Ok(Ok(packet)) = rx.try_recv() {
            payload.extend_from_slice(&packet);
            if packet.as_ref() != [0, 0] {
                samples.extend(decoder.decode(&packet[2..]).unwrap());
            }
        }

        assert!(samples.len() >= skip + audible as usize);
        rendered += samples[skip..skip + audible as usize].len() as u64;
        joined.extend_from_slice(&samples[skip..skip + audible as usize]);
        let payload = if original {
            use base64::Engine as _;

            serde_json::json!(base64::engine::general_purpose::STANDARD.encode(payload))
        } else {
            serde_json::json!(payload)
        };
        fixture_ranges.push(serde_json::json!({
            "start_ms": start, "end_ms": end,
            "bitrate_bps": quality_bitrate(quality), "payload": payload,
        }));
    }

    std::fs::remove_file(path).unwrap();
    assert_eq!(rendered, u64::from(duration_ms) * 48);
    for boundary in if original {
        vec![5000usize, 10000, 15000]
    } else {
        vec![240usize, 480, 720, 960]
    } {
        let center = boundary * 48;
        let mut error = 0.0;
        let mut energy = 0.0;
        for index in center - 240..center + 240 {
            let expected = (index as f64 * 0.0576).sin() * 10000.0;
            error += (f64::from(joined[index]) - expected).powi(2);
            energy += expected.powi(2);
        }

        assert!(error / energy < 0.05, "boundary {boundary}ms: {}", error / energy);
    }

    // Optional deterministic export is shared with the app's real-decoder
    // continuity test; ordinary server checks only use temporary source data.
    if let Ok(path) = std::env::var(if original {
        "PHONOLITE_AUTO_ORIGINAL_FIXTURE"
    } else {
        "PHONOLITE_AUTO_QUALITY_FIXTURE"
    }) {
        let fixture = serde_json::json!({
            "sample_rate": 48000, "channels": 1, "duration_ms": duration_ms, "original_sample_rate": rate,
            "amplitude": 10000, "angular_frequency": 0.0576,
            "ranges": fixture_ranges,
        });
        std::fs::write(path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    }
}

#[test]
fn interleaved_conversion_reuses_capacity_and_keeps_only_current_packet_samples() {
    let mut reused = None;
    for (capacity, frames, channels, rate) in [
        (128, 100, 2, 48000),
        (64, 17, 2, 48000),
        (32, 20, 1, 44100),
        (256, 219, 2, 48000),
        (128, 0, 1, 48000),
        (256, 256, 2, 48000),
    ] {
        let layout = if channels == 1 {
            Channels::FRONT_LEFT
        } else {
            Channels::FRONT_LEFT | Channels::FRONT_RIGHT
        };
        let spec = SignalSpec::new(rate, layout);
        let mut decoded = AudioBuffer::<f32>::new(capacity, spec);
        decoded.render_reserved(Some(frames));
        for channel in 0..channels {
            for (index, sample) in decoded.chan_mut(channel).iter_mut().enumerate() {
                *sample = ((index * 7 + channel * 13) as f32 * 0.13).sin() * 0.8;
            }
        }

        let mut fresh = SampleBuffer::<i16>::new(capacity, spec);
        fresh.copy_interleaved_ref(decoded.as_audio_buffer_ref());
        let previous = reused
            .as_ref()
            .map(|buffer: &SampleBuffer<i16>| (buffer.capacity(), buffer.samples().as_ptr()));
        let actual = interleaved_samples(&mut reused, decoded.as_audio_buffer_ref());

        assert_eq!(actual, fresh.samples());
        assert_eq!(actual.len(), frames * channels);
        if let Some((previous_capacity, previous_address)) = previous {
            if capacity as usize * channels <= previous_capacity {
                assert_eq!(actual.as_ptr(), previous_address);
            }
        }
    }
}

#[derive(Default)]
struct PacketSink {
    header: Vec<u8>,
    frames: Vec<Vec<u8>>,
    header_error: Option<io::Error>,
}

impl TranscodeSink for PacketSink {
    fn check_cancelled(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn write_header(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(error) = self.header_error.take() {
            return Err(error);
        }

        self.header.extend_from_slice(bytes);

        Ok(())
    }

    fn write_frame(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.frames.push(bytes.to_vec());

        Ok(())
    }
}

#[test]
fn raw_stream_requires_an_accepted_header_and_frames_each_packet() {
    let mut sink = PacketSink {
        header_error: Some(io::ErrorKind::BrokenPipe.into()),
        ..PacketSink::default()
    };
    assert!(matches!(RawOpusStream::begin(&mut sink, b"header"), Err(e) if e.kind() == io::ErrorKind::BrokenPipe));
    assert!(sink.frames.is_empty());

    let mut stream = RawOpusStream::begin(&mut sink, b"header").unwrap();
    stream.write_packet(b"abc").unwrap();
    let oversized = vec![0; usize::from(u16::MAX) + 1];
    assert_eq!(stream.write_packet(&oversized).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    stream.write_packet(b"d").unwrap();

    assert_eq!(sink.header, b"header");
    assert_eq!(sink.frames, [b"\x03\x00abc".to_vec(), b"\x01\x00d".to_vec()]);
}

#[test]
fn batched_pcm_consumption_preserves_packets_and_partial_frames() {
    fn framed(packet: &[u8]) -> Vec<u8> {
        let length = u16::try_from(packet.len()).unwrap().to_le_bytes();
        [length.as_slice(), packet].concat()
    }

    let meta = RawOpusMeta {
        track_id: "test".into(),
        title: "tone".into(),
        artist: String::new(),
        album: String::new(),
        duration_ms: 0,
        codec: "opus".into(),
        container: "raw".into(),
    };
    for channels in [1, 2] {
        for frame_ms in [5, 10, 20, 40, 60] {
            let frame_size = 48 * frame_ms;
            let needed = frame_size * channels;
            let mut actual = PacketSink::default();
            let mut encoder = RangeEncoder::begin(&mut actual, &meta, channels, frame_ms as u32, 160000, 0, None).unwrap();
            let mut reference_encoder = OpusEncoderWrapper::new(48000, channels as u8, 160000).unwrap();
            let mut pcm = Vec::new();
            let mut reference_pcm = Vec::new();
            let mut expected = Vec::new();
            let mut position = 0usize;
            for chunk_frames in [1, 17, 2893, 127, 4320, 73, 6201] {
                let samples: Vec<i16> = (position..position + chunk_frames * channels)
                    .map(|index| ((index as f64 * 0.073).sin() * 20000.0) as i16)
                    .collect();
                position += samples.len();
                pcm.extend_from_slice(&samples);
                reference_pcm.extend_from_slice(&samples);
                while reference_pcm.len() >= needed {
                    let packet = reference_encoder.encode(&reference_pcm[..needed], frame_size).unwrap();
                    expected.push(framed(&packet));
                    reference_pcm.drain(..needed);
                }

                let allocation = pcm.as_ptr();
                let capacity = pcm.capacity();
                encoder.encode_ready(&mut pcm).unwrap();
                assert_eq!(pcm, reference_pcm);
                assert_eq!(encoder.stream.sink.frames, expected);
                assert_eq!(pcm.as_ptr(), allocation);
                assert_eq!(pcm.capacity(), capacity);
            }

            let lookahead = encoder.lookahead;
            pcm.resize(pcm.len() + lookahead * channels, 0);
            pcm.resize(pcm.len().div_ceil(needed) * needed, 0);
            encoder.encode_ready(&mut pcm).unwrap();
            reference_pcm.resize(reference_pcm.len() + lookahead * channels, 0);
            while !reference_pcm.is_empty() {
                if reference_pcm.len() < needed {
                    reference_pcm.resize(needed, 0);
                }

                let packet = reference_encoder.encode(&reference_pcm[..needed], frame_size).unwrap();
                expected.push(framed(&packet));
                reference_pcm.drain(..needed);
            }

            assert!(pcm.is_empty());
            assert_eq!(actual.frames, expected);
        }
    }
}

#[test]
fn exact_header_preserves_fractional_millisecond_tail_and_cached_seek_length() {
    let frames = 19_207u32;
    let path = std::env::temp_dir().join(format!("phonolite-gapless-{}.wav", uuid::Uuid::new_v4()));
    let mut wave = Vec::new();
    wave.extend_from_slice(b"RIFF");
    wave.extend_from_slice(&(36 + frames * 2).to_le_bytes());
    wave.extend_from_slice(b"WAVEfmt ");
    wave.extend_from_slice(&16u32.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&48000u32.to_le_bytes());
    wave.extend_from_slice(&96000u32.to_le_bytes());
    wave.extend_from_slice(&2u16.to_le_bytes());
    wave.extend_from_slice(&16u16.to_le_bytes());
    wave.extend_from_slice(b"data");
    wave.extend_from_slice(&(frames * 2).to_le_bytes());
    for frame in 0..frames {
        let sample = ((f64::from(frame) * 0.0576).sin() * 10000.0) as i16;
        wave.extend_from_slice(&sample.to_le_bytes());
    }

    std::fs::write(&path, wave).unwrap();
    let cache = StreamCache::new(PathBuf::new(), true);
    let key = CacheKey::new("exact-tail", 20, TranscodeMode::Fixed, TranscodeQuality::High);
    let mut writer = cache.writer(key.clone()).unwrap().unwrap();
    let result = transcode_raw_opus_range_cache(
        &path,
        BitrateSelector {
            quality: TranscodeQuality::High,
            fixed_bitrate_bps: None,
        },
        20,
        RawOpusMeta {
            track_id: "exact-tail".into(),
            title: "fractional".into(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 400,
            codec: "pcm".into(),
            container: "wav".into(),
        },
        0,
        400,
        &mut writer,
    );
    std::fs::remove_file(&path).unwrap();
    result.unwrap();
    writer.finalize().unwrap();
    for (position, expected) in [(0, u64::from(frames)), (105, u64::from(frames) - 5040)] {
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        cache.reader(&key).unwrap().unwrap().stream_to(position, &tx).unwrap();
        let header = rx.try_recv().unwrap().unwrap();
        assert_eq!(header[8], 1, "legacy R01 version is retained");
        assert_eq!(header[9] & 1, 1);
        assert_eq!(u16::from_le_bytes(header[10..12].try_into().unwrap()) as usize, header.len());
        let audible = u64::from_le_bytes(header[header.len() - 8..].try_into().unwrap());
        assert_eq!(audible, expected);
        let skip = u16::from_le_bytes(header[26..28].try_into().unwrap()) as usize;
        let mut decoder = OpusDecoderWrapper::new(48000, 1).unwrap();
        let mut decoded = Vec::new();
        let mut eos = 0;
        while let Ok(Ok(packet)) = rx.try_recv() {
            if packet.as_ref() == [0, 0] {
                eos += 1;
                continue;
            }

            decoded.extend(decoder.decode(&packet[2..]).unwrap());
        }

        assert_eq!(eos, 1);
        assert!(decoded.len() >= skip + audible as usize);
        assert!(decoded[skip..skip + audible as usize].iter().any(|n| n.abs() > 100));
    }
}

#[test]
fn source_frame_arithmetic_handles_long_streams_and_unknown_mp3_trimming() {
    assert_eq!(
        timestamp_frames(u64::from(192000u32) * 86400, Some(TimeBase::new(1, 192000)), 48000),
        Some(48000u64 * 86400)
    );
    let mut params = CodecParameters::new();
    params
        .for_codec(symphonia::core::codecs::CODEC_TYPE_MP3)
        .with_sample_rate(44100)
        .with_n_frames(17640)
        .with_time_base(TimeBase::new(1, 44100));
    assert_eq!(source_output_frames(&params), None);
    params.with_delay(576).with_padding(1000);
    assert_eq!(source_output_frames(&params), Some(19200));
}

#[test]
fn legacy_mp3_index_duration_removes_known_padding_and_tail_seeks_are_empty() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.mp3");
    let params = open_format(&path).unwrap().track_codec_params;
    let actual_frames = source_output_frames(&params).unwrap();
    let raw_frames = legacy_mp3_duration_frames(&params).unwrap();
    assert!(raw_frames > actual_frames + 48);
    let raw_duration_ms = (raw_frames * 1000 / 48000) as u32;
    let padding_seek_ms = (actual_frames * 1000 / 48000) as u32 + 1;
    let cache = StreamCache::new(PathBuf::new(), true);
    let key = CacheKey::new("legacy-mp3", 20, TranscodeMode::Fixed, TranscodeQuality::High);
    let mut writer = cache.writer(key.clone()).unwrap().unwrap();
    let meta = RawOpusMeta {
        track_id: "legacy-mp3".into(),
        title: "legacy".into(),
        artist: String::new(),
        album: String::new(),
        duration_ms: raw_duration_ms,
        codec: "mp3".into(),
        container: "mp3".into(),
    };
    transcode_raw_opus_range_cache(
        &path,
        BitrateSelector {
            quality: TranscodeQuality::High,
            fixed_bitrate_bps: None,
        },
        20,
        meta.clone(),
        0,
        raw_duration_ms,
        &mut writer,
    )
    .unwrap();
    writer.finalize().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    cache.reader(&key).unwrap().unwrap().stream_to(0, &tx).unwrap();
    let header = rx.try_recv().unwrap().unwrap();
    assert_eq!(header[9] & 1, 1);
    assert_eq!(u64::from_le_bytes(header[header.len() - 8..].try_into().unwrap()), actual_frames);
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    cache.reader(&key).unwrap().unwrap().stream_to(padding_seek_ms, &tx).unwrap();
    let header = rx.try_recv().unwrap().unwrap();
    assert_eq!(u64::from_le_bytes(header[header.len() - 8..].try_into().unwrap()), 0);
    assert_eq!(u16::from_le_bytes(header[26..28].try_into().unwrap()), 0);
    assert_eq!(rx.try_recv().unwrap().unwrap().as_ref(), [0, 0]);
    assert!(rx.try_recv().is_err());
    let tail_key = key.with_range(padding_seek_ms);
    let mut writer = cache.writer(tail_key.clone()).unwrap().unwrap();
    transcode_raw_opus_range_cache(
        &path,
        BitrateSelector {
            quality: TranscodeQuality::High,
            fixed_bitrate_bps: None,
        },
        20,
        meta,
        padding_seek_ms,
        raw_duration_ms,
        &mut writer,
    )
    .unwrap();
    writer.finalize().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    cache.reader(&tail_key).unwrap().unwrap().stream_to(padding_seek_ms, &tx).unwrap();
    let header = rx.try_recv().unwrap().unwrap();
    assert_eq!(u64::from_le_bytes(header[header.len() - 8..].try_into().unwrap()), 0);
    assert_eq!(rx.try_recv().unwrap().unwrap().as_ref(), [0, 0]);
}

#[test]
fn shutdown_stops_transcoding_before_opening_the_source() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let shutdown = Arc::new(AtomicBool::new(false));
    let cache = StreamCache::new(PathBuf::new(), true).with_shutdown_flag(Arc::clone(&shutdown));
    let mut writer = cache
        .writer(CacheKey::new("cancelled", 20, TranscodeMode::Fixed, TranscodeQuality::High))
        .unwrap()
        .unwrap();
    shutdown.store(true, Ordering::Release);
    let error = transcode_raw_opus_range_cache(
        Path::new("missing-cancelled-source.flac"),
        BitrateSelector {
            quality: TranscodeQuality::High,
            fixed_bitrate_bps: None,
        },
        20,
        RawOpusMeta {
            track_id: "cancelled".into(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 5000,
            codec: "flac".into(),
            container: "flac".into(),
        },
        0,
        5000,
        &mut writer,
    )
    .unwrap_err();
    assert_eq!(error, "server shutting down");
}

fn decode_cached(reader: crate::stream_cache::CacheReader, position_ms: u32) -> (usize, usize) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    reader.stream_to(position_ms, &tx).unwrap();
    let header = rx.try_recv().unwrap().unwrap();
    let channels = header[16] as usize;
    let skip = u16::from_le_bytes(header[26..28].try_into().unwrap()) as usize;
    let mut decoder = OpusDecoderWrapper::new(48000, channels as u8).unwrap();
    let mut samples = Vec::new();
    let mut eos = 0;
    while let Ok(Ok(packet)) = rx.try_recv() {
        if packet == Bytes::from_static(&[0, 0]) {
            eos += 1;
            continue;
        }

        let length = u16::from_le_bytes(packet[..2].try_into().unwrap()) as usize;
        assert_eq!(length, packet.len() - 2);
        samples.extend(decoder.decode(&packet[2..]).unwrap());
    }

    assert_eq!(eos, 1);
    assert!(samples.iter().any(|sample| sample.abs() > 100));
    (samples.len() / channels - skip, channels)
}

#[test]
fn real_flac_and_mp3_ranges_flush_delay_and_support_cached_sample_exact_seek() {
    for extension in ["flac", "mp3"] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/tone.{extension}"));
        let cache = StreamCache::new(PathBuf::new(), true);
        let key = CacheKey::new(extension, 20, TranscodeMode::Fixed, TranscodeQuality::High)
            .with_source(&path)
            .unwrap();
        let mut writer = cache.writer(key.clone()).unwrap().unwrap();
        let meta = RawOpusMeta {
            track_id: extension.into(),
            title: "tone".into(),
            artist: "fixture".into(),
            album: "tests".into(),
            duration_ms: 400,
            codec: "opus".into(),
            container: "raw".into(),
        };
        transcode_raw_opus_range_cache(
            &path,
            BitrateSelector {
                quality: TranscodeQuality::High,
                fixed_bitrate_bps: None,
            },
            20,
            meta,
            0,
            200,
            &mut writer,
        )
        .unwrap();
        writer.finalize().unwrap();
        let (samples, _) = decode_cached(cache.reader(&key).unwrap().unwrap(), 0);
        assert!((9600..10560).contains(&samples), "{extension}: {samples}");
        let (samples, _) = decode_cached(cache.reader(&key).unwrap().unwrap(), 105);
        assert!((4560..5520).contains(&samples), "{extension} cached seek: {samples}");
        let key = key.with_range(300);
        let mut writer = cache.writer(key.clone()).unwrap().unwrap();
        transcode_raw_opus_range_cache(
            &path,
            BitrateSelector {
                quality: TranscodeQuality::High,
                fixed_bitrate_bps: None,
            },
            20,
            RawOpusMeta {
                track_id: extension.into(),
                title: "late".into(),
                artist: String::new(),
                album: String::new(),
                duration_ms: 400,
                codec: "opus".into(),
                container: "raw".into(),
            },
            300,
            400,
            &mut writer,
        )
        .unwrap();
        writer.finalize().unwrap();
        let (samples, _) = decode_cached(cache.reader(&key).unwrap().unwrap(), 300);
        assert!((4800..5760).contains(&samples), "{extension} late range: {samples}");
    }
}

#[test]
fn requested_audio_formats_decode_complete_tracks_and_seek_ranges() {
    for fixture in [
        "aac.m4a",
        "aac.mp4",
        "tone.aac",
        "alac.m4a",
        "alac.mp4",
        "opus.opus",
        "opus.ogg",
        "opus.oga",
        "vorbis.ogg",
        "vorbis.oga",
        "tone.wav",
        "tone.aif",
        "tone.aiff",
        "long-opus.oga",
        "long-vorbis.ogg",
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/formats").join(fixture);
        let duration_ms = if fixture.starts_with("long-") { 1400 } else { 400 };
        for start_ms in [0, duration_ms - 100] {
            let cache = StreamCache::new(PathBuf::new(), true);
            let key = CacheKey::new(fixture, 20, TranscodeMode::Fixed, TranscodeQuality::High)
                .with_source(&path)
                .unwrap()
                .with_range(start_ms);
            let mut writer = cache.writer(key.clone()).unwrap().unwrap();
            let meta = RawOpusMeta {
                track_id: fixture.into(),
                title: "tone".into(),
                artist: "fixture".into(),
                album: "tests".into(),
                duration_ms,
                codec: "opus".into(),
                container: "raw".into(),
            };
            transcode_raw_opus_range_cache(
                &path,
                BitrateSelector {
                    quality: TranscodeQuality::High,
                    fixed_bitrate_bps: None,
                },
                20,
                meta,
                start_ms,
                duration_ms,
                &mut writer,
            )
            .unwrap_or_else(|error| panic!("{fixture} at {start_ms}ms: {error}"));
            writer.finalize().unwrap();
            let (samples, _) = decode_cached(cache.reader(&key).unwrap().unwrap(), start_ms);
            let expected = ((duration_ms - start_ms) * 48) as usize;
            assert!(
                (expected..expected + 960).contains(&samples),
                "{fixture} at {start_ms}ms: {samples} samples, expected {expected}"
            );
        }
    }
}

#[test]
fn late_source_seek_compensates_a_source_point_more_than_250ms_early() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.flac");
    let cache = StreamCache::new(PathBuf::new(), true);
    let key = CacheKey::new("late", 20, TranscodeMode::Fixed, TranscodeQuality::High).with_range(300);
    let mut writer = cache.writer(key.clone()).unwrap().unwrap();
    let meta = RawOpusMeta {
        track_id: "late".into(),
        title: "tone".into(),
        artist: "fixture".into(),
        album: "tests".into(),
        duration_ms: 400,
        codec: "opus".into(),
        container: "raw".into(),
    };
    transcode_raw_opus_range_cache(
        &path,
        BitrateSelector {
            quality: TranscodeQuality::High,
            fixed_bitrate_bps: None,
        },
        20,
        meta,
        300,
        400,
        &mut writer,
    )
    .unwrap();
    writer.finalize().unwrap();
    let (samples, _) = decode_cached(cache.reader(&key).unwrap().unwrap(), 300);
    assert!((4800..5760).contains(&samples));
}

#[test]
fn source_failure_preserves_an_error_instead_of_emitting_successful_eos() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.flac");
    let cache = StreamCache::new(PathBuf::new(), true);
    let key = CacheKey::new("short", 20, TranscodeMode::Fixed, TranscodeQuality::High);
    let mut writer = cache.writer(key.clone()).unwrap().unwrap();
    let meta = RawOpusMeta {
        track_id: "short".into(),
        title: "tone".into(),
        artist: "fixture".into(),
        album: "tests".into(),
        duration_ms: 5000,
        codec: "opus".into(),
        container: "raw".into(),
    };
    let error = transcode_raw_opus_range_cache(
        &path,
        BitrateSelector {
            quality: TranscodeQuality::High,
            fixed_bitrate_bps: None,
        },
        20,
        meta,
        0,
        1000,
        &mut writer,
    )
    .unwrap_err();
    assert!(error.contains("source ended"));
    writer.fail(error);
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    assert!(cache.reader(&key).unwrap().unwrap().stream_to(0, &tx).is_err());
    while let Ok(Ok(packet)) = rx.try_recv() {
        assert_ne!(packet, Bytes::from_static(&[0, 0]));
    }
}

#[test]
fn ten_milliseconds_missing_at_source_end_is_an_error() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.flac");
    let cache = StreamCache::new(PathBuf::new(), true);
    let mut writer = cache
        .writer(CacheKey::new("missing-tail", 20, TranscodeMode::Fixed, TranscodeQuality::High))
        .unwrap()
        .unwrap();
    let meta = RawOpusMeta {
        track_id: "missing-tail".into(),
        title: "tone".into(),
        artist: "fixture".into(),
        album: "tests".into(),
        duration_ms: 410,
        codec: "opus".into(),
        container: "raw".into(),
    };
    let result = transcode_raw_opus_range_cache(
        &path,
        BitrateSelector {
            quality: TranscodeQuality::High,
            fixed_bitrate_bps: None,
        },
        20,
        meta,
        0,
        410,
        &mut writer,
    );
    assert!(result.unwrap_err().contains("source ended"));
}

#[test]
fn source_seek_rejects_late_unknown_and_unbounded_positions() {
    let time_base = Some(TimeBase::new(1, TARGET_SAMPLE_RATE));
    assert_eq!(source_seek_skip(time_base, 14400, 0).unwrap(), 14400);
    assert!(source_seek_skip(time_base, 14400, 14401).is_err());
    assert!(source_seek_skip(None, 14400, 0).is_err());
    assert_eq!(bounded_source_skip(30 * 48000).unwrap(), 30 * 48000);
    assert!(bounded_source_skip(30 * 48000 + 1).is_err());
}
