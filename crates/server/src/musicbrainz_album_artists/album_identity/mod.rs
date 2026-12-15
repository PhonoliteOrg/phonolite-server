//! Release-program evidence for descriptive group metadata. This module never
//! changes source credits; the original album-artist matcher owns that decision.

mod identity;
mod programme;

pub use identity::{identity_source_fingerprint, AlbumIdentityEvidence, AlbumIdentityOutcome};
