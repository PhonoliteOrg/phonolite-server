use std::io;

use library::LibraryError;
use thiserror::Error;

use super::source::SourceFileError;

/// Failures reported while opening a QUIC playback stream.
#[derive(Debug, Error)]
pub(super) enum PlaybackError {
    #[error("server shutting down")]
    ShuttingDown,
    #[error("library not ready")]
    LibraryNotReady,
    #[error("track not found")]
    TrackNotFound,
    #[error("music root not configured")]
    MusicRootNotConfigured,
    #[error("track has no playable duration")]
    NoPlayableDuration,
    #[error("source changed while preparing Auto audio")]
    SourceChanged,
    #[error("{0}")]
    Library(#[from] LibraryError),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    SourceFile(#[from] SourceFileError),
    #[error("stream capacity unavailable: {0:?}")]
    StreamCapacity(#[source] quiche::Error),
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn source_open_failure_keeps_its_io_cause_and_wire_message() {
        let cause = io::Error::new(io::ErrorKind::PermissionDenied, "access denied");
        let error = PlaybackError::from(SourceFileError::Open(cause));

        assert_eq!(error.to_string(), "source open failed: access denied");
        let file_error = error.source().unwrap();
        let cause = file_error.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.kind(), io::ErrorKind::PermissionDenied);
    }
}
