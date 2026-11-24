use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use library::Library;
use parking_lot::Mutex;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};

use super::request::{bad_request, page_size, validate_short};
use crate::shuffle::{cached_album_genres, cached_artist_genres, credited_artist_ids, normalize_genres, ShuffleError};

pub(super) const DEFAULT_PAGE_SIZE: usize = 10;
pub(super) const MAX_PAGE_SIZE: usize = 50;
const SESSION_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_SESSIONS: usize = 128;
const MAX_SESSION_IDS: usize = 1_000_000;
const MAX_TOTAL_DECK_IDS: usize = 2_000_000;
const MAX_CACHE_ENTRIES: usize = 8;
const MAX_CACHE_IDS: usize = 1_000_000;
pub(super) const MAX_FILTERS: usize = 128;
pub(super) const MAX_IDENTIFIER_BYTES: usize = 256;
const MAX_RULE_INDEXES: usize = 2;
const MAX_RULE_INDEX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct ShuffleSessionRequest {
    pub mode: String,
    #[serde(default)]
    pub artist_id: Option<String>,
    #[serde(default)]
    pub album_id: Option<String>,
    #[serde(default)]
    pub artist_ids: Vec<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub playlist_id: Option<String>,
    #[serde(default)]
    pub start_track_id: Option<String>,
    pub request_id: String,
    pub client_id: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShufflePageIds {
    pub session_id: String,
    pub offset: usize,
    pub next_offset: usize,
    pub total: usize,
    pub has_more: bool,
    pub track_ids: Vec<String>,
}

/// An authenticated import into durable account resume storage. Never exposed
/// directly over HTTP; metadata pages remain bounded.
pub struct ShuffleDeckSnapshot {
    pub track_ids: Vec<String>,
    pub mode: String,
    pub source_id: Option<String>,
    pub artist_ids: Vec<String>,
    pub genres: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum ShuffleSessionError {
    BadRequest(String),
    NotFound,
    Conflict(String),
    Busy,
    Library(String),
}

#[derive(Clone)]
pub struct ShuffleSessionStore {
    inner: Arc<Inner>,
    shutdown: crate::shutdown::Shutdown,
}

struct Inner {
    state: Mutex<StoreState>,
    work: Arc<Semaphore>,
    waiting: Arc<Semaphore>,
    catalog_work: Arc<Semaphore>,
    catalog_waiting: Arc<Semaphore>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    custom_builds: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct StoreState {
    sessions: HashMap<String, Session>,
    requests: HashMap<RequestKey, RequestRecord>,
    candidates: HashMap<CandidateKey, CandidateEntry>,
    rules: HashMap<RuleKey, RuleEntry>,
    deck_ids: usize,
}

struct Session {
    user_id: String,
    device_id: String,
    request_key: RequestKey,
    candidates: Arc<Vec<String>>,
    order: Vec<u32>,
    last_access: Instant,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct RequestKey {
    user_id: String,
    device_id: String,
    request_id: String,
}

struct RequestRecord {
    session_id: String,
    fingerprint: Fingerprint,
}

#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    scope: Scope,
    start_track_id: Option<String>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct CandidateKey {
    generation: u64,
    revision: u64,
    scope: Scope,
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) enum Scope {
    All,
    Artist(String),
    Album(String),
    Custom(Vec<String>, Vec<String>),
    Liked,
    Playlist(String),
}

struct CandidateEntry {
    value: Arc<OnceCell<Arc<Vec<String>>>>,
    last_access: Instant,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct RuleKey {
    generation: u64,
    revision: u64,
}

struct RuleEntry {
    value: Arc<OnceCell<Arc<CustomRuleIndex>>>,
    last_access: Instant,
}

/// The rule index is public catalog metadata only. Artist and genre postings
/// describe exactly the OR predicates used by the legacy custom queue.
struct CustomRuleIndex {
    ids: Vec<String>,
    artists: HashMap<String, Vec<u32>>,
    genres: HashMap<String, Vec<u32>>,
}

impl Default for ShuffleSessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ShuffleSessionStore {
    /// Public-catalog rule evaluation reuses the bounded metadata index. Empty
    /// persisted custom rules never inherit the legacy "all" alias.
    pub async fn resume_custom_candidates(
        &self,
        library: Library,
        revision: u64,
        mut artists: Vec<String>,
        genres: Vec<String>,
    ) -> Result<Arc<Vec<String>>, ShuffleSessionError> {
        artists.sort_unstable();
        artists.dedup();
        let mut genres: Vec<String> = genres
            .into_iter()
            .map(|g| g.trim().to_ascii_lowercase())
            .filter(|g| !g.is_empty())
            .collect();
        genres.sort_unstable();
        genres.dedup();

        if artists.is_empty() && genres.is_empty() {
            return Ok(Arc::new(vec![]));
        }

        let scope = Scope::Custom(artists, genres);
        let key = CandidateKey {
            generation: library.catalog_generation(),
            revision,
            scope: scope.clone(),
        };
        let cell = {
            let mut state = self.inner.state.lock();
            state.expire(Instant::now());
            if !state.candidates.contains_key(&key) {
                state.make_cache_space();

                if state.candidates.len() >= MAX_CACHE_ENTRIES {
                    return Err(ShuffleSessionError::Busy);
                }
            }

            let entry = state.candidates.entry(key.clone()).or_insert_with(|| CandidateEntry {
                value: Arc::new(OnceCell::new()),
                last_access: Instant::now(),
            });
            entry.last_access = Instant::now();
            entry.value.clone()
        };
        // Resume pages repeatedly evaluate one rule. Keep its public candidate
        // IDs in the existing bounded cache, rather than selecting every page.
        let result = cell.get_or_try_init(|| self.catalog_candidates(library, revision, scope)).await;
        match result {
            Ok(ids) => {
                let ids = ids.clone();
                self.inner.state.lock().trim_cache_ids(&key);

                Ok(ids)
            }
            Err(error) => {
                let mut state = self.inner.state.lock();
                if state.candidates.get(&key).is_some_and(|entry| Arc::ptr_eq(&entry.value, &cell)) {
                    state.candidates.remove(&key);
                }

                Err(error)
            }
        }
    }

    pub fn export_deck(&self, user: &str, client: &str, id: &str) -> Result<ShuffleDeckSnapshot, ShuffleSessionError> {
        let mut state = self.inner.state.lock();
        state.expire(Instant::now());
        let session = state.sessions.get(id).ok_or(ShuffleSessionError::NotFound)?;
        if session.user_id != user || session.device_id != client {
            return Err(ShuffleSessionError::NotFound);
        }

        let record = state.requests.get(&session.request_key).ok_or(ShuffleSessionError::NotFound)?;
        let (mode, source_id, artist_ids, genres) = match &record.fingerprint.scope {
            Scope::All => ("library", None, vec![], vec![]),
            Scope::Artist(id) => ("artist", Some(id.clone()), vec![], vec![]),
            Scope::Album(id) => ("album", Some(id.clone()), vec![], vec![]),
            Scope::Playlist(id) => ("playlist", Some(id.clone()), vec![], vec![]),
            Scope::Liked => ("liked", None, vec![], vec![]),
            Scope::Custom(artists, genres) => ("custom", None, artists.clone(), genres.clone()),
        };

        Ok(ShuffleDeckSnapshot {
            track_ids: session.order.iter().map(|&i| session.candidates[i as usize].clone()).collect(),
            mode: mode.into(),
            source_id,
            artist_ids,
            genres,
        })
    }

    pub fn purge_user(&self, user: &str) {
        let mut state = self.inner.state.lock();
        let ids: Vec<_> = state
            .sessions
            .iter()
            .filter(|(_, session)| session.user_id == user)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            state.remove_session(&id);
        }
    }

    pub fn with_shutdown(mut self, shutdown: crate::shutdown::Shutdown) -> Self {
        self.shutdown = shutdown;
        self
    }

    fn running(&self) -> Result<(), ShuffleSessionError> {
        if self.shutdown.is_cancelled() {
            Err(ShuffleSessionError::Busy)
        } else {
            Ok(())
        }
    }

    fn spawn_read<R: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<R, ShuffleSessionError> + Send + 'static,
    ) -> tokio::task::JoinHandle<Result<R, ShuffleSessionError>> {
        let stop = self.shutdown.clone();
        self.shutdown.spawn_blocking_named("shuffle_preparation", move || {
            if stop.is_cancelled() {
                return Err(ShuffleSessionError::Busy);
            }

            let value = work();

            if stop.is_cancelled() {
                return Err(ShuffleSessionError::Busy);
            }

            value
        })
    }

    pub fn new() -> Self {
        Self {
            shutdown: Default::default(),
            inner: Arc::new(Inner {
                state: Mutex::new(StoreState::default()),
                work: Arc::new(Semaphore::new(2)),
                waiting: Arc::new(Semaphore::new(32)),
                catalog_work: Arc::new(Semaphore::new(1)),
                catalog_waiting: Arc::new(Semaphore::new(MAX_CACHE_ENTRIES)),
                #[cfg(test)]
                builds: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                custom_builds: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// Shared admission for catalog builds and HTTP page hydration. The waiting
    /// queue is bounded as well as the actual blocking work.
    pub async fn acquire_work_permit(&self) -> Result<OwnedSemaphorePermit, ShuffleSessionError> {
        let _waiting = self.inner.waiting.clone().try_acquire_owned().map_err(|_| ShuffleSessionError::Busy)?;
        self.running()?;
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => Err(ShuffleSessionError::Busy),
            permit = tokio::time::timeout(Duration::from_secs(15), self.inner.work.clone().acquire_owned()) =>
                permit.map_err(|_| ShuffleSessionError::Busy)?.map_err(|_| ShuffleSessionError::Busy),
        }
    }

    pub async fn create(
        &self,
        library: Library,
        revision: u64,
        user_id: String,
        device_id: String,
        request: ShuffleSessionRequest,
        personal_ids: Option<Vec<String>>,
    ) -> Result<ShufflePageIds, ShuffleSessionError> {
        request.validate()?;
        validate_short(&user_id, "user_id", 128)?;
        validate_short(&device_id, "client_id", 128)?;
        validate_short(&request.request_id, "request_id", 128)?;

        if request.client_id != device_id {
            return Err(bad_request("client_id does not match the playback client"));
        }

        let limit = page_size(request.limit.unwrap_or(DEFAULT_PAGE_SIZE))?;
        let scope = request.scope()?;
        let fingerprint = Fingerprint {
            scope: scope.clone(),
            start_track_id: request.start_track_id,
        };
        let request_key = RequestKey {
            user_id: user_id.clone(),
            device_id: device_id.clone(),
            request_id: request.request_id,
        };
        // Check retries before touching mutable collection data or the library.
        // A retry keeps the original snapshot even after a like or playlist edit.
        if let Some(page) = self.retry(&request_key, &fingerprint, limit)? {
            return Ok(page);
        }

        let candidates = match &scope {
            Scope::Liked | Scope::Playlist(_) => {
                let ids = personal_ids.ok_or_else(|| bad_request("personal collection required"))?;
                if ids.len() > MAX_SESSION_IDS {
                    return Err(ShuffleSessionError::Busy);
                }

                for id in &ids {
                    validate_short(id, "track_id", MAX_IDENTIFIER_BYTES)?;
                }

                let catalog = self.catalog_candidates(library, revision, Scope::All).await?;
                let permit = self.acquire_work_permit().await?;
                Arc::new(
                    self.spawn_read(move || {
                        let _permit = permit;
                        let mut ids = ids;
                        ids.sort_unstable();
                        ids.dedup();
                        ids.retain(|id| catalog.binary_search(id).is_ok());

                        Ok(ids)
                    })
                    .await
                    .map_err(|err| ShuffleSessionError::Library(err.to_string()))??,
                )
            }
            _ => self.catalog_candidates(library, revision, scope).await?,
        };
        if candidates.is_empty() {
            return Err(ShuffleSessionError::NotFound);
        }

        let start_index = fingerprint.start_track_id.as_ref().and_then(|id| candidates.binary_search(id).ok());
        let total = candidates.len();
        let permit = self.acquire_work_permit().await?;
        let order = self
            .spawn_read(move || {
                let _permit = permit;
                let mut order: Vec<u32> = (0..total as u32).collect();
                order.shuffle(&mut rand::rng());
                if let Some(start) = start_index {
                    let position = order.iter().position(|&index| index as usize == start).unwrap();
                    order.swap(0, position);
                }

                Ok(order)
            })
            .await
            .map_err(|err| ShuffleSessionError::Library(err.to_string()))??;

        self.running()?;
        let now = Instant::now();
        let mut state = self.inner.state.lock();
        state.expire(now);

        // Concurrent identical creates may have both awaited the same cache
        // build. Publish one deck, then serve every caller that exact deck.
        if let Some(record) = state.requests.get(&request_key) {
            if record.fingerprint != fingerprint {
                return Err(ShuffleSessionError::Conflict("request_id already identifies a different shuffle".into()));
            }

            let id = record.session_id.clone();
            let session = state.sessions.get_mut(&id).unwrap();
            return session.page(&id, 0, limit, now);
        }

        if state.sessions.len() >= MAX_SESSIONS || state.deck_ids.saturating_add(total) > MAX_TOTAL_DECK_IDS {
            return Err(ShuffleSessionError::Busy);
        }

        let id = uuid::Uuid::new_v4().to_string();
        let mut session = Session {
            user_id,
            device_id,
            request_key: request_key.clone(),
            candidates,
            order,
            last_access: now,
        };
        let page = session.page(&id, 0, limit, now)?;
        state.deck_ids += total;
        state.sessions.insert(id.clone(), session);
        state.requests.insert(request_key, RequestRecord { session_id: id, fingerprint });

        Ok(page)
    }

    pub async fn page(
        &self,
        user_id: String,
        device_id: String,
        session_id: String,
        offset: usize,
        limit: usize,
    ) -> Result<ShufflePageIds, ShuffleSessionError> {
        let limit = page_size(limit)?;
        let now = Instant::now();
        let mut state = self.inner.state.lock();
        state.expire(now);
        let session = state.sessions.get_mut(&session_id).ok_or(ShuffleSessionError::NotFound)?;
        if session.user_id != user_id || session.device_id != device_id {
            return Err(ShuffleSessionError::NotFound);
        }

        session.page(&session_id, offset, limit, now)
    }

    /// Fast idempotency check before resolving a playlist that may since have
    /// been edited or deleted. This reads only this owner's bounded deck state.
    pub fn existing(&self, user_id: &str, device_id: &str, request: &ShuffleSessionRequest) -> Result<Option<ShufflePageIds>, ShuffleSessionError> {
        request.validate()?;
        validate_short(user_id, "user_id", 128)?;
        validate_short(device_id, "client_id", 128)?;

        if request.client_id != device_id {
            return Err(bad_request("client_id does not match the playback client"));
        }

        self.retry(
            &RequestKey {
                user_id: user_id.into(),
                device_id: device_id.into(),
                request_id: request.request_id.clone(),
            },
            &Fingerprint {
                scope: request.scope()?,
                start_track_id: request.start_track_id.clone(),
            },
            page_size(request.limit.unwrap_or(DEFAULT_PAGE_SIZE))?,
        )
    }

    /// Missing sessions are already released. A different owner/client cannot
    /// release an existing deck, nor learn anything about it from its contents.
    pub async fn remove(&self, user_id: String, device_id: String, session_id: String) -> Result<(), ShuffleSessionError> {
        let mut state = self.inner.state.lock();
        state.expire(Instant::now());
        if let Some(session) = state.sessions.get(&session_id) {
            if session.user_id != user_id || session.device_id != device_id {
                return Err(ShuffleSessionError::NotFound);
            }
        }

        state.remove_session(&session_id);

        Ok(())
    }

    fn retry(&self, key: &RequestKey, fingerprint: &Fingerprint, limit: usize) -> Result<Option<ShufflePageIds>, ShuffleSessionError> {
        let now = Instant::now();
        let mut state = self.inner.state.lock();
        state.expire(now);
        let Some(record) = state.requests.get(key) else {
            return Ok(None);
        };

        if &record.fingerprint != fingerprint {
            return Err(ShuffleSessionError::Conflict("request_id already identifies a different shuffle".into()));
        }

        let id = record.session_id.clone();
        state.sessions.get_mut(&id).unwrap().page(&id, 0, limit, now).map(Some)
    }

    async fn catalog_candidates(&self, library: Library, revision: u64, scope: Scope) -> Result<Arc<Vec<String>>, ShuffleSessionError> {
        if let Scope::Custom(artists, genres) = scope {
            let index = self.custom_rules(library, revision).await?;
            let permit = self.acquire_work_permit().await?;
            return self
                .spawn_read(move || {
                    let _permit = permit;
                    Ok(Arc::new(index.select(&artists, &genres)))
                })
                .await
                .map_err(|err| ShuffleSessionError::Library(err.to_string()))?;
        }

        let key = CandidateKey {
            generation: library.catalog_generation(),
            // Metadata enrichment cannot change an all-library ID set. Scans
            // advance the shared catalog generation when that set can change.
            revision: if matches!(scope, Scope::All) { 0 } else { revision },
            scope: scope.clone(),
        };
        let cell = {
            let mut state = self.inner.state.lock();
            state.expire(Instant::now());
            if !state.candidates.contains_key(&key) {
                state.make_cache_space();

                if state.candidates.len() >= MAX_CACHE_ENTRIES {
                    return Err(ShuffleSessionError::Busy);
                }
            }

            let entry = state.candidates.entry(key.clone()).or_insert_with(|| CandidateEntry {
                value: Arc::new(OnceCell::new()),
                last_access: Instant::now(),
            });
            entry.last_access = Instant::now();
            entry.value.clone()
        };
        let result = cell
            .get_or_try_init(|| async {
                // At most one cold catalog rule scans metadata. The other work
                // slot remains available to hydrate active playback windows.
                let waiting = self
                    .inner
                    .catalog_waiting
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| ShuffleSessionError::Busy)?;
                let work = self.inner.catalog_work.clone();
                let catalog_permit = tokio::select! {
                    biased;
                    _ = self.shutdown.cancelled() => return Err(ShuffleSessionError::Busy),
                    permit = work.acquire_owned() => permit.map_err(|_| ShuffleSessionError::Busy)?,
                };
                drop(waiting);
                let permit = self.acquire_work_permit().await?;
                let ids = self
                    .spawn_read(move || {
                        let _permit = permit;
                        let _catalog_permit = catalog_permit;
                        candidate_ids(&library, &scope)
                    })
                    .await
                    .map_err(|err| ShuffleSessionError::Library(err.to_string()))??;
                #[cfg(test)]
                self.inner.builds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                Ok(Arc::new(ids))
            })
            .await;
        let ids = match result {
            Ok(ids) => ids.clone(),
            Err(error) => {
                let mut state = self.inner.state.lock();
                if state.candidates.get(&key).is_some_and(|entry| Arc::ptr_eq(&entry.value, &cell)) {
                    state.candidates.remove(&key);
                }

                return Err(error);
            }
        };
        self.running()?;
        self.inner.state.lock().trim_cache_ids(&key);

        Ok(ids)
    }

    async fn custom_rules(&self, library: Library, revision: u64) -> Result<Arc<CustomRuleIndex>, ShuffleSessionError> {
        let key = RuleKey {
            generation: library.catalog_generation(),
            revision,
        };
        let cell = {
            let mut state = self.inner.state.lock();
            state.expire(Instant::now());
            if !state.rules.contains_key(&key) && state.rules.len() >= MAX_RULE_INDEXES {
                let oldest = state
                    .rules
                    .iter()
                    .filter(|(_, entry)| entry.value.get().is_some())
                    .min_by_key(|(_, entry)| entry.last_access)
                    .map(|(key, _)| key.clone());
                if let Some(oldest) = oldest {
                    state.rules.remove(&oldest);
                } else {
                    return Err(ShuffleSessionError::Busy);
                }
            }

            let entry = state.rules.entry(key.clone()).or_insert_with(|| RuleEntry {
                value: Arc::new(OnceCell::new()),
                last_access: Instant::now(),
            });
            entry.last_access = Instant::now();
            entry.value.clone()
        };
        let result = cell
            .get_or_try_init(|| async {
                let waiting = self
                    .inner
                    .catalog_waiting
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| ShuffleSessionError::Busy)?;
                let work = self.inner.catalog_work.clone();
                let catalog_permit = tokio::select! {
                    biased;
                    _ = self.shutdown.cancelled() => return Err(ShuffleSessionError::Busy),
                    permit = work.acquire_owned() => permit.map_err(|_| ShuffleSessionError::Busy)?,
                };
                drop(waiting);
                let permit = self.acquire_work_permit().await?;
                let index = self
                    .spawn_read(move || {
                        let _permit = permit;
                        let _catalog_permit = catalog_permit;
                        CustomRuleIndex::build(&library)
                    })
                    .await
                    .map_err(|err| ShuffleSessionError::Library(err.to_string()))??;
                #[cfg(test)]
                self.inner.custom_builds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                Ok(Arc::new(index))
            })
            .await;
        match result {
            Ok(index) => Ok(index.clone()),
            Err(error) => {
                let mut state = self.inner.state.lock();
                if state.rules.get(&key).is_some_and(|entry| Arc::ptr_eq(&entry.value, &cell)) {
                    state.rules.remove(&key);
                }

                Err(error)
            }
        }
    }
}

fn candidate_ids(library: &Library, scope: &Scope) -> Result<Vec<String>, ShuffleSessionError> {
    let mut ids = match scope {
        Scope::All => library.track_ids().map_err(|err| ShuffleSessionError::Library(err.to_string()))?,
        Scope::Artist(id) => crate::shuffle::artist_tracks(library, id)
            .map_err(|err| ShuffleSessionError::Library(err.to_string()))?
            .into_iter()
            .map(|track| track.id)
            .collect(),
        Scope::Album(id) => library
            .get_album_tracks(id)
            .map_err(|err| ShuffleSessionError::Library(err.to_string()))?
            .into_iter()
            .map(|track| track.id)
            .collect(),
        Scope::Custom(_, _) => return Err(bad_request("custom candidates require the shared rule index")),
        Scope::Liked | Scope::Playlist(_) => return Err(bad_request("personal candidates cannot be cached")),
    };
    if ids.len() > MAX_SESSION_IDS {
        return Err(ShuffleSessionError::Busy);
    }

    ids.sort_unstable();
    ids.dedup();

    Ok(ids)
}

impl CustomRuleIndex {
    fn build(library: &Library) -> Result<Self, ShuffleSessionError> {
        let generation = library.catalog_generation();
        let mut index = Self {
            ids: Vec::new(),
            artists: HashMap::new(),
            genres: HashMap::new(),
        };
        let mut album_artists = HashMap::new();
        let mut album_genres = HashMap::new();
        let mut artist_genres = HashMap::new();
        let mut bytes = 0usize;
        let mut cursor = None;
        loop {
            if library.is_cancelled() {
                return Err(ShuffleSessionError::Busy);
            }

            let (tracks, total) = library
                .page_tracks(&mut cursor, 256)
                .map_err(|err| ShuffleSessionError::Library(err.to_string()))?;
            if total > MAX_SESSION_IDS || index.ids.len().saturating_add(tracks.len()) > MAX_SESSION_IDS {
                return Err(ShuffleSessionError::Busy);
            }

            let complete = tracks.len() < 256;
            for track in tracks {
                let position = index.ids.len() as u32;
                bytes = bytes.saturating_add(track.id.len() + std::mem::size_of::<String>());

                if bytes > MAX_RULE_INDEX_BYTES {
                    return Err(ShuffleSessionError::Busy);
                }

                let artists = credited_artist_ids(library, &track, &mut album_artists).map_err(rule_error)?;
                let mut genres: HashSet<String> = normalize_genres(&track.genres).into_iter().collect();
                genres.extend(cached_album_genres(library, &track.album_id, &mut album_genres).map_err(rule_error)?);
                for artist in artists {
                    genres.extend(cached_artist_genres(library, &artist, &mut artist_genres).map_err(rule_error)?);
                    push_posting(&mut index.artists, artist, position, &mut bytes)?;
                }

                for genre in genres {
                    push_posting(&mut index.genres, genre, position, &mut bytes)?;
                }

                index.ids.push(track.id);
            }

            if complete {
                break;
            }
        }

        if library.catalog_generation() != generation {
            return Err(ShuffleSessionError::Busy);
        }

        Ok(index)
    }

    fn select(&self, artists: &[String], genres: &[String]) -> Vec<String> {
        let mut selected = vec![false; self.ids.len()];
        for posting in artists
            .iter()
            .filter_map(|id| self.artists.get(id))
            .chain(genres.iter().filter_map(|genre| self.genres.get(genre)))
        {
            for &position in posting {
                selected[position as usize] = true;
            }
        }

        let mut ids = self
            .ids
            .iter()
            .zip(selected)
            .filter_map(|(id, matched)| matched.then(|| id.clone()))
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

fn push_posting(map: &mut HashMap<String, Vec<u32>>, key: String, position: u32, bytes: &mut usize) -> Result<(), ShuffleSessionError> {
    if !map.contains_key(&key) {
        // Include a conservative allowance for hash buckets, vector headers,
        // and allocation slack. Per-edge accounting allows doubled Vec capacity.
        *bytes = bytes.saturating_add(key.len() + 128);
    }

    *bytes = bytes.saturating_add(2 * std::mem::size_of::<u32>());

    if *bytes > MAX_RULE_INDEX_BYTES {
        return Err(ShuffleSessionError::Busy);
    }

    map.entry(key).or_default().push(position);

    Ok(())
}

fn rule_error(error: ShuffleError) -> ShuffleSessionError {
    match error {
        ShuffleError::Library(error) => ShuffleSessionError::Library(error.to_string()),
        _ => bad_request("invalid custom shuffle collection"),
    }
}

impl Session {
    fn page(&mut self, id: &str, offset: usize, limit: usize, now: Instant) -> Result<ShufflePageIds, ShuffleSessionError> {
        if offset > self.order.len() {
            return Err(bad_request("offset exceeds the shuffle deck"));
        }

        self.last_access = now;
        let next = offset.saturating_add(limit).min(self.order.len());

        Ok(ShufflePageIds {
            session_id: id.to_owned(),
            offset,
            next_offset: next,
            total: self.order.len(),
            has_more: next < self.order.len(),
            track_ids: self.order[offset..next]
                .iter()
                .map(|&index| self.candidates[index as usize].clone())
                .collect(),
        })
    }
}

impl StoreState {
    fn remove_session(&mut self, id: &str) {
        if let Some(session) = self.sessions.remove(id) {
            self.deck_ids -= session.order.len();
            self.requests.remove(&session.request_key);
        }
    }

    fn expire(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| now.saturating_duration_since(session.last_access) >= SESSION_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.remove_session(&id);
        }

        self.candidates
            .retain(|_, entry| now.saturating_duration_since(entry.last_access) < SESSION_TTL);
        self.rules
            .retain(|_, entry| now.saturating_duration_since(entry.last_access) < SESSION_TTL);
    }

    fn oldest_completed(&self, keep: Option<&CandidateKey>) -> Option<CandidateKey> {
        self.candidates
            .iter()
            .filter(|(key, entry)| Some(*key) != keep && entry.value.get().is_some())
            .min_by_key(|(_, entry)| entry.last_access)
            .map(|(key, _)| key.clone())
    }

    fn make_cache_space(&mut self) {
        if self.candidates.len() >= MAX_CACHE_ENTRIES {
            if let Some(key) = self.oldest_completed(None) {
                self.candidates.remove(&key);
            }
        }
    }

    fn trim_cache_ids(&mut self, keep: &CandidateKey) {
        while self
            .candidates
            .values()
            .filter_map(|entry| entry.value.get())
            .map(|ids| ids.len())
            .sum::<usize>()
            > MAX_CACHE_IDS
        {
            let Some(key) = self.oldest_completed(Some(keep)) else {
                break;
            };

            self.candidates.remove(&key);
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
