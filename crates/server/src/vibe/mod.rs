//! VIBE (Voicing and Instrumentation-Based Embedding): 72 numbers that describe how a track sounds, for the VIBE
//! shuffle mode.
//!
//! The VIBE v1 model from https://huggingface.co/adamuremek/vibe-v1 is built into the server. Embedding a track reads
//! five 12-second excerpts of its audio, turns each into a mel spectrogram and runs the network on it. Indexing embeds
//! the library in background worker processes and stores the vectors beside the catalogue. Sessions pick songs for
//! apps with the shared `vibe_picker` crate.

mod catalogue;
mod embedding;
mod excerpts;
mod indexer;
mod network;
mod pass;
mod resample;
#[cfg(test)]
mod session_tests;
mod sessions;
mod spectrogram;
#[cfg(test)]
mod tests;
mod weights;

#[cfg(test)]
pub(crate) use embedding::MODEL;
pub(crate) use embedding::{embed_file, offline_model, TrackEmbedding};
pub(crate) use indexer::{scan_finished, ProgressView, VibeIndexer, VibeStatus};
pub(crate) use pass::PassKind;
pub(crate) use sessions::{Owner, Picks, Report, VibeSessionError, VibeSessions};
