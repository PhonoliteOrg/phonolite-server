use axum::body::to_bytes;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::Json;

use super::{render_library_tabs, render_pagination_controls, render_search_empty_state, LibraryPageView, SearchFilter};

#[test]
fn genre_display_capitalizes_legacy_labels_and_keeps_html_escaped() {
    let genres = [
        " alternative rock; ALTERNATIVE ROCK • edm ".to_string(),
        "r&b / acid jazz".to_string(),
        "<b>metal</b>".to_string(),
    ];
    assert_eq!(
        super::normalize_display_genres(&genres[..2]),
        ["Alternative Rock", "EDM", "R&B", "Acid Jazz"]
    );
    let html = super::format_genres_html(&genres);
    assert!(html.contains("R&amp;B"));
    assert!(!html.contains("<b>"));
    assert_eq!(super::format_genres_html(&[]), "<span class=\"muted\">-</span>");
}

fn library_view() -> LibraryPageView {
    LibraryPageView {
        content: "<article>Selected album &amp; tracks</article>".to_string(),
        pagination: "<a href=\"/library?offset=24\" data-library-link>Next</a>".to_string(),
        message: "<p>Library ready</p>".to_string(),
        search_block: "<form data-library-search>Search</form>".to_string(),
    }
}

#[tokio::test]
async fn full_library_html_and_json_fragment_share_rendered_content() {
    let response = Json(library_view()).into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let fragment: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(fragment.as_object().unwrap().len(), 4);

    let html = library_view().into_html(include_str!("../../../../../../web/templates/library.html").to_string(), true);
    for key in ["content", "pagination", "message", "search_block"] {
        assert!(
            html.contains(fragment[key].as_str().unwrap()),
            "initial HTML must contain the same {key} as the fragment"
        );
    }

    assert!(!html.contains("class=\"status"));
    assert!(html.contains("data-library-scanning=\"true\""));
    assert!(!html.contains("Loading library..."));
    assert!(!html.contains("{{"));
}

#[test]
fn library_filter_links_keep_queries_and_explicit_navigation_hooks() {
    let html = render_library_tabs("R&B / <live>", SearchFilter::Albums);
    assert_eq!(html.matches("data-library-link").count(), 3);
    assert_eq!(html.matches("tab-chip active").count(), 1);
    assert_eq!(html.matches("aria-current=\"page\"").count(), 1);
    assert!(html.contains("&amp;filter=albums\" data-library-link aria-current=\"page\""));
    for filter in ["artists", "albums", "tracks"] {
        assert!(html.contains(&format!("href=\"/library?search=R%26B%20%2F%20%3Clive%3E&amp;filter={filter}\"")));
    }

    assert!(!html.contains("<live>"));
}

#[test]
fn pagination_keeps_up_to_nine_page_numbers_at_the_start_middle_and_end() {
    for (total_pages, current_page, expected) in [
        (1, 0, vec![1]),
        (4, 3, vec![1, 2, 3, 4]),
        (9, 4, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]),
        (20, 0, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]),
        (20, 4, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]),
        (20, 9, vec![6, 7, 8, 9, 10, 11, 12, 13, 14]),
        (20, 18, vec![12, 13, 14, 15, 16, 17, 18, 19, 20]),
        (20, 19, vec![12, 13, 14, 15, 16, 17, 18, 19, 20]),
    ] {
        let html = render_pagination_controls("/library?filter=albums", current_page, 24, total_pages);
        let pages: Vec<usize> = html
            .split("aria-label=\"Page ")
            .skip(1)
            .map(|part| part.split('"').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(pages, expected, "page {} of {total_pages}", current_page + 1);
        assert_eq!(html.matches("aria-current=\"page\"").count(), 1);
        assert!(html.contains(&format!(
            "aria-label=\"Page {}\" aria-current=\"page\">{}",
            current_page + 1,
            current_page + 1
        )));
    }
}

#[test]
fn pagination_chevrons_stay_visible_and_only_valid_directions_are_links() {
    for (total_pages, current_page, previous, next) in [
        (1, 0, None, None),
        (20, 0, None, Some(24)),
        (20, 9, Some(192), Some(240)),
        (20, 19, Some(432), None),
    ] {
        let html = render_pagination_controls("/library?search=R%26B&filter=tracks", current_page, 24, total_pages);
        assert_eq!(html.matches("lucide-chevron-left").count(), 1);
        assert_eq!(html.matches("lucide-chevron-right").count(), 1);
        for (label, relation, offset) in [("Previous page", "prev", previous), ("Next page", "next", next)] {
            let tag = html.split('>').find(|tag| tag.contains(&format!("aria-label=\"{label}\""))).unwrap();
            if let Some(offset) = offset {
                assert!(tag.contains("<a "));
                assert!(tag.contains("data-library-link"));
                assert!(tag.contains(&format!("rel=\"{relation}\"")));
                assert!(tag.contains(&format!("href=\"/library?search=R%26B&amp;filter=tracks&amp;offset={offset}\"")));
            } else {
                assert!(tag.contains("<button "));
                assert!(tag.contains(" disabled "));
                assert!(!tag.contains("href="));
                assert!(!tag.contains("data-library-link"));
            }
        }
    }
}

#[test]
fn web_search_uses_ranked_matches_across_categories_and_renders_linked_rows() {
    let temp_root = std::env::temp_dir();
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = temp_root.join(format!("phonolite-web-search-{}-{nonce}", std::process::id()));
    assert!(root.starts_with(&temp_root));
    for file in ["Radiohead/OK Computer/Paranoid Android.mp3", "Björk/Debut/Human Behaviour.mp3"] {
        let path = root.join("music").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"not really audio").unwrap();
    }

    let (library, _) = library::Library::load_or_scan(
        vec![library::LibraryRoot::new(String::new(), root.join("music"))],
        root.join("library.redb"),
    )
    .unwrap();
    let template = include_str!("../../../../../../web/templates/partials/search_result.html");
    for query in ["Radiohead", "raidohed", "radio head"] {
        let results = crate::library_search::search_library(&library, query, 50).unwrap();
        let html = super::render_library_matches(&library, &results, query, SearchFilter::Tracks, template);
        assert!(html.contains("Search results"));
        for (kind, icon) in [("Artist", "user-round"), ("Album", "disc-3"), ("Track", "music")] {
            assert!(html.contains(&format!("data-kind=\"{}\"", kind.to_ascii_lowercase())), "{query}: {kind}");
            assert!(html.contains(&format!("class=\"library-search-result-badge\" role=\"img\" aria-label=\"{kind}\"")));
            assert!(html.contains(&format!("class=\"lucide lucide-{icon}\"")));
        }

        assert!(!html.contains("library-search-result-kind"));
        assert_eq!(html.matches("role=\"listitem\"").count(), results.len());
        assert!(html.contains("&amp;filter=tracks&amp;artist_id="));
        assert!(html.contains("&amp;filter=tracks&amp;album_id="));
        assert!(html.contains("#track-"));
        assert!(!html.contains("tile-grid"));
        assert!(!html.contains("pagination-controls"));
    }

    let best = crate::library_search::search_library(&library, "Radiohead", 1).unwrap();
    assert_eq!(best.len(), 1);
    assert_eq!(best[0].title, "Radiohead");
    let empty = super::render_library_matches(&library, &[], "<script>missing</script>", SearchFilter::Albums, template);
    assert!(empty.contains("No results found"));
    assert!(empty.contains("&lt;script&gt;missing&lt;/script&gt;"));
    assert!(!empty.contains("<script>"));
    let results = [super::SearchResult {
        target: super::SearchTarget::Artist,
        id: "artist&1".to_string(),
        title: "<script>title</script>".to_string(),
        subtitle: Some("<img src=x>".to_string()),
        score: 100,
    }];
    let html = super::render_library_matches(&library, &results, "a&b", SearchFilter::Artists, template);
    assert!(html.contains("&lt;script&gt;title&lt;/script&gt;"));
    assert!(html.contains("&lt;img src=x&gt;"));
    assert!(html.contains("search=a%26b&amp;filter=artists&amp;artist_id=artist%261"));
    assert!(!html.contains("<script>"));
    drop(library);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn empty_search_results_escape_the_query_and_distinguish_an_empty_library() {
    let html = render_search_empty_state("<script>alert(1)</script>", SearchFilter::Tracks);
    assert!(html.contains("No tracks found"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!html.contains("<script>"));

    let html = render_search_empty_state("", SearchFilter::Albums);
    assert!(html.contains("No albums yet"));
    assert!(html.contains("Add a music folder"));
    assert!(!html.contains("No matches"));
}
