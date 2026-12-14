//! A listening session: where it started, what it has played, and how it chooses the next song.

use std::collections::HashSet;
use std::sync::Arc;

use crate::catalogue::{Catalogue, Space, TrackIndex};
use crate::feedback::{Judgement, Outcome};
use crate::random::Random;
use crate::taste::Taste;
use crate::tuning::{ARTIST_GAP, EXPLORE_PICKS, OPENING_WEIGHT, PROBE_POOL, PROBE_TRIED, RECENT, TEMPERATURE, VARIETY_FROM};

/// One listener's VIBE session over one catalogue.
///
/// A session's choices depend only on its catalogue, its random seed and what it is told, so a clone told the same
/// things picks the same songs. A player can clone a session, record [`Outcome::Finished`] on the clone and ask it to
/// pick the song after the current one, then keep the clone if the current song does finish.
#[derive(Clone, Debug)]
pub struct Session {
    catalogue: Arc<Catalogue>,
    taste: Taste,
    played: Vec<bool>,
    /// Songs in the order they played, including the starting song.
    history: Vec<usize>,
    /// Songs this session has picked.
    picks: usize,
    random: Random,
}

impl Session {
    /// A session that starts from `start`, the song the listener picked, or explores when there is none.
    ///
    /// The starting song counts as heard through and is never judged again, so moving on from it soon after turning
    /// VIBE on is not a skip against it. A song without vectors is not in the catalogue; start without one.
    pub fn new(catalogue: Arc<Catalogue>, start: Option<TrackIndex>, seed: u64) -> Self {
        let mut session = Self {
            played: vec![false; catalogue.len()],
            catalogue,
            taste: Taste::default(),
            history: Vec::new(),
            picks: 0,
            random: Random::new(seed),
        };
        if let Some(start) = start {
            session.begin(start.0);
        }

        session
    }

    /// The catalogue this session picks from.
    pub fn catalogue(&self) -> &Arc<Catalogue> {
        &self.catalogue
    }

    /// Starts again from `track`, which the listener picked while the session was playing.
    ///
    /// The taste starts over from that song, as a new session's would. Songs already played stay out of later picks,
    /// and the song that was interrupted is not judged.
    pub fn restart_from(&mut self, track: TrackIndex) {
        self.taste.restart();
        self.begin(track.0);
    }

    /// Records how a track ended. A song is judged once per session: later reports on it, such as a replay from
    /// history or moving on from the starting song, change nothing.
    pub fn record(&mut self, track: TrackIndex, outcome: Outcome) {
        if self.taste.has_judged(track.0) {
            return;
        }

        let judgement = Judgement::of(outcome, self.catalogue.seconds[track.0]);
        self.taste.judge(&self.catalogue, track.0, judgement);
        self.mark_played(track.0);
    }

    /// Records the like button. A liked song counts strongly and for the whole session; unliking takes that back.
    pub fn set_liked(&mut self, track: TrackIndex, liked: bool) {
        self.taste.set_liked(track.0, liked);
    }

    /// Chooses the next song and counts it as played, or `None` when the catalogue has nothing servable.
    ///
    /// No song plays twice and no two songs within five share a credited artist, while the catalogue allows. Only
    /// songs between one and twelve minutes long, or of unknown length, are chosen.
    pub fn pick(&mut self) -> Option<TrackIndex> {
        let allowed = self.allowed();
        let candidates = (0..allowed.len()).filter(|&track| allowed[track]).collect::<Vec<_>>();
        if candidates.is_empty() {
            return None;
        }

        let has_estimate = self.taste.has_estimate(&self.catalogue, Space::Body) || self.taste.has_estimate(&self.catalogue, Space::Opening);
        let exploring = !has_estimate || (!self.taste.any_liked() && self.picks < EXPLORE_PICKS);
        let track = if exploring {
            self.explore(&candidates)
        } else {
            self.best_match(&allowed)
        };

        // Every pick joins the history, repeats included, so spacing and "never the song just played" see it.
        self.picks += 1;
        self.played[track] = true;
        self.history.push(track);

        Some(TrackIndex(track))
    }

    fn begin(&mut self, track: usize) {
        self.taste.judge(&self.catalogue, track, Judgement::CHOSEN);
        self.played[track] = true;
        self.history.push(track);
    }

    /// Counts a song the player reports as played. A song this session picked is already counted.
    fn mark_played(&mut self, track: usize) {
        if !self.played[track] {
            self.played[track] = true;
            self.history.push(track);
        }
    }

    /// The tracks this pick may choose. When the rules leave nothing, the artist gap goes first, then the rule against
    /// repeats, though never the song just played.
    fn allowed(&self) -> Vec<bool> {
        let catalogue = &self.catalogue;
        let spaced = self
            .history
            .iter()
            .rev()
            .take(ARTIST_GAP)
            .flat_map(|&track| catalogue.artists[track].iter().copied())
            .collect::<HashSet<_>>();
        let fresh = |track: usize| catalogue.servable[track] && !self.played[track];

        let strict = (0..catalogue.len())
            .map(|track| fresh(track) && !catalogue.artists[track].iter().any(|artist| spaced.contains(artist)))
            .collect::<Vec<_>>();
        if strict.contains(&true) {
            return strict;
        }

        let unplayed = (0..catalogue.len()).map(fresh).collect::<Vec<_>>();
        if unplayed.contains(&true) {
            return unplayed;
        }

        let mut servable = catalogue.servable.clone();
        if servable.iter().filter(|allowed| **allowed).count() > 1 {
            if let Some(&last) = self.history.last() {
                servable[last] = false;
            }
        }

        servable
    }

    /// An opening move: the candidate farthest from everything tried so far, or any candidate when nothing has been.
    fn explore(&mut self, candidates: &[usize]) -> usize {
        let tried = self.history.iter().rev().take(PROBE_TRIED).copied().collect::<Vec<_>>();
        if tried.is_empty() {
            return candidates[self.random.below(candidates.len())];
        }

        let pool = self.random.sample(candidates, PROBE_POOL);
        let nearest_tried = |track: usize| {
            tried
                .iter()
                .map(|&other| self.catalogue.similarity(Space::Body, track, other))
                .fold(f32::NEG_INFINITY, f32::max)
        };

        pool.iter()
            .copied()
            .min_by(|&left, &right| nearest_tried(left).total_cmp(&nearest_tried(right)))
            .expect("the pool holds at least one candidate")
    }

    /// A draw from the best matches to a sampled taste, with the pull towards a liked song, the push away from
    /// skipped ones and the guard against near-duplicates of the latest songs.
    fn best_match(&mut self, allowed: &[bool]) -> usize {
        let catalogue = Arc::clone(&self.catalogue);
        let temperature = self.taste.temperature(TEMPERATURE);
        let body = self.taste.draw(&catalogue, Space::Body, &mut self.random);
        let opening = self.taste.draw(&catalogue, Space::Opening, &mut self.random);
        let anchor = self.taste.anchor(&mut self.random);

        let mut scores = self.taste.penalties(&catalogue);
        let pull = self.taste.pull();
        if pull > 0.0 {
            let near = self.taste.near_liked(&catalogue, anchor);
            scores.iter_mut().zip(near).for_each(|(score, near)| *score += pull * near);
        }

        let recent = self.taste.recent(RECENT);
        if !recent.is_empty() {
            let variety = self.taste.variety();
            for (track, score) in scores.iter_mut().enumerate() {
                let nearest = recent
                    .iter()
                    .map(|&other| catalogue.similarity(Space::Body, track, other))
                    .fold(f32::NEG_INFINITY, f32::max);
                *score -= variety * ((nearest - VARIETY_FROM) / (1.0 - VARIETY_FROM)).clamp(0.0, 1.0);
            }
        }

        if let Some(body) = body {
            let similarities = catalogue.similarities(Space::Body, &body);
            scores.iter_mut().zip(similarities).for_each(|(score, similarity)| *score += similarity);
        }

        if let Some(opening) = opening {
            let similarities = catalogue.similarities(Space::Opening, &opening);
            scores
                .iter_mut()
                .zip(similarities)
                .for_each(|(score, similarity)| *score += OPENING_WEIGHT * similarity);
        }

        let best = (0..scores.len())
            .filter(|&track| allowed[track])
            .map(|track| scores[track])
            .fold(f32::NEG_INFINITY, f32::max);
        let weights = (0..scores.len())
            .map(|track| {
                if allowed[track] {
                    f64::from(((scores[track] - best).min(0.0) / temperature).exp())
                } else {
                    0.0
                }
            })
            .collect::<Vec<_>>();

        self.random.weighted(&weights)
    }
}
