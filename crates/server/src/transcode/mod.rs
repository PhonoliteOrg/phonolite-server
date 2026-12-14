mod encoder;
pub(crate) mod file;
mod opus;
mod pcm;
mod resample;

pub(crate) use encoder::TranscodeSink;
pub use encoder::{quality_bitrate, transcode_raw_opus_range_cache, BitrateSelector, RawOpusMeta, TranscodeMode, TranscodeQuality};
pub(crate) use pcm::{PcmBlock, PcmReader};

use encoder::{interleaved_samples, open_format, packet_trim, source_output_frames, TARGET_SAMPLE_RATE};
use resample::SincResampler;
