use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::super::musicbrainz::{
    cached_musicbrainz_group_rejection, log_musicbrainz_verified_fields, musicbrainz_album_detail_rejection, musicbrainz_id,
    verified_musicbrainz_album_metadata, verified_musicbrainz_artist_metadata, MusicBrainzArtistResponse, MusicBrainzReleaseGroupResponse,
};
use super::super::theaudiodb::{
    log_theaudiodb_album_incomplete, theaudiodb_album_identity_metadata, TheAudioDbAlbumResponse, TheAudioDbArtistResponse,
};
use super::*;

struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);

        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_logs(action: impl FnOnce()) -> String {
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || LogBuffer(writer.clone()))
        .finish();
    tracing::subscriber::with_default(subscriber, action);
    let bytes = output.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn search_diagnostics_distinguish_empty_rejected_and_ambiguous_matches() {
    let select = |items: Vec<(&'static str, &'static str)>| {
        select_unique_match(
            items,
            |item| CandidateCheck {
                artist: identity_check("Artist", item.0),
                title: Some(identity_check("Album", item.1)),
            },
            |item| format!("{:?}", item),
        )
    };
    let (matched, diagnostics) = select(vec![]);
    assert!(matched.is_none());
    assert_eq!(diagnostics.outcome(), "search_empty");
    let (matched, diagnostics) = select(vec![("Other", "Other"), ("", "Album"), ("Artist", "")]);
    assert!(matched.is_none());
    assert_eq!(diagnostics.outcome(), "no_verified_match");
    assert_eq!((diagnostics.candidates, diagnostics.exact_matches), (3, 0));
    assert_eq!((diagnostics.artist_mismatch, diagnostics.title_mismatch), (1, 1));
    assert_eq!((diagnostics.missing_artist, diagnostics.missing_title), (1, 1));
    let (matched, diagnostics) = select(vec![("Other", "Album"), ("Artist", "Album")]);
    assert_eq!(matched, Some(("Artist", "Album")));
    assert_eq!(diagnostics.outcome(), "matched");
    let (matched, diagnostics) = select(vec![("Artist", "Album"), ("artist", "album"), ("ARTIST", "ALBUM")]);
    assert!(matched.is_none());
    assert_eq!(diagnostics.outcome(), "ambiguous_match");
    assert_eq!(diagnostics.exact_matches, 3);
}

#[test]
fn provider_search_logs_explain_rejection_and_bound_candidate_samples() {
    let long_name = "東京".repeat(200);
    let payload = serde_json::json!({"album": [
        {"strArtist": "Other performer", "strAlbum": "Album"},
        {"strArtist": "Artist", "strAlbum": "Album (Live)"},
        {"strAlbum": "Album"},
        {"strArtist": long_name, "strAlbum": "Different"}
    ]});
    let log = capture_logs(|| {
        let response: TheAudioDbAlbumResponse = serde_json::from_value(payload).unwrap();
        assert!(response.into_match("Artist", "Album").is_none());
    });
    for expected in [
        "metadata_external",
        "metadata_search_result",
        "theaudiodb",
        "no_verified_match",
        "candidates=4",
        "exact_matches=0",
        "missing_artist=1",
        "artist_mismatch=2",
        "title_mismatch=2",
        "Other performer",
        "Album (Live)",
    ] {
        assert!(log.contains(expected), "missing {expected}: {log}");
    }

    // Only three rejected identities are included; Unicode truncation is safe.
    assert!(!log.contains(&long_name));
    assert_eq!(diagnostic_text(&long_name).chars().count(), 161);
    assert!(diagnostic_text(&long_name).ends_with('…'));
}

#[test]
fn album_lookup_logs_separate_no_match_from_verified_missing_description() {
    let titles = vec!["Album (Deluxe)".to_owned(), "Album".to_owned()];
    let empty_log = capture_logs(|| log_theaudiodb_album_incomplete("Artist", &titles[0], &titles, None));
    assert!(empty_log.contains("no_verified_album_match"));
    assert!(!empty_log.contains("matched_record_missing_description"));
    let partial = ExternalMetadata {
        genres: vec!["Rock".to_owned()],
        ..ExternalMetadata::default()
    };
    let partial_log = capture_logs(|| log_theaudiodb_album_incomplete("Artist", &titles[0], &titles, Some(&partial)));
    assert!(partial_log.contains("matched_record_missing_description"));
    assert!(!partial_log.contains("no_verified_album_match"));
    assert!(partial_log.contains("Album (Deluxe)"));
}

#[test]
fn musicbrainz_detail_diagnostics_identify_validation_failures_and_empty_genres() {
    for (field, value, reason) in [
        ("id", serde_json::json!(OTHER_MBID), "detail_mbid_mismatch_or_missing"),
        ("title", serde_json::json!("The Four Seasons (Live)"), "detail_title_mismatch_or_missing"),
        ("artist-credit", serde_json::json!([]), "detail_artist_mismatch_or_missing"),
    ] {
        let mut payload = album_detail();
        payload[field] = value;
        let detail = serde_json::from_value(payload).unwrap();
        assert_eq!(
            musicbrainz_album_detail_rejection(MBID, "Janine Jansen", "The Four Seasons", &detail),
            Some(reason)
        );
    }

    let detail = serde_json::from_value(album_detail()).unwrap();
    assert_eq!(
        musicbrainz_album_detail_rejection(MBID, "Janine Jansen", "The Four Seasons", &detail),
        None
    );
    let log = capture_logs(|| log_musicbrainz_verified_fields("album", "Janine Jansen", Some("The Four Seasons"), MBID, None));
    assert!(log.contains("verified_record_missing_genres"));
    assert!(log.contains("description_supported=false"));
    assert!(log.contains("genre_count=0"));
}

#[test]
fn request_error_diagnostics_strip_theaudiodb_credential_urls() {
    let url = "https://www.theaudiodb.com/api/v1/json/private-test-key/searchalbum.php?s=Artist";
    let error = Client::new().get(url).header("x-test", "\n").build().unwrap_err();
    let safe = request_error("album_search_send", error);
    assert!(safe.starts_with("album_search_send: request:"));
    assert!(!safe.contains("private-test-key"));
    assert!(!safe.contains("https://"));
}

#[tokio::test]
async fn independent_providers_overlap_while_each_provider_and_results_keep_order() {
    let sources: Vec<_> = [Provider::TheAudioDb, Provider::MusicBrainz, Provider::TheAudioDb, Provider::MusicBrainz]
        .into_iter()
        .enumerate()
        .map(|(index, provider)| ExternalSource {
            provider,
            api_key: Some(index.to_string()),
            user_agent: None,
            timeout: Duration::from_secs(1),
        })
        .collect();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let completed = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let results = tokio::time::timeout(
        Duration::from_secs(1),
        fetch_sources(&sources, |source| {
            let barrier = barrier.clone();
            let completed = completed.clone();
            Box::pin(async move {
                let marker = source.api_key.as_ref().unwrap().clone();
                // Both providers must have begun before either can finish.
                // The second entries cannot begin before their first entry.
                if marker == "0" || marker == "1" {
                    barrier.wait().await;
                }

                completed.lock().push(marker.clone());

                Ok(Some(ExternalMetadata {
                    summary: Some(marker),
                    ..ExternalMetadata::default()
                }))
            })
        }),
    )
    .await
    .expect("different providers should overlap");
    let summaries: Vec<_> = results.into_iter().map(|result| result.unwrap().unwrap().summary.unwrap()).collect();
    assert_eq!(summaries, ["0", "1", "2", "3"]);
    let completed = completed.lock();
    for (first, second) in [("0", "2"), ("1", "3")] {
        assert!(completed.iter().position(|value| value == first) < completed.iter().position(|value| value == second));
    }
}

#[tokio::test]
async fn provider_overlap_preserves_errors_and_empty_sources() {
    let results = fetch_sources(&[], |_| Box::pin(async { unreachable!() })).await;
    assert!(results.is_empty());
    let sources = [ExternalSource {
        provider: Provider::MusicBrainz,
        api_key: None,
        user_agent: None,
        timeout: Duration::from_secs(1),
    }];
    let results = fetch_sources(&sources, |_| Box::pin(async { Err("provider unavailable".to_owned()) })).await;

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].as_ref().unwrap_err(), "provider unavailable");
}

#[test]
fn collect_genres_splits_bullets_and_mojibake() {
    let genres = collect_genres(&[Some("Rock \u{2022} Alternative Rock \u{00C2}\u{20AC}\u{00A2} Nu Metal".to_string())]);

    assert_eq!(genres, vec!["Rock", "Alternative Rock", "Nu Metal"]);
}

#[test]
fn clean_text_field_uses_localized_fallback() {
    let mut fields = HashMap::new();
    fields.insert("strBiographyDE".to_string(), Value::String(" Deutsche Bio ".to_string()));

    assert_eq!(clean_text_field(None, &fields, "strBiography").as_deref(), Some("Deutsche Bio"));
    assert_eq!(
        clean_text_field(Some(" English Bio ".to_string()), &fields, "strBiography").as_deref(),
        Some("English Bio")
    );
}

#[test]
fn album_title_candidates_trim_and_remove_release_qualifiers() {
    for (title, stripped) in [
        ("Californication ", "Californication"),
        ("Chopin : Nocturnes (1999 remastered)", "Chopin : Nocturnes"),
        ("System Of A Down (Deluxe)", "System Of A Down"),
        ("Automaton (Hi-Res Version)", "Automaton"),
        ("Unseen LP7 (Deluxe Edition) (Explicit)", "Unseen LP7"),
    ] {
        let candidates = album_title_candidates(title);
        assert_eq!(candidates[0], title.trim());
        assert!(candidates.iter().any(|value| value == stripped));
        assert!(candidates.len() <= 8);
        assert!(crate::album_lookup::titles_equivalent(title, stripped));
    }
}

#[test]
fn album_title_candidates_preserve_distinct_performances() {
    for title in [
        "The Four Seasons (Live 2005)",
        "The Four Seasons (Acoustic Version)",
        "The Four Seasons (2005)",
        "The Four Seasons (Live Deluxe Edition)",
        "The Four Seasons (Remix Edition)",
        "The Four Seasons (New Recording Edition)",
    ] {
        let candidates = album_title_candidates(title);
        assert_eq!(candidates[0], title);
        assert!(candidates.iter().all(|candidate| {
            crate::album_lookup::titles_equivalent(title, candidate) && !crate::album_lookup::titles_equivalent(candidate, "The Four Seasons")
        }));
    }
}

#[test]
fn theaudiodb_identity_bridge_accepts_alias_only_for_returned_verified_group() {
    let group_id = "e248e931-c26c-4c94-aba2-2f89ce583901";
    let payload = serde_json::json!({"album": [{
        "strMusicBrainzID": group_id,
        "strArtist": "Tyler, The Creator",
        "strAlbum": "Scum Fuck Flower Boy",
        "strDescriptionEN": "A sanitized fixture description.",
        "strGenre": "Rap"
    }]});
    let search: TheAudioDbAlbumResponse = serde_json::from_value(payload.clone()).unwrap();
    assert!(search.into_match("Tyler, The Creator", "Flower Boy").is_none());
    let response = serde_json::from_value(payload).unwrap();
    let metadata = theaudiodb_album_identity_metadata(response, group_id).unwrap();

    assert_eq!(metadata.summary.as_deref(), Some("A sanitized fixture description."));
    assert_eq!(metadata.genres, ["Rap"]);
}

#[test]
fn theaudiodb_identity_bridge_rejects_wrong_missing_and_ambiguous_group_records() {
    let group_id = "e248e931-c26c-4c94-aba2-2f89ce583901";
    let valid = serde_json::json!({
        "strMusicBrainzID": group_id, "strArtist": "Source Artist", "strAlbum": "Source Alias",
        "strDescriptionEN": "A sanitized fixture description."
    });
    for (field, value) in [
        ("strMusicBrainzID", serde_json::Value::Null),
        ("strMusicBrainzID", serde_json::json!("bad-id")),
        ("strMusicBrainzID", serde_json::json!("00000000-0000-0000-0000-000000000000")),
        ("strMusicBrainzID", serde_json::json!("11111111-1111-1111-1111-111111111111")),
        ("strMusicBrainzID", serde_json::json!(42)),
        ("strArtist", serde_json::Value::Null),
        ("strArtist", serde_json::json!("  ")),
        ("strAlbum", serde_json::Value::Null),
        ("strAlbum", serde_json::json!("  ")),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        let response = serde_json::from_value(serde_json::json!({"album": [invalid]})).unwrap();
        assert!(theaudiodb_album_identity_metadata(response, group_id).is_none(), "{field}");
    }

    let mut other_alias = valid.clone();
    other_alias["strArtist"] = serde_json::json!("Different Source Billing");
    other_alias["strAlbum"] = serde_json::json!("Different Source Alias");
    let log = capture_logs(|| {
        let response = serde_json::from_value(serde_json::json!({"album": [valid, other_alias]})).unwrap();
        assert!(theaudiodb_album_identity_metadata(response, group_id).is_none());
    });
    assert!(log.contains("ambiguous_provider_group_records"));
    let empty = serde_json::from_value(serde_json::json!({"album": null})).unwrap();
    assert!(theaudiodb_album_identity_metadata(empty, group_id).is_none());
}

#[test]
fn theaudiodb_identity_bridge_keeps_missing_description_partial() {
    let group_id = "8d31a2ad-7fd3-3490-814a-d489dd46feee";
    let log = capture_logs(|| {
        let response = serde_json::from_value(serde_json::json!({"album": [{
            "strMusicBrainzID": group_id, "strArtist": "Antonio Vivaldi",
            "strAlbum": "The Four Seasons", "strDescriptionEN": "  ", "strGenre": "Composer"
        }]}))
        .unwrap();
        let metadata = theaudiodb_album_identity_metadata(response, group_id).unwrap();

        assert!(metadata.summary.is_none());
        assert_eq!(metadata.genres, ["Composer"]);
    });

    assert!(log.contains("verified_record_missing_description"));
    assert!(log.contains("description_present=false"));
}

#[test]
fn captured_seventeen_album_group_bridges_replay_availability_and_reject_changed_ids() {
    // This exercises the provider route after separate local programme proof.
    // It does not claim that title discovery or runtime resolution proves all 17 albums.
    let fixture: serde_json::Value = serde_json::from_str(include_str!("../../tests/fixtures/metadata_lookup/theaudiodb_group_bridge.json")).unwrap();
    let placeholder = fixture["description_placeholder"].as_str().unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    let mut records_present = 0;
    let mut descriptions_present = 0;
    for row in cases {
        let case = row["case"].as_str().unwrap();
        let group_id = row["requested_release_group_id"].as_str().unwrap();
        assert_eq!(musicbrainz_id(Some(group_id)).as_deref(), Some(group_id), "{case}");
        assert_ne!(group_id, "61d95895-b529-3b3c-bebf-741854c086e8", "wrong Bernstein anthology");
        assert_ne!(group_id, "921f93e3-301d-4e61-84a2-29b27460b510", "wrong 14-track Rubinstein programme");
        assert_eq!(row["captured_http_status"].as_u64(), Some(200), "{case}");

        let payload = row["payload"].clone();
        for album in payload["album"].as_array().unwrap() {
            let fields = album.as_object().unwrap();
            assert!(
                fields.keys().all(|key| matches!(
                    key.as_str(),
                    "strArtist" | "strAlbum" | "strMusicBrainzID" | "strGenre" | "strStyle" | "strDescription"
                )),
                "unexpected captured field in {case}"
            );
            if let Some(description) = fields.get("strDescription") {
                assert_eq!(description.as_str(), Some(placeholder), "{case}");
                assert_eq!(row["expected_description_present"].as_bool(), Some(true), "{case}");
            }
        }

        let response = serde_json::from_value(payload.clone()).unwrap();
        let metadata = theaudiodb_album_identity_metadata(response, group_id);
        let expected_present = row["expected_metadata_present"].as_bool().unwrap();
        let expected_description = row["expected_description_present"].as_bool().unwrap();
        assert_eq!(metadata.is_some(), expected_present, "{case}");
        let Some(metadata) = metadata else {
            assert!(!expected_description, "{case}");
            continue;
        };

        records_present += 1;
        descriptions_present += usize::from(metadata.summary.is_some());
        assert_eq!(metadata.summary.is_some(), expected_description, "{case}");
        assert_eq!(metadata.summary.as_deref(), expected_description.then_some(placeholder), "{case}");
        let expected_genres: Vec<String> = serde_json::from_value(row["expected_genres"].clone()).unwrap();
        assert_eq!(metadata.genres, expected_genres, "{case}");

        // A provider title/billing alias is allowed only while its explicit
        // release-group ID remains the already verified ID.
        for replacement in [None, Some("not-a-provider-id"), Some("11111111-1111-1111-1111-111111111111")] {
            let mut changed = payload.clone();
            for album in changed["album"].as_array_mut().unwrap() {
                let fields = album.as_object_mut().unwrap();
                if let Some(id) = replacement {
                    fields.insert("strMusicBrainzID".to_string(), serde_json::json!(id));
                } else {
                    fields.remove("strMusicBrainzID");
                }
            }

            let response = serde_json::from_value(changed).unwrap();
            assert!(
                theaudiodb_album_identity_metadata(response, group_id).is_none(),
                "{case}: {replacement:?}"
            );
        }

        let mut duplicate = payload;
        let albums = duplicate["album"].as_array_mut().unwrap();
        albums.push(albums[0].clone());
        let response = serde_json::from_value(duplicate).unwrap();
        assert!(theaudiodb_album_identity_metadata(response, group_id).is_none(), "ambiguous {case}");
    }

    assert_eq!(records_present, 14);
    assert_eq!(descriptions_present, 12);
    let original = cases.iter().find(|row| row["case"] == "eminem-murdered").unwrap();
    let side_b = cases.iter().find(|row| row["case"] == "eminem-side-b").unwrap();
    assert_eq!(side_b["requested_release_group_id"], original["requested_release_group_id"]);
    assert_eq!(side_b["payload"], original["payload"]);
    assert_eq!(side_b["captured_request_case"], "eminem-murdered");
}

fn cached_group_identity_fixture() -> AlbumSourceIdentity {
    AlbumSourceIdentity {
        schema_version: library::ALBUM_SOURCE_IDENTITY_SCHEMA_VERSION,
        context_fingerprint: "sanitized-local-program-fingerprint".to_string(),
        musicbrainz_release_id: "33333333-3333-3333-3333-333333333333".to_string(),
        musicbrainz_release_group_id: "44444444-4444-4444-4444-444444444444".to_string(),
        canonical_title: "Unseen LP2".to_string(),
        artist_names: vec!["First Artist".to_string(), "Second Artist".to_string()],
        artist_ids: vec![
            "55555555-5555-5555-5555-555555555555".to_string(),
            "66666666-6666-6666-6666-666666666666".to_string(),
        ],
        verified_at_ms: 1,
        evidence: "sanitized complete-program fixture".to_string(),
    }
}

fn cached_group_detail_fixture(identity: &AlbumSourceIdentity) -> serde_json::Value {
    serde_json::json!({
        "id": identity.musicbrainz_release_group_id,
        "title": "Unseen LP 2 (Explicit)",
        "artist-credit": [
            {"name": "First Artist", "artist": {"id": identity.artist_ids[0], "name": "First Artist"}},
            {"name": "Second Artist", "artist": {"id": identity.artist_ids[1], "name": "Second Artist"}}
        ],
        "genres": [{"name": "Rock"}]
    })
}

#[test]
fn cached_musicbrainz_identity_revalidates_group_title_and_ordered_artist_ids() {
    let identity = cached_group_identity_fixture();
    let valid = cached_group_detail_fixture(&identity);
    let detail = serde_json::from_value(valid.clone()).unwrap();
    assert_eq!(cached_musicbrainz_group_rejection(&identity, &detail), None);
    for (field, value, reason) in [
        ("id", serde_json::Value::Null, "detail_mbid_mismatch_or_missing"),
        (
            "id",
            serde_json::json!("77777777-7777-7777-7777-777777777777"),
            "detail_mbid_mismatch_or_missing",
        ),
        ("title", serde_json::Value::Null, "verified_group_title_changed_or_missing"),
        ("title", serde_json::json!("Unseen LP3"), "verified_group_title_changed_or_missing"),
        ("title", serde_json::json!("Unseen LP2 (Live)"), "verified_group_title_changed_or_missing"),
        ("artist-credit", serde_json::json!([]), "verified_group_artist_ids_changed_or_missing"),
        (
            "artist-credit",
            serde_json::json!([
                {"artist": {"id": identity.artist_ids[0]}}, {"artist": {"name": "Second Artist"}}
            ]),
            "verified_group_artist_ids_changed_or_missing",
        ),
        (
            "artist-credit",
            serde_json::json!([
                {"artist": {"id": identity.artist_ids[1]}}, {"artist": {"id": identity.artist_ids[0]}}
            ]),
            "verified_group_artist_ids_changed_or_missing",
        ),
        (
            "artist-credit",
            serde_json::json!([
                {"artist": {"id": identity.artist_ids[0]}}
            ]),
            "verified_group_artist_ids_changed_or_missing",
        ),
        (
            "artist-credit",
            serde_json::json!([
                {"artist": {"id": identity.artist_ids[0]}},
                {"artist": {"id": "77777777-7777-7777-7777-777777777777"}}
            ]),
            "verified_group_artist_ids_changed_or_missing",
        ),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        let detail = serde_json::from_value(invalid).unwrap();
        assert_eq!(cached_musicbrainz_group_rejection(&identity, &detail), Some(reason), "{field}");
    }
}

#[test]
fn identity_matching_accepts_formatting_but_not_different_names() {
    assert!(identity_matches("  JANINE JANSEN ", "Janine Jansen"));
    assert!(identity_matches("Sigur Rós", "Sigur Ro\u{301}s"));
    assert!(identity_matches("Chopin : Nocturnes", "Chopin: Nocturnes"));
    assert!(!identity_matches("Janine Jansen", "Jacques Loussier Trio"));
    assert!(!identity_matches("Janine Jansen", "Jamie Jansen"));
    assert!(!identity_matches("The Four Seasons", "Four Seasons"));
    assert!(!identity_matches("", ""));
    assert!(!identity_matches("...", "???"));
}

#[test]
fn theaudiodb_album_search_requires_artist_and_title_identity() {
    let payload = serde_json::json!({"album": [
        {"strArtist": "Jacques Loussier Trio", "strAlbum": "The Four Seasons", "strGenre": "Jazz"},
        {"strArtist": "Janine Jansen", "strAlbum": "The Four Seasons", "strGenre": "Classical"}
    ]});
    let response: TheAudioDbAlbumResponse = serde_json::from_value(payload.clone()).unwrap();
    let album = response.into_match("Janine Jansen", "The Four Seasons").unwrap();
    assert_eq!(album.genre.as_deref(), Some("Classical"));
    let response: TheAudioDbAlbumResponse = serde_json::from_value(payload).unwrap();
    assert!(response.into_match("Janine Jansen", "The Four Seasons (Live)").is_none());
    for album in [
        serde_json::json!({"strArtist": "Jacques Loussier Trio", "strAlbum": "The Four Seasons"}),
        serde_json::json!({"strAlbum": "The Four Seasons"}),
        serde_json::json!({"strArtist": "Janine Jansen"}),
    ] {
        let response: TheAudioDbAlbumResponse = serde_json::from_value(serde_json::json!({"album": [album]})).unwrap();
        assert!(response.into_match("Janine Jansen", "The Four Seasons").is_none());
    }
}

#[test]
fn theaudiodb_artist_search_rejects_wrong_missing_and_ambiguous_names() {
    let payload = serde_json::json!({"artists": [
        {"strArtist": "Jacques Loussier Trio", "strBiographyEN": "Wrong artist"},
        {"strArtist": "Janine Jansen", "strBiographyEN": "Violinist"}
    ]});
    let response: TheAudioDbArtistResponse = serde_json::from_value(payload).unwrap();
    assert_eq!(response.into_match("Janine Jansen").unwrap().bio.as_deref(), Some("Violinist"));
    for artists in [
        serde_json::json!([{"strArtist": "Jacques Loussier Trio"}]),
        serde_json::json!([{"strBiographyEN": "Unidentified artist"}]),
        serde_json::json!([{"strArtist": "Janine Jansen"}, {"strArtist": "Janine Jansen"}]),
    ] {
        let response: TheAudioDbArtistResponse = serde_json::from_value(serde_json::json!({"artists": artists})).unwrap();
        assert!(response.into_match("Janine Jansen").is_none());
    }
}

#[test]
fn musicbrainz_album_search_rejects_another_performance_of_the_same_work() {
    let wrong = serde_json::json!({
        "title": "The Four Seasons", "score": 100,
        "artist-credit": [{"name": "Jacques Loussier Trio", "artist": {"name": "Jacques Loussier Trio"}}],
        "tags": [{"name": "Jazz"}]
    });
    let correct = serde_json::json!({
        "title": "The Four Seasons", "score": 90,
        "artist-credit": [
            {"name": "Antonio Vivaldi", "joinphrase": "; ", "artist": {"name": "Antonio Vivaldi"}},
            {"name": "Janine Jansen", "artist": {"name": "Janine Jansen"}}
        ],
        "tags": [{"name": "Classical"}]
    });
    let response: MusicBrainzReleaseGroupResponse =
        serde_json::from_value(serde_json::json!({"release-groups": [wrong.clone(), correct.clone()]})).unwrap();
    assert_eq!(
        response.into_match("Janine Jansen", "The Four Seasons").unwrap().artist_credit[1]
            .name
            .as_deref(),
        Some("Janine Jansen")
    );
    for groups in [
        serde_json::json!([wrong]),
        serde_json::json!([correct.clone(), correct]),
        serde_json::json!([{"title": "The Four Seasons"}]),
        serde_json::json!([{"artist-credit": [{"name": "Janine Jansen"}]}]),
    ] {
        let response: MusicBrainzReleaseGroupResponse = serde_json::from_value(serde_json::json!({"release-groups": groups})).unwrap();
        assert!(response.into_match("Janine Jansen", "The Four Seasons").is_none());
    }
}

#[test]
fn musicbrainz_credit_supports_canonical_and_combined_artist_names() {
    let credits: Vec<MusicBrainzArtistCredit> = serde_json::from_value(serde_json::json!([
        {"name": "First Artist", "joinphrase": " & ", "artist": {"name": "Canonical First Artist"}},
        {"name": "Second Artist", "artist": {"name": "Second Artist"}}
    ]))
    .unwrap();
    assert!(musicbrainz_credit_matches("Canonical First Artist", &credits));
    assert!(musicbrainz_credit_matches("First Artist & Second Artist", &credits));
    assert!(musicbrainz_credit_matches("Canonical First Artist & Second Artist", &credits));
    assert!(!musicbrainz_credit_matches("Unrelated Artist", &credits));
}

#[test]
fn musicbrainz_artist_search_requires_a_unique_exact_name() {
    let payload = serde_json::json!({"artists": [
        {"name": "Jamie Jansen", "score": 100, "disambiguation": "Different artist"},
        {"name": "Janine Jansen", "score": 90, "disambiguation": "Violinist"}
    ]});
    let response: MusicBrainzArtistResponse = serde_json::from_value(payload).unwrap();
    assert_eq!(response.into_match("Janine Jansen").unwrap().name.as_deref(), Some("Janine Jansen"));
    for artists in [
        serde_json::json!([{"name": "Jamie Jansen"}]),
        serde_json::json!([{"disambiguation": "Unidentified artist"}]),
        serde_json::json!([{"name": "Janine Jansen"}, {"name": "JANINE JANSEN"}]),
    ] {
        let response: MusicBrainzArtistResponse = serde_json::from_value(serde_json::json!({"artists": artists})).unwrap();
        assert!(response.into_match("Janine Jansen").is_none());
    }
}

#[test]
fn musicbrainz_query_phrases_escape_quotes_and_backslashes() {
    assert_eq!(lucene_phrase("AC/DC"), "\"AC/DC\"");
    assert_eq!(lucene_phrase("A \"quoted\" \\ name"), "\"A \\\"quoted\\\" \\\\ name\"");
}

const MBID: &str = "11111111-1111-1111-1111-111111111111";
const OTHER_MBID: &str = "22222222-2222-2222-2222-222222222222";

fn artist_search() -> MusicBrainzArtistResponse {
    serde_json::from_value(serde_json::json!({"artists": [{
        "id": MBID, "name": "Janine Jansen",
        "tags": [{"name": "seen live"}], "disambiguation": "Dutch violinist"
    }]}))
    .unwrap()
}

fn album_detail() -> serde_json::Value {
    serde_json::json!({
        "id": MBID, "title": "The Four Seasons",
        "artist-credit": [{"name": "Janine Jansen", "artist": {"name": "Janine Jansen"}}],
        "genres": [{"name": "classical"}], "tags": [{"name": "favorite albums"}]
    })
}

fn album_search() -> MusicBrainzReleaseGroupResponse {
    serde_json::from_value(serde_json::json!({"release-groups": [album_detail()]})).unwrap()
}

#[tokio::test]
async fn musicbrainz_artist_genres_come_from_verified_detail_and_never_from_tags_or_comments() {
    let result = verified_musicbrainz_artist_metadata(artist_search(), "Janine Jansen", |id| {
        assert_eq!(id, MBID);
        std::future::ready(Ok(serde_json::from_value(serde_json::json!({
            "id": MBID, "name": "Janine Jansen", "disambiguation": "Dutch violinist",
            "genres": [{"name": "classical"}, {"name": "Classical"}, {"name": "funk / soul"}],
            "tags": [{"name": "seen live"}, {"name": "female vocalist"}]
        }))
        .unwrap()))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.genres, ["classical", "funk / soul"]);
    assert!(result.summary.is_none());

    let empty = verified_musicbrainz_artist_metadata(artist_search(), "Janine Jansen", |_| {
        std::future::ready(Ok(serde_json::from_value(serde_json::json!({
            "id": MBID, "name": "Janine Jansen", "disambiguation": "Dutch violinist",
            "tags": [{"name": "seen live"}]
        }))
        .unwrap()))
    })
    .await
    .unwrap();
    assert!(empty.is_none());
}

#[tokio::test]
async fn musicbrainz_missing_or_invalid_search_ids_never_request_detail() {
    for id in [
        serde_json::Value::Null,
        serde_json::json!(""),
        serde_json::json!("not-an-mbid"),
        serde_json::json!("../artist"),
        serde_json::json!(uuid::Uuid::nil().to_string()),
    ] {
        let search = serde_json::from_value(serde_json::json!({"artists": [{
            "id": id, "name": "Janine Jansen", "tags": [{"name": "classical"}]
        }]}))
        .unwrap();
        assert!(verified_musicbrainz_artist_metadata(search, "Janine Jansen", |_| {
            std::future::ready(Err("detail should not be requested".to_owned()))
        })
        .await
        .unwrap()
        .is_none());

        let mut detail = album_detail();
        detail["id"] = id;
        let search = serde_json::from_value(serde_json::json!({"release-groups": [detail]})).unwrap();
        assert!(verified_musicbrainz_album_metadata(search, "Janine Jansen", "The Four Seasons", |_| {
            std::future::ready(Err("detail should not be requested".to_owned()))
        })
        .await
        .unwrap()
        .is_none());
    }
}

#[tokio::test]
async fn musicbrainz_artist_lookup_rejects_changed_id_or_name_and_propagates_failure() {
    for detail in [
        serde_json::json!({"id": OTHER_MBID, "name": "Janine Jansen", "genres": [{"name": "jazz"}]}),
        serde_json::json!({"id": MBID, "name": "Jamie Jansen", "genres": [{"name": "jazz"}]}),
        serde_json::json!({"name": "Janine Jansen", "genres": [{"name": "jazz"}]}),
    ] {
        assert!(verified_musicbrainz_artist_metadata(artist_search(), "Janine Jansen", |_| {
            std::future::ready(Ok(serde_json::from_value(detail.clone()).unwrap()))
        })
        .await
        .unwrap()
        .is_none());
    }

    assert_eq!(
        verified_musicbrainz_artist_metadata(artist_search(), "Janine Jansen", |_| {
            std::future::ready(Err("provider unavailable".to_owned()))
        })
        .await
        .unwrap_err(),
        "provider unavailable"
    );
}

#[tokio::test]
async fn musicbrainz_album_lookup_revalidates_id_title_and_credits_before_using_genres() {
    let result = verified_musicbrainz_album_metadata(album_search(), "Janine Jansen", "The Four Seasons", |id| {
        assert_eq!(id, MBID);
        std::future::ready(Ok(serde_json::from_value(album_detail()).unwrap()))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.genres, ["classical"]);
    assert!(result.summary.is_none());

    for (field, value) in [
        ("id", serde_json::json!(OTHER_MBID)),
        ("title", serde_json::json!("The Four Seasons (Live)")),
        ("artist-credit", serde_json::json!([{"name": "Jacques Loussier Trio"}])),
        ("artist-credit", serde_json::json!([])),
    ] {
        let mut detail = album_detail();
        detail[field] = value;
        assert!(
            verified_musicbrainz_album_metadata(album_search(), "Janine Jansen", "The Four Seasons", |_| {
                std::future::ready(Ok(serde_json::from_value(detail.clone()).unwrap()))
            })
            .await
            .unwrap()
            .is_none()
        );
    }

    let mut detail = album_detail();
    detail.as_object_mut().unwrap().remove("genres");
    assert!(
        verified_musicbrainz_album_metadata(album_search(), "Janine Jansen", "The Four Seasons", |_| {
            std::future::ready(Ok(serde_json::from_value(detail.clone()).unwrap()))
        })
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
        verified_musicbrainz_album_metadata(album_search(), "Janine Jansen", "The Four Seasons", |_| {
            std::future::ready(Err("provider unavailable".to_owned()))
        })
        .await
        .unwrap_err(),
        "provider unavailable"
    );
}

#[tokio::test]
async fn unknown_identity_does_not_request_external_metadata() {
    let client = Client::new();
    let config = ExternalConfig {
        sources: vec![ExternalSource {
            provider: Provider::MusicBrainz,
            api_key: None,
            user_agent: Some("test-agent".to_string()),
            timeout: Duration::ZERO,
        }],
    };
    for artist in ["", "Unknown", " UNKNOWN ARTIST "] {
        assert!(fetch_artist(&client, &config, artist).await.unwrap().is_none());
        assert!(fetch_album(&client, &config, artist, "The Four Seasons").await.unwrap().is_none());
    }

    assert!(fetch_album(&client, &config, "Janine Jansen", "...").await.unwrap().is_none());
}

#[test]
fn musicbrainz_genres_do_not_replace_existing_summary() {
    let mut base = ExternalMetadata {
        summary: Some("Full TheAudioDB biography".to_string()),
        genres: vec!["Rock".to_string()],
        ..ExternalMetadata::default()
    };
    let incoming = ExternalMetadata {
        summary: Some("MusicBrainz disambiguation".to_string()),
        genres: vec!["Alternative".to_string()],
        ..ExternalMetadata::default()
    };

    merge_metadata(&mut base, incoming, Provider::MusicBrainz);

    assert_eq!(base.summary.as_deref(), Some("Full TheAudioDB biography"));
    assert_eq!(base.genres, vec!["Alternative"]);
}

#[test]
fn summaries_fill_empty_values() {
    let mut base = ExternalMetadata::default();
    let incoming = ExternalMetadata {
        summary: Some("Fallback summary".to_string()),
        ..ExternalMetadata::default()
    };

    merge_metadata(&mut base, incoming, Provider::MusicBrainz);

    assert_eq!(base.summary.as_deref(), Some("Fallback summary"));
}

#[test]
fn theaudiodb_summary_replaces_musicbrainz_fallback() {
    let mut base = ExternalMetadata {
        summary: Some("MusicBrainz disambiguation".to_string()),
        ..ExternalMetadata::default()
    };
    let incoming = ExternalMetadata {
        summary: Some("Full TheAudioDB biography".to_string()),
        ..ExternalMetadata::default()
    };

    merge_metadata(&mut base, incoming, Provider::TheAudioDb);

    assert_eq!(base.summary.as_deref(), Some("Full TheAudioDB biography"));
}
