use std::collections::HashMap;

use ::library::Library;

use super::page::{album_artist_name, render_album_tiles, render_artwork_placeholder, render_empty_state, render_tile_cover};
use super::*;
use crate::admin::presentation::{apply_template, escape_html, format_duration_ms, format_track_position, load_template, url_escape};
use crate::state::AppState;

pub(super) fn render_artist_detail(state: &AppState, library: &Library, artist_id: &str, message: &mut Option<String>) -> String {
    let artist = match library.get_artist(artist_id) {
        Ok(Some(artist)) => artist,
        Ok(None) => {
            return render_empty_state(
                "Artist not found",
                "This artist may have been removed. Browse the library to find another artist.",
            )
        }
        Err(err) => {
            *message = Some(format!("library error: {}", err));
            return render_empty_state("Artist could not be loaded", "Refresh the page to try again.");
        }
    };

    let releases = match library.artist_release_relationships(&artist.id) {
        Ok(items) => items,
        Err(err) => {
            *message = Some(format!("library error: {}", err));
            ::library::ArtistReleaseRelationships::default()
        }
    };

    let summary = artist.summary.unwrap_or_else(|| "No summary available.".to_string());
    let genres = format_genres_html(&artist.genres);
    let back = "/library?filter=artists".to_string();

    let banner_url = if artist.banner_ref.is_some() {
        Some(format!("/covers/artists/{}?kind=banner", url_escape(&artist.id)))
    } else {
        None
    };
    let logo_url = if artist.logo_ref.is_some() {
        Some(format!("/covers/artists/{}?kind=logo", url_escape(&artist.id)))
    } else {
        None
    };

    let (header_style, header_class) = if let Some(banner) = banner_url {
        (escape_html(&format!("--artist-banner: url('{}');", banner)), "artist-header-dynamic")
    } else {
        (String::new(), "artist-header-default")
    };

    let logo_img = if let Some(logo) = logo_url {
        format!("<img src=\"{}\" class=\"artist-logo\" alt=\"\" />", escape_html(&logo))
    } else {
        String::new()
    };

    let albums_html = if releases.albums.is_empty() {
        String::new()
    } else {
        format!(
            "<section class=\"card detail-discography\"><div class=\"detail-section-title\"><h2>Albums</h2>\
            </div>{}</section>",
            render_album_tiles(state, library, &releases.albums)
        )
    };
    let contributions_html = [
        render_artist_contributions(state, library, "Collab albums", &releases.collab_albums),
        render_artist_contributions(state, library, "Appears on", &releases.appears_on),
        render_artist_contributions(state, library, "Other credits", &releases.other_credits),
    ]
    .join("");

    let template = load_template(state, "templates/partials/artist_detail.html").unwrap_or_default();
    apply_template(
        template,
        &[
            ("header_style", header_style),
            ("header_class", header_class.to_string()),
            ("logo_img", logo_img),
            ("name", escape_html(&artist.name)),
            ("genres", genres),
            ("back_link", escape_html(&back)),
            ("summary", escape_html(&summary)),
            ("albums_html", albums_html),
            ("contributions_html", contributions_html),
        ],
    )
}

fn render_artist_contributions(
    _state: &AppState,
    library: &Library,
    heading: &str,
    contributions: &[::library::ArtistReleaseContribution],
) -> String {
    if contributions.is_empty() {
        return String::new();
    }

    let mut html = String::new();
    let mut artist_cache = HashMap::new();
    for contribution in contributions {
        let album = &contribution.album;
        let link = format!("/library?album_id={}", url_escape(&album.id));
        let roles = contribution
            .roles
            .iter()
            .map(|role| match role.as_str() {
                "featured_artist" => "Featured artist",
                "track_artist" => "Track artist",
                "composer" => "Composer",
                "conductor" => "Conductor",
                "performer" => "Performer",
                "producer" => "Producer",
                _ => role.as_str(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let count = contribution.track_ids.len();
        let songs = if count == 1 { "song" } else { "songs" };
        let titles = contribution.track_titles.iter().take(3).cloned().collect::<Vec<_>>().join(" · ");
        let remaining = if count > 3 { format!(" · +{} more", count - 3) } else { String::new() };
        let artist_name = album_artist_name(library, &mut artist_cache, album);
        let cover = render_tile_cover(
            album
                .cover_ref
                .as_ref()
                .map(|_| format!("/covers/albums/{}", url_escape(&album.id)))
                .as_deref(),
        );
        html.push_str(&format!(
            "<a class=\"tile tile-album\" data-library-link href=\"{}\">{}<div \
            class=\"tile-body\"><div class=\"tile-title\">{}</div><div class=\"tile-meta\">{}</div>\
            <div class=\"tile-meta\">{} · {} {}</div><p class=\"tile-summary\">{}{}</p></div></a>",
            escape_html(&link),
            cover,
            escape_html(&album.title),
            escape_html(&artist_name),
            escape_html(&roles),
            count,
            songs,
            escape_html(&titles),
            escape_html(&remaining)
        ));
    }

    format!(
        "<section class=\"card detail-discography\"><div class=\"detail-section-title\"><h2>{}</h2></div>\
        <div class=\"tile-grid album-grid\">{}</div></section>",
        escape_html(heading),
        html
    )
}

pub(super) fn render_album_detail(state: &AppState, library: &Library, album_id: &str, message: &mut Option<String>) -> String {
    let album = match library.get_album(album_id) {
        Ok(Some(album)) => album,
        Ok(None) => {
            return render_empty_state(
                "Album not found",
                "This album may have been removed. Browse the library to find another album.",
            )
        }
        Err(err) => {
            *message = Some(format!("library error: {}", err));
            return render_empty_state("Album could not be loaded", "Refresh the page to try again.");
        }
    };

    let mut artist_cache = HashMap::new();
    let artist_name = album_artist_name(library, &mut artist_cache, &album);
    let artist_link = format!("/library?artist_id={}", url_escape(&album.artist_id));
    let artist_credits_html = library
        .album_credits(&album.id)
        .ok()
        .map(|credits| {
            credits
                .credits
                .into_iter()
                .filter(|credit| credit.role == "album_artist")
                .map(|credit| {
                    format!(
                        "<a data-library-link href=\"/library?artist_id={}\">{}</a>{}",
                        url_escape(&credit.artist_id),
                        escape_html(&credit.credited_name),
                        escape_html(&credit.join_phrase)
                    )
                })
                .collect::<String>()
        })
        .filter(|html| !html.is_empty())
        .unwrap_or_else(|| {
            format!(
                "<a data-library-link href=\"{}\">{}</a>",
                escape_html(&artist_link),
                escape_html(&artist_name)
            )
        });
    let cover = if album.cover_ref.is_some() {
        let cover_url = format!("/covers/albums/{}", url_escape(&album.id));
        format!("<img class=\"cover-lg\" src=\"{}\" alt=\"\" />", escape_html(&cover_url))
    } else {
        render_artwork_placeholder("cover-lg")
    };
    let year = album.year.map(|value| value.to_string()).unwrap_or_else(|| "-".to_string());
    let genres = format_genres_html(&album.genres);
    let artist_genres = album
        .all_artist_ids()
        .iter()
        .filter_map(|artist_id| library.get_artist(artist_id).ok().flatten())
        .flat_map(|artist| artist.genres)
        .collect::<Vec<_>>();
    let artist_genres = format_genres_html(&artist_genres);
    let summary = album.summary.as_deref().unwrap_or("No summary available.").to_string();

    let tracks = match library.get_album_tracks(&album.id) {
        Ok(items) => items,
        Err(err) => {
            *message = Some(format!("library error: {}", err));
            Vec::new()
        }
    };

    let mut rows = String::new();
    for track in tracks {
        let pos = format_track_position(track.disc_no, track.track_no);
        let duration = format_duration_ms(track.duration_ms);
        let genres = format_genres_html(&track.genres);
        let track_artist = library
            .track_credits(&track.id)
            .ok()
            .map(|credits| credits.display_name)
            .filter(|name| !name.trim().is_empty())
            .map(|name| format!("<div class=\"muted\">{}</div>", escape_html(&name)))
            .unwrap_or_default();
        rows.push_str(&format!(
            "<tr id=\"track-{}\"><td>{}</td><td>{}{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&track.id),
            escape_html(&pos),
            escape_html(&track.title),
            track_artist,
            escape_html(&duration),
            genres
        ));
    }

    if rows.is_empty() {
        rows.push_str(&format!(
            "<tr><td colspan=\"4\">{}</td></tr>",
            render_empty_state("No tracks found", "Scan your library to refresh the tracks in this album.",)
        ));
    }

    let track_table = format!(
        "<table><thead><tr><th scope=\"col\">#</th><th scope=\"col\">Track</th><th scope=\"col\">Duration</th>\
            <th scope=\"col\">Genres</th></tr></thead><tbody>{}</tbody></table>",
        rows
    );

    let template = load_template(state, "templates/partials/album_detail.html").unwrap_or_default();
    let folder_path = library
        .resolve_relpath(&album.folder_relpath)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| album.folder_relpath.clone());
    apply_template(
        template,
        &[
            ("title", escape_html(&album.title)),
            ("artist_link", escape_html(&artist_link)),
            ("artist_name", escape_html(&artist_name)),
            ("artist_credits_html", artist_credits_html),
            ("cover", cover),
            ("year", escape_html(&year)),
            ("genres", genres),
            ("artist_genres", artist_genres),
            ("folder", escape_html(&folder_path)),
            ("summary", escape_html(&summary)),
            ("track_table", track_table),
        ],
    )
}
