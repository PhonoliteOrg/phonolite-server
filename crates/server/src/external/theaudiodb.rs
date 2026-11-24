//! Build TheAudioDB lookups and translate provider responses into metadata.

use std::collections::HashMap;

use library::AlbumSourceIdentity;
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use tracing::{info, warn};

use super::lookup::{
    album_title_candidates, clean_text_field, clean_url, collect_genres, diagnosed_unique_match, diagnostic_text, identity_check, request_error,
    send_provider_request, url_escape, CandidateCheck, SourceResult,
};
use super::musicbrainz::musicbrainz_id;
use super::{ExternalMetadata, ExternalSource, Provider};

#[derive(Deserialize)]
pub(super) struct TheAudioDbArtistResponse {
    artists: Option<Vec<TheAudioDbArtist>>,
}

impl TheAudioDbArtistResponse {
    pub(super) fn into_match(self, artist_name: &str) -> Option<TheAudioDbArtist> {
        diagnosed_unique_match(
            self.artists.unwrap_or_default(),
            Provider::TheAudioDb,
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
pub(super) struct TheAudioDbArtist {
    #[serde(rename = "strArtist")]
    name: Option<String>,
    #[serde(rename = "strBiographyEN")]
    pub(super) bio: Option<String>,
    #[serde(rename = "strGenre")]
    genre: Option<String>,
    #[serde(rename = "strStyle")]
    style: Option<String>,
    #[serde(rename = "strArtistLogo")]
    logo: Option<String>,
    #[serde(rename = "strArtistClearart")]
    clearart: Option<String>,
    #[serde(rename = "strArtistCutout")]
    cutout: Option<String>,
    #[serde(rename = "strArtistBanner")]
    banner: Option<String>,
    #[serde(rename = "strArtistThumb")]
    thumb: Option<String>,
    #[serde(rename = "strArtistWideThumb")]
    wide_thumb: Option<String>,
    #[serde(rename = "strArtistFanart")]
    fanart: Option<String>,
    #[serde(rename = "strArtistFanart2")]
    fanart2: Option<String>,
    #[serde(rename = "strArtistFanart3")]
    fanart3: Option<String>,
    #[serde(rename = "strArtistFanart4")]
    fanart4: Option<String>,
    #[serde(flatten)]
    fields: HashMap<String, Value>,
}

#[derive(Deserialize)]
pub(super) struct TheAudioDbAlbumResponse {
    album: Option<Vec<TheAudioDbAlbum>>,
}

impl TheAudioDbAlbumResponse {
    pub(super) fn into_match(self, artist_name: &str, album_title: &str) -> Option<TheAudioDbAlbum> {
        diagnosed_unique_match(
            self.album.unwrap_or_default(),
            Provider::TheAudioDb,
            "album",
            artist_name,
            Some(album_title),
            |album| CandidateCheck {
                artist: identity_check(artist_name, album.artist_name.as_deref().unwrap_or_default()),
                title: Some(identity_check(album_title, album.title.as_deref().unwrap_or_default())),
            },
            |album| {
                format!(
                    "artist={:?}, title={:?}",
                    diagnostic_text(album.artist_name.as_deref().unwrap_or_default()),
                    diagnostic_text(album.title.as_deref().unwrap_or_default())
                )
            },
        )
    }
}

#[derive(Deserialize)]
pub(super) struct TheAudioDbAlbum {
    #[serde(rename = "strArtist")]
    artist_name: Option<String>,
    #[serde(rename = "strAlbum")]
    title: Option<String>,
    #[serde(rename = "strDescriptionEN")]
    description: Option<String>,
    #[serde(rename = "strGenre")]
    pub(super) genre: Option<String>,
    #[serde(rename = "strStyle")]
    style: Option<String>,
    #[serde(flatten)]
    fields: HashMap<String, Value>,
}

pub(super) async fn fetch_theaudiodb_artist(client: &Client, source: &ExternalSource, artist_name: &str) -> Result<Option<ExternalMetadata>, String> {
    let api_key = source.api_key.as_deref().unwrap_or("").trim();
    if api_key.is_empty() {
        info!(target: "metadata_external",
            event = "metadata_source_skipped",
            provider = "theaudiodb",
            kind = "artist",
            artist = artist_name,
            reason = "missing_api_key"
        );
        return Ok(None);
    }

    let url = format!(
        "https://www.theaudiodb.com/api/v1/json/{}/search.php?s={}",
        api_key,
        url_escape(artist_name.trim())
    );
    let response = send_provider_request(client.get(&url).timeout(source.timeout), source.provider, "artist_search")
        .await
        .map_err(|err| request_error("artist_search_send", err))?;
    if !response.status().is_success() {
        return Err(format!("artist_search_http: http {}", response.status()));
    }

    let payload = response
        .json::<TheAudioDbArtistResponse>()
        .await
        .map_err(|err| request_error("artist_search_decode", err))?;
    info!(target: "metadata_external", event = "metadata_provider_response_decoded",
        provider = "theaudiodb", endpoint = "artist_search",
        records = payload.artists.as_ref().map_or(0, Vec::len),
        "Metadata provider response decoded");
    let artist = match payload.into_match(artist_name) {
        Some(artist) => artist,
        None => return Ok(None),
    };

    let summary = clean_text_field(artist.bio, &artist.fields, "strBiography");
    if summary.is_none() {
        warn!(target: "metadata_external",
            event = "metadata_fields_missing",
            provider = "theaudiodb",
            kind = "artist",
            artist = artist_name,
            reason = "matched_record_missing_description",
            "TheAudioDB verified artist has no description"
        );
    }

    let genres = collect_genres(&[artist.genre, artist.style]);
    let thumb = artist.thumb.clone();
    let logo_url = clean_url(artist.logo)
        .or_else(|| clean_url(artist.clearart))
        .or_else(|| clean_url(artist.cutout))
        .or_else(|| clean_url(thumb.clone()));
    let banner_url = clean_url(artist.fanart)
        .or_else(|| clean_url(artist.fanart2))
        .or_else(|| clean_url(artist.fanart3))
        .or_else(|| clean_url(artist.fanart4))
        .or_else(|| clean_url(artist.wide_thumb))
        .or_else(|| clean_url(artist.banner))
        .or_else(|| clean_url(thumb));

    Ok(Some(ExternalMetadata {
        summary,
        genres,
        logo_url,
        banner_url,
    }))
}

pub(super) async fn fetch_theaudiodb_album(
    client: &Client,
    source: &ExternalSource,
    artist_name: &str,
    album_title: &str,
) -> Result<Option<ExternalMetadata>, String> {
    let api_key = source.api_key.as_deref().unwrap_or("").trim();
    if api_key.is_empty() {
        info!(target: "metadata_external",
            event = "metadata_source_skipped",
            provider = "theaudiodb",
            kind = "album",
            artist = artist_name,
            album = album_title,
            reason = "missing_api_key"
        );
        return Ok(None);
    }

    let mut best = None;
    let candidates = album_title_candidates(album_title);
    info!(
        target: "metadata_external",
        event = "metadata_album_lookup",
        provider = "theaudiodb",
        artist = artist_name,
        album = album_title,
        attempted_titles = ?candidates
    );
    for (index, candidate) in candidates.iter().enumerate() {
        let metadata = fetch_theaudiodb_album_candidate(client, source, api_key, artist_name, candidate)
            .await
            .map_err(|error| format!("album_title_candidate={:?}: {error}", diagnostic_text(candidate)))?;
        info!(target: "metadata_external",
            event = "metadata_album_title_attempt",
            provider = "theaudiodb",
            artist = artist_name,
            album = album_title,
            attempted_title = candidate,
            attempt = index + 1,
            title_candidates = candidates.len(),
            matched = metadata.is_some(),
            description_present = metadata
                .as_ref()
                .is_some_and(|metadata| metadata.summary.is_some()),
            genre_count = metadata
                .as_ref()
                .map_or(0, |metadata| metadata.genres.len())
        );
        let Some(metadata) = metadata else {
            continue;
        };

        if metadata.summary.is_some() {
            return Ok(Some(metadata));
        }

        if best.is_none() {
            best = Some(metadata);
        }
    }

    log_theaudiodb_album_incomplete(artist_name, album_title, &candidates, best.as_ref());

    Ok(best)
}

pub(super) fn log_theaudiodb_album_incomplete(artist_name: &str, album_title: &str, candidates: &[String], best: Option<&ExternalMetadata>) {
    let reason = if best.is_some() {
        "matched_record_missing_description"
    } else {
        "no_verified_album_match"
    };
    warn!(target: "metadata_external",
        event = "metadata_album_lookup_incomplete", provider = "theaudiodb",
        artist = artist_name, album = album_title, reason,
        attempted_titles = ?candidates,
        "TheAudioDB album lookup could not supply a description"
    );
}

async fn fetch_theaudiodb_album_candidate(
    client: &Client,
    source: &ExternalSource,
    api_key: &str,
    artist_name: &str,
    album_title: &str,
) -> Result<Option<ExternalMetadata>, String> {
    let url = format!(
        "https://www.theaudiodb.com/api/v1/json/{}/searchalbum.php?s={}&a={}",
        api_key,
        url_escape(artist_name.trim()),
        url_escape(album_title)
    );
    let response = send_provider_request(client.get(&url).timeout(source.timeout), source.provider, "album_search")
        .await
        .map_err(|err| request_error("album_search_send", err))?;
    if !response.status().is_success() {
        return Err(format!("album_search_http: http {}", response.status()));
    }

    let payload = response
        .json::<TheAudioDbAlbumResponse>()
        .await
        .map_err(|err| request_error("album_search_decode", err))?;
    info!(target: "metadata_external", event = "metadata_provider_response_decoded",
        provider = "theaudiodb", endpoint = "album_search",
        records = payload.album.as_ref().map_or(0, Vec::len),
        "Metadata provider response decoded");
    let album = match payload.into_match(artist_name, album_title) {
        Some(album) => album,
        None => return Ok(None),
    };

    Ok(Some(theaudiodb_album_metadata(album)))
}

fn theaudiodb_album_metadata(album: TheAudioDbAlbum) -> ExternalMetadata {
    ExternalMetadata {
        summary: clean_text_field(album.description, &album.fields, "strDescription"),
        genres: collect_genres(&[album.genre, album.style]),
        logo_url: None,
        banner_url: None,
    }
}

pub(super) async fn fetch_theaudiodb_album_by_identity(client: &Client, source: &ExternalSource, identity: &AlbumSourceIdentity) -> SourceResult {
    let api_key = source.api_key.as_deref().unwrap_or("").trim();
    if api_key.is_empty() {
        return Ok(None);
    }

    let Some(group_id) = musicbrainz_id(Some(&identity.musicbrainz_release_group_id)) else {
        return Ok(None);
    };

    let url = format!("https://www.theaudiodb.com/api/v1/json/{api_key}/album-mb.php?i={group_id}");
    let response = send_provider_request(client.get(&url).timeout(source.timeout), source.provider, "album_verified_group")
        .await
        .map_err(|err| request_error("album_mbid_send", err))?;
    if !response.status().is_success() {
        return Err(format!("album_mbid_http: http {}", response.status()));
    }

    let payload = response
        .json::<TheAudioDbAlbumResponse>()
        .await
        .map_err(|err| request_error("album_mbid_decode", err))?;
    info!(target: "metadata_external", event = "metadata_provider_response_decoded",
        provider = "theaudiodb", endpoint = "album_verified_group",
        records = payload.album.as_ref().map_or(0, Vec::len),
        "Metadata provider response decoded");

    Ok(theaudiodb_album_identity_metadata(payload, &group_id))
}

pub(super) fn theaudiodb_album_identity_metadata(payload: TheAudioDbAlbumResponse, group_id: &str) -> Option<ExternalMetadata> {
    let candidates = payload.album.unwrap_or_default();
    let count = candidates.len();
    let mut matching = candidates.into_iter().filter(|album| {
        // The release programme was verified before this cross-provider lookup.
        // Billing and titles may differ (performer/composer, aliases, reissues),
        // but the provider must explicitly return that same release-group ID.
        let returned_id = album.fields.get("strMusicBrainzID").and_then(Value::as_str);
        musicbrainz_id(returned_id).as_deref() == Some(group_id)
            && album.title.as_deref().is_some_and(|v| !v.trim().is_empty())
            && album.artist_name.as_deref().is_some_and(|v| !v.trim().is_empty())
    });
    let first = matching.next();
    let ambiguous = matching.next().is_some();
    let reason = if ambiguous {
        "ambiguous_provider_group_records"
    } else if first.is_none() && count == 0 {
        "empty_provider_group_lookup"
    } else if first.is_none() {
        "provider_group_identity_mismatch_or_missing"
    } else {
        "verified_provider_group"
    };
    info!(target: "metadata_external",
        event = "metadata_provider_group_result",
        provider = "theaudiodb",
        release_group_id = group_id,
        candidates = count,
        reason
    );

    if ambiguous {
        return None;
    }

    let album = first?;
    let metadata = theaudiodb_album_metadata(album);
    info!(target: "metadata_external",
        event = "metadata_verified_record",
        provider = "theaudiodb",
        kind = "album",
        release_group_id = group_id,
        description_present = metadata.summary.is_some(),
        genre_count = metadata.genres.len(),
        reason = if metadata.summary.is_some() {
            "description_found"
        } else {
            "verified_record_missing_description"
        }
    );

    Some(metadata)
}
