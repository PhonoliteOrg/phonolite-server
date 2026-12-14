use std::path::PathBuf;
use std::sync::Arc;

use library::{file_stamp, Library, LibraryRoot, StoredTrackVectors, TrackVectorRecord, TRACK_VECTOR_LENGTH};
use vibe_picker::{Catalogue, TrackInput, DIMENSIONS};

use super::catalogue::build;
use super::sessions::{Owner, Report, VibeSessionError, VibeSessions};
use super::MODEL;

/// Forty tracks in four groups that sound alike within a group, each by its own artist.
fn catalogue() -> Arc<Catalogue> {
    let tracks = (0..40)
        .map(|number: usize| TrackInput {
            id: format!("track-{number:02}"),
            opening: std::array::from_fn(|index| if index % 4 == number % 4 { 100 } else { (number % 7) as i8 }),
            body: std::array::from_fn(|index| {
                if index % 4 == number % 4 {
                    110
                } else {
                    (index % 5) as i8 - (number % 3) as i8
                }
            }),
            artists: vec![format!("artist-{number}")],
            seconds: Some(200.0),
        })
        .collect();

    Arc::new(Catalogue::new(tracks))
}

fn owner(user: &str, client: &str) -> Owner {
    Owner {
        user_id: user.into(),
        client_id: client.into(),
    }
}

#[test]
fn a_song_that_plays_through_is_followed_by_the_song_offered_for_gapless_playback() {
    let sessions = VibeSessions::default();
    let device = owner("ana", "phone");
    let first = sessions.create(device.clone(), catalogue(), Some("track-00"), 1).unwrap();
    assert_eq!(first.step, 1);
    let offered = first.after_finish.clone().expect("a song is offered after the pick");

    let second = sessions
        .next(&device, &first.session_id, 1, &first.pick, Report::Finished, false)
        .unwrap();

    assert_eq!(second.step, 2);
    assert_eq!(second.pick, offered);
    assert_ne!(second.after_finish.as_deref(), Some(offered.as_str()));
}

#[test]
fn a_retried_report_gets_the_same_answer_and_is_applied_once() {
    let sessions = VibeSessions::default();
    let device = owner("ana", "phone");
    let first = sessions.create(device.clone(), catalogue(), None, 2).unwrap();
    let skip = Report::Skipped { heard_ms: 4_000 };

    let answer = sessions.next(&device, &first.session_id, 1, &first.pick, skip, false).unwrap();
    let retried = sessions.next(&device, &first.session_id, 1, &first.pick, skip, false).unwrap();

    assert_eq!(retried, answer);
    let changed = sessions.next(&device, &first.session_id, 1, &first.pick, Report::Finished, false);
    assert_eq!(changed, Err(VibeSessionError::Conflict("the request is for an older step")));
    let following = sessions.next(&device, &first.session_id, 2, &answer.pick, skip, false).unwrap();
    assert_eq!(following.step, 3);
}

#[test]
fn a_report_must_be_about_the_current_song() {
    let sessions = VibeSessions::default();
    let device = owner("ana", "phone");
    let first = sessions.create(device.clone(), catalogue(), None, 3).unwrap();
    let other = if first.pick == "track-39" { "track-38" } else { "track-39" };

    let wrong = sessions.next(&device, &first.session_id, 1, other, Report::Finished, false);

    assert_eq!(
        wrong,
        Err(VibeSessionError::Conflict("the report is not about the session's current song"))
    );
}

#[test]
fn restarting_from_a_tapped_song_answers_with_what_follows_it() {
    let sessions = VibeSessions::default();
    let device = owner("ana", "phone");
    let first = sessions.create(device.clone(), catalogue(), Some("track-00"), 4).unwrap();

    let restarted = sessions.restart(&device, &first.session_id, 1, "track-03").unwrap();
    let retried = sessions.restart(&device, &first.session_id, 1, "track-03").unwrap();

    assert_eq!(restarted.step, 2);
    assert_eq!(retried, restarted);
    assert_ne!(restarted.pick, "track-03");
    // Songs in the tapped song's group sit at the same position modulo four.
    let number = restarted.pick["track-".len()..].parse::<usize>().unwrap();
    assert_eq!(number % 4, 3, "{} does not follow the tapped song", restarted.pick);
}

#[test]
fn a_session_belongs_to_one_device() {
    let sessions = VibeSessions::default();
    let phone = owner("ana", "phone");
    let first = sessions.create(phone.clone(), catalogue(), None, 5).unwrap();

    for stranger in [owner("ben", "phone"), owner("ana", "tablet")] {
        assert_eq!(
            sessions.next(&stranger, &first.session_id, 1, &first.pick, Report::Finished, false),
            Err(VibeSessionError::NotFound)
        );
        assert!(!sessions.remove(&stranger, &first.session_id));
    }

    assert!(sessions.remove(&phone, &first.session_id));
    assert_eq!(
        sessions.next(&phone, &first.session_id, 1, &first.pick, Report::Finished, false),
        Err(VibeSessionError::NotFound)
    );
}

#[test]
fn a_device_keeps_one_session_and_an_account_at_most_eight() {
    let sessions = VibeSessions::default();
    let replaced = sessions.create(owner("ana", "phone"), catalogue(), None, 6).unwrap();
    let current = sessions.create(owner("ana", "phone"), catalogue(), None, 7).unwrap();
    assert!(!sessions.remove(&owner("ana", "phone"), &replaced.session_id));

    let devices = (0..8)
        .map(|device| {
            sessions
                .create(owner("ana", &format!("device-{device}")), catalogue(), None, device)
                .unwrap()
        })
        .collect::<Vec<_>>();

    assert!(
        !sessions.remove(&owner("ana", "phone"), &current.session_id),
        "the oldest session made room"
    );
    assert!(sessions.remove(&owner("ana", "device-7"), &devices[7].session_id));
}

#[test]
fn turning_vibe_off_ends_every_session() {
    let sessions = VibeSessions::default();
    let first = sessions.create(owner("ana", "phone"), catalogue(), None, 8).unwrap();

    sessions.clear();

    assert!(!sessions.remove(&owner("ana", "phone"), &first.session_id));
}

#[test]
fn an_empty_catalogue_starts_no_session() {
    let sessions = VibeSessions::default();

    let created = sessions.create(owner("ana", "phone"), Arc::new(Catalogue::new(Vec::new())), None, 9);

    assert_eq!(created, Err(VibeSessionError::Empty));
}

#[test]
fn the_picker_catalogue_holds_only_current_vectors() {
    let folder = std::env::temp_dir().join(format!("phonolite-vibe-catalogue-{}", uuid::Uuid::new_v4()));
    let album = folder.join("music/Artist/Album");
    std::fs::create_dir_all(&album).unwrap();
    for name in ["Current", "Stale", "Other model", "Unreadable", "Missing"] {
        std::fs::write(album.join(format!("{name}.mp3")), name.as_bytes()).unwrap();
    }

    let library = load(&folder);
    let entries = library.track_vector_entries().unwrap();
    let id = |title: &str| {
        entries
            .iter()
            .find(|entry| entry.file_relpath.ends_with(&format!("{title}.mp3")))
            .map(|entry| (entry.track_id.clone(), file_stamp(entry.file_size)))
            .unwrap()
    };
    let row = |model: u8, file_stamp: u32, record: TrackVectorRecord| StoredTrackVectors { model, file_stamp, record };
    let vectors = || TrackVectorRecord::Vectors {
        opening: [20; TRACK_VECTOR_LENGTH],
        body: [-20; TRACK_VECTOR_LENGTH],
    };
    let rows = [
        ("Current", MODEL.id, 0, vectors()),
        ("Stale", MODEL.id, 1, vectors()),
        ("Other model", MODEL.id + 1, 0, vectors()),
        ("Unreadable", MODEL.id, 0, TrackVectorRecord::Unreadable),
    ]
    .map(|(title, model, stamp_offset, record)| {
        let (track_id, file_stamp) = id(title);
        (track_id, row(model, file_stamp + stamp_offset, record))
    });
    library.put_track_vectors(&rows).unwrap();

    let catalogue = build(&library).unwrap();

    assert_eq!(catalogue.len(), 1);
    assert!(catalogue.index_of(&id("Current").0).is_some());
    drop(library);
    let _ = std::fs::remove_dir_all(&folder);
    assert_eq!(DIMENSIONS, TRACK_VECTOR_LENGTH);
}

fn load(folder: &std::path::Path) -> Library {
    let roots = vec![LibraryRoot::new(String::new(), folder.join("music"))];

    Library::load_or_scan(roots, PathBuf::from(folder).join("library.redb")).unwrap().0
}
