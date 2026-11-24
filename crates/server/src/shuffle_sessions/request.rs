use super::store::{Scope, DEFAULT_PAGE_SIZE, MAX_FILTERS, MAX_IDENTIFIER_BYTES, MAX_PAGE_SIZE};
use super::*;
use crate::shuffle::ShuffleMode;

impl ShuffleSessionRequest {
    pub fn validate(&self) -> Result<(), ShuffleSessionError> {
        validate_short(&self.request_id, "request_id", 128)?;
        validate_short(&self.client_id, "client_id", 128)?;
        page_size(self.limit.unwrap_or(DEFAULT_PAGE_SIZE))?;
        self.scope()?;

        Ok(())
    }

    pub(super) fn scope(&self) -> Result<Scope, ShuffleSessionError> {
        if self.artist_ids.len() > MAX_FILTERS || self.genres.len() > MAX_FILTERS {
            return Err(bad_request("too many shuffle filters"));
        }

        for id in &self.artist_ids {
            validate_short(id, "shuffle filter", MAX_IDENTIFIER_BYTES)?;
        }

        if self.genres.iter().any(|value| value.len() > MAX_IDENTIFIER_BYTES) {
            return Err(bad_request("invalid genre filter"));
        }

        for (label, value) in [
            ("artist_id", &self.artist_id),
            ("album_id", &self.album_id),
            ("playlist_id", &self.playlist_id),
            ("start_track_id", &self.start_track_id),
        ] {
            if let Some(value) = value {
                validate_short(value, label, MAX_IDENTIFIER_BYTES)?;
            }
        }

        if self.mode.len() > 32 {
            return Err(bad_request("invalid shuffle mode"));
        }

        if self.mode.trim().eq_ignore_ascii_case("playlist") {
            return Ok(Scope::Playlist(
                self.playlist_id.clone().ok_or_else(|| bad_request("playlist_id required"))?,
            ));
        }

        match ShuffleMode::parse(&self.mode).ok_or_else(|| bad_request("invalid shuffle mode"))? {
            ShuffleMode::All => Ok(Scope::All),
            ShuffleMode::Artist => Ok(Scope::Artist(self.artist_id.clone().ok_or_else(|| bad_request("artist_id required"))?)),
            ShuffleMode::Album => Ok(Scope::Album(self.album_id.clone().ok_or_else(|| bad_request("album_id required"))?)),
            ShuffleMode::Liked => Ok(Scope::Liked),
            ShuffleMode::Custom => {
                let mut artists = self.artist_ids.clone();
                artists.sort_unstable();
                artists.dedup();
                let mut genres = self
                    .genres
                    .iter()
                    .map(|value| value.trim().to_ascii_lowercase())
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>();
                genres.sort_unstable();
                genres.dedup();
                if artists.is_empty() && genres.is_empty() {
                    Ok(Scope::All)
                } else {
                    Ok(Scope::Custom(artists, genres))
                }
            }
        }
    }
}

pub(super) fn page_size(limit: usize) -> Result<usize, ShuffleSessionError> {
    if limit == 0 || limit > MAX_PAGE_SIZE {
        Err(bad_request("limit must be between 1 and 50"))
    } else {
        Ok(limit)
    }
}

pub(super) fn validate_short(value: &str, label: &str, max: usize) -> Result<(), ShuffleSessionError> {
    if value.trim().is_empty() || value.len() > max {
        Err(bad_request(&format!("invalid {label}")))
    } else {
        Ok(())
    }
}

pub(super) fn bad_request(message: &str) -> ShuffleSessionError {
    ShuffleSessionError::BadRequest(message.to_owned())
}
