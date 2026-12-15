use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use axum::http::StatusCode;
use axum::Json;
use library::{Library, LibraryStats, ScanProgress};
use parking_lot::RwLock;
use redb::Database;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::activity_store::ActivityStore;
use crate::auth::{AuthStore, AuthUser};
use crate::config::ServerConfig;
use crate::download_jobs::DownloadJobStore;
use crate::logging::LogControl;
use crate::metadata_events::MetadataEventBus;
use crate::metadata_progress::{MetadataPhase, MetadataProgress, MetadataWork};
use crate::stats_store::StatsStore;
use crate::stream_cache::StreamCache;
use crate::user_data::UserDataStore;

#[derive(Clone)]
pub struct AppState {
    pub shutdown: crate::shutdown::Shutdown,
    pub process_metrics: crate::process_metrics::ProcessMetrics,
    pub library_state: Arc<RwLock<LibraryState>>,
    pub auth: AuthStore,
    pub security: Arc<crate::security::SecurityState>,
    pub config_path: PathBuf,
    pub config: Arc<RwLock<ServerConfig>>,
    pub db: Arc<Database>,
    pub user_data: UserDataStore,
    pub stats: StatsStore,
    pub activity: ActivityStore,
    pub log_control: LogControl,
    pub watcher: Arc<RwLock<Option<crate::watch::WatchHandle>>>,
    pub external_client: Client,
    pub stream_cache: StreamCache,
    pub metadata_events: MetadataEventBus,
    pub metadata_coordinator: Arc<crate::metadata_coordinator::MetadataCoordinator>,
    pub shuffle_sessions: crate::shuffle_sessions::ShuffleSessionStore,
    pub download_jobs: DownloadJobStore,
    pub backup_jobs: crate::admin::backup::jobs::Store,
    pub resources: Arc<crate::resources::Resources>,
    pub catalogue_cache: Arc<crate::catalogue_cache::CatalogueCache>,
    pub artwork_cache: Arc<crate::artwork_cache::ArtworkCache>,
    pub vibe: crate::vibe::VibeIndexer,
    pub vibe_sessions: crate::vibe::VibeSessions,
    /// What the server started with, so the console can tell when saved settings wait for a restart.
    pub startup: Arc<crate::config::StartupSettings>,
}

#[derive(Clone)]
pub struct LibraryState {
    pub library: Option<Library>,
    pub status: LibraryStatus,
    pub metadata_work: Arc<MetadataWork>,
}

#[derive(Clone, Debug)]
pub enum LibraryStatus {
    Unconfigured,
    Missing(PathBuf),
    Scanning {
        started: SystemTime,
        progress: Arc<RwLock<ScanProgress>>,
    },
    Ready(LibraryStats),
    Error(String),
}

#[derive(Serialize)]
pub struct ErrorResponse {
    pub error: String,
}

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
}

#[derive(Serialize)]
pub struct ServerPortsResponse {
    pub http_port: u16,
    pub quic_port: u16,
    pub quic_enabled: bool,
}

#[derive(Serialize)]
pub struct ListResponse<T> {
    pub items: Vec<T>,
    pub total: usize,
}

#[derive(Serialize)]
pub struct LibraryStatusResponse {
    pub status: String,
    pub message: Option<String>,
    pub artists: Option<usize>,
    pub albums: Option<usize>,
    pub tracks: Option<usize>,
    pub progress: Option<ScanProgress>,
    pub metadata: Option<AlbumMetadataStatus>,
    pub backup: Option<crate::admin::backup::jobs::Progress>,
    /// The running VIBE indexing pass, shown beside library work in the sidebar.
    pub vibe: Option<crate::vibe::ProgressView>,
}

#[derive(Serialize)]
pub struct AlbumMetadataStatus {
    pub phase: Option<MetadataPhase>,
    pub completed: usize,
    pub total: usize,
    pub progress: Option<MetadataProgress>,
}

#[derive(Debug, Deserialize)]
pub struct ArtistQuery {
    pub search: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    #[serde(default)]
    pub include_contributors: bool,
}

#[derive(Debug, Deserialize)]
pub struct ShuffleQuery {
    pub mode: String,
    pub artist_id: Option<String>,
    pub album_id: Option<String>,
    pub artist_ids: Option<String>,
    pub genres: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub query: String,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub track_ids: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub image_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreatePlaylistRequest {
    pub name: String,
    #[serde(default)]
    pub track_ids: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdatePlaylistRequest {
    pub name: Option<String>,
    pub track_ids: Option<Vec<String>>,
    pub description: Option<String>,
}

#[derive(Clone)]
pub struct AuthContext {
    pub user: AuthUser,
}

#[derive(Deserialize)]
pub struct SetupForm {
    pub username: String,
    pub password: String,
    pub confirm: String,
}

#[derive(Deserialize)]
pub struct LoginForm {
    pub username: String,
    pub password: String,
}

#[derive(Deserialize)]
pub struct NewUserForm {
    pub username: String,
    pub password: String,
    pub role: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateUserForm {
    pub username: String,
    pub password: String,
    pub role: String,
}

#[derive(Deserialize)]
pub struct BulkDeleteForm {
    pub user_ids: String,
}

#[derive(Deserialize)]
pub struct PasswordForm {
    pub password: String,
}

#[derive(Deserialize)]
pub struct SettingsForm {
    pub index_path: String,
    pub metadata_path: String,
    pub log_dir: String,
    pub port: String,
    pub admin_port: String,
    pub admin_bind_addr: String,
    pub quic_port: String,
    pub watch_music: Option<String>,
    pub watch_debounce_secs: String,
    pub session_ttl_days: String,
    pub sessions_expire: Option<String>,
    pub stats_collection_enabled: Option<String>,
    pub external_metadata_enabled: Option<String>,
    pub external_metadata_min_interval_secs: String,
    pub external_metadata_timeout_secs: String,
    pub external_metadata_enrich_on_scan: Option<String>,
    pub external_metadata_scan_limit: String,
    pub external_metadata_on_tag_error: Option<String>,
    pub log_debug_enabled: Option<String>,
    pub vibe_index_workers: String,
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    pub message: Option<String>,
}

#[derive(Deserialize)]
pub struct AdminLibraryQuery {
    pub search: Option<String>,
    pub filter: Option<String>,
    pub offset: Option<usize>,
    pub album_id: Option<String>,
    pub artist_id: Option<String>,
}

#[derive(Deserialize)]
pub struct ArtistCoverQuery {
    pub kind: Option<String>,
    pub v: Option<String>,
    pub size: Option<u32>,
    pub rendition: Option<u8>,
}

#[derive(Deserialize)]
pub struct MetadataSourceForm {
    pub provider: String,
    pub api_key: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Deserialize)]
pub struct MusicRootForm {
    pub path: String,
}

#[derive(Deserialize)]
pub struct MusicRootUpdateForm {
    pub path: String,
}

#[derive(Deserialize)]
pub struct MetadataToggleForm {
    pub enabled: Option<String>,
}

#[derive(Deserialize)]
pub struct DebugLogToggleForm {
    pub enabled: Option<String>,
}

pub type JsonResult<T> = Result<Json<T>, (StatusCode, Json<ErrorResponse>)>;
