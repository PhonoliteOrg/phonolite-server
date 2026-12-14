use std::sync::Arc;

use vibe_picker::{Outcome, Session};

use crate::support::{catalogue, listener, play, track};

#[test]
fn a_listener_who_skips_other_music_is_served_what_they_finish() {
    let catalogue = catalogue();
    let mut liked = 0;
    let mut late = 0;
    for seed in 0..8 {
        let mut session = Session::new(Arc::clone(&catalogue), None, seed);
        let played = play(&mut session, &catalogue, 25, &listener(1));
        liked += played[10..].iter().filter(|cluster| **cluster == 1).count();
        late += played.len() - 10;
    }

    // One cluster in four would be served by chance.
    assert!(liked * 10 >= late * 7, "{liked} of {late} later picks were music the listener finishes");
}

#[test]
fn skips_move_a_session_away_from_where_it_started() {
    let catalogue = catalogue();
    let mut moved = 0;
    let mut late = 0;
    for seed in 0..8 {
        let mut session = Session::new(Arc::clone(&catalogue), Some(track(&catalogue, 0, 0)), seed);
        let played = play(&mut session, &catalogue, 25, &listener(3));
        moved += played[10..].iter().filter(|cluster| **cluster == 3).count();
        late += played.len() - 10;
    }

    assert!(
        moved * 10 >= late * 6,
        "{moved} of {late} later picks left the starting area for the music finished"
    );
}

#[test]
fn liking_then_unliking_a_song_before_moving_on_changes_nothing() {
    let catalogue = catalogue();
    let mut toggled = Session::new(Arc::clone(&catalogue), Some(track(&catalogue, 2, 0)), 11);
    let mut untouched = toggled.clone();
    let current = toggled.pick().unwrap();
    assert_eq!(untouched.pick(), Some(current));

    toggled.set_liked(current, true);
    toggled.set_liked(current, false);
    for session in [&mut toggled, &mut untouched] {
        session.record(current, Outcome::Skipped { heard_seconds: 3.0 });
    }

    let picks = |session: &mut Session| (0..10).map(|_| session.pick()).collect::<Vec<_>>();
    assert_eq!(picks(&mut toggled), picks(&mut untouched));
}

#[test]
fn a_liked_song_outweighs_an_early_skip_of_it() {
    let catalogue = catalogue();
    let start = Some(track(&catalogue, 0, 0));
    let mut liked = Session::new(Arc::clone(&catalogue), start, 2);
    let mut disliked = liked.clone();
    let current = liked.pick().unwrap();
    disliked.pick();

    liked.set_liked(current, true);
    for session in [&mut liked, &mut disliked] {
        session.record(current, Outcome::Skipped { heard_seconds: 2.0 });
    }

    let near = |session: &mut Session| {
        (0..10)
            .filter(|_| crate::support::cluster(session.pick().unwrap(), &catalogue) == crate::support::cluster(current, &catalogue))
            .count()
    };
    assert!(near(&mut liked) > near(&mut disliked));
}

#[test]
fn a_cloned_session_told_the_same_things_picks_the_same_songs() {
    let catalogue = catalogue();
    let mut session = Session::new(Arc::clone(&catalogue), Some(track(&catalogue, 1, 4)), 9);
    play(&mut session, &catalogue, 5, &listener(1));
    let current = session.pick().unwrap();

    // A player previews the song after the current one on a clone, as for gapless playback.
    let mut preview = session.clone();
    preview.record(current, Outcome::Finished);
    let previewed = preview.pick();

    session.record(current, Outcome::Finished);
    assert_eq!(session.pick(), previewed);
    assert_eq!(
        play(&mut session, &catalogue, 5, &listener(1)),
        play(&mut preview, &catalogue, 5, &listener(1))
    );
}
