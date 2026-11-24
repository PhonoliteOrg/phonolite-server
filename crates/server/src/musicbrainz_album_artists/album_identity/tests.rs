use super::*;

const ARTIST: &str = "070d193a-845c-479f-980e-bef15710653e";

fn fixture(title: &str, track_titles: &[&str]) -> (IdentityContext, Value) {
    let local = IdentityContext {
        title: title.into(),
        names: vec!["Known Performer".into()],
        display: "Known Performer".into(),
        allow_display_resolution: false,
        discovery_names: vec!["Known Performer".into()],
        tracks: track_titles
            .iter()
            .enumerate()
            .map(|(i, t)| ProgrammeTrack {
                title: (*t).into(),
                duration_ms: 200_000 + i as u32 * 1000,
                disc: Some(1),
                position: Some(i as u16 + 1),
            })
            .collect(),
        fingerprint: "fixture".into(),
    };
    let tracks: Vec<_> = track_titles
        .iter()
        .enumerate()
        .map(|(i, title)| json!({ "position": i + 1, "title": title, "length": 200_000 + i * 1000 }))
        .collect();
    let remote = json!({
        "title": title,
        "artist-credit": [{"name": "Known Performer", "artist": {"id": ARTIST, "name": "Known Performer"}}],
        "media": [{"position": 1, "track-count": track_titles.len(), "tracks": tracks}]
    });
    (local, remote)
}

#[test]
fn duration_backed_labels_preserve_mix_and_performer_boundaries() {
    let (local, mut remote) = fixture("New Album (Deluxe)", &["Song (2025 Remaster)", "Other"]);
    remote["title"] = json!("New Album");
    remote["media"][0]["tracks"][0]["title"] = json!("Song");
    let evidence = validate_programme(&local, &remote).unwrap();
    assert!(!evidence.strict_credit_eligible);
    remote["media"][0]["tracks"][0]["title"] = json!("Song (Live)");
    assert!(validate_programme(&local, &remote).is_err());
    remote["media"][0]["tracks"][0]["title"] = json!("Song");
    remote["artist-credit"][0]["artist"]["name"] = json!("Another Performer");
    remote["artist-credit"][0]["name"] = json!("Another Performer");
    assert!(validate_programme(&local, &remote).is_err());
}

#[test]
fn same_title_and_count_cannot_authenticate_reordered_or_expanded_files() {
    let (local, mut remote) = fixture("New Album", &["First", "Second", "Third"]);
    remote["media"][0]["tracks"][0]["title"] = json!("Second");
    assert!(validate_programme(&local, &remote).is_err());
    remote["media"][0]["tracks"] = json!([{"title":"First","length":200000}]);
    remote["media"][0]["track-count"] = json!(1);
    assert!(validate_programme(&local, &remote).is_err());
}

#[test]
fn missing_numbered_track_can_only_establish_group_metadata() {
    let (mut local, remote) = fixture("New Album", &["One", "Two", "Three", "Four", "Five", "Six"]);
    local.tracks.remove(2);
    let evidence = validate_programme(&local, &remote).unwrap();
    assert_eq!(evidence.match_kind, "numbered_duration_backed_subset");
    assert!(!evidence.strict_credit_eligible);
    for track in &mut local.tracks {
        track.position = None;
    }

    assert!(validate_programme(&local, &remote).is_err());
}

#[test]
fn classical_catalogue_and_movement_need_complete_duration_evidence() {
    let (local, mut remote) = fixture(
        "Vivaldi: Seasons",
        &["Concerto RV 269, Op. 8 No. 1: I. Allegro", "Concerto RV 269, Op. 8 No. 1: II. Largo"],
    );
    remote["artist-credit"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"Vivaldi","artist":{"id":"4c8ead39-b9df-4c56-a27c-51bc049cfd48","name":"Vivaldi"}}));
    remote["title"] = json!("Seasons");
    remote["media"][0]["tracks"][0]["title"] = json!("Le stagioni Op. 8 No. 1, RV 269: I. Allegro");
    remote["media"][0]["tracks"][1]["title"] = json!("Le stagioni Op. 8 No. 1, RV 269: II. Adagio");
    assert!(validate_programme(&local, &remote).is_ok());
    remote["media"][0]["tracks"][1]["length"] = json!(240000);
    assert!(validate_programme(&local, &remote).is_err());
    remote["media"][0]["tracks"][1]["length"] = json!(201000);
    remote["media"][0]["tracks"][1]["title"] = json!("Le stagioni Op. 8 No. 1, RV 269: III. Allegro");
    assert!(validate_programme(&local, &remote).is_err());
}

#[test]
fn conflicting_alias_ids_and_incomplete_artist_evidence_are_rejected() {
    let (_, mut remote) = fixture("New Album", &["One"]);
    let mut conflicting = remote["artist-credit"][0].clone();
    conflicting["artist"]["id"] = json!("4c8ead39-b9df-4c56-a27c-51bc049cfd48");
    remote["artist-credit"].as_array_mut().unwrap().push(conflicting);
    assert!(provider_credits(&remote).is_none());
    remote["artist-credit"][1]["artist"]["id"] = json!("");
    assert!(provider_credits(&remote).is_none());
}

#[test]
fn identical_titles_cannot_hide_different_performance_durations() {
    let (local, mut remote) = fixture("New Album", &["First", "Second"]);
    remote["media"][0]["tracks"][1]["length"] = json!(501000);
    assert!(validate_programme(&local, &remote).is_err());
}

#[test]
fn original_base_and_classical_work_each_retain_discovery_budget() {
    let (mut local, _) = fixture("Chopin : Nocturnes (1999 remastered)", &["Nocturnes Op. 9 No. 1"]);
    local.discovery_names = vec!["Arthur Rubinstein".into()];
    let planned = queries(&local);
    assert!(planned.len() <= MAX_SEARCHES);
    assert!(planned
        .iter()
        .any(|(group, query)| *group && query.contains("releasegroup:\"Nocturnes\"")));
    assert!(planned.iter().any(|(group, query)| !*group && query.contains("release:\"Nocturnes\"")));
}

#[test]
fn group_binding_requires_declared_identity_and_verified_redirect() {
    let (_, mut release) = fixture("Side B (Deluxe)", &["One"]);
    let group = json!({
        "id": "bc217c64-db43-4311-9b73-fca6d25c4ac5",
        "title": "Parent Album",
        "artist-credit": release["artist-credit"]
    });
    release["release-group"] = json!({"id":"23b13e7b-ad85-4aaa-9441-6707503efe11","title":"Side B (Deluxe)"});
    assert!(!group_is_bound(&release, &group, false));
    assert!(group_is_bound(&release, &group, true));
    release["release-group"]["title"] = json!("Unrelated Album");
    assert!(!group_is_bound(&release, &group, true));
    assert!(!public_id("00000000-0000-0000-0000-000000000000"));
    assert!(!public_id("BC217C64-DB43-4311-9B73-FCA6D25C4AC5"));
}

#[test]
fn captured_seventeen_programmes_replay_without_http() {
    let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/musicbrainz_programmes.json")).unwrap();
    let cases = fixture["albums"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    for case in cases {
        let local = IdentityContext {
            title: case["album"].as_str().unwrap().into(),
            names: serde_json::from_value(case["names"].clone()).unwrap(),
            display: case["display"].as_str().unwrap().into(),
            allow_display_resolution: case["allow_display_resolution"].as_bool().unwrap(),
            discovery_names: serde_json::from_value(case["names"].clone()).unwrap(),
            tracks: serde_json::from_value(case["local_tracks"].clone()).unwrap(),
            fingerprint: "captured-fixture".into(),
        };
        let results: Vec<_> = case["provider_releases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| validate_programme(&local, r))
            .collect();
        let accepted = results.iter().any(Result::is_ok);
        assert_eq!(accepted, case["expected_accepted"].as_bool().unwrap(), "{}: {:?}", local.title, results);
        // Changing the independent performer must reject the very same
        // programme and composer/catalogue identity.
        let mut wrong_performer = local.clone();
        wrong_performer.names = vec!["Unmentioned Different Performer".into()];
        wrong_performer.display = "Unmentioned Different Performer".into();
        assert!(case["provider_releases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| validate_programme(&wrong_performer, r).is_err()));
    }

    for control in fixture["wrong_controls"].as_array().unwrap() {
        let case = cases.iter().find(|c| c["album"] == control["context_album"]).unwrap();
        let local = IdentityContext {
            title: case["album"].as_str().unwrap().into(),
            names: serde_json::from_value(case["names"].clone()).unwrap(),
            display: case["display"].as_str().unwrap().into(),
            allow_display_resolution: case["allow_display_resolution"].as_bool().unwrap(),
            discovery_names: serde_json::from_value(case["names"].clone()).unwrap(),
            tracks: serde_json::from_value(case["local_tracks"].clone()).unwrap(),
            fingerprint: "captured-negative-fixture".into(),
        };
        assert!(
            validate_programme(&local, &control["provider_release"]).is_err(),
            "{}",
            control["expected_rejection"]
        );
    }
}

#[test]
fn composer_performer_dual_role_is_independent_but_composer_only_is_not() {
    let mut names = vec!["Known Performer".into()];
    retain_independent_performers(&mut names, &["Known Performer".into()], Some("known performer"));
    assert_eq!(names, ["Known Performer"]);
    let mut names = vec!["Chopin".into(), "Arthur Rubinstein".into()];
    retain_independent_performers(&mut names, &["Frédéric Chopin".into()], Some("arthur rubinstein"));
    assert_eq!(names, ["Arthur Rubinstein"]);
}
