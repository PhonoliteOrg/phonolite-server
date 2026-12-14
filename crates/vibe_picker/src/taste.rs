//! What a session has learned about the listener: the judged songs, the likes, and how settled the taste is.
//!
//! The taste is a Bayesian linear fit of each judgement's score against the song's vector, kept separately for the
//! body and the opening. Each pick samples a plausible taste from the fit, so a session explores while it is unsure
//! and settles as evidence builds.

use std::collections::{HashMap, HashSet};

use crate::catalogue::{dot, Catalogue, Space, DIMENSIONS};
use crate::feedback::Judgement;
use crate::linear::{cholesky, direction, solve_lower, solve_upper, Vector};
use crate::random::Random;
use crate::tuning::{
    CLOSE_LIKED, EXPLORE, LIKED_ANCHOR_WEIGHT, LIKED_MEMORY, LIKE_BONUS, LIKE_FLOOR, MEMORY, MOMENTUM_BASE_LOSS, MOMENTUM_CLOSE_LOSS, MOMENTUM_GAIN,
    MOMENTUM_TEMPERATURE, MOMENTUM_VARIETY, NOISE, OLD_EVIDENCE, PRIOR, PULL, PULL_WIDTH, PUSH, PUSH_MEMORY, PUSH_WIDTH, RELOCK, SEARCH_BELOW,
    SEARCH_PEAK, VARIETY,
};

#[derive(Clone, Debug)]
pub(crate) struct Taste {
    /// Oldest first.
    judged: Vec<Judged>,
    judged_tracks: HashSet<usize>,
    /// Songs liked with the like button. A like outlasts the session's memory and is about the whole song.
    liked: HashSet<usize>,
    /// For a skipped song, how much of its dislike counts. Skipping a song right in the middle of what was being liked
    /// reads as tiredness, not dislike.
    softened: HashMap<usize, f32>,
    momentum: f32,
    /// The highest momentum since the latest new search.
    peak: f32,
    /// The next like is the first since a new search.
    relock: bool,
    /// Judgements made before the latest new search.
    era: usize,
    /// Songs liked before the latest new search, which no longer pull.
    old_likes: HashSet<usize>,
}

#[derive(Clone, Copy, Debug)]
struct Judged {
    track: usize,
    judgement: Judgement,
}

/// One judgement's weight in the fit, in `space`.
struct Evidence {
    age: usize,
    track: usize,
    score: f32,
}

/// The fitted taste: its mean, and the Cholesky factor of its precision for sampling.
struct Fit {
    mean: Vector,
    factor: Vec<f64>,
}

impl Default for Taste {
    fn default() -> Self {
        Self {
            judged: Vec::new(),
            judged_tracks: HashSet::new(),
            liked: HashSet::new(),
            softened: HashMap::new(),
            momentum: 0.0,
            peak: 0.0,
            relock: false,
            era: 0,
            old_likes: HashSet::new(),
        }
    }
}

impl Taste {
    pub(crate) fn has_judged(&self, track: usize) -> bool {
        self.judged_tracks.contains(&track)
    }

    pub(crate) fn any_liked(&self) -> bool {
        self.judged.iter().any(|entry| self.score(entry) > 0.0)
    }

    /// Records a judgement, updating momentum first so a skip is weighed against the taste before it.
    pub(crate) fn judge(&mut self, catalogue: &Catalogue, track: usize, judgement: Judgement) {
        let entry = Judged { track, judgement };
        self.feel(catalogue, track, self.score(&entry));
        self.judged.push(entry);
        self.judged_tracks.insert(track);
    }

    pub(crate) fn set_liked(&mut self, track: usize, liked: bool) {
        if liked {
            self.liked.insert(track);
        } else {
            self.liked.remove(&track);
        }
    }

    /// Forgets everything learned, keeping only the like button's likes, for a session restarting from a new song.
    pub(crate) fn restart(&mut self) {
        *self = Self {
            liked: std::mem::take(&mut self.liked),
            ..Self::default()
        };
    }

    /// The latest `count` judged songs, newest first.
    pub(crate) fn recent(&self, count: usize) -> Vec<usize> {
        self.judged.iter().rev().take(count).map(|entry| entry.track).collect()
    }

    /// One plausible taste in `space`, of length 1, or `None` before any judgement counts there.
    pub(crate) fn draw(&self, catalogue: &Catalogue, space: Space, random: &mut Random) -> Option<[f32; DIMENSIONS]> {
        let fit = self.fit(catalogue, space)?;
        let noise: Vector = std::array::from_fn(|_| random.normal());
        // Lᵀ y = z gives y with the spread of the fit's covariance.
        let spread = solve_upper(&fit.factor, &noise);
        let sample: Vector = std::array::from_fn(|index| fit.mean[index] + EXPLORE * spread[index]);

        direction(&sample).map(|unit| unit.map(|value| value as f32))
    }

    /// Whether any judgement shapes the taste in `space`.
    pub(crate) fn has_estimate(&self, catalogue: &Catalogue, space: Space) -> bool {
        self.fit(catalogue, space).is_some_and(|fit| direction(&fit.mean).is_some())
    }

    /// Every track's push away from recently skipped songs, as a score of zero or less.
    pub(crate) fn penalties(&self, catalogue: &Catalogue) -> Vec<f32> {
        let mut penalties = vec![0.0; catalogue.len()];
        for (age, entry) in self.judged.iter().rev().take(PUSH_MEMORY).enumerate() {
            let score = self.score(entry);
            if score >= 0.0 {
                continue;
            }

            let space = if self.opening_only(entry) { Space::Opening } else { Space::Body };
            let strength = PUSH * score.abs() * self.softening(entry.track) * MEMORY.powi(age as i32);
            let similarities = catalogue.similarities(space, catalogue.vector(space, entry.track));
            for (penalty, similarity) in penalties.iter_mut().zip(similarities) {
                *penalty -= strength * ((similarity - 1.0) / PUSH_WIDTH).exp();
            }
        }

        penalties
    }

    /// A liked song drawn at random for this pick, so that every kind of music the listener liked gets its turn.
    pub(crate) fn anchor(&self, random: &mut Random) -> Option<usize> {
        let liked = self.likes();
        if self.pull() <= 0.0 || liked.is_empty() {
            return None;
        }

        let weights = liked
            .iter()
            .map(|&(weight, track)| {
                let button = if self.liked.contains(&track) { LIKED_ANCHOR_WEIGHT } else { 1.0 };
                let current = if self.old_likes.contains(&track) { 0.0 } else { 1.0 };
                f64::from(weight.powf(0.25) * button * current)
            })
            .collect::<Vec<_>>();
        if weights.iter().sum::<f64>() <= 0.0 {
            return None;
        }

        Some(liked[random.weighted(&weights)].1)
    }

    /// Every track's closeness to a liked song: the anchor, or with no anchor the nearest liked song.
    pub(crate) fn near_liked(&self, catalogue: &Catalogue, anchor: Option<usize>) -> Vec<f32> {
        let closeness = |similarity: f32| ((similarity - 1.0) / PULL_WIDTH).exp();
        if let Some(anchor) = anchor {
            let similarities = catalogue.similarities(Space::Body, catalogue.vector(Space::Body, anchor));
            return similarities.into_iter().map(closeness).collect();
        }

        let mut nearest = vec![0.0f32; catalogue.len()];
        for (weight, track) in self.likes() {
            let similarities = catalogue.similarities(Space::Body, catalogue.vector(Space::Body, track));
            for (near, similarity) in nearest.iter_mut().zip(similarities) {
                *near = near.max(weight * closeness(similarity));
            }
        }

        nearest
    }

    /// The pull towards liked songs, strongest when the session is settled.
    pub(crate) fn pull(&self) -> f32 {
        PULL * self.momentum
    }

    /// The guard against near-duplicates, strongest when the session is unsettled.
    pub(crate) fn variety(&self) -> f32 {
        VARIETY + MOMENTUM_VARIETY * (1.0 - self.momentum).powi(2)
    }

    /// The draw's temperature, widest when the session is unsettled.
    pub(crate) fn temperature(&self, base: f32) -> f32 {
        base * (1.0 + MOMENTUM_TEMPERATURE * (1.0 - self.momentum))
    }

    fn score(&self, entry: &Judged) -> f32 {
        if self.liked.contains(&entry.track) {
            (entry.judgement.score + LIKE_BONUS).max(LIKE_FLOOR)
        } else {
            entry.judgement.score
        }
    }

    fn opening_only(&self, entry: &Judged) -> bool {
        entry.judgement.opening_only && !self.liked.contains(&entry.track)
    }

    fn softening(&self, track: usize) -> f32 {
        self.softened.get(&track).copied().unwrap_or(1.0)
    }

    /// The judgements that shape the taste in `space`, newest first. The body taste uses every judgement; the opening
    /// taste uses skips made during the opening and every like.
    fn evidence(&self, space: Space) -> Vec<Evidence> {
        let total = self.judged.len();
        self.judged
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(position, entry)| {
                let mut score = self.score(entry);
                if space == Space::Opening && !self.opening_only(entry) && score <= 0.0 {
                    return None;
                }

                if score < 0.0 {
                    score *= self.softening(entry.track);
                }

                if position < self.era {
                    score *= OLD_EVIDENCE;
                }

                Some(Evidence {
                    age: total - 1 - position,
                    track: entry.track,
                    score,
                })
            })
            .collect()
    }

    fn fit(&self, catalogue: &Catalogue, space: Space) -> Option<Fit> {
        let evidence = self.evidence(space);
        if evidence.is_empty() {
            return None;
        }

        let mut precision = vec![0.0; DIMENSIONS * DIMENSIONS];
        (0..DIMENSIONS).for_each(|index| precision[index * DIMENSIONS + index] = PRIOR);
        let mut moment = [0.0; DIMENSIONS];
        for Evidence { age, track, score } in evidence {
            let weight = f64::from(MEMORY).powi(age as i32) / NOISE;
            let vector = catalogue.vector(space, track);
            for row in 0..DIMENSIONS {
                let value = f64::from(vector[row]);
                moment[row] += weight * f64::from(score) * value;
                for column in 0..=row {
                    precision[row * DIMENSIONS + column] += weight * value * f64::from(vector[column]);
                }
            }
        }

        let factor = cholesky(&precision);
        let mean = solve_upper(&factor, &solve_lower(&factor, &moment));

        Some(Fit { mean, factor })
    }

    /// `(weight, track)` for the liked songs, newest first. Older likes weigh less; likes from the button never fade.
    fn likes(&self) -> Vec<(f32, usize)> {
        self.judged
            .iter()
            .rev()
            .enumerate()
            .filter_map(|(age, entry)| {
                let score = self.score(entry);
                let button = self.liked.contains(&entry.track);
                if score <= 0.0 || (age >= LIKED_MEMORY && !button) {
                    return None;
                }

                let weight = if button { 1.0 } else { MEMORY.powi(age as i32) * score.min(1.0) };
                Some((weight, entry.track))
            })
            .collect()
    }

    /// From 0 to 1, how near `track` is to the songs liked lately.
    fn closeness(&self, catalogue: &Catalogue, track: usize) -> f32 {
        let best = self
            .likes()
            .iter()
            .take(CLOSE_LIKED)
            .map(|&(_, liked)| dot(catalogue.vector(Space::Body, liked), catalogue.vector(Space::Body, track)))
            .fold(f32::NEG_INFINITY, f32::max);
        if best == f32::NEG_INFINITY {
            return 0.0;
        }

        ((best - 1.0) / PULL_WIDTH).exp()
    }

    /// Updates momentum for one judgement, before it joins the judged songs.
    fn feel(&mut self, catalogue: &Catalogue, track: usize, score: f32) {
        if score > 0.0 {
            self.momentum += MOMENTUM_GAIN * score.min(1.0) * (1.0 - self.momentum);
            if self.relock {
                self.momentum = self.momentum.max(RELOCK);
                self.relock = false;
            }

            self.peak = self.peak.max(self.momentum);
        } else if score < 0.0 {
            let closeness = self.closeness(catalogue, track);
            self.softened.insert(track, 1.0 - closeness * self.momentum);
            self.momentum *= (1.0 - score.abs() * (MOMENTUM_BASE_LOSS + MOMENTUM_CLOSE_LOSS * closeness)).max(0.0);
            if self.momentum < SEARCH_BELOW && self.peak >= SEARCH_PEAK {
                self.search_again();
            }
        }
    }

    /// A settled session that keeps hearing skips looks elsewhere: older evidence counts for less and older likes stop
    /// pulling until something new is liked.
    fn search_again(&mut self) {
        self.momentum = 0.0;
        self.peak = 0.0;
        self.relock = true;
        self.old_likes = self
            .judged
            .iter()
            .filter(|entry| self.score(entry) > 0.0)
            .map(|entry| entry.track)
            .collect();
        self.era = self.judged.len();
    }
}
