//! Original-file streams with bounded read-ahead. Source bytes never enter an encoder.

mod ranges;

pub(super) use ranges::{describe, prepare, prepare_open, OriginalDescriptor, PendingSource, SourceFileError, SourceGuard, SourceTransfer};
#[cfg(test)]
pub(super) use ranges::{window_receiver, MAX_SOURCE_RANGE_BYTES};
