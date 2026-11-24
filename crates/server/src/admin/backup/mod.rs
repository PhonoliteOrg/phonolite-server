//! Authenticated, bounded portable metadata archives. No archive path is extracted.

mod archive;
pub(crate) mod jobs;
mod operations;
mod parts;

pub(super) use operations::limit_label;
pub use operations::{download_part, export, job_status, limits, list_jobs, preview, remove_job, restore, restore_job};

use operations::{
    asset_refs, decode_with_limit, ensure_archive_running, image_extension, prepare_assets, write_assets, ArchiveReader, MAGIC, MAX_COMPRESSED,
    MAX_EXPANDED, MAX_IMAGE,
};
#[cfg(test)]
use operations::{encode, BackupFile};
