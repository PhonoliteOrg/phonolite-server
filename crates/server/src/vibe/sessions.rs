//! Account-owned VIBE sessions: one per device, each with its picker session and the song after the current one.
//!
//! Every answer names the next song and the song that follows it if the next song plays through, so a player can
//! prepare gapless playback. Requests carry the step of the answer they act on: a retried request gets the same
//! answer without being applied twice, and a request for an older step is refused.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use vibe_picker::{Catalogue, Outcome, Session, TrackIndex};

use super::catalogue::CatalogueSnapshots;

/// A session nobody has used for this long is dropped; the player starts a new one from its current song.
const IDLE_EXPIRY: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_SESSIONS: usize = 256;
const MAX_SESSIONS_PER_ACCOUNT: usize = 8;
/// Requests computing picks at once. A pick over a large library takes tens of milliseconds.
const CONCURRENT_PICKS: usize = 4;

/// The account and device a session belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Owner {
    pub(crate) user_id: String,
    pub(crate) client_id: String,
}

/// How the song a session served ended, as the player reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Report {
    Finished,
    Repeated,
    Skipped { heard_ms: u64 },
}

/// A session's answer: the song to play next, and the song after it if that one plays through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Picks {
    pub(crate) session_id: String,
    /// The step the next request about this session must carry.
    pub(crate) step: u64,
    pub(crate) pick: String,
    pub(crate) after_finish: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VibeSessionError {
    /// No such session for this device: it expired, was replaced, or belongs to someone else.
    NotFound,
    /// The request acts on an older step or a song the session did not serve.
    Conflict(&'static str),
    /// No indexed track can be served.
    Empty,
}

/// Every live VIBE session, the shared picker catalogue, and the budget for computing picks. Clones share them.
#[derive(Clone)]
pub(crate) struct VibeSessions {
    sessions: Arc<Mutex<HashMap<String, Slot>>>,
    pub(crate) catalogues: CatalogueSnapshots,
    work: Arc<Semaphore>,
}

/// A session's place in the store. Lookups and eviction read the owner and last use without waiting for a request that
/// is computing picks.
struct Slot {
    owner: Owner,
    last_used: Arc<Mutex<Instant>>,
    entry: Arc<Mutex<Entry>>,
}

struct Entry {
    session: Session,
    /// The song this session served last, which plays now or next.
    current: TrackIndex,
    /// The session as it will be once `current` plays through, holding the song it picks then.
    preview: Option<(Session, TrackIndex)>,
    step: u64,
    /// The latest applied request and its answer.
    last: Option<(Request, Picks)>,
}

#[derive(Clone, Debug, PartialEq)]
enum Request {
    Next { track: String, report: Report, liked: bool },
    Restart { track: String },
}

impl Default for VibeSessions {
    fn default() -> Self {
        Self {
            sessions: Arc::default(),
            catalogues: CatalogueSnapshots::default(),
            work: Arc::new(Semaphore::new(CONCURRENT_PICKS)),
        }
    }
}

impl Report {
    fn outcome(self) -> Outcome {
        match self {
            Self::Finished => Outcome::Finished,
            Self::Repeated => Outcome::Repeated,
            Self::Skipped { heard_ms } => Outcome::Skipped {
                heard_seconds: heard_ms as f32 / 1000.0,
            },
        }
    }
}

impl VibeSessions {
    /// Waits for a share of the pick budget. Hold it while computing picks.
    pub(crate) async fn permit(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.work).acquire_owned().await.expect("the pick budget is never closed")
    }

    /// Starts a session for one device, replacing that device's previous session. `start` is the song playing now,
    /// if any; the answer's pick follows it.
    pub(crate) fn create(&self, owner: Owner, catalogue: Arc<Catalogue>, start: Option<&str>, seed: u64) -> Result<Picks, VibeSessionError> {
        let start = start.and_then(|id| catalogue.index_of(id));
        let mut session = Session::new(Arc::clone(&catalogue), start, seed);
        let current = session.pick().ok_or(VibeSessionError::Empty)?;
        let session_id = uuid::Uuid::new_v4().to_string();
        let entry = Entry {
            preview: preview(&session, current),
            session,
            current,
            step: 1,
            last: None,
        };
        let picks = entry.answer(&session_id, &catalogue);

        let mut sessions = self.sessions.lock();
        admit(&mut sessions, &owner);
        sessions.insert(
            session_id,
            Slot {
                owner,
                last_used: Arc::new(Mutex::new(Instant::now())),
                entry: Arc::new(Mutex::new(entry)),
            },
        );

        Ok(picks)
    }

    /// Reports how the current song ended and answers with the next song. When the current song played through, the
    /// answer is the song the previous answer offered as `after_finish`, which a gapless player is already playing.
    pub(crate) fn next(
        &self,
        owner: &Owner,
        session_id: &str,
        step: u64,
        track: &str,
        report: Report,
        liked: bool,
    ) -> Result<Picks, VibeSessionError> {
        let entry = self.entry(owner, session_id)?;
        let mut entry = entry.lock();
        let request = Request::Next {
            track: track.to_owned(),
            report,
            liked,
        };
        if let Some(picks) = entry.admit(step, &request)? {
            return Ok(picks);
        }

        let catalogue = entry.catalogue();
        if catalogue.index_of(track) != Some(entry.current) {
            return Err(VibeSessionError::Conflict("the report is not about the session's current song"));
        }

        let current = entry.current;
        let pick = match entry.preview.take().filter(|_| report == Report::Finished) {
            Some((session, pick)) => {
                entry.session = session;
                entry.session.set_liked(current, liked);
                pick
            }
            None => {
                entry.session.set_liked(current, liked);
                entry.session.record(current, report.outcome());
                entry.session.pick().ok_or(VibeSessionError::Empty)?
            }
        };

        Ok(entry.serve(session_id, &catalogue, pick, request))
    }

    /// Starts the session again from a song the listener tapped. The tapped song plays now and the answer's pick
    /// follows it. A tapped song without vectors keeps the taste learned so far.
    pub(crate) fn restart(&self, owner: &Owner, session_id: &str, step: u64, track: &str) -> Result<Picks, VibeSessionError> {
        let entry = self.entry(owner, session_id)?;
        let mut entry = entry.lock();
        let request = Request::Restart { track: track.to_owned() };
        if let Some(picks) = entry.admit(step, &request)? {
            return Ok(picks);
        }

        let catalogue = entry.catalogue();
        if let Some(tapped) = catalogue.index_of(track) {
            entry.session.restart_from(tapped);
        }

        entry.preview = None;
        let pick = entry.session.pick().ok_or(VibeSessionError::Empty)?;

        Ok(entry.serve(session_id, &catalogue, pick, request))
    }

    /// Ends one device's session. Returns whether it existed.
    pub(crate) fn remove(&self, owner: &Owner, session_id: &str) -> bool {
        let mut sessions = self.sessions.lock();
        let owned = sessions.get(session_id).is_some_and(|slot| slot.owner == *owner);
        if owned {
            sessions.remove(session_id);
        }

        owned
    }

    /// Ends every session and drops the catalogue, for when VIBE is turned off.
    pub(crate) fn clear(&self) {
        self.sessions.lock().clear();
        self.catalogues.clear();
    }

    /// The session `owner` holds under `session_id`, marked as used now.
    fn entry(&self, owner: &Owner, session_id: &str) -> Result<Arc<Mutex<Entry>>, VibeSessionError> {
        let sessions = self.sessions.lock();
        let slot = sessions
            .get(session_id)
            .filter(|slot| slot.owner == *owner)
            .ok_or(VibeSessionError::NotFound)?;
        *slot.last_used.lock() = Instant::now();

        Ok(Arc::clone(&slot.entry))
    }
}

impl Entry {
    fn catalogue(&self) -> Arc<Catalogue> {
        Arc::clone(self.session.catalogue())
    }

    /// Checks a request's step. Returns the earlier answer for a retry of the request that produced it.
    fn admit(&self, step: u64, request: &Request) -> Result<Option<Picks>, VibeSessionError> {
        if step + 1 == self.step {
            if let Some((last, picks)) = &self.last {
                if last == request {
                    return Ok(Some(picks.clone()));
                }
            }
        }

        if step != self.step {
            return Err(VibeSessionError::Conflict("the request is for an older step"));
        }

        Ok(None)
    }

    /// Makes `pick` the current song, prepares the song after it, and records the answer for retries.
    fn serve(&mut self, session_id: &str, catalogue: &Catalogue, pick: TrackIndex, request: Request) -> Picks {
        self.current = pick;
        self.preview = preview(&self.session, pick);
        self.step += 1;
        let picks = self.answer(session_id, catalogue);
        self.last = Some((request, picks.clone()));

        picks
    }

    fn answer(&self, session_id: &str, catalogue: &Catalogue) -> Picks {
        Picks {
            session_id: session_id.to_owned(),
            step: self.step,
            pick: catalogue.id(self.current).to_owned(),
            after_finish: self.preview.as_ref().map(|(_, next)| catalogue.id(*next).to_owned()),
        }
    }
}

/// The session as it will be once `current` plays through, and the song it picks then.
fn preview(session: &Session, current: TrackIndex) -> Option<(Session, TrackIndex)> {
    let mut preview = session.clone();
    preview.record(current, Outcome::Finished);
    let next = preview.pick()?;

    Some((preview, next))
}

/// Makes room for a new session for `owner`: drops idle sessions, the device's previous session, the account's oldest
/// beyond its share, and the least recently used beyond the total.
fn admit(sessions: &mut HashMap<String, Slot>, owner: &Owner) {
    sessions.retain(|_, slot| slot.last_used.lock().elapsed() < IDLE_EXPIRY && slot.owner != *owner);

    let mut by_age = sessions
        .iter()
        .map(|(id, slot)| (*slot.last_used.lock(), slot.owner.user_id == owner.user_id, id.clone()))
        .collect::<Vec<_>>();
    by_age.sort();

    let account = by_age.iter().filter(|(_, same_account, _)| *same_account).count();
    let mut excess_for_account = (account + 1).saturating_sub(MAX_SESSIONS_PER_ACCOUNT);
    let mut excess = (sessions.len() + 1).saturating_sub(MAX_SESSIONS);
    for (_, same_account, id) in by_age {
        if excess == 0 && excess_for_account == 0 {
            break;
        }

        if excess > 0 || (same_account && excess_for_account > 0) {
            sessions.remove(&id);
            excess = excess.saturating_sub(1);
            if same_account {
                excess_for_account = excess_for_account.saturating_sub(1);
            }
        }
    }
}
