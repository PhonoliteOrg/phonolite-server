//! Killable, database-free source readers and media computations.
//!
//! Only the parent publishes results. Worker mode is dispatched before server
//! initialization, receives one bounded request on stdin and exits after one job.

mod load;
mod worker;

pub(crate) use load::{embedding_limit, note_playback};
pub(crate) use worker::{dispatch_if_worker, embed, read_cover, read_tags_blocking, thumbnail, transcode};
