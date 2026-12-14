//! The numbers that shape a session, in one place. Starting values come from the VIBE v1 demo player and are open to
//! tuning on real listening.

// Judging what the listener did.

/// A skip after this share of the track counts as hearing it through.
pub(crate) const FINISHED_SHARE: f32 = 0.95;
/// A skip with less than this much heard is judged on the opening vector alone.
pub(crate) const BODY_FROM_SECONDS: f32 = 30.0;
/// Added to a track that played on repeat before playback moved on.
pub(crate) const REPEAT_BONUS: f32 = 0.5;
/// Added to a liked track's score, which is then at least `LIKE_FLOOR`.
pub(crate) const LIKE_BONUS: f32 = 1.0;
pub(crate) const LIKE_FLOOR: f32 = 1.0;

// The taste estimate: a Bayesian linear fit of score against vector, sampled once per pick.

/// Prior precision: how strongly the estimate starts at no preference.
pub(crate) const PRIOR: f64 = 100.0;
/// Noise in a single judgement; smaller makes each judgement count for more.
pub(crate) const NOISE: f64 = 0.05;
/// Weight kept per later judgement, so older evidence fades.
pub(crate) const MEMORY: f32 = 0.97;
/// How far each pick's sampled taste strays from the estimate.
pub(crate) const EXPLORE: f64 = 0.1;
/// How much the opening taste counts next to the body taste.
pub(crate) const OPENING_WEIGHT: f32 = 0.25;

// Scores beside the taste.

/// Strength and width of the push away from a skipped song's neighbourhood.
pub(crate) const PUSH: f32 = 1.0;
pub(crate) const PUSH_WIDTH: f32 = 0.1;
/// Only this many of the latest judgements push.
pub(crate) const PUSH_MEMORY: usize = 60;
/// Strength and width of the pull towards a liked song.
pub(crate) const PULL: f32 = 1.0;
pub(crate) const PULL_WIDTH: f32 = 0.3;
/// Liked songs older than this many judgements stop pulling, unless liked with the button.
pub(crate) const LIKED_MEMORY: usize = 200;
/// How much more often a song liked with the button is drawn as the pull's anchor.
pub(crate) const LIKED_ANCHOR_WEIGHT: f32 = 2.0;
/// The guard against near-duplicates of the latest songs: its strength, the similarity where it starts, and how many
/// songs it covers.
pub(crate) const VARIETY: f32 = 0.15;
pub(crate) const VARIETY_FROM: f32 = 0.6;
pub(crate) const RECENT: usize = 8;

// Momentum: how settled the session is, from 0 to 1.

pub(crate) const MOMENTUM_GAIN: f32 = 0.35;
pub(crate) const MOMENTUM_BASE_LOSS: f32 = 0.1;
pub(crate) const MOMENTUM_CLOSE_LOSS: f32 = 0.5;
/// How much lower momentum widens the draw and the variety guard.
pub(crate) const MOMENTUM_TEMPERATURE: f32 = 2.0;
pub(crate) const MOMENTUM_VARIETY: f32 = 0.15;
/// A session that had settled at `SEARCH_PEAK` and falls below `SEARCH_BELOW` starts a new search: older evidence
/// counts for `OLD_EVIDENCE` and older likes stop pulling. The next like restores at least `RELOCK`.
pub(crate) const SEARCH_BELOW: f32 = 0.25;
pub(crate) const SEARCH_PEAK: f32 = 0.5;
pub(crate) const OLD_EVIDENCE: f32 = 0.3;
pub(crate) const RELOCK: f32 = 0.6;
/// Liked songs compared when judging how close a skip was to the current taste.
pub(crate) const CLOSE_LIKED: usize = 10;

// Picking.

/// Softmax temperature over scores: lower stays nearer the best match.
pub(crate) const TEMPERATURE: f32 = 0.01;
/// Without a like, the first picks explore.
pub(crate) const EXPLORE_PICKS: usize = 3;
/// An exploring pick is the farthest of this many random candidates from the songs tried so far.
pub(crate) const PROBE_POOL: usize = 300;
pub(crate) const PROBE_TRIED: usize = 20;
/// Songs between two by the same credited artist.
pub(crate) const ARTIST_GAP: usize = 5;
/// Servable track lengths. A track of unknown length is servable.
pub(crate) const MIN_SECONDS: f32 = 60.0;
pub(crate) const MAX_SECONDS: f32 = 720.0;
