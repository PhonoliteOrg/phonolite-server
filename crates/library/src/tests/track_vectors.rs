use std::fs;

use super::fixtures::TestWorkspace;
use crate::{file_stamp, StoredTrackVectors, TrackVectorRecord, TRACK_VECTOR_LENGTH};

fn vectors(model: u8, file_stamp: u32, seed: i8) -> StoredTrackVectors {
    StoredTrackVectors {
        model,
        file_stamp,
        record: TrackVectorRecord::Vectors {
            opening: [seed; TRACK_VECTOR_LENGTH],
            body: std::array::from_fn(|index| if index % 2 == 0 { -127 } else { 127 }),
        },
    }
}

#[test]
fn rows_round_trip_beside_their_tracks() {
    let workspace = TestWorkspace::new("vectors-round-trip");
    workspace.write_audio("root/Artist/Album/One.mp3");
    workspace.write_audio("root/Artist/Album/Two.mp3");
    let library = workspace.load_library(&[("", "root")]);

    let entries = library.track_vector_entries().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| entry.stored.is_none()));

    let readable = vectors(1, file_stamp(entries[0].file_size), -3);
    let unreadable = StoredTrackVectors {
        model: 1,
        file_stamp: file_stamp(entries[1].file_size),
        record: TrackVectorRecord::Unreadable,
    };
    let rows = [
        (entries[0].track_id.clone(), readable.clone()),
        (entries[1].track_id.clone(), unreadable.clone()),
        ("not-a-track".to_owned(), vectors(1, 0, 9)),
    ];
    assert_eq!(library.put_track_vectors(&rows).unwrap(), 2);

    let stored = library.track_vector_entries().unwrap();
    let find = |id: &str| stored.iter().find(|entry| entry.track_id == id).unwrap().stored.clone();
    assert_eq!(find(&entries[0].track_id), Some(readable.clone()));
    assert_eq!(find(&entries[1].track_id), Some(unreadable));
    assert_eq!(library.track_vectors(&entries[0].track_id).unwrap(), Some(readable));
    assert_eq!(library.track_vectors("not-a-track").unwrap(), None);
}

#[test]
fn scans_keep_rows_and_pruning_removes_only_deleted_tracks() {
    let workspace = TestWorkspace::new("vectors-prune");
    workspace.write_audio("root/Artist/Album/Kept.mp3");
    workspace.write_audio("root/Artist/Album/Removed.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let rows = library
        .track_vector_entries()
        .unwrap()
        .into_iter()
        .map(|entry| (entry.track_id, vectors(1, file_stamp(entry.file_size), 5)))
        .collect::<Vec<_>>();
    library.put_track_vectors(&rows).unwrap();

    fs::remove_file(workspace.path("root/Artist/Album/Removed.mp3")).unwrap();
    library.rescan().unwrap();

    // The scan leaves the removed track's row; pruning is the indexer's step.
    assert_eq!(library.track_vector_entries().unwrap().len(), 1);
    assert_eq!(library.prune_track_vectors().unwrap(), 1);
    assert_eq!(library.prune_track_vectors().unwrap(), 0);

    let remaining = library.track_vector_entries().unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].stored.is_some());
}

#[test]
fn an_empty_catalogue_keeps_every_row() {
    let workspace = TestWorkspace::new("vectors-empty-catalogue");
    workspace.write_audio("root/Artist/Album/Only.mp3");
    let library = workspace.load_library(&[("", "root")]);
    let entry = library.track_vector_entries().unwrap().remove(0);
    library.put_track_vectors(&[(entry.track_id, vectors(1, 0, 1))]).unwrap();

    fs::remove_file(workspace.path("root/Artist/Album/Only.mp3")).unwrap();
    library.rescan().unwrap();

    assert!(library.track_vector_entries().unwrap().is_empty());
    assert_eq!(library.prune_track_vectors().unwrap(), 0);
}
