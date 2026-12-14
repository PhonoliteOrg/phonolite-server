//! Legacy download and offline-metadata HTTP endpoints.

use std::collections::HashSet;
use std::time::UNIX_EPOCH;

use axum::{
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    library_or_json_error, library_or_response,
    views::{liked_set, playlist_set, view_error},
};
use crate::download_files::{
    checksum_for_file_cancellable as checksum_for_file, download_content_type, download_etag, percent_encode_path_component, range_error_response,
    FileDelivery, TrackFileResponse,
};
use crate::http::{json_error, json_error_response};
use crate::offline_metadata::{offline_metadata_for_track, OfflineTrackMetadata, OFFLINE_METADATA_SCHEMA_VERSION};
use crate::state::{AppState, AuthContext, JsonResult};

#[derive(Deserialize)]
pub struct DownloadBatchRequest {
    pub track_ids: Vec<String>,
    pub client_batch_id: Option<String>,
}

const MAX_DOWNLOAD_BATCH_TRACKS: usize = 64;
const MAX_DOWNLOAD_TRACK_ID_BYTES: usize = 128;

#[derive(Serialize)]
pub struct DownloadBatchResponse {
    pub schema_version: u32,
    pub batch_id: String,
    pub created_at: u64,
    pub items: Vec<DownloadBatchItem>,
    pub unavailable: Vec<DownloadBatchUnavailable>,
}

#[derive(Serialize)]
pub struct DownloadBatchItem {
    pub track_id: String,
    pub download_url: String,
    pub offline_metadata: OfflineTrackMetadata,
    pub byte_length: u64,
    pub content_type: String,
    pub etag: String,
    pub sha256: String,
}

#[derive(Serialize)]
pub struct DownloadBatchUnavailable {
    pub track_id: String,
    pub reason: String,
}

pub async fn download_track(State(state): State<AppState>, AxumPath(track_id): AxumPath<String>, headers: HeaderMap) -> Response {
    let library = match library_or_response(&state) {
        Ok(library) => library,
        Err(response) => return response,
    };

    let track = match library.get_track(&track_id) {
        Ok(Some(track)) => track,
        Ok(None) => return json_error_response(StatusCode::NOT_FOUND, "track not found"),
        Err(err) => return json_error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("library error: {}", err)),
    };

    let path = match library.resolve_relpath(&track.file_relpath) {
        Some(path) => path,
        None => return json_error_response(StatusCode::SERVICE_UNAVAILABLE, "music root not configured"),
    };

    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return json_error_response(StatusCode::NOT_FOUND, "track file not found"),
        Err(_) => return json_error_response(StatusCode::NOT_FOUND, "track file not found"),
    };

    let size = metadata.len();
    let representation = TrackFileResponse::new(&track, &path, &metadata, FileDelivery::LegacyDownload);
    let range = match representation.requested_range(&headers) {
        Ok(range) => range,
        Err(error) => return range_error_response(error, size),
    };

    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => return json_error_response(StatusCode::NOT_FOUND, "track file not found"),
    };

    representation.stream(file, range).await
}

pub async fn create_download_batch(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    permit: Option<Extension<std::sync::Arc<crate::resources::WorkPermit>>>,
    Json(request): Json<DownloadBatchRequest>,
) -> JsonResult<DownloadBatchResponse> {
    let _permit = permit;
    if request.track_ids.len() > MAX_DOWNLOAD_BATCH_TRACKS
        || request.track_ids.iter().any(|id| id.len() > MAX_DOWNLOAD_TRACK_ID_BYTES)
        || request.client_batch_id.as_ref().is_some_and(|id| id.len() > 128)
    {
        return Err(json_error(StatusCode::BAD_REQUEST, "download batch exceeds its limits"));
    }
    let library = library_or_json_error(&state)?;
    let liked_set = liked_set(&state, &ctx.user.id)?;
    let playlist_set = playlist_set(&state, &ctx.user.id)?;

    let mut seen = HashSet::new();
    let track_ids = request
        .track_ids
        .into_iter()
        .map(|track_id| track_id.trim().to_string())
        .filter(|track_id| !track_id.is_empty())
        .filter(|track_id| seen.insert(track_id.clone()))
        .collect::<Vec<_>>();

    if track_ids.is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "track_ids must contain at least one track".to_string(),
        ));
    }

    let mut items = Vec::new();
    let mut unavailable = Vec::new();
    for track_id in track_ids {
        let track = match library.get_track(&track_id) {
            Ok(Some(track)) => track,
            Ok(None) => {
                unavailable.push(DownloadBatchUnavailable {
                    track_id,
                    reason: "track not found".to_string(),
                });
                continue;
            }
            Err(err) => {
                unavailable.push(DownloadBatchUnavailable {
                    track_id,
                    reason: format!("library error: {}", err),
                });
                continue;
            }
        };
        let path = match library.resolve_relpath(&track.file_relpath) {
            Some(path) => path,
            None => {
                unavailable.push(DownloadBatchUnavailable {
                    track_id: track.id,
                    reason: "music root not configured".to_string(),
                });
                continue;
            }
        };
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => {
                unavailable.push(DownloadBatchUnavailable {
                    track_id: track.id,
                    reason: "track file not found".to_string(),
                });
                continue;
            }
        };
        let offline_metadata = match offline_metadata_for_track(&library, &track, &liked_set, &playlist_set, crate::vibe::offline_model(&state)) {
            Ok(metadata) => metadata,
            Err(reason) => {
                unavailable.push(DownloadBatchUnavailable {
                    track_id: track.id,
                    reason: reason.to_string(),
                });
                continue;
            }
        };
        let sha256 = match checksum_for_file(&path, &metadata, &state.shutdown).await {
            Ok(sha256) => sha256,
            Err(err) => {
                unavailable.push(DownloadBatchUnavailable {
                    track_id: track.id,
                    reason: format!("checksum failed: {}", err),
                });
                continue;
            }
        };
        let byte_length = metadata.len();
        items.push(DownloadBatchItem {
            track_id: track.id.clone(),
            download_url: format!("/api/download/tracks/{}", percent_encode_path_component(&track.id)),
            offline_metadata,
            byte_length,
            content_type: download_content_type(&path),
            etag: download_etag(&track, byte_length),
            sha256,
        });
    }

    let batch_id = request
        .client_batch_id
        .and_then(|value| {
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    Ok(Json(DownloadBatchResponse {
        schema_version: OFFLINE_METADATA_SCHEMA_VERSION,
        batch_id,
        created_at: unix_timestamp_ms(),
        items,
        unavailable,
    }))
}

pub async fn get_offline_track_metadata(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    AxumPath(track_id): AxumPath<String>,
) -> JsonResult<OfflineTrackMetadata> {
    let library = library_or_json_error(&state)?;
    let track = match library.get_track(&track_id) {
        Ok(Some(track)) => track,
        Ok(None) => return Err(json_error(StatusCode::NOT_FOUND, "track not found")),
        Err(err) => return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("library error: {}", err))),
    };

    let liked_set = liked_set(&state, &ctx.user.id)?;
    let playlist_set = playlist_set(&state, &ctx.user.id)?;
    offline_metadata_for_track(&library, &track, &liked_set, &playlist_set, crate::vibe::offline_model(&state))
        .map(Json)
        .map_err(view_error)
}

fn unix_timestamp_ms() -> u64 {
    UNIX_EPOCH
        .elapsed()
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
