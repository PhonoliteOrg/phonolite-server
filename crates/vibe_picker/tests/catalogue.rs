use vibe_picker::{Catalogue, TrackInput, DIMENSIONS};

fn input(id: &str, value: i8) -> TrackInput {
    TrackInput {
        id: id.into(),
        opening: [value; DIMENSIONS],
        body: [value; DIMENSIONS],
        artists: Vec::new(),
        seconds: Some(200.0),
    }
}

#[test]
fn tracks_are_found_by_id_and_a_repeated_id_keeps_its_first_track() {
    let catalogue = Catalogue::new(vec![input("a", 1), input("b", 2), input("a", 3)]);

    assert_eq!(catalogue.len(), 2);
    let a = catalogue.index_of("a").unwrap();
    let b = catalogue.index_of("b").unwrap();
    assert_eq!((catalogue.id(a), catalogue.id(b)), ("a", "b"));
    assert_eq!(catalogue.index_of("missing"), None);
}

#[test]
fn an_empty_catalogue_is_empty() {
    let catalogue = Catalogue::new(Vec::new());

    assert!(catalogue.is_empty());
    assert_eq!(catalogue.len(), 0);
}
