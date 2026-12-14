mod artist_credits;
mod backup;
mod browsing;
mod catalog;
mod credit_repair;
mod fixtures;
mod scan_recovery;
mod track_vectors;

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{artist_identity_id, Artist, ArtistCredit};

use crate::normalization::merge_genres;
use crate::{Library, LibraryRoot, ScanProgress};
use fixtures::{prince_provider_credits, seed_cached_local_tags, seed_cached_tags, tagged_flac, TestWorkspace};
