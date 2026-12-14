//! Versioned metadata contract shared by downloads and persisted job snapshots.
//! This module has no HTTP or application-state dependency.

use std::collections::HashSet;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use common::Track;
use library::{file_stamp, StoredTrackVectors, TrackVectorRecord};
use serde::{Deserialize, Serialize};

use crate::library_views::{build_album_view, build_artist_views, build_track_views, AlbumView, ArtistView, LibraryViewError, TrackView};

pub(crate) const OFFLINE_METADATA_SCHEMA_VERSION: u32 = 7;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OfflineTrackMetadata {
    pub schema_version: u32,
    pub track: TrackView,
    pub album: AlbumView,
    pub artist: ArtistView,
    #[serde(default)]
    pub artists: Vec<ArtistView>,
    /// The track's VIBE vectors, for VIBE shuffle offline. Present from schema 7 when the server has VIBE turned on
    /// and has indexed the track's current file.
    #[serde(default)]
    pub vibe: Option<OfflineVibeVectors>,
}

/// VIBE vectors as an app stores them beside a downloaded track.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineVibeVectors {
    /// The model that produced them. Vectors from different models cannot be compared.
    pub model: String,
    /// Base64 of 144 signed bytes: the opening vector, then the body vector, each number 127 times its value.
    pub vectors: String,
}

/// The model whose VIBE vectors offline metadata carries. Callers pass `None` while VIBE is turned off.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VibeModel {
    pub(crate) id: u8,
    pub(crate) name: &'static str,
}

/// The offline metadata for one track. With a `vibe` model, it carries the track's vectors when that model has
/// indexed the track's current file.
pub(crate) fn offline_metadata_for_track(
    library: &library::Library,
    track: &Track,
    liked_set: &HashSet<String>,
    playlist_set: &HashSet<String>,
    vibe: Option<VibeModel>,
) -> Result<OfflineTrackMetadata, LibraryViewError> {
    let vibe = match vibe {
        Some(model) => {
            let stored = library.track_vectors(&track.id).map_err(LibraryViewError::Lookup)?;
            stored.and_then(|stored| offline_vibe_vectors(model, stored, track.file_size))
        }
        None => None,
    };

    let album = library
        .get_album(&track.album_id)
        .map_err(LibraryViewError::Lookup)?
        .ok_or(LibraryViewError::AlbumNotFound)?;
    let mut tracks = build_track_views(library, std::slice::from_ref(track), liked_set, playlist_set)?;
    let track = tracks.pop().ok_or(LibraryViewError::TrackNotFound)?;
    let album = build_album_view(library, album)?;
    let mut artist_ids = vec![track.artist_id.clone()];
    for credit in album.artist_credits.iter().chain(&track.artist_credits) {
        if credit.is_billed_artist() && !artist_ids.contains(&credit.artist_id) {
            artist_ids.push(credit.artist_id.clone());
        }
    }

    let contributors = artist_ids
        .iter()
        .map(|id| {
            library
                .get_artist(id)
                .map_err(LibraryViewError::Lookup)?
                .ok_or_else(|| LibraryViewError::ContributorNotFound(id.clone()))
        })
        .collect::<Result<Vec<_>, LibraryViewError>>()?;
    let artists = build_artist_views(library, contributors)?;
    let artist = artists
        .iter()
        .find(|artist| artist.id == track.artist_id)
        .cloned()
        .ok_or(LibraryViewError::ArtistNotFound)?;

    Ok(OfflineTrackMetadata {
        schema_version: OFFLINE_METADATA_SCHEMA_VERSION,
        track,
        album,
        artist,
        artists,
        vibe,
    })
}

/// The stored row as offline vectors, when `model` wrote it for the file of `file_size` bytes.
fn offline_vibe_vectors(model: VibeModel, stored: StoredTrackVectors, file_size: u64) -> Option<OfflineVibeVectors> {
    if stored.model != model.id || stored.file_stamp != file_stamp(file_size) {
        return None;
    }

    let TrackVectorRecord::Vectors { opening, body } = stored.record else {
        return None;
    };

    let bytes = opening.iter().chain(&body).map(|value| *value as u8).collect::<Vec<_>>();
    Some(OfflineVibeVectors {
        model: model.name.to_owned(),
        vectors: STANDARD.encode(bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_metadata_keeps_json_and_persisted_field_order() {
        let expected = serde_json::json!({
            "schema_version": 7,
            "track": {
                "id": "track-1", "title": "Song", "artist": "Artist", "album": "Album",
                "artist_id": "artist-1", "artist_ids": [], "artist_names": [], "artist_credits": [],
                "album_id": "album-1", "duration_ms": 120000,
                "track_no": 1, "disc_no": null, "genres": ["Jazz"],
                "listening_genres": [],
                "liked": true, "in_playlists": false
            },
            "album": {
                "id": "album-1", "artist_id": "artist-1", "artist_ids": ["artist-1"],
                "artist_name": "Artist", "artist_names": ["Artist"], "artist_credits": [], "title": "Album",
                "year": 2026, "genres": ["Jazz"], "track_count": 1, "summary": null
            },
            "artist": {
                "id": "artist-1", "name": "Artist", "genres": ["Jazz"], "album_count": 1,
                "release_count": null,
                "collab_album_count": 0,
                "appearance_count": 0, "other_credit_count": 0,
                "summary": null, "logo_ref": null, "banner_ref": null
            },
            "artists": [],
            "vibe": {"model": "vibe-small-v1", "vectors": "AQI="}
        });
        let metadata: OfflineTrackMetadata = serde_json::from_value(expected.clone()).unwrap();
        assert_eq!(serde_json::to_value(&metadata).unwrap(), expected);
        let bytes = bincode::serialize(&metadata).unwrap();
        assert_eq!(
            bytes,
            bincode::serialize(&(
                7_u32,
                &metadata.track,
                &metadata.album,
                &metadata.artist,
                &metadata.artists,
                &metadata.vibe
            ))
            .unwrap()
        );
        let restored: OfflineTrackMetadata = bincode::deserialize(&bytes).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), expected);
        assert_eq!(OFFLINE_METADATA_SCHEMA_VERSION, 7);

        let mut version_six = expected.clone();
        version_six["schema_version"] = serde_json::json!(6);
        version_six.as_object_mut().unwrap().remove("vibe");
        let restored: OfflineTrackMetadata = serde_json::from_value(version_six).unwrap();
        assert_eq!(restored.vibe, None);

        let mut legacy = expected;
        legacy.as_object_mut().unwrap().remove("vibe");
        legacy["schema_version"] = serde_json::json!(5);
        legacy.as_object_mut().unwrap().remove("artists");
        legacy["artist"].as_object_mut().unwrap().remove("collab_album_count");
        let restored: OfflineTrackMetadata = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.schema_version, 5);
        assert!(restored.artists.is_empty());
        assert_eq!(restored.artist.collab_album_count, 0);
    }

    #[test]
    fn offline_vectors_need_the_model_and_the_current_file() {
        let model = VibeModel {
            id: 1,
            name: "vibe-small-v1",
        };
        let stored = |model: u8, file_stamp: u32, record: TrackVectorRecord| StoredTrackVectors { model, file_stamp, record };
        let vectors = || TrackVectorRecord::Vectors {
            opening: std::array::from_fn(|index| index as i8),
            body: [-127; library::TRACK_VECTOR_LENGTH],
        };

        let offline = offline_vibe_vectors(model, stored(1, 900, vectors()), 900).unwrap();
        assert_eq!(offline.model, "vibe-small-v1");
        let bytes = STANDARD.decode(&offline.vectors).unwrap();
        assert_eq!(offline.vectors.len(), 192);
        assert_eq!((bytes[1], bytes[71], bytes[72], bytes[143]), (1, 71, 0x81, 0x81));

        assert_eq!(offline_vibe_vectors(model, stored(2, 900, vectors()), 900), None, "another model");
        assert_eq!(offline_vibe_vectors(model, stored(1, 900, vectors()), 901), None, "an older file");
        assert_eq!(
            offline_vibe_vectors(model, stored(1, 900, TrackVectorRecord::Unreadable), 900),
            None,
            "unreadable"
        );
    }
}
