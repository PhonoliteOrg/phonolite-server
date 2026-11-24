use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use super::matching::CONNECTOR_ARTISTS;

fn build_release_query(artist: Option<&str>, release: &str) -> String {
    let mut parts = Vec::new();
    if let Some(release) = query_term("release", release) {
        parts.push(release);
    }

    if let Some(artist) = artist.and_then(|value| query_term("artist", value)) {
        parts.push(artist);
    }

    parts.join(" AND ")
}

pub(super) fn build_release_queries(artist: Option<&str>, release: &str) -> Vec<String> {
    let mut queries = Vec::new();
    // Prefer the complete local title. Only recognized edition qualifiers
    // provide a second search title; arbitrary subtitles remain significant.
    let mut titles = vec![release];
    if let Some(base) = edition_base_title(release) {
        titles.push(base);
    }

    for title in titles {
        let variants = [
            build_exact_release_query(artist, title),
            artist.and_then(|artist| build_loose_artist_release_query(artist, title)),
            build_exact_release_query(None, title),
        ];
        for query in variants.into_iter().flatten() {
            if !queries.iter().any(|existing| existing == &query) {
                queries.push(query);
            }
        }
    }

    queries
}

pub(super) fn edition_base_title(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    let open = match trimmed.chars().last()? {
        ')' => '(',
        ']' => '[',
        _ => return None,
    };

    let start = trimmed.rfind(open)?;
    let base = trimmed[..start].trim_end();
    if base.is_empty() || !trimmed[..start].chars().last().is_some_and(char::is_whitespace) {
        return None;
    }

    let qualifier = &trimmed[start + 1..trimmed.len() - 1];
    if qualifier.contains(['(', ')', '[', ']']) {
        return None;
    }

    // An edition word in a meaningful subtitle, such as "Deluxe Live at
    // Wembley", is insufficient. Every word must be edition vocabulary.
    let words = normalize_search_text(qualifier);
    let mut has_edition = false;
    for word in words.split_whitespace() {
        match word {
            "deluxe" | "expanded" | "anniversary" | "remaster" | "remastered" | "remastering" => has_edition = true,
            "edition" | "version" | "super" | "special" | "limited" | "collectors" | "collector" | "s" | "digital" | "bonus" | "track" | "tracks"
            | "with" | "and" | "the" => {}
            _ if word.chars().all(|character| character.is_ascii_digit()) => {}
            _ if ["st", "nd", "rd", "th"].iter().any(|suffix| {
                word.strip_suffix(*suffix)
                    .is_some_and(|number| !number.is_empty() && number.chars().all(|character| character.is_ascii_digit()))
            }) => {}
            _ => return None,
        }
    }

    has_edition.then_some(base)
}

pub(super) fn edition_titles_match(local: &str, remote: &str) -> bool {
    let local_base = edition_base_title(local);
    let remote_base = edition_base_title(remote);
    (local_base.is_some() || remote_base.is_some())
        && normalize_search_text(local_base.unwrap_or(local)) == normalize_search_text(remote_base.unwrap_or(remote))
}

fn build_exact_release_query(artist: Option<&str>, release: &str) -> Option<String> {
    let query = build_release_query(artist, release);
    if query.is_empty() {
        None
    } else {
        Some(query)
    }
}

fn build_loose_artist_release_query(artist: &str, release: &str) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(release) = query_term("release", release) {
        parts.push(release);
    }

    let artist_tokens = artist_search_tokens(artist);
    if !artist_tokens.is_empty() {
        let clause = artist_tokens
            .into_iter()
            .map(|token| format!("\"{}\"", token.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        parts.push(format!("artist:({clause})"));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" AND "))
    }
}

pub(super) fn artist_search_tokens(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for token in normalize_search_text(value).split_whitespace() {
        if token.is_empty() {
            continue;
        }

        let owned = token.to_string();
        if seen.insert(owned.clone()) {
            out.push(owned);
        }
    }

    out
}

pub(super) fn query_term(field: &str, value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let escaped = trimmed.replace('\\', "\\\\").replace('"', "\\\"");

    Some(format!(r#"{field}:"{escaped}""#))
}

pub(super) fn normalize_text(value: &str) -> String {
    let normalized = value.nfkc().map(normalize_dash_char).collect::<String>().to_lowercase();
    collapse_whitespace(&normalized)
}

pub(super) fn normalize_search_text(value: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in normalize_text(value).chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }

    out.trim().to_string()
}

pub(super) fn normalize_artist_display(value: &str) -> String {
    let normalized = value.nfkc().map(normalize_dash_char).collect::<String>();
    normalized.trim().to_string()
}

fn normalize_dash_char(ch: char) -> char {
    match ch {
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
        _ => ch,
    }
}

fn collapse_whitespace(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut last_space = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }

    out.trim().to_string()
}

pub(super) fn dedupe_key(value: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in normalize_text(value).chars() {
        let mapped = match ch {
            '.' | '-' | '_' | '\'' | '`' | '\u{2019}' => ' ',
            _ => ch,
        };
        if mapped.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(mapped);
            last_space = false;
        }
    }

    out.trim().to_string()
}

pub(super) fn has_alnum(value: &str) -> bool {
    value.chars().any(|ch| ch.is_alphanumeric())
}

pub(super) fn canonicalize_artist_name(name: &str, name_map: &HashMap<String, String>) -> String {
    let cleaned = normalize_artist_display(name);
    if cleaned.is_empty() {
        return String::new();
    }

    name_map.get(&dedupe_key(&cleaned)).cloned().unwrap_or(cleaned)
}

pub(super) fn canonicalize_artist_list(names: &[String], name_map: &HashMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        let canonical = canonicalize_artist_name(name, name_map);
        let key = dedupe_key(&canonical);
        if canonical.is_empty() || key.is_empty() || !has_alnum(&canonical) || is_connector(&canonical) {
            continue;
        }

        if seen.insert(key) {
            out.push(canonical);
        }
    }

    out
}

fn split_artist_regex() -> &'static Regex {
    static SPLIT_RE: OnceLock<Regex> = OnceLock::new();
    SPLIT_RE.get_or_init(|| Regex::new(r"(?i)\s*(?:&|\band\b|feat\.?|ft\.?|featuring|with)\s+|\s*/\s*").expect("valid split regex"))
}

pub(super) fn split_artist_string(value: &str) -> Vec<String> {
    split_artist_regex()
        .split(value)
        .filter_map(|part| {
            let cleaned = normalize_artist_display(part);
            if cleaned.is_empty() || !has_alnum(&cleaned) {
                None
            } else {
                Some(cleaned)
            }
        })
        .collect()
}

pub(super) fn is_connector(name: &str) -> bool {
    CONNECTOR_ARTISTS
        .iter()
        .any(|connector| normalize_text(name) == normalize_text(connector))
}

pub(super) fn extract_credit_names(credit: Option<&[Value]>) -> Vec<String> {
    let mut names = Vec::new();
    let Some(credit) = credit else {
        return names;
    };

    for item in credit {
        if let Some(raw) = item.as_str() {
            names.extend(split_artist_string(raw));
            continue;
        }

        let Some(object) = item.as_object() else {
            continue;
        };

        let name = object.get("name").and_then(Value::as_str).or_else(|| {
            object
                .get("artist")
                .and_then(Value::as_object)
                .and_then(|artist| artist.get("name"))
                .and_then(Value::as_str)
        });

        if let Some(name) = name {
            let cleaned = normalize_artist_display(name);
            if !cleaned.is_empty() && has_alnum(&cleaned) && !is_connector(&cleaned) {
                names.push(cleaned);
            }
        }
    }

    unique_preserve_order(names)
}

pub(super) fn unique_preserve_order(names: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        let key = dedupe_key(&name);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }

        out.push(name);
    }

    out
}
