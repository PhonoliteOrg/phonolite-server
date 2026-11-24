mod coordinator;
mod enrichment;
mod sweep;
#[cfg(test)]
mod tests;

pub(crate) use coordinator::MetadataScanPause;
pub use coordinator::{
    apply_music_roots_update, external_attempt_key, external_config, external_min_interval, schedule_album_enrichment, schedule_artist_enrichment,
    set_library_missing, set_library_unconfigured, start_changed_scan, start_cover_sweep, start_enrichment_sweep, start_index, start_rescan,
};
pub use enrichment::{fetch_album_enrichment, fetch_artist_enrichment, FetchResult};
