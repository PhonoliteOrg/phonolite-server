use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;

use common::{artist_identity_key, Album, Artist, ArtistCredits};
use redb::{Database, ReadableTable, TableDefinition};
use serde::Deserialize;

use super::scan::LOCAL_ARTISTS;
use super::*;
use crate::normalization::merge_genres;
use crate::storage::{decode_value, prefix_key, ALBUMS_TABLE, ALBUM_CREDITS_TABLE, ALBUM_TRACKS_TABLE, ARTISTS_TABLE, EXTERNAL_ATTEMPTS_TABLE};
use crate::{LibraryError, LibraryRoot};

type SourceRecord<T> = (String, T, Vec<u8>);

#[derive(Default)]
pub(super) struct InvalidatedSources {
    artists: HashSet<String>,
    albums: HashSet<String>,
    album_artists: HashSet<String>,
}

pub(super) fn source_records<T: for<'de> Deserialize<'de>>(
    db: &Database,
    definition: TableDefinition<&str, &[u8]>,
    cancellation: &AtomicBool,
) -> Result<Vec<SourceRecord<T>>, LibraryError> {
    let read = db.begin_read()?;
    let table = read.open_table(definition)?;
    let records = table
        .iter()?
        .map(|entry| {
            crate::check_cancelled(cancellation)?;
            let (key, value) = entry?;
            let bytes = value.value().to_vec();

            Ok((key.value().to_string(), decode_value(&bytes)?, bytes))
        })
        .collect();
    records
}

// Keep the previous local values separately from the enriched catalog. This
// lets edits to tags/sidecars take precedence without throwing away fields
// fetched from a provider merely because an unrelated file changed.
pub(super) fn preserve_enrichment(
    roots: &[LibraryRoot],
    staged: &std::sync::Arc<Database>,
    live: &redb::WriteTransaction,
    local_artists: &[SourceRecord<Artist>],
    local_albums: &[SourceRecord<Album>],
    preserve_album_artists: bool,
    resolutions: &HashMap<String, ArtistCredits>,
    cancellation: &std::sync::Arc<AtomicBool>,
) -> Result<InvalidatedSources, LibraryError> {
    let mut invalidated = InvalidatedSources::default();
    let library = crate::Library {
        cancellation: std::sync::Arc::clone(cancellation),
        tag_reader: None,
        cancel_reads: false,
        roots: roots.to_vec(),
        db: std::sync::Arc::clone(staged),
        cache_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(crate::next_catalog_generation())),
        metadata_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(crate::next_catalog_generation())),
        browse_projection: std::sync::Arc::new(Default::default()),
        search_state: std::sync::Arc::new(Default::default()),
    };
    let artists = live.open_table(ARTISTS_TABLE)?;
    let artist_sources = live.open_table(LOCAL_ARTISTS)?;
    let mut artist_names = HashMap::new();
    for (id, incoming, _) in local_artists {
        crate::check_cancelled(cancellation)?;
        let Some(value) = artists.get(id.as_str())? else {
            continue;
        };

        let existing: Artist = decode_value(value.value())?;
        let baseline = artist_sources
            .get(id.as_str())?
            .map(|value| decode_value::<Artist>(value.value()))
            .transpose()?;
        let query_name = baseline.as_ref().unwrap_or(&existing).name.as_str();
        if artist_identity_key(&incoming.name) != artist_identity_key(query_name) {
            invalidated.artists.insert(id.clone());
            continue;
        }

        artist_names.insert(
            id.clone(),
            if baseline.as_ref().is_some_and(|old| old.name == incoming.name) {
                existing.name.clone()
            } else {
                incoming.name.clone()
            },
        );
        let summary = preserve_field(&incoming.summary, baseline.as_ref().map(|old| &old.summary), &existing.summary);
        let genres = preserve_genres(&incoming.genres, baseline.as_ref().map(|old| old.genres.as_slice()), &existing.genres);
        let logo = preserve_field(&incoming.logo_ref, baseline.as_ref().map(|old| &old.logo_ref), &existing.logo_ref);
        let banner = preserve_field(&incoming.banner_ref, baseline.as_ref().map(|old| &old.banner_ref), &existing.banner_ref);
        if summary != incoming.summary || genres != incoming.genres || logo != incoming.logo_ref || banner != incoming.banner_ref {
            library.update_artist_enrichment(id, summary, &genres, logo, banner, true)?;
        }
    }

    let albums = live.open_table(ALBUMS_TABLE)?;
    let album_sources = live.open_table(LOCAL_ALBUMS)?;
    let live_tracks = live.open_table(ALBUM_TRACKS_TABLE)?;
    let stage_read = staged.begin_read()?;
    let stage_tracks = stage_read.open_table(ALBUM_TRACKS_TABLE)?;
    let previous_credits = live.open_table(ALBUM_CREDITS_TABLE)?;
    let current_credits = stage_read.open_table(ALBUM_CREDITS_TABLE)?;
    for (id, incoming, _) in local_albums {
        crate::check_cancelled(cancellation)?;
        let Some(value) = albums.get(id.as_str())? else {
            continue;
        };

        let existing: Album = decode_value(value.value())?;
        let baseline = album_sources
            .get(id.as_str())?
            .map(|value| decode_value::<Album>(value.value()))
            .transpose()?;
        let same_query_identity = baseline.as_ref().map_or_else(
            || {
                // Legacy catalogs lack the prior local artist credits. The
                // current local primary must still be one of the old credits.
                same_album_title_year(incoming, &existing) && existing.all_artist_ids().contains(&incoming.artist_id)
            },
            |old| {
                same_album_title_year(incoming, old)
                    && incoming.artist_id == old.artist_id
                    && incoming.artist_ids == old.artist_ids
                    && incoming
                        .artist_names
                        .iter()
                        .map(|name| artist_identity_key(name))
                        .eq(old.artist_names.iter().map(|name| artist_identity_key(name)))
            },
        );
        let repaired_display = if !same_query_identity && baseline.as_ref().is_some_and(|old| same_album_title_year(incoming, old)) {
            match (previous_credits.get(id.as_str())?, current_credits.get(id.as_str())?) {
                (Some(previous), Some(current)) => {
                    let previous: ArtistCredits = decode_value(previous.value())?;
                    let current: ArtistCredits = decode_value(current.value())?;
                    let key = crate::credits::display_credit_key(&current.display_name);
                    key == crate::credits::display_credit_key(&previous.display_name)
                        && resolutions.get(&key).is_some_and(|resolution| {
                            resolution
                                .credits
                                .iter()
                                .map(|credit| artist_identity_key(&credit.name))
                                .eq(incoming.artist_names.iter().map(|name| artist_identity_key(name)))
                        })
                }
                _ => false,
            }
        } else {
            false
        };
        if !same_query_identity && !repaired_display {
            invalidated.albums.insert(id.clone());
            invalidated.album_artists.insert(id.clone());
            continue;
        }

        let prefix = prefix_key(id);
        let mut end = prefix.clone();
        end.push('\u{10ffff}');
        let previous_count = live_tracks
            .range(prefix.as_str()..end.as_str())?
            .try_fold(0usize, |count, entry| entry.map(|_| count + 1))?;
        let current_count = stage_tracks
            .range(prefix.as_str()..end.as_str())?
            .try_fold(0usize, |count, entry| entry.map(|_| count + 1))?;
        if previous_count != current_count {
            // Release matching uses track count. Keep the displayed credits
            // until resolution succeeds but allow a fresh provider lookup.
            invalidated.album_artists.insert(id.clone());
        }

        let summary = preserve_field(&incoming.summary, baseline.as_ref().map(|old| &old.summary), &existing.summary);
        let genres = preserve_genres(&incoming.genres, baseline.as_ref().map(|old| old.genres.as_slice()), &existing.genres);
        if summary != incoming.summary || genres != incoming.genres {
            library.update_album_enrichment(id, summary, &genres, true)?;
        }

        if !preserve_album_artists || repaired_display {
            // Rebuild old album associations from source billing once, while
            // preserving descriptions, artwork, media IDs and download links.
            invalidated.album_artists.insert(id.clone());
            continue;
        }

        {
            let mut credited = Vec::new();
            for artist_id in existing.all_artist_ids() {
                let mut artist = match library.get_artist(artist_id)? {
                    Some(artist) => artist,
                    None => match artists.get(artist_id.as_str())? {
                        Some(value) => decode_value(value.value())?,
                        None => continue,
                    },
                };

                if let Some(name) = artist_names.get(artist_id) {
                    artist.name = name.clone();
                }

                credited.push(artist);
            }

            // The existing transaction helper updates album/artist/track
            // search indices together, including added credit artists.
            let credited_ids = credited.iter().map(|artist| artist.id.clone()).collect::<Vec<_>>();
            let credited_names = credited.iter().map(|artist| artist.name.clone()).collect::<Vec<_>>();
            if incoming.all_artist_ids() != credited_ids || incoming.artist_names != credited_names {
                library.merge_album_artists(id, &credited)?;
            }
        }
    }

    Ok(invalidated)
}

fn same_album_title_year(incoming: &Album, previous: &Album) -> bool {
    incoming.title.trim().eq_ignore_ascii_case(previous.title.trim()) && incoming.year == previous.year
}

fn preserve_field(incoming: &Option<String>, baseline: Option<&Option<String>>, existing: &Option<String>) -> Option<String> {
    if baseline.map_or(incoming.is_none(), |old| incoming == old) {
        existing.clone()
    } else {
        incoming.clone()
    }
}

fn preserve_genres(incoming: &[String], baseline: Option<&[String]>, existing: &[String]) -> Vec<String> {
    if baseline.is_some_and(|old| incoming == old) {
        return existing.to_vec();
    }

    let mut merged = incoming.to_vec();
    let external = existing
        .iter()
        .filter(|genre| !baseline.is_some_and(|old| old.iter().any(|local| local.eq_ignore_ascii_case(genre))))
        .cloned()
        .collect::<Vec<_>>();
    merge_genres(&mut merged, &external);
    merged
}

pub(super) fn replace_source_records<T>(
    live: &redb::WriteTransaction,
    definition: TableDefinition<&str, &[u8]>,
    records: &[SourceRecord<T>],
    cancellation: &AtomicBool,
) -> Result<(), LibraryError> {
    let mut table = live.open_table(definition)?;
    let current = records.iter().map(|(id, _, _)| id.as_str()).collect::<std::collections::HashSet<_>>();
    let obsolete = table
        .iter()?
        .filter_map(|entry| match entry {
            Ok((key, _)) if !current.contains(key.value()) => Some(Ok(key.value().to_string())),
            Ok(_) => None,
            Err(err) => Some(Err(err)),
        })
        .collect::<Result<Vec<_>, _>>()?;
    for id in obsolete {
        crate::check_cancelled(cancellation)?;
        table.remove(id.as_str())?;
    }

    for (id, _, bytes) in records {
        crate::check_cancelled(cancellation)?;
        let changed = table.get(id.as_str())?.map_or(true, |old| old.value() != bytes.as_slice());
        if changed {
            table.insert(id.as_str(), bytes.as_slice())?;
        }
    }

    Ok(())
}

pub(super) fn prune_external_attempts(
    live: &redb::WriteTransaction,
    staged: &redb::ReadTransaction,
    invalidated: &InvalidatedSources,
    cancellation: &AtomicBool,
) -> Result<(), LibraryError> {
    let artists = staged.open_table(ARTISTS_TABLE)?;
    let albums = staged.open_table(ALBUMS_TABLE)?;
    let mut attempts = live.open_table(EXTERNAL_ATTEMPTS_TABLE)?;
    let mut obsolete = Vec::new();
    for entry in attempts.iter()? {
        crate::check_cancelled(cancellation)?;
        let (key, _) = entry?;
        let retain = match key.value().split_once(':') {
            Some(("artist", id)) => artists.get(id)?.is_some() && !invalidated.artists.contains(id),
            Some(("album", id)) => albums.get(id)?.is_some() && !invalidated.albums.contains(id),
            Some(("album_artists", id)) => albums.get(id)?.is_some() && !invalidated.album_artists.contains(id),
            // Leave unknown caller-owned keys intact.
            _ => true,
        };
        if !retain {
            obsolete.push(key.value().to_string());
        }
    }

    for key in obsolete {
        crate::check_cancelled(cancellation)?;
        attempts.remove(key.as_str())?;
    }

    Ok(())
}
