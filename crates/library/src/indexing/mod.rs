//! Filesystem change detection, cached tag parsing, and atomic live-catalog commit.

mod catalog;
mod preservation;
mod scan;

pub(super) use scan::{
    needs_catalog_recovery, needs_identity_policy_recovery, scan, scan_detailed, scan_lock, scan_locked, DISPLAY_CREDIT_RESOLUTIONS_DIRTY,
    LOCAL_ALBUMS, SCAN_LOCK,
};
