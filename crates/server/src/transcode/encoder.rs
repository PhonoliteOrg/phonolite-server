use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use codecs_ffi::OpusEncoderWrapper;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{CodecParameters, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_OPUS, CODEC_TYPE_VORBIS};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use super::*;
use crate::stream_cache::CacheWriter;

pub(super) const TARGET_SAMPLE_RATE: u32 = 48_000;
const MAX_SOURCE_PREROLL_MS: u32 = 30_000;
const ENCODER_PREROLL_MS: u32 = 80;

pub struct BitrateSelector {
    pub quality: TranscodeQuality,
    pub fixed_bitrate_bps: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TranscodeMode {
    Auto,
    Fixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TranscodeQuality {
    High,
    Medium,
    Low,
}

/// A range has its own encoder epoch and explicit delay. Production fills only
/// this bounded range; it never waits for a playback/PCM consumer.
pub fn transcode_raw_opus_range_cache(
    path: &Path,
    selector: BitrateSelector,
    frame_ms: u32,
    meta: RawOpusMeta,
    start_ms: u32,
    end_ms: u32,
    sink: &mut impl TranscodeSink,
) -> Result<(), String> {
    check_cancelled(sink)?;
    let frame_ms = validate_frame_ms(frame_ms)?;

    if end_ms < start_ms {
        return Err("invalid transcode range".into());
    }

    let bundle = open_format(path)?;
    check_cancelled(sink)?;
    let mut format = bundle.format;
    let mut track_id = bundle.track_id;
    let mut codec_params = bundle.track_codec_params;
    let mut time_base = bundle.track_time_base;
    let start_frame = u64::from(start_ms) * 48;
    let nominal_end = u64::from(end_ms) * 48;
    let source_frames = source_output_frames(&codec_params);
    let final_range = end_ms == meta.duration_ms;
    let legacy_mp3_duration = legacy_mp3_duration_frames(&codec_params).is_some_and(|frames| frames.abs_diff(nominal_end) <= 48);
    let edited_mp4 = matches!(codec_params.codec, CODEC_TYPE_AAC | CODEC_TYPE_ALAC) && codec_params.delay.is_some() && codec_params.padding.is_some();
    // Correct fractional-ms indexing and legacy MP3 durations that explicitly
    // included trusted codec delay/padding. Other truncation remains an error.
    let exact_end = if edited_mp4 {
        let frames = source_frames.ok_or("MP4 presentation frame count is not representable")?;
        if final_range && frames.abs_diff(nominal_end) <= 48 {
            frames
        } else {
            nominal_end.min(frames)
        }
    } else {
        source_frames
            .filter(|&frames| final_range && (frames.abs_diff(nominal_end) <= 48 || legacy_mp3_duration))
            .unwrap_or(nominal_end)
    };
    let playable_frames = if edited_mp4 || !final_range || source_frames.is_some_and(|n| n.abs_diff(nominal_end) <= 48 || legacy_mp3_duration) {
        Some(exact_end.saturating_sub(start_frame))
    } else {
        None
    };
    let encode_start_ms = start_ms.saturating_sub(ENCODER_PREROLL_MS);
    let encode_start_frame = u64::from(encode_start_ms) * 48;
    let encoder_preroll = start_frame - encode_start_frame;
    let bitrate = selector.fixed_bitrate_bps.unwrap_or_else(|| quality_bitrate(selector.quality));

    if playable_frames == Some(0) {
        // A legacy index may include known MP3 padding. Seeking inside that
        // discarded tail is a valid empty final range, not missing source data.
        let channels = if let Some(channels) = codec_params.channels {
            channels.count()
        } else {
            // MP4 AAC may carry its layout only in AudioSpecificConfig.
            let decoder = opus::make_decoder(&codec_params, &DecoderOptions::default()).map_err(|error| error.to_string())?;
            decoder.last_decoded().spec().channels.count()
        };
        if !matches!(channels, 1 | 2) {
            return Err("unsupported channel count".into());
        }

        let mut encoder = RangeEncoder::begin(sink, &meta, channels, frame_ms, bitrate, 0, Some(0))?;
        let silence = vec![0; encoder.frame_size * channels];
        for _ in 0..encoder.lookahead.div_ceil(encoder.frame_size).max(1) {
            encoder.encode_packet(&silence)?;
        }

        return Ok(());
    }

    let (seek_used, seek_skip) = apply_seek(
        path,
        &mut format,
        &mut track_id,
        &mut codec_params,
        &mut time_base,
        encode_start_ms,
        encode_start_ms > 0,
    )?;
    check_cancelled(sink)?;
    let mut decoder = opus::make_decoder(&codec_params, &DecoderOptions::default()).map_err(|error| error.to_string())?;
    let mut output = RangeOutput::AwaitingFormat(sink);
    let mut resampler: Option<SincResampler> = None;
    let mut source_rate = None;
    let mut skip = if seek_used { seek_skip.unwrap_or(0) } else { encode_start_frame };
    let mut input_remaining = exact_end.saturating_sub(encode_start_frame);
    let mut samples = None;
    let mut pcm = Vec::new();
    let mut input_done = input_remaining == 0;
    while !input_done {
        // Filesystem reads can be synchronous, so stop at each read/decode/
        // encode boundary rather than waiting for the whole range to finish.
        output.check_cancelled()?;
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                if let (Some(resampler), RangeOutput::Encoding(encoder)) = (&mut resampler, &mut output) {
                    let tail = resampler.finish();
                    append_range_pcm(&tail, encoder.channels, &mut skip, &mut input_remaining, &mut pcm);
                    encoder.encode_ready(&mut pcm)?;
                }

                // Known exact lengths must be fulfilled completely. A format
                // without a reliable length keeps the legacy sub-ms tolerance.
                if input_remaining > if playable_frames.is_some() { 0 } else { 48 } {
                    return Err(format!(
                        "source ended before requested range was complete (missing {input_remaining} frames)"
                    ));
                }

                break;
            }
            Err(error) => return Err(error.to_string()),
        };

        output.check_cancelled()?;

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(error)) => {
                let packet_end = timestamp_frames(packet.ts().saturating_add(packet.dur()), time_base, TARGET_SAMPLE_RATE);
                if source_rate.is_none() && packet_end.is_some_and(|end| end <= encode_start_frame) {
                    // A seek may start before the compressed decoder has enough
                    // history. Only discard errors wholly before wanted input.
                    continue;
                }

                return Err(format!("source audio decode failed: {error}"));
            }
            Err(error) => return Err(error.to_string()),
        };

        // Symphonia 0.5's AAC/ALAC decoders leave MP4 edit-list trim to
        // their caller. Other supported decoders already trim internally.
        let (trim_start, trim_end) = packet_trim(codec_params.codec, &packet, decoded.frames())?;
        if decoded.frames() == trim_start + trim_end && (trim_start > 0 || trim_end > 0) {
            continue;
        }

        if decoded.frames() == 0 && codec_params.codec == CODEC_TYPE_VORBIS {
            // After a seek, Vorbis consumes one packet to prime its overlap
            // window. Its duration has elapsed even though it emits no PCM.
            if let Some(time_base) = time_base {
                let elapsed = time_base.calc_time(packet.dur());
                let frames = elapsed.seconds * TARGET_SAMPLE_RATE as u64 + (elapsed.frac * TARGET_SAMPLE_RATE as f64).round() as u64;
                skip = skip.saturating_sub(frames);
            }

            continue;
        }

        let spec = *decoded.spec();
        let decoded_channels = spec.channels.count();
        if decoded_channels == 0 || decoded_channels > 2 {
            return Err("unsupported channel count".into());
        }

        if let Some(rate) = source_rate {
            if rate != spec.rate {
                return Err("sample rate changed within range".into());
            }
        } else {
            source_rate = Some(spec.rate);
            let origin = timestamp_frames(packet.ts().saturating_sub(codec_params.start_ts), time_base, spec.rate).unwrap_or(0);
            let output_origin = if spec.rate == TARGET_SAMPLE_RATE {
                origin
            } else {
                let sampler = SincResampler::new(spec.rate, TARGET_SAMPLE_RATE, decoded_channels as u8, origin);
                let first = sampler.first_output_frame();
                resampler = Some(sampler);
                first
            };
            if output_origin > encode_start_frame {
                return Err("source seek landed after requested audio".into());
            }

            skip = encode_start_frame - output_origin;
        }

        let mut encoder = match output {
            RangeOutput::AwaitingFormat(sink) => {
                RangeEncoder::begin(sink, &meta, decoded_channels, frame_ms, bitrate, encoder_preroll, playable_frames)?
            }
            RangeOutput::Encoding(encoder) => encoder,
        };
        let channels = encoder.channels;
        if decoded_channels != channels {
            return Err("channel count changed within range".into());
        }

        let samples = interleaved_samples(&mut samples, decoded);
        let samples = &samples[trim_start * channels..samples.len() - trim_end * channels];
        if spec.rate == TARGET_SAMPLE_RATE {
            append_range_pcm(samples, channels, &mut skip, &mut input_remaining, &mut pcm);
        } else {
            let output = resampler.as_mut().unwrap().process(samples);
            append_range_pcm(&output, channels, &mut skip, &mut input_remaining, &mut pcm);
        }

        input_done = input_remaining == 0;
        encoder.encode_ready(&mut pcm)?;
        output = RangeOutput::Encoding(encoder);
    }

    let RangeOutput::Encoding(mut encoder) = output else {
        return Err("range has no decodable audio".into());
    };

    // Flush encoder delay. New clients use the exact playable frame count;
    // legacy clients retain millisecond range trimming.
    pcm.resize(pcm.len() + encoder.lookahead * encoder.channels, 0);
    let needed = encoder.frame_size * encoder.channels;
    pcm.resize(pcm.len().div_ceil(needed) * needed, 0);
    encoder.encode_ready(&mut pcm)?;

    Ok(())
}

pub(super) fn interleaved_samples<'a>(buffer: &'a mut Option<SampleBuffer<i16>>, decoded: AudioBufferRef<'_>) -> &'a [i16] {
    let spec = *decoded.spec();
    let required = decoded.capacity() * spec.channels.count();
    if buffer.as_ref().is_none_or(|buffer| buffer.capacity() < required) {
        *buffer = Some(SampleBuffer::new(decoded.capacity() as u64, spec));
    }

    // SampleBuffer stores only sample capacity, not a signal specification.
    // Conversion uses each decoded packet's actual layout and written frames.
    let buffer = buffer.as_mut().unwrap();
    buffer.copy_interleaved_ref(decoded);
    buffer.samples()
}

pub(super) fn packet_trim(
    codec: symphonia::core::codecs::CodecType,
    packet: &symphonia::core::formats::Packet,
    frames: usize,
) -> Result<(usize, usize), String> {
    let trim = if matches!(codec, CODEC_TYPE_AAC | CODEC_TYPE_ALAC) {
        (packet.trim_start() as usize, packet.trim_end() as usize)
    } else {
        (0, 0)
    };
    if trim.0 + trim.1 > frames {
        return Err("source packet trim exceeds decoded audio".into());
    }

    Ok(trim)
}

fn append_range_pcm(output: &[i16], channels: usize, skip: &mut u64, remaining: &mut u64, pcm: &mut Vec<i16>) {
    let frames = output.len() / channels;
    let discard = (*skip).min(frames as u64) as usize;
    *skip -= discard as u64;
    let take = (*remaining).min((frames - discard) as u64) as usize;
    pcm.extend_from_slice(&output[discard * channels..(discard + take) * channels]);
    *remaining -= take as u64;
}

enum RangeOutput<'a, S> {
    AwaitingFormat(&'a mut S),
    Encoding(RangeEncoder<'a, S>),
}

impl<S: TranscodeSink> RangeOutput<'_, S> {
    fn check_cancelled(&self) -> Result<(), String> {
        match self {
            Self::AwaitingFormat(sink) => sink.check_cancelled(),
            Self::Encoding(encoder) => encoder.stream.check_cancelled(),
        }
        .map_err(|error| error.to_string())
    }
}

struct RangeEncoder<'a, S> {
    codec: OpusEncoderWrapper,
    stream: RawOpusStream<'a, S>,
    channels: usize,
    frame_size: usize,
    lookahead: usize,
}

#[derive(Debug, thiserror::Error)]
enum RangeEncodeError {
    #[error(transparent)]
    Codec(#[from] codecs_ffi::OpusEncodeError),
    #[error(transparent)]
    Output(#[from] io::Error),
    #[error("encoder delay exceeds protocol limit")]
    DelayTooLarge,
}

impl From<RangeEncodeError> for String {
    fn from(error: RangeEncodeError) -> Self {
        error.to_string()
    }
}

impl<'a, S: TranscodeSink> RangeEncoder<'a, S> {
    fn begin(
        sink: &'a mut S,
        meta: &RawOpusMeta,
        channels: usize,
        frame_ms: u32,
        bitrate: u32,
        preroll: u64,
        playable_frames: Option<u64>,
    ) -> Result<Self, RangeEncodeError> {
        let codec = OpusEncoderWrapper::new(TARGET_SAMPLE_RATE, channels as u8, bitrate)?;
        let lookahead = codec.lookahead()?;
        let pre_skip = u16::try_from(u64::from(lookahead) + preroll).map_err(|_| RangeEncodeError::DelayTooLarge)?;
        let header = raw_opus_header(meta, channels as u8, frame_ms, bitrate, pre_skip, playable_frames)?;
        let stream = RawOpusStream::begin(sink, &header)?;

        Ok(Self {
            codec,
            stream,
            channels,
            frame_size: (TARGET_SAMPLE_RATE / 1000 * frame_ms) as usize,
            lookahead: lookahead as usize,
        })
    }

    fn encode_packet(&mut self, samples: &[i16]) -> Result<(), RangeEncodeError> {
        self.stream.check_cancelled()?;
        let packet = self.codec.encode(samples, self.frame_size)?;
        self.stream.write_packet(&packet)?;

        Ok(())
    }

    fn encode_ready(&mut self, pcm: &mut Vec<i16>) -> Result<(), RangeEncodeError> {
        let needed = self.frame_size * self.channels;
        let mut frames = pcm.chunks_exact(needed);
        for samples in &mut frames {
            self.encode_packet(samples)?;
        }

        let remaining = frames.remainder().len();
        let consumed = pcm.len() - remaining;
        if consumed > 0 {
            // Move the partial frame once per decoded batch, not after every packet.
            pcm.copy_within(consumed.., 0);
            pcm.truncate(remaining);
        }

        Ok(())
    }
}

fn timestamp_frames(timestamp: u64, time_base: Option<TimeBase>, rate: u32) -> Option<u64> {
    let base = time_base?;
    let numerator = u128::from(timestamp).checked_mul(u128::from(base.numer))?.checked_mul(u128::from(rate))?;
    u64::try_from((numerator + u128::from(base.denom / 2)) / u128::from(base.denom)).ok()
}

pub(super) fn source_output_frames(params: &CodecParameters) -> Option<u64> {
    // A bare MP3/VBR duration estimate is not a sample-exact boundary.
    if params.codec == symphonia::core::codecs::CODEC_TYPE_MP3 && (params.delay.is_none() || params.padding.is_none()) {
        return None;
    }

    timestamp_frames(
        params.n_frames?,
        params.time_base.or_else(|| params.sample_rate.map(|rate| TimeBase::new(1, rate))),
        TARGET_SAMPLE_RATE,
    )
}

fn legacy_mp3_duration_frames(params: &CodecParameters) -> Option<u64> {
    if params.codec != symphonia::core::codecs::CODEC_TYPE_MP3 {
        return None;
    }

    let frames = params
        .n_frames?
        .checked_add(u64::from(params.delay?))?
        .checked_add(u64::from(params.padding?))?;
    timestamp_frames(
        frames,
        params.time_base.or_else(|| params.sample_rate.map(|rate| TimeBase::new(1, rate))),
        TARGET_SAMPLE_RATE,
    )
}

pub(crate) trait TranscodeSink {
    fn check_cancelled(&self) -> std::io::Result<()>;
    fn write_header(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    fn write_frame(&mut self, bytes: &[u8]) -> std::io::Result<()>;
}

impl TranscodeSink for CacheWriter {
    fn check_cancelled(&self) -> std::io::Result<()> {
        CacheWriter::check_cancelled(self)
    }

    fn write_header(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        CacheWriter::write_header(self, bytes)
    }

    fn write_frame(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        CacheWriter::write_frame(self, bytes)
    }
}

fn check_cancelled(cache: &impl TranscodeSink) -> Result<(), String> {
    cache.check_cancelled().map_err(|error| error.to_string())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RawOpusMeta {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u32,
    pub codec: String,
    pub container: String,
}

pub(super) struct FormatBundle {
    pub(super) format: Box<dyn FormatReader>,
    pub(super) track_id: u32,
    pub(super) track_codec_params: CodecParameters,
    track_time_base: Option<TimeBase>,
}

pub(super) fn open_format(path: &Path) -> Result<FormatBundle, String> {
    let file = std::fs::File::open(path).map_err(|err| err.to_string())?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..FormatOptions::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(|err| err.to_string())?;
    let format = probed.format;
    // MP4 may list video before its audio track. Select a supported audio codec.
    let track = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec == CODEC_TYPE_OPUS || symphonia::default::get_codecs().get_codec(track.codec_params.codec).is_some())
        .ok_or_else(|| "no supported audio track".to_string())?;
    let track_id = track.id;
    let mut track_codec_params = track.codec_params.clone();
    if let Some(frames) = aiff_frame_count(path)? {
        // Symphonia 0.5's AIFF data-length fallback includes the eight SSND
        // control bytes. COMM carries the actual frame count.
        track_codec_params.n_frames = Some(frames);
    }

    let track_time_base = track.codec_params.time_base;

    Ok(FormatBundle {
        format,
        track_id,
        track_codec_params,
        track_time_base,
    })
}

fn aiff_frame_count(path: &Path) -> Result<Option<u64>, String> {
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    let mut form = [0; 12];
    if file.read_exact(&mut form).is_err() || &form[..4] != b"FORM" || !matches!(&form[8..], b"AIFF" | b"AIFC") {
        return Ok(None);
    }

    let mut position = 12u64;
    // Read fixed-size chunk headers only. Tags/artwork cannot force allocations
    // or an unbounded scan before playback begins.
    for _ in 0..256 {
        if position + 8 > length {
            break;
        }

        file.seek(SeekFrom::Start(position)).map_err(|error| error.to_string())?;
        let mut chunk = [0; 8];
        file.read_exact(&mut chunk).map_err(|error| error.to_string())?;
        let size = u64::from(u32::from_be_bytes(chunk[4..8].try_into().unwrap()));
        if size > length - position - 8 {
            return Err("truncated AIFF chunk".into());
        }

        if &chunk[..4] == b"COMM" && size >= 18 {
            let mut common = [0; 6];
            file.read_exact(&mut common).map_err(|error| error.to_string())?;
            return Ok(Some(u64::from(u32::from_be_bytes(common[2..6].try_into().unwrap()))));
        }

        position += 8 + size + (size & 1);
    }

    Ok(None)
}

fn apply_seek(
    path: &Path,
    format: &mut Box<dyn FormatReader>,
    track_id: &mut u32,
    track_codec_params: &mut CodecParameters,
    track_time_base: &mut Option<TimeBase>,
    start_ms: u32,
    force_seek: bool,
) -> Result<(bool, Option<u64>), String> {
    if !force_seek && start_ms == 0 {
        return Ok((false, None));
    }

    let seek_ms = start_ms.saturating_sub(source_preroll_ms(track_codec_params));
    let time = Time::new((seek_ms / 1000) as u64, (seek_ms % 1000) as f64 / 1000.0);
    let seek_error = match format.seek(
        SeekMode::Accurate,
        SeekTo::Time {
            time,
            track_id: Some(*track_id),
        },
    ) {
        Ok(seeked) => match source_seek_skip(*track_time_base, seeked.required_ts, seeked.actual_ts) {
            Ok(skip) => {
                let skip = skip + TARGET_SAMPLE_RATE as u64 * (start_ms - seek_ms) as u64 / 1000;
                tracing::info!(
                    "QUIC transcode seek start_ms={} actual_ts={} required_ts={} skip_samples_per_channel={}",
                    start_ms,
                    seeked.actual_ts,
                    seeked.required_ts,
                    skip
                );
                return Ok((true, Some(skip)));
            }
            Err(error) => error,
        },
        Err(error) => error.to_string(),
    };
    // Broken/missing indexes can fall back for a short initial seek. Never
    // decode an entire long track just to answer one seek request.
    bounded_source_skip(TARGET_SAMPLE_RATE as u64 * start_ms as u64 / 1000)?;
    tracing::warn!("QUIC transcode seek failed (bounded fallback to skip): {}", seek_error);
    let bundle = open_format(path)?;
    *format = bundle.format;
    *track_id = bundle.track_id;
    *track_codec_params = bundle.track_codec_params;
    *track_time_base = bundle.track_time_base;

    Ok((false, None))
}

fn source_preroll_ms(params: &CodecParameters) -> u32 {
    if matches!(params.codec, symphonia::core::codecs::CODEC_TYPE_MP3 | CODEC_TYPE_AAC) {
        // Restore compressed history and AAC overlap before the encoder's
        // own priming interval. Seeking straight to a frame can decode silence.
        1000
    } else if params.codec == CODEC_TYPE_OPUS {
        // A fresh Opus decoder needs 80 ms of history.
        80
    } else if params.codec == CODEC_TYPE_VORBIS {
        // Prime at least one full Vorbis window. The identification header
        // stores the long-window exponent in the upper half of byte 28.
        let exponent = params
            .extra_data
            .as_deref()
            .filter(|header| header.starts_with(b"\x01vorbis"))
            .and_then(|header| header.get(28))
            .map(|sizes| sizes >> 4)
            .filter(|exponent| (6..=13).contains(exponent))
            .unwrap_or(13);
        let rate = params.sample_rate.unwrap_or(TARGET_SAMPLE_RATE).max(1);
        ((1u64 << exponent) * 1000).div_ceil(rate as u64) as u32
    } else {
        0
    }
}

fn source_seek_skip(time_base: Option<TimeBase>, required_ts: u64, actual_ts: u64) -> Result<u64, String> {
    if actual_ts > required_ts {
        return Err("source seek landed after the requested timestamp".into());
    }

    let frames = timestamp_frames(required_ts - actual_ts, time_base, TARGET_SAMPLE_RATE).ok_or("source seek has no timestamp time base")?;
    bounded_source_skip(frames)
}

fn bounded_source_skip(samples: u64) -> Result<u64, String> {
    if samples > TARGET_SAMPLE_RATE as u64 * MAX_SOURCE_PREROLL_MS as u64 / 1000 {
        return Err("source does not support efficient seeking at this position (preroll exceeds 30 seconds)".into());
    }

    Ok(samples)
}

fn raw_opus_header(
    meta: &RawOpusMeta,
    channels: u8,
    frame_ms: u32,
    bitrate_bps: u32,
    pre_skip: u16,
    playable_frames: Option<u64>,
) -> io::Result<Vec<u8>> {
    let track_id = meta.track_id.as_bytes();
    let title = meta.title.as_bytes();
    let artist = meta.artist.as_bytes();
    let album = meta.album.as_bytes();
    let codec = meta.codec.as_bytes();
    let container = meta.container.as_bytes();

    let header_len = 8
        + 1
        + 1
        + 2
        + 4
        + 1
        + 1
        + 4
        + 4
        + 2
        + 2 * 6
        + track_id.len()
        + title.len()
        + artist.len()
        + album.len()
        + codec.len()
        + container.len()
        + if playable_frames.is_some() { 8 } else { 0 };
    if header_len > u16::MAX as usize {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "raw opus header too large"));
    }

    let mut buf = Vec::with_capacity(header_len);
    buf.extend_from_slice(b"OPUSR01\0");
    buf.push(1);
    // Optional trailing extension, backwards compatible with length-framed R01.
    buf.push(u8::from(playable_frames.is_some()));
    buf.extend_from_slice(&(header_len as u16).to_le_bytes());
    buf.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
    buf.push(channels);
    buf.push(frame_ms as u8);
    buf.extend_from_slice(&bitrate_bps.to_le_bytes());
    buf.extend_from_slice(&meta.duration_ms.to_le_bytes());
    buf.extend_from_slice(&pre_skip.to_le_bytes());
    buf.extend_from_slice(&(track_id.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(title.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(artist.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(album.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(codec.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(container.len() as u16).to_le_bytes());
    buf.extend_from_slice(track_id);
    buf.extend_from_slice(title);
    buf.extend_from_slice(artist);
    buf.extend_from_slice(album);
    buf.extend_from_slice(codec);
    buf.extend_from_slice(container);
    if let Some(frames) = playable_frames {
        buf.extend_from_slice(&frames.to_le_bytes());
    }

    Ok(buf)
}

/// Each stream writes its header before accepting packets for that range.
struct RawOpusStream<'a, S> {
    sink: &'a mut S,
    frame: Vec<u8>,
}

impl<'a, S: TranscodeSink> RawOpusStream<'a, S> {
    fn begin(sink: &'a mut S, header: &[u8]) -> io::Result<Self> {
        sink.write_header(header)?;

        Ok(Self { sink, frame: Vec::new() })
    }

    fn check_cancelled(&self) -> io::Result<()> {
        self.sink.check_cancelled()
    }

    fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        let Ok(length) = u16::try_from(packet.len()) else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "opus frame too large"));
        };

        self.frame.clear();
        self.frame.extend_from_slice(&length.to_le_bytes());
        self.frame.extend_from_slice(packet);

        self.sink.write_frame(&self.frame)
    }
}

fn validate_frame_ms(frame_ms: u32) -> Result<u32, String> {
    match frame_ms {
        2 | 5 | 10 | 20 | 40 | 60 => Ok(frame_ms),
        _ => Err("invalid frame_ms (allowed 2,5,10,20,40,60)".to_string()),
    }
}

pub fn quality_bitrate(quality: TranscodeQuality) -> u32 {
    match quality {
        TranscodeQuality::High => 160_000,
        TranscodeQuality::Medium => 96_000,
        TranscodeQuality::Low => 48_000,
    }
}

#[cfg(test)]
#[path = "presentation_tests.rs"]
mod presentation_tests;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
