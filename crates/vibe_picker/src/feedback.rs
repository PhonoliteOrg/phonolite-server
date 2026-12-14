//! What one listen says about the listener's taste.

use crate::tuning::{BODY_FROM_SECONDS, FINISHED_SHARE, REPEAT_BONUS};

/// How a track ended, as the player saw it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// It played to its end by itself, gaplessly or not.
    Finished,
    /// It played to its end on repeat at least once more before playback moved on.
    Repeated,
    /// The listener moved on, with Next, a media key or the car, after `heard_seconds` of audio. Count only audio that
    /// played: a seek forward is not listening.
    Skipped { heard_seconds: f32 },
}

/// A listen's score from -1 (an immediate skip) to 1 (heard through), and whether it concerns only the opening.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Judgement {
    pub(crate) score: f32,
    pub(crate) opening_only: bool,
}

impl Judgement {
    /// The listener chose this song themselves, so it counts as heard through.
    pub(crate) const CHOSEN: Self = Self {
        score: 1.0,
        opening_only: false,
    };

    /// `seconds` is the track's length, when known. A skip of a track of unknown length counts as an immediate skip.
    pub(crate) fn of(outcome: Outcome, seconds: Option<f32>) -> Self {
        match outcome {
            Outcome::Finished => Self::CHOSEN,
            Outcome::Repeated => Self {
                score: 1.0 + REPEAT_BONUS,
                opening_only: false,
            },
            Outcome::Skipped { heard_seconds } => {
                let heard = if heard_seconds.is_finite() { heard_seconds.max(0.0) } else { 0.0 };
                let score = match seconds {
                    Some(total) => {
                        let share = (heard / total).min(1.0);
                        if share >= FINISHED_SHARE {
                            1.0
                        } else {
                            (2.0 * share - 1.0).clamp(-1.0, 1.0)
                        }
                    }
                    None => -1.0,
                };

                Self {
                    score,
                    opening_only: heard < BODY_FROM_SECONDS,
                }
            }
        }
    }
}
