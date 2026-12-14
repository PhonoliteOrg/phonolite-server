//! Picks the next song for VIBE shuffle from how the listener treated the songs before it.
//!
//! A [`Catalogue`] holds every candidate track's two VIBE vectors, credited artists and length. A [`Session`] starts
//! from the song the listener picked, or explores when there is none. It learns a taste from what the listener
//! finishes, skips and likes, and draws each next song from the best matches. The crate does no I/O and has no
//! dependencies, so the server and the app run the same rules.
//!
//! The ideas follow the VIBE v1 demo player (<https://huggingface.co/spaces/adamuremek/vibe-v1-demo>): a Bayesian
//! estimate of taste sampled for each pick, a push away from skipped songs, a pull towards liked ones, and momentum
//! that decides how tightly to stay in one area.
//!
//! ```
//! use std::sync::Arc;
//! use vibe_picker::{Catalogue, Outcome, Session, TrackInput, DIMENSIONS};
//!
//! let tracks = (0..4)
//!     .map(|n| TrackInput {
//!         id: format!("track-{n}"),
//!         opening: [n as i8 * 30; DIMENSIONS],
//!         body: std::array::from_fn(|d| if d % 4 == n { 120 } else { 0 }),
//!         artists: vec![format!("artist-{n}")],
//!         seconds: Some(200.0),
//!     })
//!     .collect();
//! let catalogue = Arc::new(Catalogue::new(tracks));
//! let picked = catalogue.index_of("track-0");
//! let mut session = Session::new(Arc::clone(&catalogue), picked, 7);
//!
//! let next = session.pick().unwrap();
//! session.record(next, Outcome::Skipped { heard_seconds: 4.0 });
//! assert_ne!(session.pick(), Some(next));
//! ```

mod catalogue;
mod feedback;
mod linear;
mod random;
mod session;
mod taste;
mod tuning;

pub use catalogue::{Catalogue, TrackIndex, TrackInput, DIMENSIONS};
pub use feedback::Outcome;
pub use session::Session;
