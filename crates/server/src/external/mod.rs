mod lookup;
mod musicbrainz;
mod theaudiodb;

pub use lookup::{
    fetch_album_with_identity, fetch_album_with_policy, fetch_artist, fetch_artist_with_policy, provider_from_str, test_source, ExternalConfig,
    ExternalMetadata, ExternalSource, Provider,
};
