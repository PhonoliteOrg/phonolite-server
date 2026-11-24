//! Account-owned playback decks with small, repeatable metadata windows.
//!
//! Only catalog candidate IDs are shared. A session owns its random permutation,
//! and personal collection candidates never enter the shared cache.

mod request;
mod store;

pub use store::{ShuffleDeckSnapshot, ShufflePageIds, ShuffleSessionError, ShuffleSessionRequest, ShuffleSessionStore};
