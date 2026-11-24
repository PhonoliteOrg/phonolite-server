//! Map MusicBrainz lookups and verified identities to provider results.

use std::future::Future;

use library::AlbumSourceIdentity;
use reqwest::Client;
use serde::Deserialize;
use tracing::info;

use super::lookup::{
    diagnosed_unique_match, diagnostic_text, identity_check, identity_matches, lucene_phrase, musicbrainz_credit_check, musicbrainz_credit_display,
    musicbrainz_credit_matches, url_escape, CandidateCheck, SourceResult,
};
use super::{ExternalMetadata, ExternalSource, Provider};
use crate::musicbrainz_http;

pub(super) async fn fetch_musicbrainz_album_by_identity(client: &Client, source: &ExternalSource, identity: &AlbumSourceIdentity) -> SourceResult {
    let user_agent = source.user_agent.as_deref().unwrap_or("").trim();
    if user_agent.is_empty() {
        return Ok(None);
    }

    let Some(group_id) = musicbrainz_id(Some(&identity.musicbrainz_release_group_id)) else {
        return Ok(None);
    };

    let url = format!("https://musicbrainz.org/ws/2/release-group/{group_id}?fmt=json&inc=genres+artist-credits");
    let detail: MusicBrainzReleaseGroup = musicbrainz_http::get_json(client, &url, user_agent, source.timeout)
        .await
        .map_err(|error| format!("album_verified_group_detail: {error}"))?;
    if let Some(reason) = cached_musicbrainz_group_rejection(identity, &detail) {
        info!(target: "metadata_external",
            event = "metadata_detail_rejected",
            provider = "musicbrainz",
            kind = "album",
            release_group_id = group_id,
            reason,
            returned_mbid = diagnostic_text(detail.id.as_deref().unwrap_or_default())
        );
        return Ok(None);
    }

    let metadata = musicbrainz_genre_metadata(detail.genres);
    log_musicbrainz_verified_fields(
        "album",
        &identity.artist_names.join(" / "),
        Some(&identity.canonical_title),
        &group_id,
        metadata.as_ref(),
    );

    Ok(metadata)
}

pub(super) fn cached_musicbrainz_group_rejection(identity: &AlbumSourceIdentity, detail: &MusicBrainzReleaseGroup) -> Option<&'static str> {
    if musicbrainz_id(detail.id.as_deref()).as_deref() != Some(identity.musicbrainz_release_group_id.as_str()) {
        return Some("detail_mbid_mismatch_or_missing");
    }

    if !crate::album_lookup::titles_equivalent(&identity.canonical_title, detail.title.as_deref().unwrap_or_default()) {
        return Some("verified_group_title_changed_or_missing");
    }

    let returned: Vec<_> = detail
        .artist_credit
        .iter()
        .filter_map(|credit| musicbrainz_id(credit.artist.as_ref()?.id.as_deref()))
        .collect();
    if returned.is_empty()
        || returned.len() != detail.artist_credit.len()
        || returned.len() != identity.artist_ids.len()
        || !returned.iter().zip(&identity.artist_ids).all(|(a, b)| a == b)
    {
        return Some("verified_group_artist_ids_changed_or_missing");
    }

    None
}

#[derive(Deserialize)]
pub(super) struct MusicBrainzArtistResponse {
    artists: Option<Vec<MusicBrainzArtist>>,
}

impl MusicBrainzArtistResponse {
    pub(super) fn into_match(self, artist_name: &str) -> Option<MusicBrainzArtist> {
        diagnosed_unique_match(
            self.artists.unwrap_or_default(),
            Provider::MusicBrainz,
            "artist",
            artist_name,
            None,
            |artist| CandidateCheck {
                artist: identity_check(artist_name, artist.name.as_deref().unwrap_or_default()),
                title: None,
            },
            |artist| format!("artist={:?}", diagnostic_text(artist.name.as_deref().unwrap_or_default())),
        )
    }
}

#[derive(Deserialize)]
pub(super) struct MusicBrainzArtist {
    id: Option<String>,
    pub(super) name: Option<String>,
    genres: Option<Vec<MusicBrainzGenre>>,
}

#[derive(Deserialize)]
pub(super) struct MusicBrainzReleaseGroupResponse {
    #[serde(rename = "release-groups")]
    release_groups: Option<Vec<MusicBrainzReleaseGroup>>,
}

impl MusicBrainzReleaseGroupResponse {
    pub(super) fn into_match(self, artist_name: &str, album_title: &str) -> Option<MusicBrainzReleaseGroup> {
        diagnosed_unique_match(
            self.release_groups.unwrap_or_default(),
            Provider::MusicBrainz,
            "album",
            artist_name,
            Some(album_title),
            |album| CandidateCheck {
                artist: musicbrainz_credit_check(artist_name, &album.artist_credit),
                title: Some(identity_check(album_title, album.title.as_deref().unwrap_or_default())),
            },
            |album| {
                format!(
                    "artist_credit={:?}, title={:?}",
                    diagnostic_text(&musicbrainz_credit_display(&album.artist_credit)),
                    diagnostic_text(album.title.as_deref().unwrap_or_default())
                )
            },
        )
    }
}

#[derive(Deserialize)]
pub(super) struct MusicBrainzReleaseGroup {
    id: Option<String>,
    title: Option<String>,
    #[serde(rename = "artist-credit", default)]
    pub(super) artist_credit: Vec<MusicBrainzArtistCredit>,
    genres: Option<Vec<MusicBrainzGenre>>,
}

#[derive(Deserialize)]
pub(super) struct MusicBrainzArtistCredit {
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) joinphrase: String,
    pub(super) artist: Option<MusicBrainzCreditArtist>,
}

#[derive(Deserialize)]
pub(super) struct MusicBrainzCreditArtist {
    id: Option<String>,
    pub(super) name: Option<String>,
}

#[derive(Deserialize)]
struct MusicBrainzGenre {
    name: String,
}

pub(super) async fn fetch_musicbrainz_artist(
    client: &Client,
    source: &ExternalSource,
    artist_name: &str,
) -> Result<Option<ExternalMetadata>, String> {
    let user_agent = source.user_agent.as_deref().unwrap_or("").trim();
    if user_agent.is_empty() {
        info!(target: "metadata_external",
            event = "metadata_source_skipped",
            provider = "musicbrainz",
            kind = "artist",
            artist = artist_name,
            reason = "missing_user_agent"
        );
        return Ok(None);
    }

    let query = format!("artist:{}", lucene_phrase(artist_name.trim()));
    let url = format!("https://musicbrainz.org/ws/2/artist/?query={}&fmt=json&limit=25", url_escape(&query));
    let payload: MusicBrainzArtistResponse = musicbrainz_http::get_json(client, &url, user_agent, source.timeout)
        .await
        .map_err(|error| format!("artist_search: {error}"))?;
    verified_musicbrainz_artist_metadata(payload, artist_name, |id| async move {
        let url = format!("https://musicbrainz.org/ws/2/artist/{id}?fmt=json&inc=genres");
        musicbrainz_http::get_json(client, &url, user_agent, source.timeout)
            .await
            .map_err(|error| format!("artist_detail: {error}"))
    })
    .await
}

pub(super) async fn fetch_musicbrainz_album(
    client: &Client,
    source: &ExternalSource,
    artist_name: &str,
    album_title: &str,
) -> Result<Option<ExternalMetadata>, String> {
    let user_agent = source.user_agent.as_deref().unwrap_or("").trim();
    if user_agent.is_empty() {
        info!(target: "metadata_external",
            event = "metadata_source_skipped",
            provider = "musicbrainz",
            kind = "album",
            artist = artist_name,
            album = album_title,
            reason = "missing_user_agent"
        );
        return Ok(None);
    }

    let query = format!(
        "artist:{} AND releasegroup:{}",
        lucene_phrase(artist_name.trim()),
        lucene_phrase(album_title.trim())
    );
    let url = format!(
        "https://musicbrainz.org/ws/2/release-group/?query={}&fmt=json&limit=25",
        url_escape(&query)
    );
    let payload: MusicBrainzReleaseGroupResponse = musicbrainz_http::get_json(client, &url, user_agent, source.timeout)
        .await
        .map_err(|error| format!("album_search: {error}"))?;
    verified_musicbrainz_album_metadata(payload, artist_name, album_title, |id| async move {
        let url = format!("https://musicbrainz.org/ws/2/release-group/{id}?fmt=json&inc=genres+artist-credits");
        musicbrainz_http::get_json(client, &url, user_agent, source.timeout)
            .await
            .map_err(|error| format!("album_detail: {error}"))
    })
    .await
}

pub(super) fn musicbrainz_id(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.len() != 36 {
        return None;
    }

    let id = uuid::Uuid::parse_str(value).ok()?;
    (!id.is_nil()).then(|| id.hyphenated().to_string())
}

// Search results expose general folksonomy tags. Genres require a separate
// MBID lookup with inc=genres, followed by identity validation of that detail.
// A disambiguation comment distinguishes homonyms; it is not an artist bio.
pub(super) async fn verified_musicbrainz_artist_metadata<F, Fut>(search: MusicBrainzArtistResponse, artist_name: &str, mut lookup: F) -> SourceResult
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<MusicBrainzArtist, String>>,
{
    let Some(artist) = search.into_match(artist_name) else {
        return Ok(None);
    };
    let Some(id) = musicbrainz_id(artist.id.as_deref()) else {
        info!(target: "metadata_external",
            event = "metadata_detail_rejected",
            provider = "musicbrainz",
            kind = "artist",
            artist = artist_name,
            reason = "missing_or_invalid_mbid"
        );
        return Ok(None);
    };

    let detail = lookup(id.clone()).await?;
    if let Some(reason) = musicbrainz_artist_detail_rejection(&id, artist_name, &detail) {
        info!(target: "metadata_external",
            event = "metadata_detail_rejected",
            provider = "musicbrainz",
            kind = "artist",
            artist = artist_name,
            mbid = id,
            reason,
            returned_artist = diagnostic_text(detail.name.as_deref().unwrap_or_default()),
            returned_mbid = diagnostic_text(detail.id.as_deref().unwrap_or_default())
        );
        return Ok(None);
    }

    let metadata = musicbrainz_genre_metadata(detail.genres);
    log_musicbrainz_verified_fields("artist", artist_name, None, &id, metadata.as_ref());

    Ok(metadata)
}

pub(super) async fn verified_musicbrainz_album_metadata<F, Fut>(
    search: MusicBrainzReleaseGroupResponse,
    artist_name: &str,
    album_title: &str,
    mut lookup: F,
) -> SourceResult
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<MusicBrainzReleaseGroup, String>>,
{
    let Some(album) = search.into_match(artist_name, album_title) else {
        return Ok(None);
    };
    let Some(id) = musicbrainz_id(album.id.as_deref()) else {
        info!(target: "metadata_external",
            event = "metadata_detail_rejected",
            provider = "musicbrainz",
            kind = "album",
            artist = artist_name,
            album = album_title,
            reason = "missing_or_invalid_mbid"
        );
        return Ok(None);
    };

    let detail = lookup(id.clone()).await?;
    if let Some(reason) = musicbrainz_album_detail_rejection(&id, artist_name, album_title, &detail) {
        info!(target: "metadata_external",
            event = "metadata_detail_rejected",
            provider = "musicbrainz",
            kind = "album",
            artist = artist_name,
            album = album_title,
            mbid = id,
            reason,
            returned_title = diagnostic_text(detail.title.as_deref().unwrap_or_default()),
            returned_artist_credit =
                diagnostic_text(&musicbrainz_credit_display(&detail.artist_credit)),
            returned_mbid = diagnostic_text(detail.id.as_deref().unwrap_or_default())
        );
        return Ok(None);
    }

    let metadata = musicbrainz_genre_metadata(detail.genres);
    log_musicbrainz_verified_fields("album", artist_name, Some(album_title), &id, metadata.as_ref());

    Ok(metadata)
}

fn musicbrainz_artist_detail_rejection(id: &str, artist: &str, detail: &MusicBrainzArtist) -> Option<&'static str> {
    if musicbrainz_id(detail.id.as_deref()).as_deref() != Some(id) {
        Some("detail_mbid_mismatch_or_missing")
    } else if !identity_matches(artist, detail.name.as_deref().unwrap_or_default()) {
        Some("detail_artist_mismatch_or_missing")
    } else {
        None
    }
}

pub(super) fn musicbrainz_album_detail_rejection(id: &str, artist: &str, album: &str, detail: &MusicBrainzReleaseGroup) -> Option<&'static str> {
    if musicbrainz_id(detail.id.as_deref()).as_deref() != Some(id) {
        Some("detail_mbid_mismatch_or_missing")
    } else if !identity_matches(album, detail.title.as_deref().unwrap_or_default()) {
        Some("detail_title_mismatch_or_missing")
    } else if !musicbrainz_credit_matches(artist, &detail.artist_credit) {
        Some("detail_artist_mismatch_or_missing")
    } else {
        None
    }
}

pub(super) fn log_musicbrainz_verified_fields(kind: &'static str, artist: &str, album: Option<&str>, id: &str, metadata: Option<&ExternalMetadata>) {
    info!(target: "metadata_external",
        event = "metadata_verified_record", provider = "musicbrainz", kind, artist,
        album = album.unwrap_or_default(), mbid = id,
        reason = if metadata.is_some() { "genres_found" } else { "verified_record_missing_genres" },
        genre_count = metadata.map_or(0, |metadata| metadata.genres.len()), description_supported = false,
        "Verified MusicBrainz record; this integration supplies genres and does not supply descriptions"
    );
}

fn musicbrainz_genre_metadata(genres: Option<Vec<MusicBrainzGenre>>) -> Option<ExternalMetadata> {
    let mut out = Vec::new();
    for genre in genres.unwrap_or_default() {
        let name = genre.name.trim();
        if !name.is_empty() && !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(name)) {
            // API genre names are individual labels. Do not split punctuation
            // within recognized names such as "funk / soul".
            out.push(name.to_owned());
        }
    }

    (!out.is_empty()).then(|| ExternalMetadata {
        genres: out,
        ..ExternalMetadata::default()
    })
}
