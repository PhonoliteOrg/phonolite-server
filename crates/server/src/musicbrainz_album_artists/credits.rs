use std::collections::{HashMap, HashSet};

use common::ArtistCredit;
use serde::Deserialize;
use serde_json::Value;

use super::discovery::{
    canonicalize_artist_list, canonicalize_artist_name, extract_credit_names, has_alnum, is_connector, normalize_artist_display,
    normalize_search_text, split_artist_string, unique_preserve_order,
};
use super::*;

pub(super) fn collect_release_artists(release: &ReleaseDetail) -> Vec<String> {
    extract_credit_names(release.artist_credit.as_deref())
}

pub(super) fn provider_artist_credits(release: &ReleaseDetail) -> Vec<ArtistCredit> {
    let mut result = Vec::new();
    for value in release.artist_credit.as_deref().unwrap_or_default() {
        let Some(artist) = value.get("artist") else {
            return Vec::new();
        };
        let Some(id) = artist.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
            return Vec::new();
        };

        let Some(name) = artist.get("name").and_then(Value::as_str).filter(|name| !name.trim().is_empty()) else {
            return Vec::new();
        };

        result.push(ArtistCredit {
            artist_id: id.to_owned(),
            name: name.to_owned(),
            credited_name: value.get("name").and_then(Value::as_str).unwrap_or(name).to_owned(),
            role: "album_artist".into(),
            join_phrase: value.get("joinphrase").and_then(Value::as_str).unwrap_or_default().to_owned(),
            source: "musicbrainz".into(),
        });
    }

    result
}

pub(super) fn release_year_from_release(release: &ReleaseDetail) -> Option<i32> {
    release.date.as_deref().and_then(parse_year)
}

pub(super) fn release_track_count(release: &ReleaseDetail) -> usize {
    release
        .media
        .iter()
        .map(|medium| {
            if !medium.tracks.is_empty() {
                medium.tracks.len()
            } else {
                medium.track_count.unwrap_or(0)
            }
        })
        .sum()
}

pub(super) fn collect_release_track_artists(release: &ReleaseDetail) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for medium in &release.media {
        for track in &medium.tracks {
            let mut names = Vec::new();
            names.extend(extract_credit_names(track.artist_credit.as_deref()));
            if let Some(recording) = &track.recording {
                names.extend(extract_credit_names(recording.artist_credit.as_deref()));
            }

            out.push(unique_preserve_order(names));
        }
    }

    out
}

pub(super) fn release_tracks_align(local: &LocalAlbumInfo, release: &ReleaseDetail) -> bool {
    let remote: Vec<_> = release.media.iter().flat_map(|medium| &medium.tracks).collect();
    !local.track_titles.is_empty()
        && local.track_titles.len() == remote.len()
        && local.track_titles.iter().zip(remote).all(|(title, track)| {
            let key = normalize_search_text(title);
            let remote_title = track
                .title
                .as_deref()
                .or_else(|| track.recording.as_ref().and_then(|recording| recording.title.as_deref()));
            !key.is_empty() && key == normalize_search_text(remote_title.unwrap_or_default())
        })
}

pub(super) fn infer_name_map_from_release(release: &ReleaseDetail) -> HashMap<String, String> {
    let mut alias_counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut canonical_counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut display_names: HashMap<(String, String), String> = HashMap::new();

    let mut harvest_credit = |credit: Option<&[Value]>| {
        let Some(credit) = credit else {
            return;
        };

        for item in credit {
            let Some(object) = item.as_object() else {
                continue;
            };
            let Some(artist) = object.get("artist").and_then(Value::as_object) else {
                continue;
            };

            let artist_id = artist.get("id").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if artist_id.is_empty() {
                continue;
            }

            if let Some(credited_name) = object.get("name").and_then(Value::as_str) {
                add_alias_name(
                    &mut alias_counts,
                    &mut canonical_counts,
                    &mut display_names,
                    &artist_id,
                    credited_name,
                    false,
                );
            }

            if let Some(artist_name) = artist.get("name").and_then(Value::as_str) {
                add_alias_name(
                    &mut alias_counts,
                    &mut canonical_counts,
                    &mut display_names,
                    &artist_id,
                    artist_name,
                    true,
                );
            }
        }
    };

    harvest_credit(release.artist_credit.as_deref());
    for medium in &release.media {
        for track in &medium.tracks {
            harvest_credit(track.artist_credit.as_deref());
            if let Some(recording) = &track.recording {
                harvest_credit(recording.artist_credit.as_deref());
            }
        }
    }

    let mut inferred = HashMap::new();
    let mut ambiguous = HashSet::new();
    for (artist_id, aliases) in alias_counts {
        let pool = canonical_counts.get(&artist_id).unwrap_or(&aliases);
        let Some((canonical_key, _)) = pool.iter().max_by(|left, right| left.1.cmp(right.1).then_with(|| right.0.cmp(left.0))) else {
            continue;
        };
        let Some(canonical_name) = display_names.get(&(artist_id.clone(), canonical_key.clone())).cloned() else {
            continue;
        };

        for alias_key in aliases.keys() {
            if inferred
                .get(alias_key)
                .is_some_and(|name: &String| dedupe_key(name) != dedupe_key(&canonical_name))
            {
                ambiguous.insert(alias_key.clone());
            }

            inferred.insert(alias_key.clone(), canonical_name.clone());
        }
    }

    inferred.retain(|alias, _| !ambiguous.contains(alias));
    inferred
}

fn add_alias_name(
    alias_counts: &mut HashMap<String, HashMap<String, usize>>,
    canonical_counts: &mut HashMap<String, HashMap<String, usize>>,
    display_names: &mut HashMap<(String, String), String>,
    artist_id: &str,
    raw_name: &str,
    canonical: bool,
) {
    let cleaned = normalize_artist_display(raw_name);
    if cleaned.is_empty() || !has_alnum(&cleaned) || is_connector(&cleaned) {
        return;
    }

    let key = dedupe_key(&cleaned);
    if key.is_empty() {
        return;
    }

    alias_counts
        .entry(artist_id.to_string())
        .or_default()
        .entry(key.clone())
        .and_modify(|count| *count += 1)
        .or_insert(1);
    display_names.insert((artist_id.to_string(), key.clone()), cleaned);

    if canonical {
        canonical_counts
            .entry(artist_id.to_string())
            .or_default()
            .entry(key)
            .and_modify(|count| *count += 1)
            .or_insert(1);
    }
}

pub(super) fn build_track_collaborators(
    local_artist: &str,
    album_artists: &[String],
    release_artists: &[String],
    name_map: &HashMap<String, String>,
) -> Vec<String> {
    let album_canonical = canonicalize_artist_list(album_artists, name_map);
    let release_canonical = canonicalize_artist_list(release_artists, name_map);
    if !release_canonical.is_empty() {
        return unique_preserve_order(album_canonical.into_iter().chain(release_canonical).collect::<Vec<_>>());
    }

    if !album_canonical.is_empty() {
        return album_canonical;
    }

    if local_artist.trim().is_empty() {
        return Vec::new();
    }

    canonicalize_artist_list(&split_artist_string(local_artist), name_map)
}

pub(super) fn rank_selected_album_artists(
    selected: &[String],
    local_track_artists: &[String],
    track_collaborators: &[Vec<String>],
    name_map: &HashMap<String, String>,
) -> Vec<String> {
    if selected.len() <= 1 {
        return unique_preserve_order(selected.to_vec());
    }

    let mut local_counts = HashMap::<String, usize>::new();
    for local_artist in local_track_artists {
        for name in local_track_artist_candidates(local_artist, name_map) {
            let key = dedupe_key(&name);
            if key.is_empty() {
                continue;
            }

            local_counts.entry(key).and_modify(|count| *count += 1).or_insert(1);
        }
    }

    let mut collaborator_counts = HashMap::<String, usize>::new();
    for names in track_collaborators {
        for name in unique_preserve_order(names.clone()) {
            let key = dedupe_key(&name);
            if key.is_empty() {
                continue;
            }

            collaborator_counts.entry(key).and_modify(|count| *count += 1).or_insert(1);
        }
    }

    let mut ranked = selected.iter().enumerate().map(|(index, name)| (index, name.clone())).collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        let left_key = dedupe_key(&left.1);
        let right_key = dedupe_key(&right.1);
        local_counts
            .get(&right_key)
            .copied()
            .unwrap_or(0)
            .cmp(&local_counts.get(&left_key).copied().unwrap_or(0))
            .then_with(|| {
                collaborator_counts
                    .get(&right_key)
                    .copied()
                    .unwrap_or(0)
                    .cmp(&collaborator_counts.get(&left_key).copied().unwrap_or(0))
            })
            .then_with(|| left.0.cmp(&right.0))
    });

    unique_preserve_order(ranked.into_iter().map(|(_, name)| name).collect())
}

fn local_track_artist_candidates(local_artist: &str, name_map: &HashMap<String, String>) -> Vec<String> {
    let split = split_artist_string(local_artist);
    let canonical = canonicalize_artist_list(&split, name_map);
    if !canonical.is_empty() {
        return canonical;
    }

    let single = canonicalize_artist_name(local_artist, name_map);
    let key = dedupe_key(&single);
    if single.is_empty() || key.is_empty() || !has_alnum(&single) || is_connector(&single) {
        Vec::new()
    } else {
        vec![single]
    }
}

fn parse_year(value: &str) -> Option<i32> {
    let mut digits = String::new();
    for ch in value.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);

            if digits.len() == 4 {
                break;
            }
        } else if !digits.is_empty() {
            break;
        }
    }

    if digits.len() == 4 {
        digits.parse().ok()
    } else {
        None
    }
}

pub(super) fn deserialize_optional_score<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    let score = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.parse::<f64>().ok(),
        _ => None,
    };

    Ok(score)
}
