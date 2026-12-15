mod coordinator;
mod enrichment;
mod sweep;
#[cfg(test)]
mod tests;

pub(crate) use coordinator::MetadataScanPause;
pub use coordinator::{
    apply_music_roots_update, external_attempt_key, schedule_artist_enrichment, set_library_missing, start_changed_scan, start_cover_sweep,
    start_enrichment_sweep, start_index, start_rescan,
};
pub use enrichment::{fetch_album_enrichment, fetch_artist_enrichment, FetchResult};
