use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use common::ArtistCredit;
use regex::Regex;
use serde_json::Value;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

use super::super::discovery::normalize_search_text;
use super::identity::{artist_supported, provider_credits, IdentityContext, ProgrammeTrack};
use super::*;
use crate::album_lookup;

fn fold(value: &str) -> String {
    let plain: String = value.nfkd().filter(|c| !is_combining_mark(*c)).collect();
    normalize_search_text(&plain)
}

fn strip_track_labels(value: &str) -> String {
    static LABEL: OnceLock<Regex> = OnceLock::new();
    let re = LABEL.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)\s*\((?:(?:\d{4}\s+)?(?:digital\s+)?remaster(?:ed)?|explicit|"#,
            r#"album(?:\s+version(?:\s+\(explicit\))?)?|digital\s+version)\)\s*$"#
        ))
        .unwrap()
    });
    let mut title = value.trim().to_owned();
    for _ in 0..4 {
        let stripped = re.replace(&title, "").trim().to_owned();
        if stripped == title {
            break;
        }

        title = stripped;
    }

    title
}

fn track_key(value: &str) -> String {
    album_lookup::release_title_key(&strip_track_labels(value))
}

fn material_versions(value: &str) -> BTreeSet<String> {
    static VERSION: OnceLock<Regex> = OnceLock::new();
    let re = VERSION.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)\b(live|remix|mix|acoustic|instrumental|demo|"#,
            r#"rerecorded|re recorded|extended|radio edit|mono|stereo)\b"#
        ))
        .unwrap()
    });
    re.find_iter(&fold(value)).map(|v| v.as_str().to_owned()).collect()
}

fn duration_matches(local: &ProgrammeTrack, remote: &ProgrammeTrack) -> bool {
    local.duration_ms > 0 && remote.duration_ms > 0 && local.duration_ms.abs_diff(remote.duration_ms) <= 3000
}

fn default_single_key(value: &str) -> String {
    // An omitted default single label is only compatible with a duration-backed
    // full programme. Never erase 12-inch, remix, live or extended distinctions.
    static SINGLE: OnceLock<Regex> = OnceLock::new();
    let re = SINGLE.get_or_init(|| Regex::new(r#"(?i)\s*\(7\s*["″\u{2033}]?\s*(?:inch\s+)?version\)\s*$"#).unwrap());
    track_key(&re.replace(&strip_track_labels(value), ""))
}

fn classical_parts(value: &str) -> Option<(BTreeSet<String>, Option<String>)> {
    static CATALOGUE: OnceLock<Regex> = OnceLock::new();
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    static MOVEMENT: OnceLock<Regex> = OnceLock::new();
    let text = fold(value);
    let catalogue = CATALOGUE.get_or_init(|| Regex::new(r"\b(rv|op|bwv|k|hob)\s+(\d+[a-z]?)\b").unwrap());
    let number = NUMBER.get_or_init(|| Regex::new(r"\bno\s+(\d+)\b").unwrap());
    let movement = MOVEMENT.get_or_init(|| Regex::new(r"(?i):\s*([ivx]+)\s*[.:(]").unwrap());
    let mut parts = BTreeSet::new();
    for found in catalogue.captures_iter(&text) {
        parts.insert(format!("{}:{}", &found[1], &found[2]));
        if &found[1] == "op" {
            if let Some(no) = number.captures(&text[found.get(0)?.end()..]) {
                parts.insert(format!("op-number:{}", &no[1]));
            }
        }
    }

    if parts.is_empty() {
        return None;
    }

    let movement = movement.captures(value).map(|m| m[1].to_ascii_lowercase());

    Some((parts, movement))
}

fn classical_track_matches(local: &str, remote: &str) -> bool {
    if !material_versions(local).is_empty() || !material_versions(remote).is_empty() {
        return false;
    }

    match (classical_parts(local), classical_parts(remote)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn programme_track_matches(local: &ProgrammeTrack, remote: &ProgrammeTrack) -> bool {
    if !duration_matches(local, remote) || material_versions(&local.title) != material_versions(&remote.title) {
        return false;
    }

    if normalize_search_text(&local.title) == normalize_search_text(&remote.title) {
        return true;
    }

    track_key(&local.title) == track_key(&remote.title)
        || default_single_key(&local.title) == default_single_key(&remote.title)
        || classical_track_matches(&local.title, &remote.title)
}

fn remote_tracks(release: &Value) -> Option<Vec<ProgrammeTrack>> {
    let media = release.get("media")?.as_array()?;
    let mut result = Vec::new();
    for (disc_index, medium) in media.iter().enumerate() {
        let tracks = medium.get("tracks")?.as_array()?;
        if medium
            .get("track-count")
            .and_then(Value::as_u64)
            .is_some_and(|n| n as usize != tracks.len())
        {
            return None;
        }

        for (index, track) in tracks.iter().enumerate() {
            let recording = track.get("recording").unwrap_or(&Value::Null);
            let title = track.get("title").or_else(|| recording.get("title"))?.as_str()?.trim();
            if title.is_empty() {
                return None;
            }

            result.push(ProgrammeTrack {
                title: title.into(),
                duration_ms: track
                    .get("length")
                    .or_else(|| recording.get("length"))
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0),
                disc: Some(
                    medium
                        .get("position")
                        .and_then(Value::as_u64)
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or((disc_index + 1) as u16),
                ),
                position: Some(
                    track
                        .get("position")
                        .and_then(Value::as_u64)
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or((index + 1) as u16),
                ),
            });
        }
    }

    (!result.is_empty()).then_some(result)
}

pub(super) fn has_classical_programme(local: &IdentityContext) -> bool {
    !local.tracks.is_empty() && local.tracks.iter().filter(|t| classical_parts(&t.title).is_some()).count() * 5 >= local.tracks.len() * 4
}

fn classical_title_supported(local: &IdentityContext, credits: &[ArtistCredit]) -> bool {
    if !has_classical_programme(local) {
        return false;
    }

    let Some((composer, _)) = local.title.split_once(':') else {
        return false;
    };

    let key = fold(composer);
    if key.is_empty() {
        return false;
    }

    credits.iter().any(|credit| {
        [&credit.name, &credit.credited_name].iter().any(|name| {
            let remote = fold(name);
            remote == key || remote.ends_with(&format!(" {key}"))
        })
    })
}

pub(super) fn validate_programme(local: &IdentityContext, release: &Value) -> Result<AlbumIdentityEvidence, &'static str> {
    let credits = provider_credits(release).ok_or("missing or conflicting structured artist IDs")?;
    if !artist_supported(local, &credits) {
        return Err("local performer or complete display credit not supported");
    }

    let title = release.get("title").and_then(Value::as_str).unwrap_or_default();
    let title_equivalent = album_lookup::titles_equivalent(&local.title, title);

    if material_versions(&local.title) != material_versions(title) {
        return Err("material album version mismatch");
    }

    let classical = classical_title_supported(local, &credits);
    if !title_equivalent && !classical {
        return Err("album title mismatch");
    }

    let remote = remote_tracks(release).ok_or("missing or incomplete remote programme")?;

    if local.tracks.is_empty() {
        return Err("no local programme evidence");
    }

    let strict = local.tracks.len() == remote.len()
        && local
            .tracks
            .iter()
            .zip(&remote)
            .all(|(a, b)| normalize_search_text(&a.title) == normalize_search_text(&b.title));

    if local.tracks.len() == remote.len() && local.tracks.iter().zip(&remote).all(|(a, b)| programme_track_matches(a, b)) {
        // A classical work-only discovery requires every duration, not merely
        // repeated opus titles shared by many performances.
        if !title_equivalent && !local.tracks.iter().zip(&remote).all(|(a, b)| duration_matches(a, b)) {
            return Err("classical duration evidence missing or conflicting");
        }

        return Ok(AlbumIdentityEvidence {
            match_kind: if strict {
                "complete_ordered_titles"
            } else if classical {
                "complete_classical_programme"
            } else {
                "complete_duration_backed_programme"
            }
            .into(),
            local_track_count: local.tracks.len(),
            remote_track_count: remote.len(),
            matched_track_count: local.tracks.len(),
            strict_credit_eligible: strict,
        });
    }

    // A small explicitly numbered gap is different from an expanded local
    // edition with absent provider bonus tracks. All local files must match.
    if title_equivalent && remote.len() > local.tracks.len() && remote.len() - local.tracks.len() <= 3 && local.tracks.len() * 5 >= remote.len() * 4 {
        let mut used = HashSet::new();
        let mut previous = None;
        let all = local.tracks.iter().all(|track| {
            let Some(position) = track.position else {
                return false;
            };

            let disc = track.disc.unwrap_or(1);
            let matches: Vec<_> = remote
                .iter()
                .enumerate()
                .filter(|(_, t)| t.position == Some(position) && t.disc == Some(disc))
                .collect();
            if matches.len() != 1 {
                return false;
            }

            let (index, remote_track) = matches[0];
            if previous.is_some_and(|p| index <= p)
                || !used.insert(index)
                || !duration_matches(track, remote_track)
                || !programme_track_matches(track, remote_track)
            {
                return false;
            }

            previous = Some(index);
            true
        });
        if all {
            return Ok(AlbumIdentityEvidence {
                match_kind: "numbered_duration_backed_subset".into(),
                local_track_count: local.tracks.len(),
                remote_track_count: remote.len(),
                matched_track_count: local.tracks.len(),
                strict_credit_eligible: false,
            });
        }
    }

    Err("track programme, order, version or duration mismatch")
}
