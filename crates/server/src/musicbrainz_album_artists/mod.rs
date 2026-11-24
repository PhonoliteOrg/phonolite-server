mod album_identity;
mod credits;
mod discovery;
mod matching;

pub use album_identity::{identity_source_fingerprint, AlbumIdentityOutcome};
pub use matching::{AlbumArtistResolution, MusicBrainzAlbumArtistResolver, ResolveOptions};

use credits::{collect_release_artists, infer_name_map_from_release, provider_artist_credits, rank_selected_album_artists, release_tracks_align};
use discovery::{build_release_queries, dedupe_key};
use matching::{LocalAlbumInfo, ReleaseDetail};
