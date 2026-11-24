//! Real decoding and seek verification without a server, network listener, or audio device.

#![allow(dead_code)]

#[path = "../src/stream_cache.rs"]
mod stream_cache;
#[path = "../src/transcode/mod.rs"]
mod transcode;
