//! HTTP-facing bindings for catalog metadata and user personalization.

pub use crate::library_views::{build_album_views, build_artist_view, build_artist_views, build_track_views, get_album_view, AlbumView, TrackView};

use std::collections::HashSet;

use axum::{http::StatusCode, Json};

use crate::http::json_error;
use crate::library_views::LibraryViewError;
use crate::state::{AppState, Playlist};

pub(crate) fn view_error(error: impl Into<LibraryViewError>) -> (StatusCode, Json<crate::state::ErrorResponse>) {
    let error = error.into();
    let status = match error {
        LibraryViewError::AlbumNotFound
        | LibraryViewError::TrackNotFound
        | LibraryViewError::ArtistNotFound
        | LibraryViewError::ContributorNotFound(_) => StatusCode::NOT_FOUND,
        LibraryViewError::Library(_) | LibraryViewError::Lookup(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };

    json_error(status, error.to_string())
}

pub(crate) fn liked_set(state: &AppState, user_id: &str) -> Result<HashSet<String>, (StatusCode, Json<crate::state::ErrorResponse>)> {
    let liked_ids = state
        .user_data
        .list_likes(user_id)
        .map_err(|err| json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{:?}", err)))?;

    Ok(liked_ids.into_iter().collect())
}

pub(crate) fn playlist_set(state: &AppState, user_id: &str) -> Result<HashSet<String>, (StatusCode, Json<crate::state::ErrorResponse>)> {
    let playlists = state
        .user_data
        .list_playlists(user_id)
        .map_err(|err| json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{:?}", err)))?;

    Ok(playlist_track_ids(&playlists))
}

fn playlist_track_ids(playlists: &[Playlist]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for playlist in playlists {
        for track_id in &playlist.track_ids {
            ids.insert(track_id.clone());
        }
    }

    ids
}
