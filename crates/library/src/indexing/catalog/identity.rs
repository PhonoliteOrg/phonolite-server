use common::{artist_identity_key, Track};

use super::builder::TrackDraft;
use crate::storage::KEY_SEP;

pub(super) fn canonical_artist_key(name: &str) -> String {
    artist_identity_key(name)
}

pub(super) fn unambiguous_identity(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.contains([',', ';', '\0'])
        && ![" & ", " and ", " x ", " / ", " featuring ", " feat ", " feat. ", " ft ", " ft. "]
            .iter()
            .any(|join| lower.contains(join))
}

pub(super) fn canonical_album_group_key(artist_key: &str, album_title: &str) -> String {
    let mut out = String::new();
    out.push_str(artist_key);
    out.push(KEY_SEP);
    out.push_str(&canonical_text_key(album_title));
    out
}

fn canonical_text_key(value: &str) -> String {
    artist_identity_key(value)
}

pub(super) fn clean_tag_text(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned)
}

pub(super) fn find_compatible_album_identity(identities: &[AlbumIdentity], year: Option<i32>) -> Option<usize> {
    identities.iter().position(|existing| album_years_compatible(existing.year, year))
}

fn album_years_compatible(existing: Option<i32>, incoming: Option<i32>) -> bool {
    match (existing, incoming) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

pub(super) fn merged_album_year(existing: Option<i32>, incoming: Option<i32>) -> Option<i32> {
    existing.or(incoming)
}

pub(super) fn track_identity_from_track(track: &Track, artist_credit_key: String) -> TrackIdentity {
    TrackIdentity {
        id: track.id.clone(),
        artist_id: track.artist_id.clone(),
        artist_credit_key,
        disc_no: track.disc_no,
        track_no: track.track_no,
        title_key: canonical_text_key(&track.title),
        duration_ms: track.duration_ms,
    }
}

pub(super) fn find_duplicate_track_id(identities: &[TrackIdentity], draft: &TrackDraft, artist_id: &str) -> Option<String> {
    identities
        .iter()
        .find(|existing| track_identity_matches(existing, draft, artist_id))
        .map(|existing| existing.id.clone())
}

fn track_identity_matches(existing: &TrackIdentity, draft: &TrackDraft, artist_id: &str) -> bool {
    if existing.artist_credit_key != artist_id {
        return false;
    }

    if let (Some(left), Some(right)) = (existing.track_no, draft.track_no) {
        if left != right || !disc_numbers_compatible(existing.disc_no, draft.disc_no) {
            return false;
        }
    }

    existing.title_key == canonical_text_key(&draft.title) && durations_compatible(existing.duration_ms, draft.duration_ms)
}

fn disc_numbers_compatible(existing: Option<u16>, incoming: Option<u16>) -> bool {
    match (existing, incoming) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

fn durations_compatible(existing_ms: u32, incoming_ms: u32) -> bool {
    if existing_ms == 0 || incoming_ms == 0 {
        return true;
    }

    existing_ms.abs_diff(incoming_ms) <= 5_000
}

#[derive(Debug, Clone)]
pub(super) struct AlbumIdentity {
    pub(super) id: String,
    pub(super) year: Option<i32>,
}

#[derive(Debug, Clone)]
pub(super) struct TrackIdentity {
    pub(super) id: String,
    pub(super) artist_id: String,
    pub(super) artist_credit_key: String,
    pub(super) disc_no: Option<u16>,
    pub(super) track_no: Option<u16>,
    pub(super) title_key: String,
    pub(super) duration_ms: u32,
}
