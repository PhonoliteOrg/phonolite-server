//! VIBE (Voicing and Instrumentation-Based Embedding): 72 numbers that describe how a track sounds, for the VIBE
//! shuffle mode.
//!
//! The VIBE v1 model from https://huggingface.co/adamuremek/vibe-v1 is built into the server. Embedding a track reads
//! five 12-second excerpts of its audio, turns each into a mel spectrogram and runs the network on it. Indexing embeds
//! the library in background worker processes and stores the vectors beside the catalogue.

mod embedding;
mod excerpts;
mod indexer;
mod network;
mod pass;
mod resample;
mod spectrogram;
#[cfg(test)]
mod tests;
mod weights;

pub(crate) use embedding::{embed_file, TrackEmbedding, MODEL};
pub(crate) use indexer::{scan_finished, VibeIndexer};
pub(crate) use pass::PassKind;
