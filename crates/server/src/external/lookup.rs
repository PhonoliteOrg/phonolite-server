use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use library::AlbumSourceIdentity;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization;

use super::musicbrainz::{fetch_musicbrainz_album, fetch_musicbrainz_album_by_identity, fetch_musicbrainz_artist, MusicBrainzArtistCredit};
use super::theaudiodb::{fetch_theaudiodb_album, fetch_theaudiodb_album_by_identity, fetch_theaudiodb_artist};
use crate::{musicbrainz_rate_limit, performance};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    TheAudioDb,
    MusicBrainz,
}

#[derive(Clone, Debug)]
pub struct ExternalSource {
    pub provider: Provider,
    pub api_key: Option<String>,
    pub user_agent: Option<String>,
    pub timeout: Duration,
}

#[derive(Clone, Debug)]
pub struct ExternalConfig {
    pub sources: Vec<ExternalSource>,
}

#[derive(Clone, Debug, Default)]
pub struct ExternalMetadata {
    pub summary: Option<String>,
    pub genres: Vec<String>,
    pub logo_url: Option<String>,
    pub banner_url: Option<String>,
}

pub fn provider_from_str(value: &str) -> Option<Provider> {
    match value.trim().to_ascii_lowercase().as_str() {
        "theaudiodb" | "audio_db" | "audiodb" => Some(Provider::TheAudioDb),
        "musicbrainz" | "music_brainz" | "mb" => Some(Provider::MusicBrainz),
        _ => None,
    }
}

pub async fn fetch_artist(client: &Client, config: &ExternalConfig, artist_name: &str) -> Result<Option<ExternalMetadata>, String> {
    fetch_artist_with_policy(client, config, artist_name, None).await
}

pub async fn fetch_artist_with_policy(
    client: &Client,
    config: &ExternalConfig,
    artist_name: &str,
    policy: Option<&crate::metadata_policy::Lookup<'_>>,
) -> Result<Option<ExternalMetadata>, String> {
    if !known_artist_name(artist_name) {
        info!(target: "metadata_external",
            event = "metadata_lookup_skipped",
            kind = "artist",
            artist = artist_name,
            reason = "unknown_artist_identity"
        );
        return Ok(None);
    }

    let mut combined = ExternalMetadata::default();
    let mut found = false;
    let mut last_error: Option<String> = None;
    let results = fetch_sources(&config.sources, |source| {
        Box::pin(with_lookup(policy, source, fetch_artist_source(client, source, artist_name)))
    })
    .await;
    for (source, result) in config.sources.iter().zip(results) {
        log_source_result(source.provider, "artist", artist_name, None, &result);
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                warn!(target: "metadata_external",
                    event = "metadata_source_failed", provider = provider_name(source.provider),
                    kind = "artist", artist = artist_name, error = %err,
                    "External artist metadata source failed"
                );
                last_error = Some(err);
                continue;
            }
        };
        if let Some(metadata) = result {
            merge_metadata(&mut combined, metadata, source.provider);
            found = true;
        }
    }

    if found {
        Ok(Some(combined))
    } else if let Some(err) = last_error {
        Err(err)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
async fn fetch_album(client: &Client, config: &ExternalConfig, artist_name: &str, album_title: &str) -> Result<Option<ExternalMetadata>, String> {
    fetch_album_with_identity(client, config, artist_name, album_title, None).await
}

pub async fn fetch_album_with_identity(
    client: &Client,
    config: &ExternalConfig,
    artist_name: &str,
    album_title: &str,
    identity: Option<&AlbumSourceIdentity>,
) -> Result<Option<ExternalMetadata>, String> {
    fetch_album_with_policy(client, config, artist_name, album_title, identity, None).await
}

pub async fn fetch_album_with_policy(
    client: &Client,
    config: &ExternalConfig,
    artist_name: &str,
    album_title: &str,
    identity: Option<&AlbumSourceIdentity>,
    policy: Option<&crate::metadata_policy::Lookup<'_>>,
) -> Result<Option<ExternalMetadata>, String> {
    if !known_artist_name(artist_name) || normalized_identity(album_title).is_empty() {
        info!(target: "metadata_external",
            event = "metadata_lookup_skipped",
            kind = "album",
            artist = artist_name,
            album = album_title,
            reason = "missing_album_or_artist_identity"
        );
        return Ok(None);
    }

    let mut combined = ExternalMetadata::default();
    let mut found = false;
    let mut last_error: Option<String> = None;
    if config.sources.is_empty() {
        info!(target: "metadata_external",
            event = "metadata_lookup_skipped",
            kind = "album",
            artist = artist_name,
            album = album_title,
            reason = "no_sources"
        );
    }

    let results = fetch_sources(&config.sources, |source| {
        Box::pin(with_lookup(policy, source, async move {
            match identity {
                Some(identity) => fetch_album_source_by_identity(client, source, artist_name, album_title, identity).await,
                None => fetch_album_source(client, source, artist_name, album_title).await,
            }
        }))
    })
    .await;
    for (source, result) in config.sources.iter().zip(results) {
        log_source_result(source.provider, "album", artist_name, Some(album_title), &result);
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                warn!(target: "metadata_external",
                    event = "metadata_source_failed", provider = provider_name(source.provider),
                    kind = "album", artist = artist_name, album = album_title, error = %err,
                    "External album metadata source failed"
                );
                last_error = Some(err);
                continue;
            }
        };
        if let Some(metadata) = result {
            merge_metadata(&mut combined, metadata, source.provider);
            found = true;
        }
    }

    if found {
        info!(target: "metadata_external",
            event = "metadata_album_merge", artist = artist_name, album = album_title,
            description_present = combined.summary.is_some(), genre_count = combined.genres.len(),
            complete = combined.summary.is_some() && !combined.genres.is_empty(),
            provider_error = last_error.is_some(),
            "Combined album metadata fields; completeness here describes the response before storage"
        );

        Ok(Some(combined))
    } else if let Some(err) = last_error {
        Err(err)
    } else {
        Ok(None)
    }
}

pub(super) type SourceResult = Result<Option<ExternalMetadata>, String>;

async fn with_lookup(
    policy: Option<&crate::metadata_policy::Lookup<'_>>,
    source: &ExternalSource,
    fetch: impl Future<Output = SourceResult>,
) -> SourceResult {
    let attempt = match policy {
        Some(policy) => match policy.claim(source)? {
            Some(attempt) => Some(attempt),
            None => return Ok(None),
        },
        None => None,
    };

    let result = fetch.await;
    if let (Some(policy), Some(attempt)) = (policy, attempt) {
        let outcome = match &result {
            Ok(Some(metadata)) if !metadata.genres.is_empty() && (source.provider == Provider::MusicBrainz || metadata.summary.is_some()) => {
                "matched"
            }
            Ok(Some(_)) => "partial",
            Ok(None) => "no_usable_metadata",
            Err(_) => "request_failed",
        };
        policy.received(attempt, outcome);
    }

    result
}

fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::TheAudioDb => "theaudiodb",
        Provider::MusicBrainz => "musicbrainz",
    }
}

fn log_source_result(provider: Provider, kind: &'static str, artist: &str, album: Option<&str>, result: &SourceResult) {
    let (outcome, description_present, genre_count, logo_present, banner_present) = match result {
        Ok(Some(metadata)) => (
            "matched",
            metadata.summary.is_some(),
            metadata.genres.len(),
            metadata.logo_url.is_some(),
            metadata.banner_url.is_some(),
        ),
        Ok(None) => ("no_usable_metadata", false, 0, false, false),
        Err(_) => ("request_failed", false, 0, false, false),
    };
    info!(target: "metadata_external",
        event = "metadata_source_result",
        provider = provider_name(provider),
        kind,
        artist,
        album = album.unwrap_or_default(),
        outcome,
        description_present,
        genre_count,
        description_supported = matches!(provider, Provider::TheAudioDb),
        logo_present,
        banner_present,
        "Metadata provider outcome"
    );
}

// TheAudioDB puts its credential in the URL path. Never propagate that URL in
// reqwest errors that are displayed or written to logs.
pub(super) fn request_error(stage: &'static str, error: reqwest::Error) -> String {
    let reason = if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connection"
    } else if error.is_decode() {
        "decode"
    } else if error.is_body() {
        "response_body"
    } else {
        "request"
    };
    let error = error.without_url().to_string();
    warn!(target: "metadata_external", event = "metadata_provider_request_failed",
        stage, reason, error, "Metadata provider request could not complete");
    format!("{stage}: {reason}: {error}")
}

// Endpoint labels deliberately exclude TheAudioDB's API-key path segment and
// every provider's query string, credentials, and request/response headers.
pub(super) async fn send_provider_request(
    request: reqwest::RequestBuilder,
    provider: Provider,
    endpoint: &'static str,
) -> Result<reqwest::Response, reqwest::Error> {
    let request_id = performance::next_id();
    let started = Instant::now();
    tracing::debug!(target: "metadata_external", event = "metadata_provider_request",
        request_id, provider = provider_name(provider), endpoint, method = "GET",
        "Sending metadata provider request");
    let result = request.send().await;
    if let Ok(response) = &result {
        info!(target: "metadata_external", event = "metadata_provider_response",
            request_id, provider = provider_name(provider), endpoint,
            http_status = response.status().as_u16(),
            content_length = response.content_length(),
            elapsed_ms = performance::milliseconds(started.elapsed()),
            "Metadata provider returned HTTP response");
    } else if let Err(error) = &result {
        warn!(target: "metadata_external", event = "metadata_provider_request_failed",
            request_id, provider = provider_name(provider), endpoint, stage = "send",
            reason = if error.is_timeout() {
                "timeout"
            } else if error.is_connect() {
                "connection"
            } else if error.is_builder() {
                "request_builder"
            } else {
                "request"
            },
            http_status = error.status().map(|status| status.as_u16()),
            elapsed_ms = performance::milliseconds(started.elapsed()),
            "Metadata provider request failed before receiving a response");
    }

    result
}

// The two independent providers can overlap. Entries for the same provider
// remain sequential, and callers still merge every result in configured order.
async fn fetch_sources<'a, F>(sources: &'a [ExternalSource], fetch: F) -> Vec<SourceResult>
where
    F: Fn(&'a ExternalSource) -> BoxFuture<'a, SourceResult>,
{
    async fn fetch_provider<'a, F>(sources: &'a [ExternalSource], provider: Provider, fetch: &F) -> Vec<(usize, SourceResult)>
    where
        F: Fn(&'a ExternalSource) -> BoxFuture<'a, SourceResult>,
    {
        let mut results = Vec::new();
        for (index, source) in sources.iter().enumerate() {
            if source.provider == provider {
                results.push((index, fetch(source).await));
            }
        }

        results
    }

    let (audio_db, musicbrainz) = tokio::join!(
        fetch_provider(sources, Provider::TheAudioDb, &fetch),
        fetch_provider(sources, Provider::MusicBrainz, &fetch),
    );
    let mut results: Vec<_> = audio_db.into_iter().chain(musicbrainz).collect();
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

async fn fetch_artist_source(client: &Client, source: &ExternalSource, artist_name: &str) -> SourceResult {
    let started = performance::enabled().then(Instant::now);
    let result = match source.provider {
        Provider::TheAudioDb => fetch_theaudiodb_artist(client, source, artist_name).await,
        Provider::MusicBrainz => fetch_musicbrainz_artist(client, source, artist_name).await,
    };
    record_source_timing(source.provider, "artist", started, &result);
    result
}

async fn fetch_album_source(client: &Client, source: &ExternalSource, artist_name: &str, album_title: &str) -> SourceResult {
    let started = performance::enabled().then(Instant::now);
    let result = match source.provider {
        Provider::TheAudioDb => fetch_theaudiodb_album(client, source, artist_name, album_title).await,
        Provider::MusicBrainz => fetch_musicbrainz_album(client, source, artist_name, album_title).await,
    };
    record_source_timing(source.provider, "album", started, &result);
    result
}

async fn fetch_album_source_by_identity(
    client: &Client,
    source: &ExternalSource,
    artist_name: &str,
    album_title: &str,
    identity: &AlbumSourceIdentity,
) -> SourceResult {
    let started = performance::enabled().then(Instant::now);
    let result = match source.provider {
        Provider::TheAudioDb => fetch_theaudiodb_album_by_identity(client, source, identity).await,
        Provider::MusicBrainz => fetch_musicbrainz_album_by_identity(client, source, identity).await,
    };
    info!(target: "metadata_external",
        event = "metadata_album_identity_lookup",
        provider = provider_name(source.provider),
        artist = artist_name,
        album = album_title,
        release_group_id = identity.musicbrainz_release_group_id,
        evidence = identity.evidence,
        matched = matches!(&result, Ok(Some(_))),
        "Album metadata lookup uses a locally verified release-group identity"
    );
    record_source_timing(source.provider, "album", started, &result);
    result
}

fn record_source_timing(provider: Provider, kind: &'static str, started: Option<Instant>, result: &SourceResult) {
    let Some(started) = started else { return };

    let provider = match provider {
        Provider::TheAudioDb => "theaudiodb",
        Provider::MusicBrainz => "musicbrainz",
    };
    let outcome = match result {
        Ok(Some(_)) => "found",
        Ok(None) => "not_found",
        Err(_) => "error",
    };
    tracing::info!(
        target: "metadata_external",
        event = "metadata_source_fetch",
        provider,
        kind,
        outcome,
        elapsed_ms = performance::milliseconds(started.elapsed()),
    );
}

pub async fn test_source(client: &Client, source: &ExternalSource) -> Result<(), String> {
    match source.provider {
        Provider::TheAudioDb => {
            let api_key = source.api_key.as_deref().unwrap_or("");
            if api_key.trim().is_empty() {
                return Err("api key is required".to_string());
            }

            let url = format!("https://www.theaudiodb.com/api/v1/json/{}/search.php?s=radiohead", api_key.trim());
            let response = send_provider_request(client.get(&url).timeout(source.timeout), source.provider, "source_test")
                .await
                .map_err(|err| request_error("source_test_send", err))?;
            if response.status().is_success() {
                Ok(())
            } else {
                Err(format!("http {}", response.status()))
            }
        }
        Provider::MusicBrainz => {
            let user_agent = source.user_agent.as_deref().unwrap_or("");
            if user_agent.trim().is_empty() {
                return Err("user_agent is required".to_string());
            }

            let url = "https://musicbrainz.org/ws/2/artist/?query=artist:radiohead&fmt=json&limit=1";
            musicbrainz_rate_limit::wait_for_slot().await;
            let response = send_provider_request(
                client.get(url).timeout(source.timeout).header("User-Agent", user_agent.trim()),
                source.provider,
                "source_test",
            )
            .await
            .map_err(|err| request_error("source_test_send", err))?;
            if response.status().is_success() {
                Ok(())
            } else {
                Err(format!("http {}", response.status()))
            }
        }
    }
}

pub(super) fn collect_genres(values: &[Option<String>]) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        if let Some(value) = clean_text(value.clone()) {
            add_genre_parts(&mut out, &value);
        }
    }

    out
}

fn add_genre_parts(out: &mut Vec<String>, value: &str) {
    let value = normalize_genre_separators(value);
    for part in value.split(&[';', ',', '/', '|', '\0'][..]) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }

        if !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
}

fn normalize_genre_separators(value: &str) -> String {
    value
        .replace("&bull;", "|")
        .replace("&#8226;", "|")
        .replace("&#x2022;", "|")
        .replace("&middot;", "|")
        .replace("\u{2022}", "|")
        .replace("\u{00B7}", "|")
        .replace("\u{00E2}\u{20AC}\u{00A2}", "|")
        .replace("\u{00E2}\u{0080}\u{00A2}", "|")
        .replace("\u{00C2}\u{20AC}\u{00A2}", "|")
}

fn merge_metadata(base: &mut ExternalMetadata, incoming: ExternalMetadata, provider: Provider) {
    let prefer_summary = matches!(provider, Provider::TheAudioDb);
    let prefer_genres = matches!(provider, Provider::MusicBrainz);

    if let Some(summary) = incoming.summary {
        if prefer_summary || base.summary.is_none() {
            base.summary = Some(summary);
        }
    }

    if !incoming.genres.is_empty() {
        if prefer_genres || base.genres.is_empty() {
            base.genres = incoming.genres;
        }
    }

    if base.logo_url.is_none() {
        base.logo_url = incoming.logo_url;
    }

    if base.banner_url.is_none() {
        base.banner_url = incoming.banner_url;
    }
}

pub(super) fn album_title_candidates(title: &str) -> Vec<String> {
    crate::album_lookup::title_candidates(title)
}

fn normalized_identity(value: &str) -> String {
    let mut normalized = String::new();
    let mut separated = false;
    for ch in value.nfkc().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if separated && !normalized.is_empty() {
                normalized.push(' ');
            }

            normalized.push(ch);
            separated = false;
        } else {
            separated = true;
        }
    }

    normalized
}

fn known_artist_name(value: &str) -> bool {
    !matches!(normalized_identity(value).as_str(), "" | "unknown" | "unknown artist")
}

pub(super) fn identity_matches(expected: &str, actual: &str) -> bool {
    let expected = normalized_identity(expected);
    !expected.is_empty() && expected == normalized_identity(actual)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IdentityCheck {
    Matched,
    Missing,
    Mismatch,
}

pub(super) fn identity_check(expected: &str, actual: &str) -> IdentityCheck {
    if identity_matches(expected, actual) {
        IdentityCheck::Matched
    } else if normalized_identity(actual).is_empty() {
        IdentityCheck::Missing
    } else {
        IdentityCheck::Mismatch
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CandidateCheck {
    pub(super) artist: IdentityCheck,
    pub(super) title: Option<IdentityCheck>,
}

impl CandidateCheck {
    fn matched(self) -> bool {
        self.artist == IdentityCheck::Matched && self.title.is_none_or(|title| title == IdentityCheck::Matched)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SearchDiagnostics {
    candidates: usize,
    exact_matches: usize,
    missing_artist: usize,
    artist_mismatch: usize,
    missing_title: usize,
    title_mismatch: usize,
    rejected_samples: Vec<String>,
}

impl SearchDiagnostics {
    fn outcome(&self) -> &'static str {
        match (self.candidates, self.exact_matches) {
            (0, _) => "search_empty",
            (_, 0) => "no_verified_match",
            (_, 1) => "matched",
            _ => "ambiguous_match",
        }
    }
}

// Search ranking is not evidence of identity. Preserve the unique-match policy
// while examining all candidates so rejection counts explain the result.
fn select_unique_match<T>(items: Vec<T>, check: impl Fn(&T) -> CandidateCheck, describe: impl Fn(&T) -> String) -> (Option<T>, SearchDiagnostics) {
    let mut diagnostics = SearchDiagnostics::default();
    let mut selected = None;
    for item in items {
        diagnostics.candidates += 1;
        let identity = check(&item);
        match identity.artist {
            IdentityCheck::Missing => diagnostics.missing_artist += 1,
            IdentityCheck::Mismatch => diagnostics.artist_mismatch += 1,
            IdentityCheck::Matched => {}
        }

        match identity.title {
            Some(IdentityCheck::Missing) => diagnostics.missing_title += 1,
            Some(IdentityCheck::Mismatch) => diagnostics.title_mismatch += 1,
            _ => {}
        }

        if identity.matched() {
            diagnostics.exact_matches += 1;
            if diagnostics.exact_matches == 1 {
                selected = Some(item);
            } else {
                selected = None;
            }
        } else if diagnostics.rejected_samples.len() < 3 {
            diagnostics
                .rejected_samples
                .push(format!("{}; artist={:?}, title={:?}", describe(&item), identity.artist, identity.title));
        }
    }

    (selected, diagnostics)
}

pub(super) fn diagnosed_unique_match<T>(
    items: Vec<T>,
    provider: Provider,
    kind: &'static str,
    artist: &str,
    album: Option<&str>,
    check: impl Fn(&T) -> CandidateCheck,
    describe: impl Fn(&T) -> String,
) -> Option<T> {
    let (selected, diagnostics) = select_unique_match(items, check, describe);
    info!(target: "metadata_external",
        event = "metadata_search_result", provider = provider_name(provider), kind, artist,
        attempted_title = album.unwrap_or_default(), outcome = diagnostics.outcome(),
        candidates = diagnostics.candidates, exact_matches = diagnostics.exact_matches,
        missing_artist = diagnostics.missing_artist, artist_mismatch = diagnostics.artist_mismatch,
        missing_title = diagnostics.missing_title, title_mismatch = diagnostics.title_mismatch,
        rejected_samples = ?diagnostics.rejected_samples,
        "Metadata identity search result; a candidate can have multiple rejection reasons"
    );
    selected
}

pub(super) fn diagnostic_text(value: &str) -> String {
    let mut chars = value.chars();
    let mut bounded: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        bounded.push('…');
    }

    bounded
}

pub(super) fn musicbrainz_credit_check(expected: &str, credits: &[MusicBrainzArtistCredit]) -> IdentityCheck {
    if musicbrainz_credit_matches(expected, credits) {
        IdentityCheck::Matched
    } else if credits.iter().all(|credit| {
        normalized_identity(credit.name.as_deref().unwrap_or_default()).is_empty()
            && normalized_identity(credit.artist.as_ref().and_then(|artist| artist.name.as_deref()).unwrap_or_default()).is_empty()
    }) {
        IdentityCheck::Missing
    } else {
        IdentityCheck::Mismatch
    }
}

pub(super) fn musicbrainz_credit_display(credits: &[MusicBrainzArtistCredit]) -> String {
    // Bound work and output even if a malformed provider response has many credits.
    credits
        .iter()
        .take(8)
        .map(|credit| {
            format!(
                "credited={:?}, canonical={:?}, join={:?}",
                diagnostic_text(credit.name.as_deref().unwrap_or_default()),
                diagnostic_text(credit.artist.as_ref().and_then(|artist| artist.name.as_deref()).unwrap_or_default()),
                diagnostic_text(&credit.joinphrase)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub(super) fn musicbrainz_credit_matches(expected: &str, credits: &[MusicBrainzArtistCredit]) -> bool {
    let mut combined_credit = String::new();
    let mut combined_canonical = String::new();
    for credit in credits {
        let credited_name = credit.name.as_deref().unwrap_or_default();
        let canonical_name = credit.artist.as_ref().and_then(|artist| artist.name.as_deref()).unwrap_or(credited_name);
        if identity_matches(expected, credited_name) || identity_matches(expected, canonical_name) {
            return true;
        }

        combined_credit.push_str(credited_name);
        combined_credit.push_str(&credit.joinphrase);
        combined_canonical.push_str(canonical_name);
        combined_canonical.push_str(&credit.joinphrase);
    }

    identity_matches(expected, &combined_credit) || identity_matches(expected, &combined_canonical)
}

pub(super) fn lucene_phrase(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

pub(super) fn clean_text_field(primary: Option<String>, fields: &HashMap<String, Value>, prefix: &str) -> Option<String> {
    if let Some(value) = clean_text(primary) {
        return Some(value);
    }

    let mut keys = fields.keys().filter(|key| key.starts_with(prefix)).cloned().collect::<Vec<_>>();
    keys.sort();
    for key in keys {
        if let Some(value) = fields.get(&key).and_then(Value::as_str) {
            if let Some(value) = clean_text(Some(value.to_string())) {
                return Some(value);
            }
        }
    }

    None
}

fn clean_text(value: Option<String>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(super) fn clean_url(value: Option<String>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(super) fn url_escape(input: &str) -> String {
    let mut out = String::new();
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*byte as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }

    out
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
