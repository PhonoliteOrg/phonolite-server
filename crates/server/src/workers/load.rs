//! Keeps background source work from competing with listeners.
//!
//! Streaming, sign-in and health checks share the host's CPU and disk with the
//! library scanner. Background workers lower their own OS priority, and the
//! scanner runs fewer tag readers while anyone has listened recently.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Matches the playback presence heartbeat timeout: a listener counts as
/// active until it has gone this long without streaming or reporting.
const PLAYBACK_GRACE: Duration = Duration::from_secs(15);
const PLAYING_TAG_READERS: usize = 2;
const MIN_IDLE_TAG_READERS: usize = 2;
const MAX_IDLE_TAG_READERS: usize = 8;

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Zero means no playback since the server started.
static LAST_PLAYBACK_MS: AtomicU64 = AtomicU64::new(0);

/// Records that a listener is streaming or reported playing.
pub(crate) fn note_playback() {
    let elapsed = u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX);
    LAST_PLAYBACK_MS.fetch_max(elapsed.max(1), Ordering::Relaxed);
}

fn playback_recent() -> bool {
    let last = LAST_PLAYBACK_MS.load(Ordering::Relaxed);
    let now = u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX);
    last != 0 && now.saturating_sub(last) < PLAYBACK_GRACE.as_millis() as u64
}

/// The number of tag-reader processes the scanner may run at once now.
pub(super) fn tag_reader_limit() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    tag_reader_limit_for(cores, playback_recent())
}

fn tag_reader_limit_for(cores: usize, playing: bool) -> usize {
    if playing {
        return PLAYING_TAG_READERS;
    }

    (cores / 2).clamp(MIN_IDLE_TAG_READERS, MAX_IDLE_TAG_READERS)
}

/// The number of VIBE embedding processes indexing may run at once now: the administrator's `idle_limit`, or one
/// while anyone is listening or a library scan is running.
pub(crate) fn embedding_limit(idle_limit: usize, scanning: bool) -> usize {
    embedding_limit_for(idle_limit, playback_recent() || scanning)
}

fn embedding_limit_for(idle_limit: usize, busy: bool) -> usize {
    if busy {
        1
    } else {
        idle_limit.max(1)
    }
}

/// Lowers this worker process's CPU and disk priority, so the OS serves
/// streaming and request handling first whenever both want the machine.
/// Failure leaves normal priority; the work itself is unaffected.
pub(super) fn enter_background() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, PROCESS_MODE_BACKGROUND_BEGIN};

        // SAFETY: GetCurrentProcess returns a pseudo-handle that is always
        // valid for this process; background mode takes no other input.
        unsafe {
            SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN);
        }
    }

    #[cfg(unix)]
    {
        // SAFETY: setpriority takes plain integers and only changes the
        // calling process's scheduling niceness.
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS as _, 0, 10);
        }
    }

    #[cfg(target_os = "linux")]
    {
        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_IDLE: libc::c_long = 3;
        const IOPRIO_CLASS_SHIFT: libc::c_long = 13;

        // SAFETY: ioprio_set takes plain integers and only changes the
        // calling process's disk scheduling class.
        unsafe {
            libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                0 as libc::c_long,
                IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_limit_scales_with_cores_within_bounds() {
        assert_eq!(tag_reader_limit_for(1, false), MIN_IDLE_TAG_READERS);
        assert_eq!(tag_reader_limit_for(4, false), 2);
        assert_eq!(tag_reader_limit_for(12, false), 6);
        assert_eq!(tag_reader_limit_for(64, false), MAX_IDLE_TAG_READERS);
    }

    #[test]
    fn playback_caps_the_limit_regardless_of_cores() {
        assert_eq!(tag_reader_limit_for(1, true), PLAYING_TAG_READERS);
        assert_eq!(tag_reader_limit_for(64, true), PLAYING_TAG_READERS);
    }

    #[test]
    fn embedding_drops_to_one_process_while_busy() {
        assert_eq!(embedding_limit_for(4, false), 4);
        assert_eq!(embedding_limit_for(4, true), 1);
        assert_eq!(embedding_limit_for(0, false), 1);
    }

    #[test]
    fn noted_playback_counts_as_recent() {
        note_playback();
        assert!(playback_recent());
    }
}
