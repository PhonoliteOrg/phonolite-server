use std::collections::HashSet;
use std::sync::Arc;

use vibe_picker::{Catalogue, Session, TrackInput, DIMENSIONS};

use crate::support::{catalogue, clustered, listener, play, track, CLUSTERS, PER_CLUSTER};

fn input(id: &str, artist: &str, seconds: Option<f32>, value: i8) -> TrackInput {
    TrackInput {
        id: id.into(),
        opening: [value; DIMENSIONS],
        body: std::array::from_fn(|index| if index % 3 == 0 { value } else { -value }),
        artists: vec![artist.into()],
        seconds,
    }
}

#[test]
fn no_song_plays_twice_while_others_remain() {
    let catalogue = catalogue();
    let mut session = Session::new(Arc::clone(&catalogue), Some(track(&catalogue, 0, 0)), 1);
    let mut played = HashSet::from([track(&catalogue, 0, 0)]);

    for _ in 0..CLUSTERS * PER_CLUSTER - 1 {
        let pick = session.pick().unwrap();
        assert!(played.insert(pick), "{} played twice", catalogue.id(pick));
    }
}

#[test]
fn songs_by_one_artist_are_at_least_five_apart() {
    // Ten artists with twelve songs each, spread across the clusters.
    let catalogue = clustered(|cluster, number| Some(format!("artist-{}", (cluster * PER_CLUSTER + number) % 10)));
    let start = track(&catalogue, 1, 0);
    let mut session = Session::new(Arc::clone(&catalogue), Some(start), 4);
    let mut order = vec![start];
    order.extend((0..40).map(|_| session.pick().unwrap()));

    let artist = |index: usize| catalogue.id(order[index]).to_owned();
    let artist_of = |index: usize| {
        let id = artist(index);
        let (cluster, number) = id[1..].split_once('-').unwrap();
        (cluster.parse::<usize>().unwrap() * PER_CLUSTER + number.parse::<usize>().unwrap()) % 10
    };
    for later in 1..order.len() {
        for earlier in later.saturating_sub(5)..later {
            assert_ne!(
                artist_of(earlier),
                artist_of(later),
                "{} and {} are too close",
                artist(earlier),
                artist(later)
            );
        }
    }
}

#[test]
fn only_songs_of_one_to_twelve_minutes_or_unknown_length_are_chosen() {
    let tracks = vec![
        input("short", "a", Some(45.0), 10),
        input("long", "b", Some(800.0), 20),
        input("unknown", "c", None, 30),
        input("song", "d", Some(240.0), 40),
        input("edge", "e", Some(60.0), 50),
    ];
    let catalogue = Arc::new(Catalogue::new(tracks));
    let mut session = Session::new(Arc::clone(&catalogue), None, 8);

    let picks = (0..12).map(|_| catalogue.id(session.pick().unwrap()).to_owned()).collect::<HashSet<_>>();

    assert_eq!(picks, HashSet::from(["unknown".to_owned(), "song".to_owned(), "edge".to_owned()]));
}

#[test]
fn a_small_catalogue_bends_the_rules_but_never_repeats_the_last_song() {
    let tracks = (0..3)
        .map(|number| input(&format!("t{number}"), "same artist", Some(200.0), 20 * number as i8 + 5))
        .collect();
    let catalogue = Arc::new(Catalogue::new(tracks));
    let mut session = Session::new(Arc::clone(&catalogue), None, 6);

    let picks = (0..12).map(|_| session.pick().expect("a song is always available")).collect::<Vec<_>>();

    assert_eq!(picks[..3].iter().collect::<HashSet<_>>().len(), 3, "every song plays before any repeats");
    assert!(picks.windows(2).all(|pair| pair[0] != pair[1]), "a song repeated straight away");
}

#[test]
fn an_empty_catalogue_has_nothing_to_pick() {
    let mut session = Session::new(Arc::new(Catalogue::new(Vec::new())), None, 0);

    assert_eq!(session.pick(), None);
}

#[test]
fn replays_from_history_are_not_judged_again() {
    let catalogue = catalogue();
    let mut session = Session::new(Arc::clone(&catalogue), Some(track(&catalogue, 2, 0)), 12);
    play(&mut session, &catalogue, 4, &listener(2));
    let mut replayed = session.clone();

    // The listener goes back to a song they finished and skips it this time.
    let earlier = track(&catalogue, 2, 0);
    replayed.record(earlier, vibe_picker::Outcome::Skipped { heard_seconds: 2.0 });

    assert_eq!(
        play(&mut replayed, &catalogue, 6, &listener(2)),
        play(&mut session, &catalogue, 6, &listener(2))
    );
}
