//! VIBE shuffle for apps: per-device sessions that pick each next song, and the indexing status.
//!
//! Picks run on blocking workers within the session store's budget. Each answer carries the track views of the next
//! song and of the song after it, so the app can queue both without another request.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Extension, Json,
};
use serde::{Deserialize, Serialize};

use super::{library_or_json_error, views::TrackView};
use crate::http::json_error;
use crate::state::{AppState, AuthContext, ErrorResponse, JsonResult};
use crate::vibe::{Owner, Picks, Report, VibeSessionError, VibeStatus};

const MAX_CLIENT_ID_BYTES: usize = 128;
const MAX_TRACK_ID_BYTES: usize = 256;
/// A day of listening: longer reports are not a single song.
const MAX_HEARD_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    pub client_id: String,
    /// The song playing now, if any. The session starts from it and picks what follows.
    #[serde(default)]
    pub start_track_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct NextRequest {
    pub client_id: String,
    pub step: u64,
    /// The session's current song, which this report is about.
    pub track_id: String,
    pub outcome: OutcomeField,
    /// Audio heard before a skip, in milliseconds. Required for `skipped`.
    #[serde(default)]
    pub heard_ms: Option<u64>,
    /// Whether the listener has the song liked when it ends.
    #[serde(default)]
    pub liked: bool,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeField {
    Finished,
    Repeated,
    Skipped,
}

#[derive(Debug, Deserialize)]
pub struct RestartRequest {
    pub client_id: String,
    pub step: u64,
    /// The song the listener tapped, which plays now.
    pub track_id: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteQuery {
    pub client_id: String,
}

#[derive(Debug, Serialize)]
pub struct PicksResponse {
    pub session_id: String,
    /// The step the next request about this session must carry.
    pub step: u64,
    /// The song to play next.
    pub pick: TrackView,
    /// The song after `pick` if `pick` plays through. Prepare it for gapless playback; after a skip, ask again.
    pub after_finish: Option<TrackView>,
}

type ApiError = (StatusCode, Json<ErrorResponse>);

pub async fn status(State(state): State<AppState>) -> Json<VibeStatus> {
    Json(state.vibe.status(&state).await)
}

pub async fn create_session(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(request): Json<CreateRequest>,
) -> JsonResult<PicksResponse> {
    require_enabled(&state)?;
    let owner = owner(&ctx, &request.client_id)?;
    if let Some(track) = &request.start_track_id {
        check_track_id(track)?;
    }

    let catalogue = state
        .vibe_sessions
        .catalogues
        .latest(&state)
        .await
        .map_err(|error| json_error(StatusCode::SERVICE_UNAVAILABLE, error))?;
    let sessions = state.vibe_sessions.clone();
    let seed = uuid::Uuid::new_v4().as_u64_pair().0;
    let session_owner = owner.clone();
    let picks = run(&state, move || {
        sessions.create(session_owner, catalogue, request.start_track_id.as_deref(), seed)
    })
    .await?;

    respond(state, owner, picks).await
}

pub async fn next(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(session_id): Path<String>,
    Json(request): Json<NextRequest>,
) -> JsonResult<PicksResponse> {
    require_enabled(&state)?;
    let owner = owner(&ctx, &request.client_id)?;
    check_track_id(&request.track_id)?;
    let report = match (request.outcome, request.heard_ms) {
        (OutcomeField::Finished, _) => Report::Finished,
        (OutcomeField::Repeated, _) => Report::Repeated,
        (OutcomeField::Skipped, Some(heard_ms)) if heard_ms <= MAX_HEARD_MS => Report::Skipped { heard_ms },
        (OutcomeField::Skipped, _) => return Err(json_error(StatusCode::BAD_REQUEST, "skipped needs heard_ms of at most a day")),
    };

    let sessions = state.vibe_sessions.clone();
    let session_owner = owner.clone();
    let picks = run(&state, move || {
        sessions.next(&session_owner, &session_id, request.step, &request.track_id, report, request.liked)
    })
    .await?;

    respond(state, owner, picks).await
}

pub async fn restart(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(session_id): Path<String>,
    Json(request): Json<RestartRequest>,
) -> JsonResult<PicksResponse> {
    require_enabled(&state)?;
    let owner = owner(&ctx, &request.client_id)?;
    check_track_id(&request.track_id)?;

    let sessions = state.vibe_sessions.clone();
    let session_owner = owner.clone();
    let picks = run(&state, move || {
        sessions.restart(&session_owner, &session_id, request.step, &request.track_id)
    })
    .await?;

    respond(state, owner, picks).await
}

pub async fn delete_session(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(session_id): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> Result<StatusCode, ApiError> {
    let owner = owner(&ctx, &query.client_id)?;
    if state.vibe_sessions.remove(&owner, &session_id) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(session_error(VibeSessionError::NotFound))
    }
}

/// Computes picks on a blocking worker within the store's budget.
async fn run(state: &AppState, work: impl FnOnce() -> Result<Picks, VibeSessionError> + Send + 'static) -> Result<Picks, ApiError> {
    let permit = state.vibe_sessions.permit().await;
    state
        .shutdown
        .spawn_blocking_named("VIBE picks", move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "VIBE worker failed"))?
        .map_err(session_error)
}

/// Adds the track views. A picked song that has left the library since the session started ends the session; the app
/// starts a new one from its current song.
async fn respond(state: AppState, owner: Owner, picks: Picks) -> JsonResult<PicksResponse> {
    let library = library_or_json_error(&state)?;
    let user_id = owner.user_id.clone();
    let blocking = state.clone();
    let views = state
        .shutdown
        .spawn_blocking_named("VIBE track views", move || {
            let ids = std::iter::once(picks.pick.clone()).chain(picks.after_finish.clone()).collect::<Vec<_>>();
            let tracks = library.tracks_by_ids(&ids).map_err(|error| error.to_string())?;
            let (liked, in_playlists) = blocking
                .user_data
                .track_membership(&user_id, &ids)
                .map_err(|error| format!("personal data: {error:?}"))?;
            let views = super::views::build_track_views(&library, &tracks, &liked, &in_playlists).map_err(|error| error.to_string())?;

            Ok::<_, String>((picks, views))
        })
        .await
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "VIBE worker failed"))?
        .map_err(|error| json_error(StatusCode::INTERNAL_SERVER_ERROR, error))?;

    let (picks, mut views) = views;
    let mut take = |id: &str| views.iter().position(|view| view.id == id).map(|index| views.swap_remove(index));
    let Some(pick) = take(&picks.pick) else {
        state.vibe_sessions.remove(&owner, &picks.session_id);
        return Err(json_error(StatusCode::NOT_FOUND, "VIBE session needs to start again"));
    };
    let after_finish = picks.after_finish.as_deref().and_then(&mut take);

    Ok(Json(PicksResponse {
        session_id: picks.session_id,
        step: picks.step,
        pick,
        after_finish,
    }))
}

fn require_enabled(state: &AppState) -> Result<(), ApiError> {
    if state.config.read().vibe_enabled {
        Ok(())
    } else {
        Err(json_error(StatusCode::CONFLICT, "VIBE shuffle is turned off on this server"))
    }
}

fn owner(ctx: &AuthContext, client_id: &str) -> Result<Owner, ApiError> {
    if client_id.trim().is_empty() || client_id.len() > MAX_CLIENT_ID_BYTES {
        return Err(json_error(StatusCode::BAD_REQUEST, "invalid client_id"));
    }

    Ok(Owner {
        user_id: ctx.user.id.clone(),
        client_id: client_id.to_owned(),
    })
}

fn check_track_id(track_id: &str) -> Result<(), ApiError> {
    if track_id.trim().is_empty() || track_id.len() > MAX_TRACK_ID_BYTES {
        Err(json_error(StatusCode::BAD_REQUEST, "invalid track_id"))
    } else {
        Ok(())
    }
}

fn session_error(error: VibeSessionError) -> ApiError {
    match error {
        VibeSessionError::NotFound => json_error(StatusCode::NOT_FOUND, "VIBE session not found; start a new one"),
        VibeSessionError::Conflict(message) => json_error(StatusCode::CONFLICT, message),
        VibeSessionError::Empty => json_error(StatusCode::CONFLICT, "no tracks are indexed for VIBE yet"),
    }
}
