//! Original-file streams with bounded read-ahead. Source bytes never enter an encoder.

mod ranges;

pub(super) use ranges::{
    describe, prepare, prepare_open, window_receiver, OriginalDescriptor, PendingSource, SourceFileError, SourceGuard, SourceTransfer, SourceWindow,
    MAX_SOURCE_RANGE_BYTES, SOURCE_CHUNK_BYTES,
};
