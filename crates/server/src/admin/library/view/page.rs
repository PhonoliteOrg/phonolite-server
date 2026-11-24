use std::collections::HashMap;

use ::library::{Library, LibraryStats};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use common::{genre_display_label, Album, Artist, Track};
use serde::Serialize;

use super::detail::{render_album_detail, render_artist_detail};
use super::*;
use crate::admin::library_for_admin;
use crate::admin::presentation::{
    apply_template, escape_html, format_duration_ms, format_track_position, html_error, load_template, render_admin_response, truncate_text,
    url_escape, PageLayout,
};
use crate::library_search::search_library;
use crate::state::{AdminLibraryQuery, AppState, LibraryStatus};

pub(in super::super) fn admin_library_page(state: &AppState, query: AdminLibraryQuery, mut message: Option<String>, headers: &HeaderMap) -> Response {
    let template = match load_template(state, "templates/library.html") {
        Ok(template) => template,
        Err(err) => return html_error(state, StatusCode::INTERNAL_SERVER_ERROR, format!("template error: {}", err)),
    };

    let is_fragment = headers.get("X-Fragment").map(|v| v == "true").unwrap_or(false);

    let search = query.search.clone().unwrap_or_default();
    let search_trimmed = search.trim().to_string();
    let filter = normalize_filter(query.filter.as_deref());
    let offset = query.offset.unwrap_or(0);
    let limit = 24;
    let mut search_block = render_library_search_block(state, &search_trimmed, filter);

    let content: String;
    let mut pagination = String::new();

    let library = match library_for_admin(state) {
        Ok(library) => Some(library),
        Err(err) => {
            if message.is_none() {
                message = Some(err);
            }

            None
        }
    };

    let status = state.library_state.read().status.clone();
    if let LibraryStatus::Ready(stats) = &status {
        search_block = render_library_snapshot(state, stats, &search_trimmed, filter, &search_block);
    }

    if let Some(library) = library {
        if let Some(album_id) = query.album_id {
            content = render_album_detail(state, &library, &album_id, &mut message);
        } else if let Some(artist_id) = query.artist_id {
            content = render_artist_detail(state, &library, &artist_id, &mut message);
        } else if !search_trimmed.is_empty() {
            content = render_ranked_search(state, &library, &search_trimmed, filter, &mut message);
        } else {
            let (block, total) = render_browse_results(state, &library, &search_trimmed, filter, limit, offset, &mut message);
            content = block;
            if let Some(total) = total {
                let base = search_base_query(&search_trimmed, filter);
                pagination = render_pagination(state, &base, offset, limit, total);
            }
        }
    } else {
        content = render_empty_state(
            "No music found yet",
            "Artists, albums, and tracks will appear here once your music is indexed.",
        );
    }

    let view = LibraryPageView {
        content,
        pagination,
        message: message
            .map(|error| format!(r#"<p class="inline-error visible" role="alert">{}</p>"#, escape_html(&error)))
            .unwrap_or_default(),
        search_block,
    };

    if is_fragment {
        return Json(view).into_response();
    }

    let body = view.into_html(template, matches!(status, LibraryStatus::Scanning { .. }));
    render_admin_response(state, StatusCode::OK, "Library", &body, PageLayout::standard())
}

#[derive(Serialize)]
struct LibraryPageView {
    content: String,
    pagination: String,
    message: String,
    search_block: String,
}

impl LibraryPageView {
    fn into_html(self, template: String, scanning: bool) -> String {
        apply_template(
            template,
            &[
                ("message", self.message),
                ("library_scanning", scanning.to_string()),
                ("search_block", self.search_block),
                ("pagination", self.pagination),
                ("content", self.content),
            ],
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchFilter {
    Artists,
    Albums,
    Tracks,
}

fn normalize_filter(value: Option<&str>) -> SearchFilter {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        Some(ref v) if v == "artists" => SearchFilter::Artists,
        Some(ref v) if v == "albums" => SearchFilter::Albums,
        Some(ref v) if v == "tracks" => SearchFilter::Tracks,
        _ => SearchFilter::Artists,
    }
}

fn filter_label(filter: SearchFilter) -> &'static str {
    match filter {
        SearchFilter::Artists => "artists",
        SearchFilter::Albums => "albums",
        SearchFilter::Tracks => "tracks",
    }
}

fn search_base_query(search: &str, filter: SearchFilter) -> String {
    let mut out = format!("/library?search={}", url_escape(search));
    out.push_str(&format!("&filter={}", filter_label(filter)));
    out
}

fn render_library_search_block(state: &AppState, search: &str, filter: SearchFilter) -> String {
    let value = escape_html(search);
    let hidden_filter = format!("<input type=\"hidden\" name=\"filter\" value=\"{}\" />", filter_label(filter));

    let clear_icon = include_str!("../../../../../../web/static/icons/lucide/x.svg");

    let clear_link = search_base_query("", filter);
    let clear_button = format!(
        r#"<a href="{}" class="icon-button search-clear" data-library-link aria-label="Clear search"{}>{}</a>"#,
        escape_html(&clear_link),
        if value.is_empty() { " hidden" } else { "" },
        clear_icon
    );

    let template = load_template(state, "templates/partials/library_search.html").unwrap_or_default();
    apply_template(
        template,
        &[("value", value), ("clear_button", clear_button), ("hidden_filter", hidden_filter)],
    )
}

fn render_library_tabs(search: &str, filter: SearchFilter) -> String {
    let options = [
        (SearchFilter::Artists, "Artists"),
        (SearchFilter::Albums, "Albums"),
        (SearchFilter::Tracks, "Tracks"),
    ];
    let mut tabs_html = String::new();
    for (option, label) in options {
        let href = search_base_query(search, option);
        let class = if option == filter { "tab-chip active" } else { "tab-chip" };
        let current = if option == filter { " aria-current=\"page\"" } else { "" };
        tabs_html.push_str(&format!(
            "<a class=\"{}\" href=\"{}\" data-library-link{}>{}</a>",
            class,
            escape_html(&href),
            current,
            label
        ));
    }

    tabs_html
}

pub(super) fn render_empty_state(title: &str, description: &str) -> String {
    format!(
        "<div class=\"empty-state\" role=\"status\"><p class=\"empty-state-title\">{}</p><p>{}</p></div>",
        escape_html(title),
        escape_html(description)
    )
}

fn render_search_empty_state(search: &str, filter: SearchFilter) -> String {
    let kind = filter_label(filter);
    if search.trim().is_empty() {
        render_empty_state(
            &format!("No {kind} yet"),
            "Add a music folder in Settings or scan your library to discover your collection.",
        )
    } else {
        render_empty_state(
            &format!("No {kind} found"),
            &format!("No matches for \"{search}\". Try another search or browse a different category."),
        )
    }
}

fn render_ranked_search(state: &AppState, library: &Library, search: &str, filter: SearchFilter, message: &mut Option<String>) -> String {
    if search.chars().count() < 2 {
        return render_empty_state("Search library", "Type at least 2 characters to search.");
    }

    let results = match search_library(library, search, 50) {
        Ok(results) => results,
        Err(err) => {
            *message = Some(format!("library error: {err}"));
            return render_empty_state("Search could not be loaded", "Try searching again.");
        }
    };
    let template = load_template(state, "templates/partials/search_result.html").unwrap_or_default();
    render_library_matches(library, &results, search, filter, &template)
}

fn render_library_matches(library: &Library, results: &[SearchResult], search: &str, filter: SearchFilter, template: &str) -> String {
    if results.is_empty() {
        return render_empty_state("No results found", &format!("No matches for \"{search}\". Try another search term."));
    }

    let base = search_base_query(search, filter);
    let mut rows = String::new();
    for result in results {
        let (kind, kind_icon, link, cover_url) = match &result.target {
            SearchTarget::Artist => (
                "Artist",
                include_str!("../../../../../../web/static/icons/lucide/user-round.svg"),
                format!("{base}&artist_id={}", url_escape(&result.id)),
                artist_cover_url(library, &result.id),
            ),
            SearchTarget::Album { album_id } => (
                "Album",
                include_str!("../../../../../../web/static/icons/lucide/disc-3.svg"),
                format!("{base}&album_id={}", url_escape(album_id)),
                search_album_cover_url(library, album_id),
            ),
            SearchTarget::Track { album_id } => (
                "Track",
                include_str!("../../../../../../web/static/icons/lucide/music.svg"),
                format!("{base}&album_id={}#track-{}", url_escape(album_id), url_escape(&result.id)),
                search_album_cover_url(library, album_id),
            ),
        };
        rows.push_str(&apply_template(
            template.to_string(),
            &[
                ("link", escape_html(&link)),
                ("cover", render_tile_cover(cover_url.as_deref())),
                ("title", escape_html(&result.title)),
                ("subtitle", escape_html(result.subtitle.as_deref().unwrap_or_default())),
                ("kind", kind.to_string()),
                ("result_kind", kind.to_ascii_lowercase()),
                ("kind_icon", kind_icon.to_string()),
                (
                    "chevron",
                    include_str!("../../../../../../web/static/icons/lucide/chevron-right.svg").to_string(),
                ),
            ],
        ));
    }

    format!(
        concat!(
            r#"<section class="library-search-results" aria-labelledby="library-results-title">"#,
            r#"<div class="tile-section-header"><h2 id="library-results-title">Search results</h2>"#,
            r#"<p class="muted" role="status">{} matches</p></div>"#,
            r#"<div class="library-search-results-list" role="list" aria-label="Search results">{rows}</"#,
            r#"div></section>"#
        ),
        results.len(),
        rows = rows
    )
}

fn search_album_cover_url(library: &Library, album_id: &str) -> Option<String> {
    let album = library.get_album(album_id).ok().flatten()?;
    album.cover_ref?;

    Some(format!("/covers/albums/{}", url_escape(album_id)))
}

fn render_browse_results(
    state: &AppState,
    library: &Library,
    search: &str,
    filter: SearchFilter,
    limit: usize,
    offset: usize,
    message: &mut Option<String>,
) -> (String, Option<usize>) {
    match filter {
        SearchFilter::Artists => {
            let (items, total) = render_artist_tiles_section(state, library, search, limit, offset, message);
            (items, Some(total))
        }
        SearchFilter::Albums => {
            let (items, total) = render_album_tiles_section(state, library, search, limit, offset, message);
            (items, Some(total))
        }
        SearchFilter::Tracks => {
            let (items, total) = render_track_tiles_section(state, library, search, limit, offset, message);
            (items, Some(total))
        }
    }
}

fn render_artist_tiles_section(
    state: &AppState,
    library: &Library,
    search: &str,
    limit: usize,
    offset: usize,
    message: &mut Option<String>,
) -> (String, usize) {
    let search_opt = search.trim();
    let search_opt = if search_opt.is_empty() { None } else { Some(search_opt) };

    let (items, total) = match library.list_artists_for_browse(search_opt, limit, offset, false) {
        Ok(result) => result,
        Err(err) => {
            *message = Some(format!("library error: {}", err));
            return (render_empty_state("Artists could not be loaded", "Refresh the page to try again."), 0);
        }
    };

    if items.is_empty() {
        return (render_search_empty_state(search, SearchFilter::Artists), total);
    }

    let tiles = render_artist_tiles(state, library, &items);
    (tiles, total)
}

fn render_album_tiles_section(
    state: &AppState,
    library: &Library,
    search: &str,
    limit: usize,
    offset: usize,
    message: &mut Option<String>,
) -> (String, usize) {
    let search_opt = search.trim();
    let search_opt = if search_opt.is_empty() { None } else { Some(search_opt) };

    let (items, total) = match library.list_albums(search_opt, limit, offset) {
        Ok(result) => result,
        Err(err) => {
            *message = Some(format!("library error: {}", err));
            return (render_empty_state("Albums could not be loaded", "Refresh the page to try again."), 0);
        }
    };

    if items.is_empty() {
        return (render_search_empty_state(search, SearchFilter::Albums), total);
    }

    let tiles = render_album_tiles(state, library, &items);
    (tiles, total)
}

fn render_track_tiles_section(
    state: &AppState,
    library: &Library,
    search: &str,
    limit: usize,
    offset: usize,
    message: &mut Option<String>,
) -> (String, usize) {
    let search_opt = search.trim();
    let search_opt = if search_opt.is_empty() { None } else { Some(search_opt) };

    let (items, total) = match library.list_tracks(search_opt, limit, offset) {
        Ok(result) => result,
        Err(err) => {
            *message = Some(format!("library error: {}", err));
            return (render_empty_state("Tracks could not be loaded", "Refresh the page to try again."), 0);
        }
    };

    if items.is_empty() {
        return (render_search_empty_state(search, SearchFilter::Tracks), total);
    }

    let tiles = render_track_tiles(state, library, &items);
    (tiles, total)
}

fn render_artist_tiles(state: &AppState, library: &Library, artists: &[Artist]) -> String {
    if artists.is_empty() {
        return render_search_empty_state("", SearchFilter::Artists);
    }

    let template = load_template(state, "templates/partials/tile_artist.html").unwrap_or_default();
    let mut tiles = String::new();
    for artist in artists {
        let logo_url = artist_cover_url(library, &artist.id);
        let cover_html = if let Some(url) = &logo_url {
            format!(
                "<img class=\"tile-cover artist-cover-img\" src=\"{}\" alt=\"\" loading=\"lazy\" />",
                escape_html(url)
            )
        } else {
            render_artwork_placeholder("tile-cover artist-cover-placeholder")
        };
        let link = format!("/library?artist_id={}", url_escape(&artist.id));
        let genres = format_genres_html(&artist.genres);
        tiles.push_str(&apply_template(
            template.clone(),
            &[
                ("link", escape_html(&link)),
                ("cover_html", cover_html),
                ("name", escape_html(&artist.name)),
                ("genres", genres),
            ],
        ));
    }

    format!("<div class=\"tile-grid artist-grid\">{}</div>", tiles)
}

pub(super) fn render_album_tiles(state: &AppState, library: &Library, albums: &[Album]) -> String {
    if albums.is_empty() {
        return render_empty_state("No albums yet", "Albums will appear here when this artist has indexed tracks.");
    }

    let template = load_template(state, "templates/partials/tile_album.html").unwrap_or_default();
    let mut artist_cache: HashMap<String, Artist> = HashMap::new();
    let mut tiles = String::new();
    for album in albums {
        let link = format!("/library?album_id={}", url_escape(&album.id));
        let cover_url = if album.cover_ref.is_some() {
            Some(format!("/covers/albums/{}", url_escape(&album.id)))
        } else {
            None
        };
        let cover = render_tile_cover(cover_url.as_deref());
        let artist_name = album_artist_name(library, &mut artist_cache, album);
        let year = album.year.map(|value| value.to_string()).unwrap_or_else(|| "-".to_string());
        let summary = render_tile_summary(album.summary.as_deref());
        let genres = format_genres_html(&album.genres);
        tiles.push_str(&apply_template(
            template.clone(),
            &[
                ("link", escape_html(&link)),
                ("cover", cover),
                ("title", escape_html(&album.title)),
                ("artist", escape_html(&artist_name)),
                ("year", escape_html(&year)),
                ("genres", genres),
                ("summary", summary),
            ],
        ));
    }

    format!("<div class=\"tile-grid album-grid\">{}</div>", tiles)
}

fn render_track_tiles(state: &AppState, library: &Library, tracks: &[Track]) -> String {
    if tracks.is_empty() {
        return render_search_empty_state("", SearchFilter::Tracks);
    }

    let template = load_template(state, "templates/partials/tile_track.html").unwrap_or_default();
    let mut album_cache: HashMap<String, Album> = HashMap::new();
    let mut artist_cache: HashMap<String, Artist> = HashMap::new();
    let mut tiles = String::new();
    for track in tracks {
        let album_link = format!("/library?album_id={}", url_escape(&track.album_id));
        let album = album_cache.get(&track.album_id).cloned().or_else(|| {
            library.get_album(&track.album_id).ok().flatten().map(|album| {
                album_cache.insert(track.album_id.clone(), album.clone());
                album
            })
        });
        let album_title = album
            .as_ref()
            .map(|album| album.title.clone())
            .unwrap_or_else(|| "Unknown Album".to_string());
        let artist = artist_cache.get(&track.artist_id).cloned().or_else(|| {
            library.get_artist(&track.artist_id).ok().flatten().map(|artist| {
                artist_cache.insert(track.artist_id.clone(), artist.clone());
                artist
            })
        });
        let artist_name = library
            .track_credits(&track.id)
            .ok()
            .map(|credits| credits.display_name)
            .filter(|name| !name.trim().is_empty())
            .or_else(|| artist.as_ref().map(|artist| artist.name.clone()))
            .unwrap_or_else(|| "Unknown Artist".to_string());
        let cover_url = album
            .as_ref()
            .and_then(|album| album.cover_ref.as_ref())
            .map(|_| format!("/covers/albums/{}", url_escape(&track.album_id)));
        let cover = render_tile_cover(cover_url.as_deref());
        let summary_source = album
            .as_ref()
            .and_then(|album| album.summary.as_deref())
            .or_else(|| artist.as_ref().and_then(|artist| artist.summary.as_deref()));
        let summary = render_tile_summary(summary_source);
        let duration = format_duration_ms(track.duration_ms);
        let position = format_track_position(track.disc_no, track.track_no);
        let genres = format_genres_html(&track.genres);
        tiles.push_str(&apply_template(
            template.clone(),
            &[
                ("link", escape_html(&album_link)),
                ("cover", cover),
                ("title", escape_html(&track.title)),
                ("position", escape_html(&position)),
                ("duration", escape_html(&duration)),
                ("artist", escape_html(&artist_name)),
                ("album", escape_html(&album_title)),
                ("genres", genres),
                ("summary", summary),
            ],
        ));
    }

    format!("<div class=\"tile-grid track-grid\">{}</div>", tiles)
}

pub(super) fn render_tile_cover(url: Option<&str>) -> String {
    match url {
        Some(url) => format!("<img class=\"tile-cover\" src=\"{}\" alt=\"\" loading=\"lazy\" />", escape_html(url)),
        None => render_artwork_placeholder("tile-cover"),
    }
}

pub(super) fn render_artwork_placeholder(classes: &str) -> String {
    format!(
        concat!(
            r#"<div class="{} artwork-placeholder" aria-hidden="true">"#,
            r#"<svg viewBox="0 0 24 24" width="40" height="40" fill="none" stroke="currentColor" "#,
            r#"stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" focusable="false">"#,
            r#"<path d="M9 18V5l12-2v13M9 8l12-2"/><ellipse cx="6" cy="18" rx="3" ry="2"/>"#,
            r#"<ellipse cx="18" cy="16" rx="3" ry="2"/></svg></div>"#
        ),
        escape_html(classes)
    )
}

fn render_tile_summary(summary: Option<&str>) -> String {
    let summary = summary.map(|value| value.trim()).filter(|value| !value.is_empty());
    let summary = match summary {
        Some(value) => value,
        None => return String::new(),
    };

    let truncated = truncate_text(summary, 160);
    format!("<div class=\"tile-summary\">{}</div>", escape_html(&truncated))
}

pub(super) fn album_artist_name(library: &Library, artist_cache: &mut HashMap<String, Artist>, album: &Album) -> String {
    if let Ok(credits) = library.album_credits(&album.id) {
        if !credits.display_name.trim().is_empty() {
            return credits.display_name;
        }
    }

    let display = album.artist_display_name();
    if !display.trim().is_empty() {
        return display;
    }

    artist_cache
        .get(&album.artist_id)
        .cloned()
        .or_else(|| {
            library.get_artist(&album.artist_id).ok().flatten().map(|artist| {
                artist_cache.insert(album.artist_id.clone(), artist.clone());
                artist
            })
        })
        .map(|artist| artist.name)
        .unwrap_or_else(|| "Unknown Artist".to_string())
}

fn artist_cover_url(library: &Library, artist_id: &str) -> Option<String> {
    if let Ok(Some(artist)) = library.get_artist(artist_id) {
        if artist.logo_ref.is_some() {
            return Some(format!("/covers/artists/{}?kind=logo", url_escape(artist_id)));
        }

        if artist.banner_ref.is_some() {
            return Some(format!("/covers/artists/{}", url_escape(artist_id)));
        }
    }

    let albums = library.list_artist_albums(artist_id).ok()?;
    for album in albums {
        if album.cover_ref.is_some() {
            return Some(format!("/covers/artists/{}", url_escape(artist_id)));
        }
    }

    None
}

fn render_pagination(state: &AppState, base: &str, offset: usize, limit: usize, total: usize) -> String {
    if total == 0 || limit == 0 {
        return String::new();
    }

    let start = offset.saturating_add(1).min(total);
    let end = offset.saturating_add(limit).min(total);
    let total_pages = (total - 1) / limit + 1;
    let current_page = (offset / limit).min(total_pages - 1);
    let controls = render_pagination_controls(base, current_page, limit, total_pages);
    let template = load_template(state, "templates/partials/pagination.html").unwrap_or_default();
    apply_template(
        template,
        &[
            ("start", start.to_string()),
            ("end", end.to_string()),
            ("total", total.to_string()),
            ("controls", controls),
        ],
    )
}

fn render_pagination_controls(base: &str, current_page: usize, limit: usize, total_pages: usize) -> String {
    let mut controls = render_pagination_step(
        base,
        current_page.checked_sub(1).map(|page| page * limit),
        "prev",
        "Previous page",
        include_str!("../../../../../../web/static/icons/lucide/chevron-left.svg"),
    );
    let visible_pages = total_pages.min(9);
    let start_page = current_page.saturating_sub(visible_pages / 2).min(total_pages - visible_pages);
    for page in start_page..start_page + visible_pages {
        let page_offset = page * limit;
        let href = format!("{}&offset={}", base, page_offset);
        let class = if page == current_page { "page-link active" } else { "page-link" };
        let current = if page == current_page { " aria-current=\"page\"" } else { "" };
        controls.push_str(&format!(
            "<a class=\"{}\" href=\"{}\" data-library-link aria-label=\"Page {}\"{}>{}</a>",
            class,
            escape_html(&href),
            page + 1,
            current,
            page + 1
        ));
    }

    controls.push_str(&render_pagination_step(
        base,
        current_page.checked_add(1).filter(|page| *page < total_pages).map(|page| page * limit),
        "next",
        "Next page",
        include_str!("../../../../../../web/static/icons/lucide/chevron-right.svg"),
    ));
    controls
}

fn render_pagination_step(base: &str, offset: Option<usize>, relation: &str, label: &str, icon: &str) -> String {
    let label = escape_html(label);
    if let Some(offset) = offset {
        let href = escape_html(&format!("{base}&offset={offset}"));
        format!(
            concat!(
                r#"<a class="page-link page-step" href="{href}" data-library-link rel="{relation}" "#,
                r#"aria-label="{label}">{icon}</a>"#
            ),
            href = href,
            relation = relation,
            label = label,
            icon = icon
        )
    } else {
        format!(r#"<button class="page-link page-step" type="button" disabled aria-label="{label}">{icon}</button>"#)
    }
}

pub(super) fn format_genres_html(genres: &[String]) -> String {
    let genres = normalize_display_genres(genres);
    if genres.is_empty() {
        "<span class=\"muted\">-</span>".to_string()
    } else {
        escape_html(&genres.join(", "))
    }
}

fn normalize_display_genres(genres: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for genre in genres {
        let genre = normalize_genre_separators(genre);
        for part in genre.split(&[';', ',', '/', '|', '\0'][..]) {
            let trimmed = genre_display_label(part);
            if trimmed.is_empty() {
                continue;
            }

            if !out.iter().any(|existing: &String| existing == &trimmed) {
                out.push(trimmed);
            }
        }
    }

    out
}

fn normalize_genre_separators(value: &str) -> String {
    value
        .replace("&bull;", "|")
        .replace("&#8226;", "|")
        .replace("&#x2022;", "|")
        .replace("&middot;", "|")
        .replace("\u{2022}", "|")
        .replace("\u{00B7}", "|")
        .replace("\u{00E2}\u{20AC}\u{00A2}", "|")
        .replace("\u{00E2}\u{0080}\u{00A2}", "|")
        .replace("\u{00C2}\u{20AC}\u{00A2}", "|")
}

fn render_library_snapshot(state: &AppState, stats: &LibraryStats, search: &str, filter: SearchFilter, search_form: &str) -> String {
    let template = load_template(state, "templates/partials/library_snapshot.html").unwrap_or_default();
    let tabs_html = render_library_tabs(search, filter);
    apply_template(
        template,
        &[
            ("artists", stats.artists.to_string()),
            ("albums", stats.albums.to_string()),
            ("tracks", stats.tracks.to_string()),
            ("search_form", search_form.to_string()),
            ("tabs_hidden", if search.is_empty() { "" } else { " hidden" }.to_string()),
            ("tabs_html", tabs_html),
        ],
    )
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
