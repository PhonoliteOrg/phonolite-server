//! Build a complete staged catalog from parsed tags and filesystem metadata.
//!
//! Identity, duplicate precedence, multi-disc grouping, and their index writes stay
//! together so a catalog is always produced as one coherent transaction.

mod builder;
mod files;
mod identity;

pub(super) use builder::build_catalog;
pub(super) use files::{audio_codec, is_audio_file};
