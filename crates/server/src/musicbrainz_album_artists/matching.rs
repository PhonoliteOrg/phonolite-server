use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{artist_identity_id, Album, Artist, ArtistCredit, Track};
use library::Library;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::Value;
use strsim::normalized_levenshtein;

use super::credits::{
    build_track_collaborators, collect_release_track_artists, deserialize_optional_score, release_track_count, release_year_from_release,
};
use super::discovery::{
    canonicalize_artist_list, canonicalize_artist_name, edition_titles_match, normalize_artist_display, normalize_search_text, normalize_text,
    unique_preserve_order,
};
use super::*;
use crate::shutdown::Shutdown;
use crate::{musicbrainz_http, performance};

const DEFAULT_MB_LIMIT: usize = 25;

pub(super) const CONNECTOR_ARTISTS: &[&str] = &["&", "and", "feat", "feat.", "ft", "ft.", "featuring", "with"];

const DEFAULT_ARTIST_NAME_MAP: &[(&str, &str)] = &[("ye", "Kanye West")];

#[derive(Clone, Copy, Debug)]
pub struct ResolveOptions {
    pub mb_limit: usize,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self { mb_limit: DEFAULT_MB_LIMIT }
    }
}

pub struct MusicBrainzAlbumArtistResolver<'a> {
    pub(super) client: &'a Client,
    pub(super) user_agent: &'a str,
    pub(super) timeout: Duration,
    pub(super) options: ResolveOptions,
    shutdown: Option<Shutdown>,
}

pub struct AlbumArtistResolution {
    pub artists: Vec<Artist>,
    pub source_credit_repaired: bool,
}

impl<'a> MusicBrainzAlbumArtistResolver<'a> {
    pub fn new(client: &'a Client, user_agent: &'a str, timeout: Duration, options: ResolveOptions) -> Self {
        Self {
            client,
            user_agent,
            timeout,
            options,
            shutdown: None,
        }
    }

    pub fn with_shutdown(mut self, shutdown: Shutdown) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    pub async fn resolve_album_artists(
        &self,
        library: &Library,
        album: &Album,
        tracks: &[Track],
        existing_artists: &[Artist],
    ) -> Result<Option<AlbumArtistResolution>, String> {
        if library.is_cancelled() {
            return Err("library work cancelled".into());
        }

        if self.user_agent.trim().is_empty() {
            return Ok(None);
        }

        // Enriched credits can already contain a wrong primary. Always search
        // using the locally indexed identity rather than feeding it back into
        // the provider on later sweeps.
        let mut source_album = library
            .get_local_album(&album.id)
            .map_err(|err| err.to_string())?
            .unwrap_or_else(|| album.clone());
        let mut local = build_local_album_info(&source_album, tracks.len());
        let source_credit = library.album_credits(&album.id).map_err(|err| err.to_string())?;
        local.allow_display_resolution = source_credit
            .credits
            .iter()
            .filter(|credit| credit.is_album_artist())
            .all(|credit| matches!(credit.source.as_str(), "local_tags" | "folder"));
        if local.allow_display_resolution && !source_credit.display_name.trim().is_empty() {
            local.artist_hint = source_credit.display_name;
        }

        local.track_titles = tracks.iter().map(|track| track.title.clone()).collect();
        let base_name_map = default_artist_name_map();
        let started = performance::enabled().then(Instant::now);
        let result = self.resolve_album_with_musicbrainz(&local).await;

        if library.is_cancelled() {
            return Err("library work cancelled".into());
        }

        if let Some(started) = started {
            tracing::info!(
                target: "metadata_external",
                event = "metadata_source_fetch",
                provider = "musicbrainz",
                kind = "album_artists",
                outcome = match &result {
                    Ok(Some(_)) => "found",
                    Ok(None) => "not_found",
                    Err(_) => "error",
                },
                elapsed_ms = performance::milliseconds(started.elapsed()),
            );
        }

        let resolved = match result? {
            Some(resolved) => resolved,
            None => return Ok(None),
        };

        let mut source_credit_repaired = false;
        if local.allow_display_resolution && !resolved.artist_credits.is_empty() {
            let repair_library = library.clone();
            let album_id = album.id.clone();
            let provider_credits = resolved.artist_credits.clone();
            let apply_context = crate::metadata_coordinator::ApplyContext::current();
            let repaired = blocking_work(self.shutdown.as_ref(), move || {
                repair_library.resolve_album_display_credit_with_guard(&album_id, &provider_credits, || {
                    apply_context.as_ref().map(|context| context.guard()).transpose()
                })
            })
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
            if repaired {
                source_credit_repaired = true;
                source_album = library.get_local_album(&album.id).map_err(|err| err.to_string())?.unwrap_or(source_album);
            }
        }

        // Local collaborator tags are only needed after a remote release match.
        // Unmatched albums no longer reread every audio file during this sweep.
        local.track_artists = read_local_track_artists(library, tracks, self.shutdown.as_ref()).await?;

        if library.is_cancelled() {
            return Err("library work cancelled".into());
        }

        let effective_name_map = build_effective_name_map(&base_name_map, Some(&resolved.auto_name_map));
        let album_artists = canonicalize_artist_list(&resolved.album_artists, &effective_name_map);
        let mut album_track_collaborators = Vec::with_capacity(local.track_artists.len());

        for (index, local_artist) in local.track_artists.iter().enumerate() {
            let release_artists = resolved.track_artists.get(index).cloned().unwrap_or_default();
            let collaborators = build_track_collaborators(local_artist, &album_artists, &release_artists, &effective_name_map);
            album_track_collaborators.push(collaborators);
        }

        // Only release-level billing can establish album ownership. Repeated
        // song features remain song credits, regardless of their frequency.
        let selected = unique_preserve_order(album_artists.clone());
        // A shared composer, band name, or work title cannot identify a
        // performer. A release can authenticate the existing local primary
        // without proving that its additional credits belong to these files.
        // Only add artists independently supported by the local tags, and do
        // not let remote alias maps manufacture that supporting evidence.
        let selected = locally_supported_artists(&selected, &source_album, &local.track_artists, &base_name_map);
        let selected = rank_selected_album_artists(&selected, &local.track_artists, &album_track_collaborators, &effective_name_map);
        if selected.is_empty() {
            return Ok(None);
        }

        let artists = materialize_artists(&selected, existing_artists, &effective_name_map);
        let artists = preserve_local_primary(artists, &source_album, existing_artists, &effective_name_map);
        if artists.is_empty() {
            Ok(None)
        } else {
            Ok(Some(AlbumArtistResolution {
                artists,
                source_credit_repaired,
            }))
        }
    }

    async fn resolve_album_with_musicbrainz(&self, local: &LocalAlbumInfo) -> Result<Option<ResolvedRelease>, String> {
        if !usable_artist_hint(&local.artist_hint) {
            return Ok(None);
        }

        let mut diagnostics = ReleaseMatchDiagnostics::default();
        for query in build_release_queries(Some(local.artist_hint.as_str()), local.album_hint.as_str()) {
            let candidates = self.search_releases(query.as_str(), self.options.mb_limit).await?;
            let best = best_matching_release_with_diagnostics(
                local,
                &candidates,
                |release_id| async move { self.fetch_release(&release_id).await },
                &mut diagnostics,
            )
            .await;
            if let Some(release) = best {
                return Ok(Some(ResolvedRelease {
                    album_artists: collect_release_artists(&release),
                    artist_credits: if release_tracks_align(local, &release) {
                        provider_artist_credits(&release)
                    } else {
                        Vec::new()
                    },
                    // Equal counts alone do not identify corresponding tracks.
                    track_artists: if release_tracks_align(local, &release) {
                        collect_release_track_artists(&release)
                    } else {
                        Vec::new()
                    },
                    auto_name_map: infer_name_map_from_release(&release),
                }));
            }
        }

        tracing::info!(target: "metadata_external",
            provider = "musicbrainz",
            kind = "album_artists",
            album = %local.album_hint,
            artist = %local.artist_hint,
            candidates = diagnostics.candidates,
            reasons = %diagnostics.summary(),
            "MusicBrainz album-artist candidates did not establish the local release identity"
        );

        Ok(None)
    }

    async fn search_releases(&self, query: &str, limit: usize) -> Result<Vec<ReleaseSearchCandidate>, String> {
        if query.is_empty() {
            return Ok(Vec::new());
        }

        let url = Url::parse_with_params(
            "https://musicbrainz.org/ws/2/release",
            &[("query", query), ("fmt", "json"), ("limit", limit.to_string().as_str())],
        )
        .map_err(|err| err.to_string())?;
        let payload: ReleaseSearchResponse = musicbrainz_http::get_json(self.client, url.as_str(), self.user_agent, self.timeout).await?;

        Ok(payload.releases)
    }

    async fn fetch_release(&self, release_id: &str) -> Result<ReleaseDetail, String> {
        let url = Url::parse_with_params(
            &format!("https://musicbrainz.org/ws/2/release/{release_id}"),
            &[("fmt", "json"), ("inc", "recordings+artist-credits")],
        )
        .map_err(|err| err.to_string())?;
        musicbrainz_http::get_json(self.client, url.as_str(), self.user_agent, self.timeout).await
    }
}

#[derive(Clone, Debug)]
pub(super) struct LocalAlbumInfo {
    pub(super) allow_display_resolution: bool,
    pub(super) album_hint: String,
    pub(super) artist_hint: String,
    pub(super) local_artist_names: Vec<String>,
    pub(super) year_hint: Option<i32>,
    pub(super) track_artists: Vec<String>,
    pub(super) track_titles: Vec<String>,
    pub(super) track_count: usize,
}

#[derive(Clone, Debug)]
struct ResolvedRelease {
    artist_credits: Vec<ArtistCredit>,
    album_artists: Vec<String>,
    track_artists: Vec<Vec<String>>,
    auto_name_map: HashMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
struct ReleaseSearchResponse {
    #[serde(default)]
    releases: Vec<ReleaseSearchCandidate>,
}

#[derive(Clone, Debug, Deserialize)]
struct ReleaseSearchCandidate {
    id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_score")]
    score: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ReleaseDetail {
    title: Option<String>,
    pub(super) date: Option<String>,
    #[serde(rename = "artist-credit")]
    pub(super) artist_credit: Option<Vec<Value>>,
    #[serde(default)]
    pub(super) media: Vec<ReleaseMedium>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ReleaseMedium {
    #[serde(rename = "track-count")]
    pub(super) track_count: Option<usize>,
    #[serde(default)]
    pub(super) tracks: Vec<ReleaseTrack>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ReleaseTrack {
    pub(super) title: Option<String>,
    #[serde(rename = "artist-credit")]
    pub(super) artist_credit: Option<Vec<Value>>,
    pub(super) recording: Option<ReleaseRecording>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ReleaseRecording {
    pub(super) title: Option<String>,
    #[serde(rename = "artist-credit")]
    pub(super) artist_credit: Option<Vec<Value>>,
}

async fn read_local_track_artists(library: &Library, tracks: &[Track], shutdown: Option<&Shutdown>) -> Result<Vec<String>, String> {
    if library.is_cancelled() {
        return Err("library work cancelled".into());
    }

    let cancellation = library.cancellation_flag();
    let paths: Vec<Option<PathBuf>> = tracks.iter().map(|track| library.resolve_relpath(&track.file_relpath)).collect();
    blocking_work(shutdown, move || {
        let mut artists = Vec::with_capacity(paths.len());
        for path in paths {
            if cancellation.load(std::sync::atomic::Ordering::Acquire) {
                return Err("library work cancelled".to_owned());
            }

            artists.push(
                path.and_then(|path| crate::workers::read_tags_blocking(&path, &cancellation).ok())
                    .and_then(|tag| tag.artist.or(tag.album_artist))
                    .unwrap_or_default(),
            );
        }

        if cancellation.load(std::sync::atomic::Ordering::Acquire) {
            return Err("library work cancelled".to_owned());
        }

        Ok(artists)
    })
    .await
    .map_err(|err| err.to_string())?
}

fn blocking_work<F, R>(shutdown: Option<&Shutdown>, work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match shutdown {
        Some(shutdown) => shutdown.spawn_blocking(work),
        None => tokio::task::spawn_blocking(work),
    }
}

fn build_local_album_info(album: &Album, track_count: usize) -> LocalAlbumInfo {
    let artist_hint = album
        .artist_names
        .first()
        .cloned()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            let display = album.artist_display_name();
            if display.trim().is_empty() {
                None
            } else {
                Some(display)
            }
        })
        .unwrap_or_else(|| "Unknown Artist".to_string());

    LocalAlbumInfo {
        allow_display_resolution: false,
        album_hint: album.title.clone(),
        artist_hint,
        local_artist_names: album.artist_names.clone(),
        year_hint: album.year,
        track_artists: Vec::new(),
        track_titles: Vec::new(),
        track_count,
    }
}

fn default_artist_name_map() -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (alias, canonical) in DEFAULT_ARTIST_NAME_MAP {
        out.insert(dedupe_key(alias), normalize_artist_display(canonical));
    }

    out
}

fn locally_supported_artists(
    selected: &[String],
    source_album: &Album,
    local_track_artists: &[String],
    local_name_map: &HashMap<String, String>,
) -> Vec<String> {
    let supported = source_album
        .artist_names
        .iter()
        .chain(local_track_artists)
        // Repeated artist tag fields are joined with semicolons by the tag
        // reader. Slashes, commas, ampersands and "and" can be part of one
        // artist's name and must not authenticate separate remote artists.
        .flat_map(|value| value.split([';', '\0']))
        .map(|name| dedupe_key(&canonicalize_artist_name(name, local_name_map)))
        .filter(|key| !key.is_empty())
        .collect::<HashSet<_>>();
    selected
        .iter()
        .filter(|name| supported.contains(&dedupe_key(&canonicalize_artist_name(name, local_name_map))))
        .cloned()
        .collect()
}

fn preserve_local_primary(
    mut artists: Vec<Artist>,
    source_album: &Album,
    existing_artists: &[Artist],
    name_map: &HashMap<String, String>,
) -> Vec<Artist> {
    let Some(name) = source_album.artist_names.first() else {
        return artists;
    };

    let local_key = dedupe_key(&canonicalize_artist_name(name, name_map));
    artists.retain(|artist| artist.id != source_album.artist_id && dedupe_key(&canonicalize_artist_name(&artist.name, name_map)) != local_key);
    let primary = existing_artists
        .iter()
        .find(|artist| artist.id == source_album.artist_id)
        .cloned()
        .map(|artist| Artist {
            name: name.clone(),
            ..artist
        })
        .unwrap_or_else(|| Artist {
            id: source_album.artist_id.clone(),
            name: name.clone(),
            genres: Vec::new(),
            summary: None,
            logo_ref: None,
            banner_ref: None,
        });
    artists.insert(0, primary);
    artists
}

fn build_effective_name_map(base_map: &HashMap<String, String>, auto_map: Option<&HashMap<String, String>>) -> HashMap<String, String> {
    let mut effective = base_map.clone();
    let Some(auto_map) = auto_map else {
        return effective;
    };

    for (alias_raw, mapped_name) in auto_map {
        let alias_key = dedupe_key(alias_raw);
        if alias_key.is_empty() || effective.contains_key(&alias_key) {
            continue;
        }

        let resolved = canonicalize_artist_name(mapped_name, base_map);
        let resolved_key = dedupe_key(&resolved);
        if resolved.is_empty() || resolved_key.is_empty() || resolved_key == alias_key {
            continue;
        }

        effective.insert(alias_key, resolved);
    }

    effective
}

fn materialize_artists(selected_names: &[String], existing_artists: &[Artist], name_map: &HashMap<String, String>) -> Vec<Artist> {
    let mut existing_by_id = HashMap::new();
    let mut existing_lookup = HashMap::new();
    for artist in existing_artists {
        existing_by_id.insert(artist.id.clone(), artist.clone());
        let canonical = canonicalize_artist_name(&artist.name, name_map);
        let key = dedupe_key(&canonical);
        if key.is_empty() {
            continue;
        }

        existing_lookup.entry(key).or_insert_with(|| artist.clone());
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for name in selected_names {
        let canonical = canonicalize_artist_name(name, name_map);
        let key = dedupe_key(&canonical);
        if key.is_empty() || !seen.insert(key.clone()) {
            continue;
        }

        let canonical_id = artist_identity_id(canonical.as_str());
        if let Some(existing) = existing_by_id.get(&canonical_id) {
            let mut artist = existing.clone();
            artist.name = canonical;
            out.push(artist);
            continue;
        }

        let mut artist = existing_lookup.get(&key).cloned().unwrap_or(Artist {
            id: canonical_id.clone(),
            name: canonical.clone(),
            genres: Vec::new(),
            summary: None,
            logo_ref: None,
            banner_ref: None,
        });
        artist.id = canonical_id.clone();
        artist.name = canonical;

        existing_by_id.insert(canonical_id, artist.clone());
        existing_lookup.insert(key, artist.clone());
        out.push(artist);
    }

    out
}

fn ratio(left: &str, right: &str) -> f64 {
    let left = normalize_text(left);
    let right = normalize_text(right);
    if left.is_empty() && right.is_empty() {
        return 1.0;
    }

    if left.is_empty() || right.is_empty() {
        return 0.0;
    }

    normalized_levenshtein(&left, &right)
}

pub(super) fn usable_artist_hint(name: &str) -> bool {
    let key = normalize_search_text(name);
    !key.is_empty() && !matches!(key.as_str(), "unknown" | "unknown artist" | "various" | "various artists")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReleaseIdentityRejection {
    TitleMismatch,
    UnusableLocalArtist,
    MissingArtistCredits,
    MissingArtistIds,
    TracklistMismatch,
    ArtistMismatch,
}

impl ReleaseIdentityRejection {
    fn description(self) -> &'static str {
        match self {
            Self::TitleMismatch => "title mismatch",
            Self::UnusableLocalArtist => "unusable local artist",
            Self::MissingArtistCredits => "missing artist credits",
            Self::MissingArtistIds => "missing structured artist IDs",
            Self::TracklistMismatch => "track count, titles or order mismatch",
            Self::ArtistMismatch => "artist identities not supported locally",
        }
    }
}

#[derive(Default)]
struct ReleaseMatchDiagnostics {
    candidates: usize,
    detail_failures: usize,
    missing_release_ids: usize,
    rejections: HashMap<&'static str, usize>,
}

impl ReleaseMatchDiagnostics {
    fn reject(&mut self, rejection: ReleaseIdentityRejection) {
        *self.rejections.entry(rejection.description()).or_default() += 1;
    }

    fn summary(&self) -> String {
        if self.candidates == 0 {
            return "no search candidates".to_owned();
        }

        let mut counts = self.rejections.clone();
        if self.detail_failures > 0 {
            counts.insert("release detail fetch failed", self.detail_failures);
        }

        if self.missing_release_ids > 0 {
            counts.insert("missing release IDs", self.missing_release_ids);
        }

        let mut entries = counts.into_iter().collect::<Vec<_>>();
        entries.sort_unstable_by_key(|(reason, _)| *reason);
        entries
            .into_iter()
            .map(|(reason, count)| format!("{reason}: {count}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn edition_artist_credits_supported(local: &LocalAlbumInfo, provider_credits: &[ArtistCredit]) -> bool {
    if provider_credits.is_empty() {
        return false;
    }

    if local.allow_display_resolution && library::resolve_display_credit(&local.artist_hint, provider_credits).is_some() {
        return true;
    }

    // Names already established by explicit local credits are independent
    // evidence. Do not split punctuation or introduce remote-inferred aliases
    // here: either can manufacture support for an unmentioned collaborator.
    let name_map = default_artist_name_map();
    let local_names = local
        .local_artist_names
        .iter()
        .map(|name| dedupe_key(&canonicalize_artist_name(name, &name_map)))
        .filter(|key| !key.is_empty())
        .collect::<HashSet<_>>();
    if local_names.is_empty() {
        return false;
    }

    let mut covered = HashMap::new();
    let mut identified = HashMap::new();
    for credit in provider_credits {
        let matches = [&credit.name, &credit.credited_name]
            .into_iter()
            .map(|name| dedupe_key(&canonicalize_artist_name(name, &name_map)))
            .filter(|key| local_names.contains(key))
            .collect::<HashSet<_>>();
        if matches.len() != 1 {
            return false;
        }

        let local_key = matches.into_iter().next().unwrap();
        if covered
            .insert(local_key.clone(), credit.artist_id.clone())
            .is_some_and(|previous_id| previous_id != credit.artist_id)
            || identified
                .insert(credit.artist_id.clone(), local_key.clone())
                .is_some_and(|previous_key| previous_key != local_key)
        {
            return false;
        }
    }

    covered.len() == local_names.len()
}

pub(super) fn release_identity_rejection(local: &LocalAlbumInfo, release: &ReleaseDetail) -> Option<ReleaseIdentityRejection> {
    let title_key = normalize_search_text(&local.album_hint);
    let remote_title = release.title.as_deref().unwrap_or_default();
    let exact_title = title_key == normalize_search_text(remote_title);
    if title_key.is_empty() || (!exact_title && !edition_titles_match(&local.album_hint, remote_title)) {
        return Some(ReleaseIdentityRejection::TitleMismatch);
    }

    if !usable_artist_hint(&local.artist_hint) {
        return Some(ReleaseIdentityRejection::UnusableLocalArtist);
    }

    let Some(credits) = release.artist_credit.as_deref().filter(|credits| !credits.is_empty()) else {
        return Some(ReleaseIdentityRejection::MissingArtistCredits);
    };

    if !exact_title {
        let provider_credits = provider_artist_credits(release);
        if provider_credits.is_empty() {
            return Some(ReleaseIdentityRejection::MissingArtistIds);
        }

        if !release_tracks_align(local, release) {
            return Some(ReleaseIdentityRejection::TracklistMismatch);
        }

        return (!edition_artist_credits_supported(local, &provider_credits)).then_some(ReleaseIdentityRejection::ArtistMismatch);
    }

    // Search relevance is not identity evidence. In particular, classical
    // releases often share a work title, year and track count across performers.
    // Accept only the credited name, canonical name, or full joint credit;
    // never use fuzzy artist similarity to change an album's attribution.
    // Track aliases cannot authenticate a release artist. A shared or
    // conflicting track alias must never remap the trusted local identity.
    let release_credit_only = ReleaseDetail {
        media: Vec::new(),
        ..release.clone()
    };
    let name_map = build_effective_name_map(&default_artist_name_map(), Some(&infer_name_map_from_release(&release_credit_only)));
    let local_key = normalize_search_text(&canonicalize_artist_name(&local.artist_hint, &name_map));
    let mut full_credit = String::new();
    let mut matched = false;
    for credit in credits {
        let credited = credit.as_str().or_else(|| credit.get("name").and_then(Value::as_str));
        let canonical = credit.get("artist").and_then(|artist| artist.get("name")).and_then(Value::as_str);
        for name in credited.into_iter().chain(canonical) {
            if normalize_search_text(&canonicalize_artist_name(name, &name_map)) == local_key {
                matched = true;
            }
        }

        if let Some(name) = credited.or(canonical) {
            full_credit.push_str(name);
        }

        if let Some(joinphrase) = credit.get("joinphrase").and_then(Value::as_str) {
            full_credit.push_str(joinphrase);
        }
    }

    if matched || normalize_search_text(&full_credit) == local_key {
        return None;
    }

    if local.allow_display_resolution {
        let provider_credits = provider_artist_credits(release);
        if provider_credits.is_empty() {
            return Some(ReleaseIdentityRejection::MissingArtistIds);
        }

        if library::resolve_display_credit(&local.artist_hint, &provider_credits).is_some() {
            return (!release_tracks_align(local, release)).then_some(ReleaseIdentityRejection::TracklistMismatch);
        }
    }

    Some(ReleaseIdentityRejection::ArtistMismatch)
}

#[cfg(test)]
fn release_matches_local_identity(local: &LocalAlbumInfo, release: &ReleaseDetail) -> bool {
    release_identity_rejection(local, release).is_none()
}

fn candidate_score(local: &LocalAlbumInfo, candidate: &ReleaseSearchCandidate, release: &ReleaseDetail) -> f64 {
    let mb_score_raw = candidate.score.unwrap_or(0.0);
    let mb_score = mb_score_raw.min(100.0) / 10.0;
    let title_score = 40.0 * ratio(local.album_hint.as_str(), release.title.as_deref().unwrap_or(""));

    let mut year_score = 0.0;
    if let (Some(local_year), Some(release_year)) = (local.year_hint, release_year_from_release(release)) {
        if local_year == release_year {
            year_score = 20.0;
        } else if (local_year - release_year).abs() <= 2 {
            year_score = 10.0;
        }
    }

    let mut count_score = 0.0;
    let remote_tracks = release_track_count(release);
    if local.track_count > 0 && remote_tracks > 0 {
        let diff = (local.track_count as f64 - remote_tracks as f64).abs();
        let max_count = local.track_count.max(remote_tracks) as f64;
        count_score = 30.0 * (1.0 - (diff / max_count));
    }

    mb_score + title_score + year_score + count_score.clamp(0.0, 30.0)
}

fn candidate_score_upper_bound(local: &LocalAlbumInfo, candidate: &ReleaseSearchCandidate) -> f64 {
    candidate.score.unwrap_or(0.0).min(100.0) / 10.0
        + 40.0 // A perfect title match.
        + if local.year_hint.is_some() { 20.0 } else { 0.0 }
        + if local.track_count > 0 { 30.0 } else { 0.0 }
}

#[cfg(test)]
async fn best_matching_release<F, Fut>(local: &LocalAlbumInfo, candidates: &[ReleaseSearchCandidate], fetch: F) -> Option<ReleaseDetail>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<ReleaseDetail, String>>,
{
    best_matching_release_with_diagnostics(local, candidates, fetch, &mut ReleaseMatchDiagnostics::default()).await
}

async fn best_matching_release_with_diagnostics<F, Fut>(
    local: &LocalAlbumInfo,
    candidates: &[ReleaseSearchCandidate],
    mut fetch: F,
    diagnostics: &mut ReleaseMatchDiagnostics,
) -> Option<ReleaseDetail>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<ReleaseDetail, String>>,
{
    let mut best_score = -1.0f64;
    let mut best = None;
    let mut fetched = HashMap::new();
    for candidate in candidates {
        diagnostics.candidates += 1;
        let Some(release_id) = candidate.id.as_deref() else {
            diagnostics.missing_release_ids += 1;
            continue;
        };

        // Equal scores retain the first candidate, matching the original search
        // order. A detail request cannot change that when its best possible
        // score is no better. A perfect first result skips the remaining 24
        // requests at the default search limit.
        if candidate_score_upper_bound(local, candidate) <= best_score {
            continue;
        }

        let release = match fetched.get(release_id) {
            Some(release) => release,
            None => {
                let Ok(release) = fetch(release_id.to_owned()).await else {
                    diagnostics.detail_failures += 1;
                    // Failed requests are not cached: a duplicate candidate may
                    // still succeed if the provider recovers later in this pass.
                    continue;
                };

                fetched.insert(release_id.to_owned(), release);
                &fetched[release_id]
            }
        };
        if let Some(rejection) = release_identity_rejection(local, release) {
            diagnostics.reject(rejection);
            continue;
        }

        let score = candidate_score(local, candidate, release);
        if score > best_score {
            best_score = score;
            best = Some(release.clone());
        }
    }

    best
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
