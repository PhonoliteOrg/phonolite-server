use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{Album, ArtistCredit, Track};
use library::Library;
use parking_lot::Mutex;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::super::discovery::{normalize_search_text, query_term, unique_preserve_order};
use super::super::matching::{release_identity_rejection, usable_artist_hint};
use super::super::MusicBrainzAlbumArtistResolver;
use super::programme::{has_classical_programme, validate_programme};
use crate::{album_lookup, musicbrainz_http};

const MAX_SEARCHES: usize = 12;
const MAX_RELEASE_DETAILS: usize = 12;
const MAX_GROUP_BROWSES: usize = 4;
const MAX_GROUP_DETAILS: usize = 8;
const CACHE_LIMIT: usize = 256;
const CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_CACHED_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlbumIdentityEvidence {
    pub match_kind: String,
    pub local_track_count: usize,
    pub remote_track_count: usize,
    pub matched_track_count: usize,
    pub strict_credit_eligible: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerifiedAlbumIdentity {
    pub release_id: String,
    pub release_group_id: String,
    pub release_title: String,
    pub canonical_title: String,
    pub credited_artists: Vec<ArtistCredit>,
    pub release_artist_credits: Vec<ArtistCredit>,
    pub genres: Vec<String>,
    pub evidence: AlbumIdentityEvidence,
    pub source_fingerprint: String,
}

#[derive(Clone, Debug)]
pub enum AlbumIdentityOutcome {
    Verified(VerifiedAlbumIdentity),
    NoMatch,
    Ambiguous,
}

impl VerifiedAlbumIdentity {
    pub fn to_source_identity(&self) -> library::AlbumSourceIdentity {
        library::AlbumSourceIdentity {
            schema_version: library::ALBUM_SOURCE_IDENTITY_SCHEMA_VERSION,
            context_fingerprint: self.source_fingerprint.clone(),
            musicbrainz_release_id: self.release_id.clone(),
            musicbrainz_release_group_id: self.release_group_id.clone(),
            canonical_title: self.canonical_title.clone(),
            artist_names: self.credited_artists.iter().map(|c| c.credited_name.clone()).collect(),
            artist_ids: self.credited_artists.iter().map(|c| c.artist_id.clone()).collect(),
            verified_at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
                .unwrap_or(1),
            evidence: serde_json::to_string(&self.evidence).unwrap_or_else(|_| self.evidence.match_kind.clone()),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ProgrammeTrack {
    pub(super) title: String,
    pub(super) duration_ms: u32,
    pub(super) disc: Option<u16>,
    pub(super) position: Option<u16>,
}

#[derive(Clone, Debug)]
pub(super) struct IdentityContext {
    pub(super) title: String,
    names: Vec<String>,
    display: String,
    allow_display_resolution: bool,
    discovery_names: Vec<String>,
    pub(super) tracks: Vec<ProgrammeTrack>,
    fingerprint: String,
}

fn source_context(library: &Library, album: &Album, tracks: &[Track]) -> Result<IdentityContext, String> {
    let source = library
        .get_local_album(&album.id)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| album.clone());
    let credits = library.raw_album_credits(&album.id).map_err(|e| e.to_string())?;
    // Only explicitly structured local identities are independent name lists.
    // An unstructured display is kept whole and must resolve completely against
    // provider IDs. Prior display repairs must not manufacture trusted names.
    let structured_names: Vec<_> = credits
        .credits
        .iter()
        .filter(|c| c.is_album_artist() && c.source == "local_tags_structured")
        .map(|c| c.name.clone())
        .collect();
    let display = if credits.display_name.trim().is_empty() {
        source.artist_display_name()
    } else {
        credits.display_name.clone()
    };
    let mut names = if structured_names.is_empty() {
        vec![display.clone()]
    } else {
        structured_names.clone()
    };
    let mut discovery_names = names.clone();
    let mut composer_names = Vec::new();
    let mut track_credit_context = Vec::new();
    for track in tracks {
        let mut credit = library.raw_track_credits(&track.id).map_err(|e| e.to_string())?;
        credit
            .credits
            .retain(|c| matches!(c.source.as_str(), "local_tags" | "local_tags_structured" | "folder"));
        for item in &credit.credits {
            if item.role == "composer" {
                composer_names.push(item.name.clone());
            } else if matches!(item.role.as_str(), "track_artist" | "album_artist") {
                if item.source == "local_tags_structured" {
                    discovery_names.push(item.name.clone());
                }
            }
        }

        if !credit.display_name.trim().is_empty() {
            discovery_names.push(credit.display_name.clone());
        }

        track_credit_context.push(credit);
    }

    for credit in &credits.credits {
        if credit.role == "composer" && matches!(credit.source.as_str(), "local_tags" | "local_tags_structured" | "folder") {
            composer_names.push(credit.name.clone());
        }
    }

    // A consistent original song performer is independent evidence for
    // classical folders billed primarily to a composer. Features are excluded.
    let mut independent_performer = None;
    if let Some(first) = track_credit_context.first().filter(|c| !c.display_name.trim().is_empty()) {
        if track_credit_context
            .iter()
            .all(|c| c.display_name == first.display_name && c.credits.iter().any(|v| v.role == "track_artist"))
        {
            names.push(first.display_name.clone());
            independent_performer = Some(normalize_search_text(&first.display_name));
        }
    }

    retain_independent_performers(&mut names, &composer_names, independent_performer.as_deref());
    names = unique_preserve_order(names);
    discovery_names = unique_preserve_order(discovery_names);
    composer_names = unique_preserve_order(composer_names);
    let fingerprint_payload = json!({
        "policy": 1,
        "title": source.title,
        "year": source.year,
        "original_album_display": display,
        "structured_album_names": structured_names,
        "local_contributors": composer_names,
        "original_track_credits": track_credit_context.iter().map(|c| json!({
            "display": c.display_name,
            "structured_names": c.credits.iter()
                .filter(|v| v.source == "local_tags_structured")
                .map(|v| (&v.role, &v.name)).collect::<Vec<_>>(),
            "local_contributors": c.credits.iter()
                .filter(|v| !v.is_billed_artist())
                .map(|v| (&v.role, &v.name)).collect::<Vec<_>>()
        })).collect::<Vec<_>>(),
        "tracks": tracks.iter().map(|t| (&t.title, t.duration_ms, t.disc_no, t.track_no)).collect::<Vec<_>>()
    });
    let fingerprint = blake3::hash(fingerprint_payload.to_string().as_bytes()).to_hex().to_string();

    Ok(IdentityContext {
        title: source.title,
        names,
        display,
        allow_display_resolution: credits
            .credits
            .iter()
            .filter(|c| c.is_album_artist())
            .all(|c| matches!(c.source.as_str(), "local_tags" | "folder")),
        discovery_names,
        tracks: tracks
            .iter()
            .map(|t| ProgrammeTrack {
                title: t.title.clone(),
                duration_ms: t.duration_ms,
                disc: t.disc_no,
                position: t.track_no,
            })
            .collect(),
        fingerprint,
    })
}

fn retain_independent_performers(names: &mut Vec<String>, composers: &[String], performer_key: Option<&str>) {
    names.retain(|name| {
        let name = normalize_search_text(name);
        performer_key == Some(name.as_str())
            || !composers.iter().any(|composer| {
                let composer = normalize_search_text(composer);
                name == composer || composer.ends_with(&format!(" {name}"))
            })
    });
}

/// Cache keys follow raw source identity and programme evidence, never metadata
/// previously returned by a provider. Library I/O errors are retained as errors.
pub fn identity_source_fingerprint(library: &Library, album: &Album, tracks: &[Track]) -> Result<String, String> {
    Ok(source_context(library, album, tracks)?.fingerprint)
}

struct CachedPayload {
    at: Instant,
    value: Value,
    bytes: usize,
}

fn payload_cache() -> &'static Mutex<HashMap<String, CachedPayload>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedPayload>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(in super::super) async fn cached_json(resolver: &MusicBrainzAlbumArtistResolver<'_>, url: &str) -> Result<Value, String> {
    if let Some(value) = payload_cache()
        .lock()
        .get(url)
        .filter(|v| v.at.elapsed() < CACHE_TTL)
        .map(|v| v.value.clone())
    {
        return Ok(value);
    }

    // Only successful public payloads are cached. Failures remain retryable and
    // all actual requests use the shared global pacing/retry policy.
    let value: Value = musicbrainz_http::get_json(resolver.client, url, resolver.user_agent, resolver.timeout).await?;
    let bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
    if bytes > MAX_CACHED_PAYLOAD_BYTES {
        return Ok(value);
    }

    let mut cache = payload_cache().lock();
    cache.retain(|_, v| v.at.elapsed() < CACHE_TTL);
    while cache.len() >= CACHE_LIMIT || cache.values().map(|entry| entry.bytes).sum::<usize>() + bytes > MAX_CACHE_BYTES {
        if let Some(oldest) = cache.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone()) {
            cache.remove(&oldest);
        } else {
            break;
        }
    }

    cache.insert(
        url.to_owned(),
        CachedPayload {
            at: Instant::now(),
            value: value.clone(),
            bytes,
        },
    );

    Ok(value)
}

pub(super) async fn get(resolver: &MusicBrainzAlbumArtistResolver<'_>, path: &str, params: &[(&str, String)]) -> Result<Value, String> {
    let url = Url::parse_with_params(&format!("https://musicbrainz.org/ws/2/{path}"), params).map_err(|e| e.to_string())?;
    cached_json(resolver, url.as_str()).await
}

fn public_id(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

pub(super) fn provider_credits(payload: &Value) -> Option<Vec<ArtistCredit>> {
    let values = payload.get("artist-credit")?.as_array()?;
    if values.is_empty() {
        return None;
    }

    let mut credits = Vec::new();
    let mut aliases = HashMap::new();
    for value in values {
        let artist = value.get("artist")?;
        let id = artist.get("id")?.as_str()?;
        let name = artist.get("name")?.as_str()?.trim();
        let credited_name = value.get("name").and_then(Value::as_str).unwrap_or(name).trim();
        if !public_id(id) || name.is_empty() || credited_name.is_empty() {
            return None;
        }

        for label in [name, credited_name] {
            let key = normalize_search_text(label);
            if aliases.insert(key, id).is_some_and(|previous| previous != id) {
                return None;
            }
        }

        credits.push(ArtistCredit {
            artist_id: id.to_owned(),
            name: name.to_owned(),
            credited_name: credited_name.to_owned(),
            role: "album_artist".into(),
            join_phrase: value.get("joinphrase").and_then(Value::as_str).unwrap_or_default().into(),
            source: "musicbrainz".into(),
        });
    }

    Some(credits)
}

pub(super) fn artist_supported(local: &IdentityContext, credits: &[ArtistCredit]) -> bool {
    let local_names: HashSet<_> = local.names.iter().map(|v| normalize_search_text(v)).filter(|v| !v.is_empty()).collect();
    let direct = credits.iter().any(|c| {
        [&c.name, &c.credited_name]
            .iter()
            .any(|n| local_names.contains(&normalize_search_text(n)))
    });
    direct || (!local.names.is_empty() && local.allow_display_resolution && library::resolve_display_credit(&local.display, credits).is_some())
}

fn artist_clause(local: &IdentityContext) -> Option<String> {
    let names: Vec<_> = local
        .discovery_names
        .iter()
        .flat_map(|name| album_lookup::artist_name_variants(name))
        .filter(|name| usable_artist_hint(name))
        .take(8)
        .filter_map(|name| query_term("artist", &name))
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(format!("({})", names.join(" OR ")))
    }
}

fn discovery_titles(local: &IdentityContext) -> Vec<String> {
    let variants = album_lookup::title_candidates(&local.title);
    let mut titles = vec![local.title.clone()];
    let base = album_lookup::strip_release_qualifiers(&local.title);
    if !base.is_empty() && !titles.contains(&base) {
        titles.push(base.clone());
    }

    if has_classical_programme(local) {
        if let Some((_, work)) = base.split_once(':') {
            let work = work.trim().to_owned();
            if !work.is_empty() && !titles.contains(&work) {
                titles.push(work);
            }
        }
    }

    for variant in variants {
        if !titles.contains(&variant) && titles.len() < 4 {
            titles.push(variant);
        }
    }

    titles.truncate(4);
    titles
}

fn queries(local: &IdentityContext) -> Vec<(bool, String)> {
    let Some(artist) = artist_clause(local) else {
        return Vec::new();
    };

    let titles = discovery_titles(local);
    let mut result = Vec::new();
    // Reserve each title a count-constrained release, uncounted release and
    // group stage. A title variant cannot consume the entire fallback budget.
    for title in &titles {
        if let Some(title) = query_term("release", title) {
            result.push((false, format!("{title} AND {artist} AND tracks:{}", local.tracks.len())));
        }

        if let Some(title) = query_term("release", title) {
            result.push((false, format!("{title} AND {artist}")));
        }

        if let Some(title) = query_term("releasegroup", title) {
            result.push((true, format!("{title} AND {artist}")));
        }
    }

    result.truncate(MAX_SEARCHES);
    result
}

fn candidate_track_count(release: &Value) -> usize {
    release
        .get("track-count")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .or_else(|| {
            release
                .get("media")
                .and_then(Value::as_array)
                .map(|m| m.iter().filter_map(|v| v.get("track-count").and_then(Value::as_u64)).sum::<u64>() as usize)
        })
        .unwrap_or(0)
}

fn group_payload_agrees(left: &Value, right: &Value) -> bool {
    left.get("id") == right.get("id")
        && left
            .get("title")
            .and_then(Value::as_str)
            .zip(right.get("title").and_then(Value::as_str))
            .is_some_and(|(a, b)| normalize_search_text(a) == normalize_search_text(b))
        && provider_credits(left)
            .zip(provider_credits(right))
            .is_some_and(|(a, b)| a.iter().map(|c| &c.artist_id).eq(b.iter().map(|c| &c.artist_id)))
}

fn group_is_bound(release: &Value, group: &Value, canonical_redirect_verified: bool) -> bool {
    let Some(embedded) = release.get("release-group") else {
        return false;
    };

    let same_id = embedded.get("id") == group.get("id");
    let titles_agree = embedded
        .get("title")
        .and_then(Value::as_str)
        .zip(group.get("title").and_then(Value::as_str))
        .is_some_and(|(a, b)| normalize_search_text(a) == normalize_search_text(b))
        || (canonical_redirect_verified
            && embedded
                .get("title")
                .and_then(Value::as_str)
                .zip(release.get("title").and_then(Value::as_str))
                .is_some_and(|(a, b)| album_lookup::titles_equivalent(a, b)));
    let credits_agree = if embedded.get("artist-credit").is_some() {
        provider_credits(embedded)
            .zip(provider_credits(group))
            .is_some_and(|(a, b)| a.iter().map(|c| &c.artist_id).eq(b.iter().map(|c| &c.artist_id)))
    } else {
        true
    };
    (same_id || canonical_redirect_verified) && titles_agree && credits_agree
}

async fn identity_from_release(
    resolver: &MusicBrainzAlbumArtistResolver<'_>,
    local: &IdentityContext,
    release: &Value,
    group_lookups: &mut HashSet<String>,
    group_budget_exhausted: &mut bool,
) -> Result<Option<VerifiedAlbumIdentity>, String> {
    let mut evidence = match validate_programme(local, release) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };

    let Some(release_id) = release.get("id").and_then(Value::as_str).filter(|id| public_id(id)) else {
        return Ok(None);
    };

    let Some(group_id) = release
        .get("release-group")
        .and_then(|g| g.get("id"))
        .and_then(Value::as_str)
        .filter(|id| public_id(id))
    else {
        return Ok(None);
    };

    if !group_lookups.contains(group_id) {
        if group_lookups.len() >= MAX_GROUP_DETAILS {
            *group_budget_exhausted = true;
            return Ok(None);
        }

        group_lookups.insert(group_id.to_owned());
    }

    let group = get(
        resolver,
        &format!("release-group/{group_id}"),
        &[("fmt", "json".into()), ("inc", "genres+artist-credits".into())],
    )
    .await?;
    let Some(canonical_group_id) = group.get("id").and_then(Value::as_str).filter(|id| public_id(id)) else {
        return Ok(None);
    };

    let redirect_verified = if canonical_group_id == group_id {
        false
    } else {
        if !group_lookups.contains(canonical_group_id) {
            if group_lookups.len() >= MAX_GROUP_DETAILS {
                *group_budget_exhausted = true;
                return Ok(None);
            }

            group_lookups.insert(canonical_group_id.to_owned());
        }

        let canonical = get(
            resolver,
            &format!("release-group/{canonical_group_id}"),
            &[("fmt", "json".into()), ("inc", "genres+artist-credits".into())],
        )
        .await?;
        group_payload_agrees(&group, &canonical)
    };
    if !group_is_bound(release, &group, redirect_verified) {
        return Ok(None);
    }

    let Some(credited_artists) = provider_credits(&group) else {
        return Ok(None);
    };

    if !artist_supported(local, &credited_artists) {
        return Ok(None);
    }

    let Some(canonical_title) = group.get("title").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) else {
        return Ok(None);
    };

    // Metadata programme evidence never loosens the original credit-repair
    // contract. Keep that eligibility distinct in the shared result.
    let legacy_local = super::super::LocalAlbumInfo {
        allow_display_resolution: local.allow_display_resolution,
        album_hint: local.title.clone(),
        artist_hint: local.display.clone(),
        local_artist_names: local.names.clone(),
        year_hint: None,
        track_artists: Vec::new(),
        track_titles: local.tracks.iter().map(|t| t.title.clone()).collect(),
        track_count: local.tracks.len(),
    };
    evidence.strict_credit_eligible = evidence.strict_credit_eligible
        && serde_json::from_value::<super::super::ReleaseDetail>(release.clone())
            .ok()
            .is_some_and(|remote| release_identity_rejection(&legacy_local, &remote).is_none());
    let genres = group
        .get("genres")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|g| g.get("name").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .collect();

    Ok(Some(VerifiedAlbumIdentity {
        release_id: release_id.into(),
        release_group_id: canonical_group_id.into(),
        release_title: release.get("title").and_then(Value::as_str).unwrap_or_default().into(),
        canonical_title: canonical_title.into(),
        credited_artists,
        release_artist_credits: provider_credits(release).unwrap_or_default(),
        genres,
        evidence,
        source_fingerprint: local.fingerprint.clone(),
    }))
}

impl MusicBrainzAlbumArtistResolver<'_> {
    /// Keep known ambiguity distinct so callers can suppress less specific
    /// provider fallback instead of hiding conflicting verified programmes.
    pub async fn resolve_album_identity_outcome(&self, library: &Library, album: &Album, tracks: &[Track]) -> Result<AlbumIdentityOutcome, String> {
        if self.user_agent.trim().is_empty() {
            return Ok(AlbumIdentityOutcome::NoMatch);
        }

        let local = source_context(library, album, tracks)?;
        if local.tracks.is_empty() || local.names.is_empty() {
            return Ok(AlbumIdentityOutcome::NoMatch);
        }

        let mut seen_releases = HashSet::new();
        let mut seen_groups = HashSet::new();
        let mut detail_count = 0;
        let mut verified = HashMap::<String, VerifiedAlbumIdentity>::new();
        let mut truncated = false;
        let mut unexamined_candidates = 0usize;
        let mut group_lookups = HashSet::new();
        let mut group_budget_exhausted = false;
        let mut rejections = HashMap::<&'static str, usize>::new();
        for (group_search, query) in queries(&local) {
            let path = if group_search { "release-group" } else { "release" };
            let payload = get(
                self,
                path,
                &[
                    ("query", query.clone()),
                    ("fmt", "json".into()),
                    ("limit", self.options.mb_limit.clamp(1, 100).to_string()),
                ],
            )
            .await?;
            let field = if group_search { "release-groups" } else { "releases" };
            let mut candidates = payload.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
            let returned_candidates = candidates.len();
            let provider_count = payload.get("count").and_then(Value::as_u64).unwrap_or(returned_candidates as u64);
            if provider_count > returned_candidates as u64 {
                truncated = true;
            }

            candidates.sort_by_key(|c| {
                (
                    usize::from(candidate_track_count(c) != local.tracks.len()),
                    usize::from(!album_lookup::titles_equivalent(
                        &local.title,
                        c.get("title").and_then(Value::as_str).unwrap_or_default(),
                    )),
                )
            });
            let mut programmes = Vec::new();
            if group_search {
                for group in candidates {
                    let Some(id) = group.get("id").and_then(Value::as_str).filter(|id| public_id(id)) else {
                        continue;
                    };

                    let Some(credits) = provider_credits(&group) else {
                        continue;
                    };

                    if !artist_supported(&local, &credits) {
                        continue;
                    }

                    if seen_groups.contains(id) {
                        continue;
                    }

                    if seen_groups.len() >= MAX_GROUP_BROWSES {
                        truncated = true;
                        unexamined_candidates += 1;
                        continue;
                    }

                    seen_groups.insert(id.to_owned());
                    let browse = get(
                        self,
                        "release",
                        &[
                            ("release-group", id.into()),
                            ("fmt", "json".into()),
                            ("inc", "recordings+artist-credits+release-groups".into()),
                            ("limit", "100".into()),
                        ],
                    )
                    .await?;
                    if browse
                        .get("release-count")
                        .and_then(Value::as_u64)
                        .is_some_and(|count| count > browse.get("releases").and_then(Value::as_array).map(|r| r.len()).unwrap_or(0) as u64)
                    {
                        truncated = true;
                    }

                    for programme in browse.get("releases").and_then(Value::as_array).into_iter().flatten() {
                        if programme.get("release-group").and_then(|g| g.get("id")).and_then(Value::as_str) != Some(id) {
                            *rejections.entry("browsed release did not belong to requested group").or_default() += 1;
                            continue;
                        }

                        programmes.push(programme.clone());
                    }
                }
            } else {
                let mut stage_details = 0;
                for candidate in candidates {
                    let Some(id) = candidate.get("id").and_then(Value::as_str).filter(|id| public_id(id)) else {
                        continue;
                    };

                    if let Some(credits) = provider_credits(&candidate) {
                        if !artist_supported(&local, &credits) {
                            continue;
                        }
                    }

                    if seen_releases.contains(id) {
                        continue;
                    }

                    if detail_count >= MAX_RELEASE_DETAILS || stage_details >= 3 {
                        truncated = true;
                        unexamined_candidates += 1;
                        continue;
                    }

                    seen_releases.insert(id.to_owned());
                    // Search credits and programme counts are discovery hints;
                    // the lookup payload supplies identity evidence.
                    detail_count += 1;
                    stage_details += 1;
                    let detail = get(
                        self,
                        &format!("release/{id}"),
                        &[("fmt", "json".into()), ("inc", "recordings+artist-credits+release-groups".into())],
                    )
                    .await?;
                    if detail.get("id").and_then(Value::as_str) != Some(id) {
                        *rejections.entry("release lookup ID did not match the discovery candidate").or_default() += 1;
                        continue;
                    }

                    programmes.push(detail);
                }
            }

            for programme in programmes {
                match validate_programme(&local, &programme) {
                    Ok(_) => {
                        if let Some(identity) =
                            identity_from_release(self, &local, &programme, &mut group_lookups, &mut group_budget_exhausted).await?
                        {
                            verified
                                .entry(identity.release_group_id.clone())
                                .and_modify(|previous| {
                                    if identity.evidence.strict_credit_eligible && !previous.evidence.strict_credit_eligible {
                                        *previous = identity.clone();
                                    }
                                })
                                .or_insert(identity);
                        }
                    }
                    Err(reason) => {
                        *rejections.entry(reason).or_default() += 1;
                    }
                }
            }

            tracing::info!(
                target: "metadata_external",
                provider = "musicbrainz",
                kind = "album_identity",
                album_id = %album.id,
                album = %local.title,
                search_query = %query,
                returned_candidates,
                provider_count,
                truncated,
                unexamined_candidates,
                verified_groups = verified.len(),
                release_detail_requests = detail_count,
                group_browses = seen_groups.len(),
                "MusicBrainz album identity discovery stage completed"
            );

            if verified.len() > 1 {
                tracing::info!(
                    target: "metadata_external",
                    provider = "musicbrainz",
                    kind = "album_identity",
                    album_id = %album.id,
                    reason = "ambiguous_verified_programmes",
                    group_count = verified.len(),
                    "MusicBrainz album identity was not selected"
                );
                return Ok(AlbumIdentityOutcome::Ambiguous);
            }
        }

        truncated |= group_budget_exhausted;

        if group_budget_exhausted {
            tracing::info!(
                target: "metadata_external",
                provider = "musicbrainz",
                kind = "album_identity",
                album_id = %album.id,
                reason = "group_detail_budget_exhausted_without_unique_identity",
                group_details = group_lookups.len(),
                "MusicBrainz album identity remains inconclusive"
            );
            return Ok(AlbumIdentityOutcome::NoMatch);
        }

        if let Some(identity) = verified.into_values().next() {
            tracing::info!(
                target: "metadata_external",
                provider = "musicbrainz",
                kind = "album_identity",
                album_id = %album.id,
                release_id = %identity.release_id,
                release_group_id = %identity.release_group_id,
                evidence = %identity.evidence.match_kind,
                truncated,
                unexamined_candidates,
                "MusicBrainz album group identity verified against local programme within the bounded search"
            );
            return Ok(AlbumIdentityOutcome::Verified(identity));
        }

        let mut reasons: Vec<_> = rejections.into_iter().collect();
        reasons.sort_unstable_by_key(|(reason, _)| *reason);
        tracing::info!(
            target: "metadata_external",
            provider = "musicbrainz",
            kind = "album_identity",
            album_id = %album.id,
            album = %local.title,
            reason = if truncated {
                "search_budget_exhausted_without_verified_identity"
            } else {
                "no_verified_programme"
            },
            truncated,
            unexamined_candidates,
            rejection_counts = ?reasons,
            release_detail_requests = detail_count,
            group_browses = seen_groups.len(),
            "MusicBrainz album identity was not selected"
        );

        Ok(AlbumIdentityOutcome::NoMatch)
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
