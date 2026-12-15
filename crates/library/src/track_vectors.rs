//! VIBE vectors kept beside the catalogue: one fixed-size row per track, keyed by track ID.
//!
//! The server computes the vectors and this store keeps them. Scans and reindexing never clear the table, so a row
//! outlives a rebuild of its track. Each row names the model that produced it and stamps the track's file size, so
//! the caller can tell when a row is stale. The metadata backup carries each readable row that matches its file, and a
//! restore puts it back only on a file of the same size.
//!
//! A row is the model byte, the stamp as a little-endian `u32`, then the opening and body vectors as 72 signed bytes
//! each. A row for a file the model could not read stops after the stamp.

use common::Track;
use redb::{ReadableTable, TableError};

use crate::storage::{decode_value, TRACKS_TABLE, TRACK_VECTORS_TABLE};
use crate::{Library, LibraryError};

/// Numbers in each of a track's two vectors.
pub const TRACK_VECTOR_LENGTH: usize = 72;

const STAMP_LENGTH: usize = 5;
const ROW_LENGTH: usize = STAMP_LENGTH + 2 * TRACK_VECTOR_LENGTH;

/// What reading one track with one model produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackVectorRecord {
    /// The opening and body vectors, each number scaled by 127 and rounded.
    Vectors {
        opening: [i8; TRACK_VECTOR_LENGTH],
        body: [i8; TRACK_VECTOR_LENGTH],
    },
    /// The model could not read the file.
    Unreadable,
}

/// A stored row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredTrackVectors {
    /// The model that produced the row, as the server numbers its models.
    pub model: u8,
    /// [`file_stamp`] of the track's file size when it was read.
    pub file_stamp: u32,
    pub record: TrackVectorRecord,
}

/// One catalogue track and the row stored for it.
#[derive(Clone, Debug)]
pub struct TrackVectorEntry {
    pub track_id: String,
    pub file_relpath: String,
    pub file_size: u64,
    pub stored: Option<StoredTrackVectors>,
}

/// The stamp a row records for a file of `file_size` bytes: its low 32 bits.
pub fn file_stamp(file_size: u64) -> u32 {
    file_size as u32
}

impl StoredTrackVectors {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(ROW_LENGTH);
        bytes.push(self.model);
        bytes.extend_from_slice(&self.file_stamp.to_le_bytes());
        if let TrackVectorRecord::Vectors { opening, body } = &self.record {
            bytes.extend(opening.iter().chain(body).map(|value| *value as u8));
        }

        bytes
    }

    /// `None` for a row of any other length, which the caller treats as missing and computes again.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != STAMP_LENGTH && bytes.len() != ROW_LENGTH {
            return None;
        }

        let signed = |range: std::ops::Range<usize>| -> [i8; TRACK_VECTOR_LENGTH] { std::array::from_fn(|index| bytes[range.start + index] as i8) };
        let record = if bytes.len() == ROW_LENGTH {
            TrackVectorRecord::Vectors {
                opening: signed(STAMP_LENGTH..STAMP_LENGTH + TRACK_VECTOR_LENGTH),
                body: signed(STAMP_LENGTH + TRACK_VECTOR_LENGTH..ROW_LENGTH),
            }
        } else {
            TrackVectorRecord::Unreadable
        };

        Some(Self {
            model: bytes[0],
            file_stamp: u32::from_le_bytes(bytes[1..STAMP_LENGTH].try_into().unwrap()),
            record,
        })
    }
}

impl Library {
    /// Every catalogue track with the row stored for it, from one consistent read.
    ///
    /// # Errors
    ///
    /// Fails when the catalogue cannot be read or a track record cannot be decoded.
    pub fn track_vector_entries(&self) -> Result<Vec<TrackVectorEntry>, LibraryError> {
        let read = self.db.begin_read()?;
        let tracks = read.open_table(TRACKS_TABLE)?;
        let vectors = match read.open_table(TRACK_VECTORS_TABLE) {
            Ok(table) => Some(table),
            Err(TableError::TableDoesNotExist(_)) => None,
            Err(error) => return Err(error.into()),
        };

        let mut entries = Vec::new();
        for entry in tracks.iter()? {
            self.check_read_cancelled()?;
            let (key, value) = entry?;
            let track: Track = decode_value(value.value())?;
            let stored = match &vectors {
                Some(table) => table.get(key.value())?.and_then(|row| StoredTrackVectors::decode(row.value())),
                None => None,
            };

            entries.push(TrackVectorEntry {
                track_id: track.id,
                file_relpath: track.file_relpath,
                file_size: track.file_size,
                stored,
            });
        }

        Ok(entries)
    }

    /// The row stored for one track, if any. A row of an unknown length reads as absent.
    ///
    /// # Errors
    ///
    /// Fails when the catalogue cannot be read.
    pub fn track_vectors(&self, track_id: &str) -> Result<Option<StoredTrackVectors>, LibraryError> {
        let read = self.db.begin_read()?;
        let table = match read.open_table(TRACK_VECTORS_TABLE) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let row = table.get(track_id)?;

        Ok(row.and_then(|row| StoredTrackVectors::decode(row.value())))
    }

    /// Stores rows in one transaction and returns how many were written. Rows for tracks no longer in the catalogue
    /// are skipped, so a scan that removed a track during indexing leaves no row behind.
    ///
    /// # Errors
    ///
    /// Fails when the catalogue cannot be written, or with [`LibraryError::Cancelled`] once the server is stopping.
    pub fn put_track_vectors(&self, rows: &[(String, StoredTrackVectors)]) -> Result<usize, LibraryError> {
        self.check_cancelled()?;
        let write = crate::begin_write_cancellable(&self.db, &self.cancellation)?;
        let mut written = 0;

        {
            let tracks = write.open_table(TRACKS_TABLE)?;
            let mut vectors = write.open_table(TRACK_VECTORS_TABLE)?;
            for (track_id, row) in rows {
                if tracks.get(track_id.as_str())?.is_some() {
                    vectors.insert(track_id.as_str(), row.encode().as_slice())?;
                    written += 1;
                }
            }
        }

        write.commit_cancellable(&self.cancellation)?;

        Ok(written)
    }

    /// Deletes rows whose track is no longer in the catalogue and returns how many it deleted.
    ///
    /// An empty catalogue can mean an unavailable music folder rather than deleted music, so with no tracks at all
    /// the rows stay.
    ///
    /// # Errors
    ///
    /// Fails when the catalogue cannot be written, or with [`LibraryError::Cancelled`] once the server is stopping.
    pub fn prune_track_vectors(&self) -> Result<usize, LibraryError> {
        self.check_cancelled()?;
        let write = crate::begin_write_cancellable(&self.db, &self.cancellation)?;

        let removed = {
            let tracks = write.open_table(TRACKS_TABLE)?;
            if tracks.is_empty()? {
                return Ok(0);
            }

            let mut vectors = write.open_table(TRACK_VECTORS_TABLE)?;
            let mut orphans = Vec::new();
            for entry in vectors.iter()? {
                let (key, _) = entry?;
                if tracks.get(key.value())?.is_none() {
                    orphans.push(key.value().to_owned());
                }
            }

            for track_id in &orphans {
                vectors.remove(track_id.as_str())?;
            }

            orphans.len()
        };

        write.commit_cancellable(&self.cancellation)?;

        Ok(removed)
    }
}

/// A row as the metadata backup carries it: the stored bytes as lowercase hex.
///
/// A value that is not a valid row reads as absent, so a damaged field costs that track a recompute rather than the
/// whole restore.
pub(crate) mod hex_row {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::StoredTrackVectors;

    pub(crate) fn serialize<S: Serializer>(row: &Option<StoredTrackVectors>, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(row) = row else {
            return serializer.serialize_none();
        };

        let text = row.encode().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        serializer.serialize_some(&text)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<StoredTrackVectors>, D::Error> {
        let Some(text) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };

        if text.len() % 2 != 0 || !text.is_ascii() {
            return Ok(None);
        }

        let bytes = (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).ok())
            .collect::<Option<Vec<_>>>();

        Ok(bytes.and_then(|bytes| StoredTrackVectors::decode(&bytes)))
    }
}
