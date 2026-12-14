use std::collections::HashSet;
use std::sync::Arc;

use vibe_picker::{Outcome, Session};

use crate::support::{catalogue, cluster, listener, play, track, CLUSTERS};

#[test]
fn a_chosen_song_draws_the_first_picks_near_it() {
    let catalogue = catalogue();
    let mut near = 0;
    let mut total = 0;
    for seed in 0..10 {
        let mut session = Session::new(Arc::clone(&catalogue), Some(track(&catalogue, 2, 0)), seed);
        for _ in 0..3 {
            let pick = session.pick().unwrap();
            near += usize::from(cluster(pick, &catalogue) == 2);
            total += 1;
        }
    }

    assert!(near * 10 >= total * 8, "{near} of {total} first picks were near the chosen song");
}

#[test]
fn without_a_chosen_song_the_first_picks_spread_out() {
    let catalogue = catalogue();
    for seed in 0..10 {
        let mut session = Session::new(Arc::clone(&catalogue), None, seed);
        let clusters = (0..CLUSTERS)
            .map(|_| cluster(session.pick().unwrap(), &catalogue))
            .collect::<HashSet<_>>();
        assert!(clusters.len() >= 3, "seed {seed} explored only {clusters:?}");
    }
}

#[test]
fn moving_on_from_the_chosen_song_is_not_a_skip_against_it() {
    let catalogue = catalogue();
    let start = track(&catalogue, 1, 0);
    let mut skipped = Session::new(Arc::clone(&catalogue), Some(start), 3);
    let mut untouched = skipped.clone();

    skipped.record(start, Outcome::Skipped { heard_seconds: 1.0 });

    let liked = listener(1);
    assert_eq!(play(&mut skipped, &catalogue, 10, &liked), play(&mut untouched, &catalogue, 10, &liked));
}

#[test]
fn restarting_from_a_tapped_song_follows_it_and_keeps_played_songs_out() {
    let catalogue = catalogue();
    let mut session = Session::new(Arc::clone(&catalogue), Some(track(&catalogue, 0, 0)), 5);
    let before = (0..8).map(|_| session.pick().unwrap()).collect::<HashSet<_>>();

    let tapped = track(&catalogue, 3, 29);
    session.restart_from(tapped);
    let after = (0..20).map(|_| session.pick().unwrap()).collect::<Vec<_>>();

    assert!(
        after.iter().all(|pick| !before.contains(pick) && *pick != tapped),
        "a played song came back"
    );
    let near = after[..3].iter().filter(|pick| cluster(**pick, &catalogue) == 3).count();
    assert!(near >= 2, "only {near} of the first three picks after the tap were near it");
}
