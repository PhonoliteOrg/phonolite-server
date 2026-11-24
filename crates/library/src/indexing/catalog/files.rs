use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use common::{relpath_from, Codec, SeekIndex, SeekPoint};
use serde::Deserialize;

use super::builder::SEEK_STEP_MS;
use crate::{prefix_relpath, LibraryError};

pub(super) fn collect_album_dirs<'a>(
    root: &Path,
    files: impl Iterator<Item = &'a PathBuf>,
    cancellation: &AtomicBool,
) -> Result<Vec<PathBuf>, LibraryError> {
    let mut dirs_with_audio = HashSet::new();
    for file in files {
        crate::check_cancelled(cancellation)?;
        if file.starts_with(root) {
            if let Some(parent) = file.parent() {
                dirs_with_audio.insert(parent.to_path_buf());
            }
        }
    }

    let mut has_descendant_audio = HashSet::new();
    for dir in &dirs_with_audio {
        crate::check_cancelled(cancellation)?;
        let mut ancestor = dir.parent();
        while let Some(current) = ancestor {
            if !current.starts_with(root) {
                break;
            }

            has_descendant_audio.insert(current.to_path_buf());

            if current == root {
                break;
            }

            ancestor = current.parent();
        }
    }

    let mut album_dirs: HashSet<PathBuf> = dirs_with_audio
        .iter()
        .filter(|dir| !has_descendant_audio.contains(*dir))
        .cloned()
        .collect();

    let mut parent_to_children: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for dir in &album_dirs {
        crate::check_cancelled(cancellation)?;
        if let Some(parent) = dir.parent() {
            if parent == root {
                continue;
            }

            parent_to_children.entry(parent.to_path_buf()).or_default().push(dir.clone());
        }
    }

    let mut promoted: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for (parent, children) in parent_to_children {
        crate::check_cancelled(cancellation)?;

        if children.is_empty() {
            continue;
        }

        if dirs_with_audio.contains(&parent) {
            continue;
        }

        if !children
            .iter()
            .all(|child| child.file_name().and_then(|name| name.to_str()).map(is_disc_folder_name).unwrap_or(false))
        {
            continue;
        }

        promoted.push((parent, children));
    }

    for (parent, children) in promoted {
        crate::check_cancelled(cancellation)?;
        for child in children {
            album_dirs.remove(&child);
        }

        album_dirs.insert(parent);
    }

    let mut album_dirs: Vec<PathBuf> = album_dirs.into_iter().collect();
    album_dirs.sort();

    Ok(album_dirs)
}

pub(in super::super) fn audio_codec(path: &Path) -> Option<Codec> {
    // Keep the pre-existing fallback for damaged legacy files. New formats must
    // provide a parsed codec so ambiguous or unsupported encodings are not
    // guessed from their container extension.
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    match ext.as_str() {
        "mp3" => Some(Codec::Mp3),
        "flac" => Some(Codec::Flac),
        _ => None,
    }
}

pub(in super::super) fn is_audio_file(path: &Path) -> bool {
    let Some(extension) = path.extension() else {
        return false;
    };

    matches!(
        extension.to_string_lossy().to_ascii_lowercase().as_str(),
        "mp3" | "flac" | "m4a" | "aac" | "mp4" | "opus" | "ogg" | "oga" | "wav" | "aif" | "aiff"
    )
}

pub(super) fn build_seek_index(duration_ms: u32, file_size: u64) -> SeekIndex {
    let mut points = Vec::new();
    points.push(SeekPoint { t_ms: 0, byte: 0 });

    if duration_ms > 0 && file_size > 0 {
        let mut t = SEEK_STEP_MS;
        while t < duration_ms {
            let byte = file_size.saturating_mul(u64::from(t)) / u64::from(duration_ms);
            points.push(SeekPoint { t_ms: t, byte });
            t = t.saturating_add(SEEK_STEP_MS);
        }

        points.push(SeekPoint {
            t_ms: duration_ms,
            byte: file_size.saturating_sub(1),
        });
    }

    SeekIndex {
        duration_ms,
        points,
        hint: "Client should request Range: bytes=byte-".to_string(),
    }
}

pub(super) fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Unknown Track".to_string())
}

pub(super) fn split_title_year(input: &str) -> (String, Option<i32>) {
    let trimmed = input.trim();
    if let Some((title, year)) = split_year_suffix(trimmed, '(', ')') {
        return (title.to_string(), Some(year));
    }

    if let Some((title, year)) = split_year_suffix(trimmed, '[', ']') {
        return (title.to_string(), Some(year));
    }

    (trimmed.to_string(), None)
}

fn split_year_suffix(input: &str, open: char, close: char) -> Option<(&str, i32)> {
    let trimmed = input.trim_end();
    if !trimmed.ends_with(close) {
        return None;
    }

    let open_idx = trimmed.rfind(open)?;
    let year_str = trimmed.get(open_idx + open.len_utf8()..trimmed.len() - close.len_utf8())?.trim();
    if year_str.len() != 4 || !year_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }

    let year = year_str.parse::<i32>().ok()?;
    let title = trimmed[..open_idx].trim_end();
    if title.is_empty() {
        return None;
    }

    Some((title, year))
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
pub(super) struct SidecarInfo {
    pub(super) summary: Option<String>,
    pub(super) genres: Vec<String>,
}

pub(super) fn read_sidecar_info(path: &Path) -> Option<SidecarInfo> {
    let data = fs::read(path).ok()?;
    let mut info: SidecarInfo = serde_json::from_slice(&data).ok()?;
    if let Some(summary) = &info.summary {
        if summary.trim().is_empty() {
            info.summary = None;
        }
    }

    info.genres.retain(|genre| !genre.trim().is_empty());
    if info.summary.is_none() && info.genres.is_empty() {
        None
    } else {
        Some(info)
    }
}

pub(super) fn load_sidecar_info(cache: &mut HashMap<PathBuf, Option<SidecarInfo>>, path: PathBuf) -> Option<SidecarInfo> {
    if let Some(cached) = cache.get(&path) {
        return cached.clone();
    }

    let info = read_sidecar_info(&path);
    cache.insert(path, info.clone());
    info
}

pub(super) fn find_folder_cover(root: &Path, root_id: &str, album_dir: &Path) -> Option<String> {
    const COVERS: &[&str] = &[
        "cover.jpg",
        "cover.jpeg",
        "cover.png",
        "folder.jpg",
        "folder.jpeg",
        "folder.png",
        "front.jpg",
        "front.jpeg",
        "front.png",
        "album.jpg",
        "album.png",
    ];

    let mut candidates = HashSet::new();
    for name in COVERS {
        candidates.insert(*name);
    }

    let entries = fs::read_dir(album_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let name = path.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase())?;
        if candidates.contains(name.as_str()) {
            let relpath = relpath_from(root, &path)?;
            return Some(prefix_relpath(root_id, &relpath));
        }
    }

    None
}

fn is_disc_folder_name(name: &str) -> bool {
    parse_disc_number(name).is_some()
}

pub(super) fn disc_number_from_path(file: &Path, album_dir: &Path) -> Option<u16> {
    if !file.starts_with(album_dir) {
        return None;
    }

    let mut current = file.parent()?;
    loop {
        if current == album_dir {
            break;
        }

        if let Some(name) = current.file_name().and_then(|s| s.to_str()) {
            if let Some(num) = parse_disc_number(name) {
                return Some(num);
            }
        }

        current = current.parent()?;
    }

    None
}

fn parse_disc_number(name: &str) -> Option<u16> {
    let cleaned = normalize_disc_name(name);
    if cleaned.is_empty() {
        return None;
    }

    for prefix in DISC_KEYWORDS {
        if let Some(rest) = cleaned.strip_prefix(prefix) {
            let rest = rest.trim();
            if let Some(num) = parse_number_token(rest) {
                return Some(num);
            }
        }
    }

    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }

    let last = tokens[tokens.len() - 1];
    let num = parse_number_token(last)?;

    if tokens[..tokens.len() - 1].iter().any(|token| is_disc_keyword(token)) {
        return Some(num);
    }

    None
}

fn normalize_disc_name(name: &str) -> String {
    let mut cleaned = String::with_capacity(name.len());
    for ch in name.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch == '_' || ch == '-' || ch == '.' {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }

    cleaned.trim().to_string()
}

fn parse_number_token(token: &str) -> Option<u16> {
    if token.chars().all(|c| c.is_ascii_digit()) {
        return token.parse::<u16>().ok();
    }

    if token.chars().all(is_roman_char) {
        return roman_to_u16(token);
    }

    None
}

fn is_disc_keyword(token: &str) -> bool {
    matches!(
        token,
        "cd" | "disc" | "disk" | "dvd" | "medium" | "media" | "format" | "vol" | "volume" | "part" | "side" | "lp"
    )
}

const DISC_KEYWORDS: &[&str] = &[
    "cd", "disc", "disk", "dvd", "medium", "media", "format", "vol", "volume", "part", "side", "lp",
];

fn is_roman_char(ch: char) -> bool {
    matches!(ch, 'i' | 'v' | 'x' | 'l' | 'c' | 'd' | 'm')
}

fn roman_to_u16(input: &str) -> Option<u16> {
    let mut total = 0u16;
    let mut prev = 0u16;
    for ch in input.chars().rev() {
        let value = match ch {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            'l' => 50,
            'c' => 100,
            'd' => 500,
            'm' => 1000,
            _ => return None,
        };
        if value < prev {
            total = total.saturating_sub(value);
        } else {
            total = total.saturating_add(value);
            prev = value;
        }
    }

    if total == 0 {
        None
    } else {
        Some(total)
    }
}
