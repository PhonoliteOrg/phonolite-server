use common::{artist_identity_id, stable_id, Artist};

use super::discovery::{artist_search_tokens, edition_base_title};
use super::{build_release_queries, dedupe_key, default_artist_name_map, materialize_artists, rank_selected_album_artists};

fn local_fixture(year: Option<i32>, tracks: usize) -> super::LocalAlbumInfo {
    super::LocalAlbumInfo {
        allow_display_resolution: false,
        album_hint: "Album".to_owned(),
        artist_hint: "Artist".to_owned(),
        local_artist_names: vec!["Artist".to_owned()],
        year_hint: year,
        track_artists: Vec::new(),
        track_titles: Vec::new(),
        track_count: tracks,
    }
}

fn candidate_fixture(id: Option<&str>, score: Option<f64>) -> super::ReleaseSearchCandidate {
    super::ReleaseSearchCandidate {
        id: id.map(str::to_owned),
        score,
    }
}

fn release_fixture(title: &str, year: Option<i32>, tracks: usize, artist: &str) -> super::ReleaseDetail {
    super::ReleaseDetail {
        title: Some(title.to_owned()),
        date: year.map(|year| year.to_string()),
        artist_credit: Some(vec![serde_json::json!({
            "name": artist, "artist": {"id": "fixture-artist", "name": "Artist"}
        })]),
        media: vec![super::ReleaseMedium {
            track_count: Some(tracks),
            tracks: Vec::new(),
        }],
    }
}

fn credited_release(title: &str, artist: &str) -> super::ReleaseDetail {
    let mut release = release_fixture(title, Some(2005), 12, artist);
    release.artist_credit = Some(vec![serde_json::json!({
        "name": artist, "artist": {"id": artist, "name": artist}
    })]);
    release
}

fn source_album(names: &[&str]) -> common::Album {
    serde_json::from_value(serde_json::json!({
        "id": "album", "artist_id": artist_identity_id(names[0]),
        "artist_names": names, "title": "The Four Seasons", "year": 2005,
        "folder_relpath": "Vivaldi/The Four Seasons", "cover_ref": null
    }))
    .unwrap()
}

#[test]
fn repeated_song_guests_require_release_billing_to_qualify_as_album_artists() {
    let mut release = release_fixture("Album", Some(2026), 4, "Main");
    let source = source_album(&["Main"]);
    let track_artists = vec!["Main; Guest".to_owned(); 4];
    let release_artists = super::collect_release_artists(&release);
    assert_eq!(
        super::locally_supported_artists(&release_artists, &source, &track_artists, &default_artist_name_map()),
        ["Main"]
    );
    release.artist_credit.as_mut().unwrap().push(serde_json::json!({
        "name": "Guest", "artist": {"id": "guest", "name": "Guest"}
    }));
    let joint_billing = super::collect_release_artists(&release);
    assert_eq!(
        super::locally_supported_artists(&joint_billing, &source, &track_artists, &default_artist_name_map()),
        ["Main", "Guest"]
    );
}

#[tokio::test]
async fn a_composer_match_cannot_import_an_unconfirmed_performer() {
    let source = source_album(&["Antonio Vivaldi"]);
    let mut local = super::build_local_album_info(&source, 12);
    local.track_artists = vec!["Antonio Vivaldi".to_owned(); 12];
    let remote: super::ReleaseDetail = serde_json::from_value(serde_json::json!({
        "title": "The Four Seasons", "date": "2005",
        "artist-credit": [
            {"name": "Antonio Vivaldi", "artist": {"id": "composer", "name": "Antonio Vivaldi"}},
            {"name": "Unconfirmed Performer", "artist": {"id": "performer", "name": "Unconfirmed Performer"}}
        ],
        "media": [{"track-count": 12}]
    }))
    .unwrap();
    let matched = super::best_matching_release(&local, &[candidate_fixture(Some("perfect-but-ambiguous"), Some(100.0))], |_| {
        std::future::ready(Ok(remote.clone()))
    })
    .await
    .unwrap();
    let supported = super::locally_supported_artists(
        &super::collect_release_artists(&matched),
        &source,
        &local.track_artists,
        &default_artist_name_map(),
    );
    assert_eq!(supported, ["Antonio Vivaldi"]);
}

#[test]
fn named_local_performers_and_explicit_tag_lists_support_additional_credits() {
    let source = source_album(&["Antonio Vivaldi"]);
    let selected = [
        "Antonio Vivaldi".to_owned(),
        "Janine Jansen".to_owned(),
        "Another Performer".to_owned(),
        "Unknown Guest".to_owned(),
    ];
    let supported = super::locally_supported_artists(
        &selected,
        &source,
        &["Janine Jansen; Another Performer".to_owned()],
        &default_artist_name_map(),
    );
    assert_eq!(supported, ["Antonio Vivaldi", "Janine Jansen", "Another Performer"]);
}

#[test]
fn remote_aliases_and_band_punctuation_do_not_manufacture_local_artist_evidence() {
    let source = source_album(&["AC/DC"]);
    let selected = [
        "AC/DC".to_owned(),
        "AC".to_owned(),
        "DC".to_owned(),
        "Earth".to_owned(),
        "Wind".to_owned(),
        "Fire".to_owned(),
        "Remote Canonical Artist".to_owned(),
        "Kanye West".to_owned(),
    ];
    let supported = super::locally_supported_artists(
        &selected,
        &source,
        &["Earth, Wind & Fire".to_owned(), "Local Artist Alias".to_owned(), "Ye".to_owned()],
        &default_artist_name_map(),
    );
    assert_eq!(supported, ["AC/DC", "Kanye West"]);
}

#[tokio::test]
async fn four_seasons_requires_the_local_performer_even_for_a_perfect_search_hit() {
    let mut local = local_fixture(Some(2005), 12);
    local.album_hint = "The Four Seasons".to_owned();
    local.artist_hint = "Janine Jansen".to_owned();
    let wrong = credited_release("The Four Seasons", "Jacques Loussier Trio");
    let right = credited_release("The Four Seasons", "Janine Jansen");
    let candidates = [
        candidate_fixture(Some("wrong"), Some(100.0)),
        candidate_fixture(Some("right"), Some(80.0)),
    ];
    let release = super::best_matching_release(&local, &candidates, |id| {
        std::future::ready(Ok(if id == "wrong" { wrong.clone() } else { right.clone() }))
    })
    .await
    .unwrap();

    assert_eq!(super::collect_release_artists(&release), ["Janine Jansen"]);
    assert!(
        super::best_matching_release(&local, &candidates[..1], |_| { std::future::ready(Ok(wrong.clone())) })
            .await
            .is_none()
    );
}

#[test]
fn identity_validation_rejects_missing_credits_unknown_artists_and_other_versions() {
    let mut local = local_fixture(Some(2020), 10);
    let mut release = credited_release("Album", "Artist");
    assert!(super::release_matches_local_identity(&local, &release));
    release.artist_credit = None;
    assert!(!super::release_matches_local_identity(&local, &release));
    release = credited_release("Album (Live)", "Artist");
    assert!(!super::release_matches_local_identity(&local, &release));
    for name in ["", "Unknown Artist", "Various Artists"] {
        local.artist_hint = name.to_owned();
        release = credited_release("Album", name);
        assert!(!super::release_matches_local_identity(&local, &release));
    }
}

#[test]
fn artist_identity_accepts_release_credit_aliases_but_never_track_aliases() {
    let local = local_fixture(Some(2020), 10);
    let release: super::ReleaseDetail = serde_json::from_value(serde_json::json!({
        "title": "Album",
        "artist-credit": [{"name": "Artist", "artist": {"id": "a", "name": "Canonical"}}]
    }))
    .unwrap();
    assert!(super::release_matches_local_identity(&local, &release));

    let release: super::ReleaseDetail = serde_json::from_value(serde_json::json!({
        "title": "Album",
        "artist-credit": [{"artist": {"id": "other", "name": "Other Artist"}}],
        "media": [{"tracks": [{
            "artist-credit": [{"name": "Artist", "artist": {"id": "other", "name": "Other Artist"}}]
        }]}]
    }))
    .unwrap();
    assert!(!super::release_matches_local_identity(&local, &release));
}

#[test]
fn conflicting_artist_aliases_are_not_canonicalized() {
    let release: super::ReleaseDetail = serde_json::from_value(serde_json::json!({
        "artist-credit": [{"name": "Shared Name", "artist": {"id": "a", "name": "First Artist"}}],
        "media": [{"tracks": [{
            "artist-credit": [{"name": "Shared Name", "artist": {"id": "b", "name": "Second Artist"}}]
        }]}]
    }))
    .unwrap();
    let map = super::infer_name_map_from_release(&release);
    assert!(!map.contains_key(&dedupe_key("Shared Name")));
}

#[test]
fn verified_alias_keeps_the_original_local_primary_identity() {
    let source: common::Album = serde_json::from_value(serde_json::json!({
        "id": "album", "artist_id": artist_identity_id("Ye"),
        "artist_names": ["Ye"], "title": "Album", "year": null,
        "folder_relpath": "Ye/Album", "cover_ref": null
    }))
    .unwrap();
    let map = default_artist_name_map();
    let remote = materialize_artists(&["Guest Artist".to_owned(), "Kanye West".to_owned()], &[], &map);
    let artists = super::preserve_local_primary(remote, &source, &[], &map);
    assert_eq!(artists[0].id, source.artist_id);
    assert_eq!(artists[0].name, "Ye");
    assert_eq!(artists.len(), 2);
    assert_eq!(artists[1].name, "Guest Artist");
}

#[test]
fn track_credits_require_matching_titles_and_order_not_just_count() {
    let mut local = local_fixture(Some(2020), 2);
    local.track_titles = vec!["First".to_owned(), "Second".to_owned()];
    let mut release: super::ReleaseDetail = serde_json::from_value(serde_json::json!({
        "media": [{"tracks": [
            {"title": "First"}, {"recording": {"title": "Second"}}
        ]}]
    }))
    .unwrap();
    assert!(super::release_tracks_align(&local, &release));
    release.media[0].tracks.reverse();
    assert!(!super::release_tracks_align(&local, &release));
    release.media[0].tracks.pop();
    assert!(!super::release_tracks_align(&local, &release));
    local.track_titles.clear();
    assert!(!super::release_tracks_align(&local, &release));
}

#[test]
fn duplicated_prince_display_requires_complete_provider_ids_and_an_aligned_tracklist() {
    let mut local = local_fixture(Some(1984), 2);
    local.allow_display_resolution = true;
    local.album_hint = "Purple Rain".into();
    local.artist_hint = "Prince, Prince and the Revolution".into();
    local.track_titles = vec!["Let's Go Crazy".into(), "Take Me with U".into()];
    let mut release: super::ReleaseDetail = serde_json::from_value(serde_json::json!({
        "title": "Purple Rain", "date": "1984",
        "artist-credit": [
            {"name": "Prince", "joinphrase": " and ", "artist": {
                "id": "070d193a-845c-479f-980e-bef15710653e", "name": "Prince"}},
            {"name": "the Revolution", "joinphrase": "", "artist": {
                "id": "4c8ead39-b9df-4c56-a27c-51bc049cfd48", "name": "The Revolution"}}
        ],
        "media": [{"tracks": [{"title": "Let's Go Crazy"}, {"title": "Take Me with U"}]}]
    }))
    .unwrap();
    assert!(super::release_matches_local_identity(&local, &release));
    let credits = super::provider_artist_credits(&release);
    assert_eq!(credits[0].join_phrase, " and ");
    let resolved = library::resolve_display_credit(&local.artist_hint, &credits).unwrap();
    assert_eq!(
        resolved.iter().map(|credit| credit.name.as_str()).collect::<Vec<_>>(),
        ["Prince", "The Revolution"]
    );

    local.allow_display_resolution = false;
    assert!(!super::release_matches_local_identity(&local, &release));
    local.allow_display_resolution = true;
    release.media[0].tracks.reverse();
    assert!(!super::release_matches_local_identity(&local, &release));
    release.media[0].tracks.reverse();
    release.artist_credit.as_mut().unwrap()[1]["artist"].as_object_mut().unwrap().remove("id");
    assert!(super::provider_artist_credits(&release).is_empty());
    assert!(!super::release_matches_local_identity(&local, &release));
}

fn prince_expanded_fixture() -> (super::LocalAlbumInfo, super::ReleaseDetail) {
    let mut local = local_fixture(Some(1985), 22);
    local.allow_display_resolution = true;
    local.album_hint = "Around The World In A Day (Deluxe Expanded Edition)".into();
    local.artist_hint = "Prince, Prince and the Revolution".into();
    local.local_artist_names = vec![local.artist_hint.clone()];
    // Synthetic track names test an expanded catalog without implying that
    // this user-specific edition exists in the live provider catalog.
    local.track_titles = (1..=22).map(|number| format!("Track {number}")).collect();
    let tracks = local
        .track_titles
        .iter()
        .map(|title| serde_json::json!({"title": title}))
        .collect::<Vec<_>>();
    let release = serde_json::from_value(serde_json::json!({
        "title": "Around The World In A Day", "date": "1985",
        "artist-credit": [
            {"name": "Prince", "joinphrase": " and ", "artist": {
                "id": "070d193a-845c-479f-980e-bef15710653e", "name": "Prince"}},
            {"name": "the Revolution", "joinphrase": "", "artist": {
                "id": "4c8ead39-b9df-4c56-a27c-51bc049cfd48", "name": "The Revolution"}}
        ],
        "media": [{"tracks": tracks}]
    }))
    .unwrap();
    (local, release)
}

#[tokio::test]
async fn expanded_title_fallback_selects_only_the_fully_aligned_twenty_two_track_release() {
    let (local, right) = prince_expanded_fixture();
    let mut standard = right.clone();
    standard.media[0].tracks.truncate(9);
    let mut wrong_performer = right.clone();
    wrong_performer.artist_credit = credited_release("unused", "Another Performer").artist_credit;
    let candidates = [
        candidate_fixture(Some("standard"), Some(100.0)),
        candidate_fixture(Some("wrong-performer"), Some(100.0)),
        candidate_fixture(Some("expanded"), Some(80.0)),
    ];
    let selected = super::best_matching_release(&local, &candidates, |id| {
        std::future::ready(Ok(match id.as_str() {
            "standard" => standard.clone(),
            "wrong-performer" => wrong_performer.clone(),
            _ => right.clone(),
        }))
    })
    .await
    .unwrap();

    assert_eq!(super::collect_release_artists(&selected), ["Prince", "the Revolution"]);
    assert!(super::release_tracks_align(&local, &selected));
    assert!(super::best_matching_release(&local, &candidates[..2], |id| {
        std::future::ready(Ok(if id == "standard" { standard.clone() } else { wrong_performer.clone() }))
    })
    .await
    .is_none());
}

#[test]
fn edition_title_variants_require_every_track_and_complete_supported_artist_ids() {
    let (local, right) = prince_expanded_fixture();
    assert!(super::release_matches_local_identity(&local, &right));
    let mut release = right.clone();
    release.title = Some("Around The World In A Day [25th Anniversary Remastered Edition]".into());
    assert!(super::release_matches_local_identity(&local, &release));

    release = right.clone();
    release.media[0].tracks.swap(0, 1);
    assert!(!super::release_matches_local_identity(&local, &release));
    release = right.clone();
    release.media[0].tracks.pop();
    assert!(!super::release_matches_local_identity(&local, &release));
    release = right.clone();
    release.media[0].tracks[0].title = Some("Different recording".into());
    assert!(!super::release_matches_local_identity(&local, &release));
    release = right.clone();
    release.artist_credit.as_mut().unwrap()[1]["artist"].as_object_mut().unwrap().remove("id");
    assert!(!super::release_matches_local_identity(&local, &release));
    release = right.clone();
    release.artist_credit.as_mut().unwrap().push(serde_json::json!({
        "name": "Unmentioned Guest", "artist": {"id": "guest", "name": "Unmentioned Guest"}
    }));
    assert!(!super::release_matches_local_identity(&local, &release));
    release = right.clone();
    release.artist_credit.as_mut().unwrap().remove(0);
    assert!(!super::release_matches_local_identity(&local, &release));
}

#[test]
fn explicit_local_artist_names_support_edition_variants_without_parsing_display_punctuation() {
    let (template, right) = prince_expanded_fixture();
    let mut album = source_album(&["Prince", "The Revolution"]);
    album.title = template.album_hint;
    let mut local = super::build_local_album_info(&album, 22);
    local.track_titles = template.track_titles;
    assert!(!local.allow_display_resolution);
    assert_eq!(local.artist_hint, "Prince");
    assert_eq!(local.local_artist_names, ["Prince", "The Revolution"]);
    assert!(super::release_matches_local_identity(&local, &right));

    let mut release = right.clone();
    release.artist_credit.as_mut().unwrap().pop();
    assert!(!super::release_matches_local_identity(&local, &release));
    local.local_artist_names = vec!["Prince".into()];
    assert!(!super::release_matches_local_identity(&local, &right));
    local.local_artist_names = vec!["Prince, Prince and the Revolution".into()];
    local.artist_hint = local.local_artist_names[0].clone();
    assert!(!super::release_matches_local_identity(&local, &right));
}

#[test]
fn edition_variants_reject_conflicting_aliases_and_identity_collapses() {
    let (mut local, right) = prince_expanded_fixture();
    local.allow_display_resolution = false;
    local.artist_hint = "Prince".into();
    local.local_artist_names = vec!["Prince".into(), "The Revolution".into()];
    let mut release = right.clone();
    // A canonical name and its alias cannot merge two established local
    // artists into a single provider identity.
    release.artist_credit.as_mut().unwrap().pop();
    release.artist_credit.as_mut().unwrap()[0]["name"] = "The Revolution".into();
    assert!(!super::release_matches_local_identity(&local, &release));

    // A shared alias cannot authenticate an additional, distinct artist ID.
    local.local_artist_names = vec!["Prince".into()];
    release = right.clone();
    release.artist_credit.as_mut().unwrap()[1]["name"] = "Prince".into();
    assert!(!super::release_matches_local_identity(&local, &release));
    release.artist_credit.as_mut().unwrap()[1]["artist"]["name"] = "Prince".into();
    assert!(!super::release_matches_local_identity(&local, &release));

    // Repeated references to the same authenticated identity are harmless.
    release.artist_credit.as_mut().unwrap()[1]["artist"]["id"] = "070d193a-845c-479f-980e-bef15710653e".into();
    assert!(super::release_matches_local_identity(&local, &release));
}

#[test]
fn release_queries_prefer_full_title_and_only_strip_known_trailing_edition_qualifiers() {
    let full = "Around The World In A Day (Deluxe Expanded Edition)";
    let queries = build_release_queries(Some("Prince, Prince and the Revolution"), full);
    assert_eq!(queries.len(), 6);
    assert!(queries[..3].iter().all(|query| query.contains(&format!(r#"release:"{full}""#))));
    assert!(queries[3..].iter().all(|query| query.contains(r#"release:"Around The World In A Day""#)));

    for suffix in [
        "(Deluxe Edition)",
        "[Super Deluxe Expanded Edition]",
        "(2011 Remaster)",
        "(Remastered)",
        "(25th Anniversary Edition)",
    ] {
        let title = format!("Album {suffix}");
        assert_eq!(edition_base_title(&title), Some("Album"));
    }

    for title in [
        "Album (Live)",
        "Album (The Motion Picture)",
        "Album (Deluxe Live at Wembley)",
        "Album (Special Edition)",
        "Album (Live (Deluxe))",
        "Album(Deluxe)",
        "(Deluxe Edition)",
        "Album (Expanded Experience)",
    ] {
        assert_eq!(edition_base_title(title), None, "{title}");
        assert_eq!(build_release_queries(Some("Artist"), title).len(), 3, "{title}");
    }

    let (mut local, right) = prince_expanded_fixture();
    local.album_hint = "Around The World In A Day (Live)".into();
    assert!(!super::release_matches_local_identity(&local, &right));
}

#[tokio::test]
async fn unmatched_release_diagnostics_distinguish_fetch_title_tracks_ids_and_artists() {
    let (local, right) = prince_expanded_fixture();
    let candidates = [
        candidate_fixture(None, Some(100.0)),
        candidate_fixture(Some("fetch-failed"), Some(100.0)),
        candidate_fixture(Some("wrong-title"), Some(100.0)),
        candidate_fixture(Some("wrong-tracks"), Some(100.0)),
        candidate_fixture(Some("missing-ids"), Some(100.0)),
        candidate_fixture(Some("wrong-artist"), Some(100.0)),
    ];
    let mut diagnostics = super::ReleaseMatchDiagnostics::default();
    assert!(super::best_matching_release_with_diagnostics(
        &local,
        &candidates,
        |id| {
            let mut release = right.clone();
            match id.as_str() {
                "fetch-failed" => return std::future::ready(Err("provider unavailable".into())),
                "wrong-title" => release.title = Some("Unrelated Album".into()),
                "wrong-tracks" => {
                    release.media[0].tracks.pop();
                }
                "missing-ids" => {
                    release.artist_credit.as_mut().unwrap()[0]["artist"].as_object_mut().unwrap().remove("id");
                }
                _ => release.artist_credit = credited_release("unused", "Another Performer").artist_credit,
            }
            std::future::ready(Ok(release))
        },
        &mut diagnostics
    )
    .await
    .is_none());
    assert_eq!(diagnostics.candidates, 6);
    let summary = diagnostics.summary();
    for reason in [
        "release detail fetch failed: 1",
        "missing release IDs: 1",
        "title mismatch: 1",
        "track count, titles or order mismatch: 1",
        "missing structured artist IDs: 1",
        "artist identities not supported locally: 1",
    ] {
        assert!(summary.contains(reason), "{summary}");
    }

    assert_eq!(super::ReleaseMatchDiagnostics::default().summary(), "no search candidates");
}

#[test]
fn structured_provider_group_credit_is_one_identity_even_with_a_joint_display() {
    let release: super::ReleaseDetail = serde_json::from_value(serde_json::json!({
        "title": "Raising Sand",
        "artist-credit": [{"name": "Robert Plant | Alison Krauss", "artist": {
            "id": "38eb4af8-2282-4b8f-8819-1c7f92640dde", "name": "Robert Plant & Alison Krauss"}}]
    }))
    .unwrap();
    let credits = super::provider_artist_credits(&release);
    let resolved = library::resolve_display_credit("Robert Plant | Alison Krauss", &credits).unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].artist_id, "38eb4af8-2282-4b8f-8819-1c7f92640dde");
    assert_eq!(super::collect_release_artists(&release), ["Robert Plant | Alison Krauss"]);
}

#[test]
fn identity_validation_keeps_non_latin_names_distinct() {
    let mut local = local_fixture(None, 0);
    local.artist_hint = "東京".to_owned();
    local.album_hint = "Album 東京".to_owned();
    assert!(super::release_matches_local_identity(&local, &credited_release("Album 東京", "東京")));
    assert!(!super::release_matches_local_identity(&local, &credited_release("Album 大阪", "東京")));
    assert!(!super::release_matches_local_identity(&local, &credited_release("Album 東京", "大阪")));
}

#[tokio::test]
async fn perfect_release_skips_remaining_24_requests_and_retains_first_tie() {
    let local = local_fixture(Some(2020), 10);
    let candidates: Vec<_> = (0..25).map(|index| candidate_fixture(Some(&index.to_string()), Some(100.0))).collect();
    let mut requests = 0;
    let release = super::best_matching_release(&local, &candidates, |id| {
        requests += 1;
        std::future::ready(Ok(release_fixture("Album", Some(2020), 10, &id)))
    })
    .await
    .unwrap();

    assert_eq!(requests, 1);
    assert_eq!(super::collect_release_artists(&release), ["0"]);
}

#[tokio::test]
async fn missing_local_year_and_count_use_lower_bound_without_changing_ties() {
    let local = local_fixture(None, 0);
    let candidates = [candidate_fixture(Some("first"), None), candidate_fixture(Some("second"), Some(0.0))];
    let mut requests = 0;
    let release = super::best_matching_release(&local, &candidates, |id| {
        requests += 1;
        std::future::ready(Ok(release_fixture("Album", Some(2020), 10, &id)))
    })
    .await
    .unwrap();

    assert_eq!(requests, 1);
    assert_eq!(super::collect_release_artists(&release), ["first"]);
}

#[tokio::test]
async fn successful_duplicate_release_ids_reuse_details_with_new_search_score() {
    let local = local_fixture(Some(2020), 10);
    let candidates = [
        candidate_fixture(Some("same"), Some(50.0)),
        candidate_fixture(Some("same"), Some(100.0)),
        candidate_fixture(Some("cannot_win"), Some(99.0)),
    ];
    let mut requests = 0;
    let release = super::best_matching_release(&local, &candidates, |id| {
        requests += 1;
        std::future::ready(Ok(release_fixture("Album", Some(2020), 10, &id)))
    })
    .await
    .unwrap();

    assert_eq!(requests, 1);
    assert_eq!(super::collect_release_artists(&release), ["same"]);
}

#[tokio::test]
async fn failed_duplicate_release_can_recover_and_missing_ids_do_not_fetch() {
    let local = local_fixture(Some(2020), 10);
    let candidates = [
        candidate_fixture(None, Some(100.0)),
        candidate_fixture(Some("same"), Some(100.0)),
        candidate_fixture(Some("same"), Some(100.0)),
    ];
    let mut requests = 0;
    let release = super::best_matching_release(&local, &candidates, |id| {
        requests += 1;
        std::future::ready(if requests == 1 {
            Err("provider unavailable".to_owned())
        } else {
            Ok(release_fixture("Album", Some(2020), 10, &id))
        })
    })
    .await;

    assert!(release.is_some());
    assert_eq!(requests, 2);
}

#[tokio::test]
async fn no_candidates_or_all_failed_details_return_no_match() {
    let local = local_fixture(Some(2020), 10);
    let mut requests = 0;
    let mut fetch = |_| {
        requests += 1;
        std::future::ready(Err("not available".to_owned()))
    };
    assert!(super::best_matching_release(&local, &[], &mut fetch).await.is_none());
    let candidates = [candidate_fixture(Some("failed"), Some(100.0))];
    assert!(super::best_matching_release(&local, &candidates, &mut fetch).await.is_none());
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn pruning_matches_exhaustive_scoring_for_partial_and_different_releases() {
    let releases = [
        release_fixture("Other", None, 0, "other"),
        release_fixture("Albums", Some(2018), 8, "close"),
        release_fixture("Album", Some(2020), 10, "perfect"),
        release_fixture("Album", Some(2020), 10, "equal"),
    ];
    for year in [None, Some(2020), Some(2010)] {
        for tracks in [0, 10, 20] {
            for search_score in [None, Some(-10.0), Some(50.0), Some(100.0), Some(150.0)] {
                let local = local_fixture(year, tracks);
                let candidates: Vec<_> = (0..releases.len())
                    .map(|index| candidate_fixture(Some(&index.to_string()), search_score))
                    .collect();
                let mut expected = None;
                let mut best_score = -1.0;
                for (candidate, release) in candidates.iter().zip(&releases) {
                    let score = super::candidate_score(&local, candidate, release);
                    assert!(score <= super::candidate_score_upper_bound(&local, candidate));
                    if super::release_matches_local_identity(&local, release) && score > best_score {
                        best_score = score;
                        expected = Some(super::collect_release_artists(release));
                    }
                }

                let actual = super::best_matching_release(&local, &candidates, |id| {
                    std::future::ready(Ok(releases[id.parse::<usize>().unwrap()].clone()))
                })
                .await
                .map(|release| super::collect_release_artists(&release));
                assert_eq!(actual, expected);
            }
        }
    }
}

#[test]
fn dedupe_key_normalizes_dash_variants() {
    assert_eq!(dedupe_key("Jay-Z"), dedupe_key("Jay‐Z"));
}

#[test]
fn materialize_artists_uses_canonical_artist_id() {
    let artists = materialize_artists(
        &[String::from("Ye")],
        &[Artist {
            id: stable_id("Ye"),
            name: String::from("Ye"),
            genres: vec![String::from("hip hop")],
            summary: Some(String::from("alias metadata")),
            logo_ref: None,
            banner_ref: None,
        }],
        &default_artist_name_map(),
    );

    assert_eq!(artists.len(), 1);
    assert_eq!(artists[0].id, artist_identity_id("Kanye West"));
    assert_eq!(artists[0].name, "Kanye West");
    assert_eq!(artists[0].summary.as_deref(), Some("alias metadata"));
}

#[test]
fn materialize_artists_reuses_case_variant_identity() {
    let artists = materialize_artists(
        &[String::from("System of a Down")],
        &[Artist {
            id: artist_identity_id("System Of A Down"),
            name: String::from("System Of A Down"),
            genres: vec![String::from("Metal")],
            summary: None,
            logo_ref: None,
            banner_ref: None,
        }],
        &default_artist_name_map(),
    );

    assert_eq!(artists.len(), 1);
    assert_eq!(artists[0].id, artist_identity_id("System of a Down"));
    assert_eq!(artists[0].name, "System of a Down");
    assert_eq!(artists[0].genres, vec![String::from("Metal")]);
}

#[test]
fn build_release_queries_adds_loose_artist_fallback() {
    let queries = build_release_queries(Some("Prince, 3RDEYEGIRL"), "PlectrumElectrum");

    assert_eq!(queries.len(), 3);
    assert!(queries[0].contains(r#"artist:"Prince, 3RDEYEGIRL""#));
    assert!(queries[1].contains(r#"artist:("prince" OR "3rdeyegirl")"#));
    assert!(queries[2].contains(r#"release:"PlectrumElectrum""#));
}

#[test]
fn artist_search_tokens_normalizes_punctuation() {
    assert_eq!(
        artist_search_tokens("Tyler, The Creator"),
        vec![String::from("tyler"), String::from("the"), String::from("creator"),]
    );
}

#[test]
fn rank_selected_album_artists_prioritizes_main_local_track_artist() {
    let ranked = rank_selected_album_artists(
        &[String::from("Guest Artist"), String::from("Another Guest"), String::from("Kanye West")],
        &[String::from("Ye"), String::from("Ye"), String::from("Ye")],
        &[
            vec![String::from("Kanye West"), String::from("Guest Artist")],
            vec![String::from("Kanye West"), String::from("Another Guest")],
            vec![String::from("Kanye West")],
        ],
        &default_artist_name_map(),
    );

    assert_eq!(
        ranked,
        vec![String::from("Kanye West"), String::from("Guest Artist"), String::from("Another Guest"),]
    );
}

#[test]
fn two_artist_releases_also_prioritize_the_local_track_artist() {
    let ranked = rank_selected_album_artists(
        &["Guest Artist".to_owned(), "Janine Jansen".to_owned()],
        &["Janine Jansen".to_owned(), "Janine Jansen".to_owned()],
        &[],
        &default_artist_name_map(),
    );
    assert_eq!(ranked, ["Janine Jansen", "Guest Artist"]);
}
