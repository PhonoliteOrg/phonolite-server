//! Decoded audio from a source file, for analysis that reads samples instead of re-encoding them.

use std::io;
use std::path::Path;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CodecType, Decoder, DecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::FormatReader;

use super::{open_format, opus, packet_trim};

/// Reads the audio track of one source file as interleaved 32-bit float samples, in decoding order.
///
/// Decoding, gapless trimming and Opus support match the transcoder, so analysis sees the same audio a listener hears.
pub(crate) struct PcmReader {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    codec: CodecType,
    declared_frames: Option<u64>,
    declared_rate: Option<u32>,
    layout: Option<(u32, usize)>,
    samples: Option<SampleBuffer<f32>>,
}

/// One decoded packet: interleaved samples for `channels` channels at `rate` frames per second.
pub(crate) struct PcmBlock<'a> {
    pub(crate) rate: u32,
    pub(crate) channels: usize,
    pub(crate) samples: &'a [f32],
}

impl PcmReader {
    pub(crate) fn open(source: &Path) -> Result<Self, String> {
        let bundle = open_format(source)?;
        let decoder = opus::make_decoder(&bundle.track_codec_params, &DecoderOptions::default()).map_err(|error| error.to_string())?;
        let params = &bundle.track_codec_params;

        Ok(Self {
            codec: params.codec,
            declared_frames: params.n_frames,
            declared_rate: params.sample_rate,
            format: bundle.format,
            decoder,
            track_id: bundle.track_id,
            layout: None,
            samples: None,
        })
    }

    /// The track length in frames per channel, when the container states it.
    ///
    /// Some MP3 files only allow an estimate, so treat the value as a length for planning, not an exact sample count.
    pub(crate) fn declared_frames(&self) -> Option<u64> {
        self.declared_frames
    }

    /// The sample rate the container states, before any audio is decoded.
    pub(crate) fn declared_rate(&self) -> Option<u32> {
        self.declared_rate
    }

    /// The next decoded packet with any gapless padding removed, or `None` at the end of the track.
    ///
    /// # Errors
    ///
    /// Returns a description when the file cannot be read or decoded, or when its rate or channel count changes mid-track.
    pub(crate) fn next_block(&mut self) -> Result<Option<PcmBlock<'_>>, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(error)) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            if packet.track_id() != self.track_id {
                continue;
            }

            let decoded = self.decoder.decode(&packet).map_err(|error| error.to_string())?;
            let (trim_start, trim_end) = packet_trim(self.codec, &packet, decoded.frames())?;
            if decoded.frames() == trim_start + trim_end {
                continue;
            }

            let spec = *decoded.spec();
            let layout = (spec.rate, spec.channels.count());
            if self.layout.is_some_and(|known| known != layout) {
                return Err("source audio format changes within a track".into());
            }

            self.layout = Some(layout);
            let required = decoded.capacity() * layout.1;
            if self.samples.as_ref().is_none_or(|buffer| buffer.capacity() < required) {
                self.samples = Some(SampleBuffer::new(decoded.capacity() as u64, spec));
            }

            let buffer = self.samples.as_mut().unwrap();
            buffer.copy_interleaved_ref(decoded);
            let samples = buffer.samples();

            return Ok(Some(PcmBlock {
                rate: layout.0,
                channels: layout.1,
                samples: &samples[trim_start * layout.1..samples.len() - trim_end * layout.1],
            }));
        }
    }
}
