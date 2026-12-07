//! Exercise original QUIC byte-window production without listeners or devices.

#![allow(dead_code)]

#[path = "../src/shutdown.rs"]
mod shutdown;
#[path = "../src/quic/source/mod.rs"]
mod source;

mod workers {
    pub(crate) fn note_playback() {}
}
