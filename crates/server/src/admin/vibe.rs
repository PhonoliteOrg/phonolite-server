//! The console's VIBE controls: the on/off switch, the index and stop buttons, and the status the settings page polls.
//! Each change answers with the new status.

use axum::{
    extract::{Form, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use super::require_admin_json;
use crate::config::{save_config, ServerConfig};
use crate::http::json_error_response;
use crate::state::AppState;
use crate::vibe::PassKind;

#[derive(Deserialize)]
pub struct VibeToggleForm {
    pub enabled: Option<String>,
}

pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin_json(&state, &headers) {
        return response;
    }

    status_response(&state).await
}

/// Turning VIBE off also stops indexing and clears the request to index, so turning it on again starts nothing until
/// the index button is pressed.
pub async fn toggle(State(state): State<AppState>, headers: HeaderMap, Form(form): Form<VibeToggleForm>) -> Response {
    if let Err(response) = require_admin_json(&state, &headers) {
        return response;
    }

    let enabled = form.enabled.is_some();
    if let Err(response) = update_config(&state, |config| {
        config.vibe_enabled = enabled;
        config.vibe_indexing &= enabled;
    }) {
        return response;
    }

    if !enabled {
        state.vibe.stop();
        state.vibe_sessions.clear();
    }

    status_response(&state).await
}

/// Starts indexing every track without current vectors, retrying files that could not be read, and keeps indexing
/// new and changed tracks after each scan until stopped.
pub async fn index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin_json(&state, &headers) {
        return response;
    }

    if !state.config.read().vibe_enabled {
        return json_error_response(StatusCode::CONFLICT, "Turn on VIBE before indexing.");
    }

    if let Err(response) = update_config(&state, |config| config.vibe_indexing = true) {
        return response;
    }

    state.vibe.request(&state, PassKind::Manual);

    status_response(&state).await
}

/// Stops the running pass and the indexing that would follow later scans. Vectors already stored are kept.
pub async fn stop(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin_json(&state, &headers) {
        return response;
    }

    if let Err(response) = update_config(&state, |config| config.vibe_indexing = false) {
        return response;
    }

    state.vibe.stop();

    status_response(&state).await
}

async fn status_response(state: &AppState) -> Response {
    Json(state.vibe.status(state).await).into_response()
}

fn update_config(state: &AppState, change: impl FnOnce(&mut ServerConfig)) -> Result<(), Response> {
    let mut config = state.config.read().clone();
    change(&mut config);
    save_config(&state.config_path, &config).map_err(|error| json_error_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    *state.config.write() = config;

    Ok(())
}
