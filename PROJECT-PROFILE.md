# Phonolite server Rust profile

The [Rust standards](RUST-STANDARDS.md) apply to this Cargo workspace. Each member uses Rust 2021. The default member is `server`, so use `-p` to select a different package or `--workspace` to include them all. [Workspace manifest](Cargo.toml)

## Where a change belongs

| Package | Responsibility | Start here |
| --- | --- | --- |
| `common` | Catalogue values and identity rules shared across crates | [Shared types and identifiers](crates/common/src/lib.rs) |
| `metadata` | Reading tags and embedded artwork from media | [Metadata reader](crates/metadata/src/lib.rs) |
| `library` | Catalogue indexing, queries, and persistent storage | [Library API](crates/library/src/lib.rs) and [write admission](crates/library/src/write_admission.rs) |
| `codecs_ffi` | Rust ownership of native Opus encoder and decoder handles | [Opus wrappers](crates/codecs_ffi/src/opus.rs) |
| `vibe_picker` | VIBE shuffle's song choice, shared by the server and the app, with no I/O or dependencies | [Picker API](crates/vibe_picker/src/lib.rs) |
| `server` | Process assembly, transport adapters, and server-owned workflows | [Entry point](crates/server/src/main.rs), [HTTP API](crates/server/src/api/mod.rs), and [shutdown coordination](crates/server/src/shutdown.rs) |
| `tools` | The import command that calls into the library | [Import tool](tools/import_scan.rs) |

## Examples to consult

- **Typed HTTP errors.** The album handler calls `get_album_view(&library, &album_id).map(Json).map_err(view_error)`. The shared HTTP mapper returns 404 for `AlbumNotFound` and 500 for a library read failure, then formats the JSON error message. [Album handler](crates/server/src/api/library.rs) and [HTTP error mapper](crates/server/src/api/views.rs)
- **Error ownership.** `StreamCache::open_range` returns `io::Result<RangeAccess>`. The playback caller uses `?` to preserve that I/O cause in `PlaybackError`. A successful library lookup returning no track becomes `PlaybackError::TrackNotFound` because starting playback requires a track. [Cache operation](crates/server/src/stream_cache.rs), [playback caller](crates/server/src/quic/transport.rs), and [playback error type](crates/server/src/quic/playback_error.rs)
- **Fluent configuration.** Backup staging names each file option before opening the file. A smaller example is `Library::with_cancellable_reads`, which configures an existing library value in one call. [Backup staging](crates/server/src/admin/backup/archive.rs) and [library options](crates/library/src/lib.rs)
- **Structs and traits.** The transcoder uses `TranscodeSink` to check cancellation and deliver headers and frames. `CacheWriter` writes to the stream cache, `PipeSink` sends worker messages, and the presentation tests use `PacketSink` to inspect the output. [Transcoder and cache implementation](crates/server/src/transcode/encoder.rs), [worker pipe implementation](crates/server/src/workers/worker.rs), and [test sink](crates/server/src/transcode/presentation_tests.rs)
- **Absence and failure.** A successful scan can find no embedded picture. An unreadable file leaves that question open. The signature `read_cover(&Path) -> Result<Option<CoverArt>, MetadataError>` preserves the difference so the caller can decide whether to keep existing artwork. [Metadata reader](crates/metadata/src/lib.rs)
- **Closed alternatives.** `DownloadProfile` gives each supported quality a stable wire ID. Its `bitrate` method returns `None` for original-file delivery. A handler that needs a bitrate can ask the profile directly. [Download profile](crates/server/src/download_profile.rs)
- **Worker lifetime.** When adding server-owned work, check which admission, cancellation, and completion guarantees it needs. The shutdown owner exposes separate operations for cancellable blocking work and commits that must finish. [Shutdown coordination](crates/server/src/shutdown.rs)
- **Tokio cancellation.** Dropping a `JoinHandle` detaches the task. A started `spawn_blocking` closure runs until it returns. Use the shutdown owner's cancellation signal for interruptible work and track commits through completion. [Tokio task handles](https://docs.rs/tokio/latest/tokio/task/struct.JoinHandle.html) and [blocking tasks](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html)
- **Native ownership.** The Opus encoder and decoder wrappers pair native creation with destruction in `Drop`. A change to buffer lengths or frame units belongs at that boundary, where every Rust caller can benefit from the same checks. [Opus wrappers](crates/codecs_ffi/src/opus.rs)

## Verification

The workspace formatter uses a 120-column target with standard four-space Rust indentation. Authors supply the blank lines between logical steps. [Formatter configuration](rustfmt.toml) and [signatures and spacing](RUST-STANDARDS.md#signatures-and-spacing)

Run checks from the directory containing the workspace manifest. Choose the scope that covers the change.

| Scope | Command |
| --- | --- |
| Check workspace formatting | `cargo fmt --all -- --check` |
| Compile a crate and its test targets, for example the library | `cargo check --locked -p library --all-targets` |
| Check all workspace members and their targets | `cargo check --locked --workspace --all-targets` |
| Lint an affected crate, for example metadata | `cargo clippy --locked -p metadata --all-targets` |
| Exercise the download profile's wire IDs in isolation | `cargo test --locked -p server --bin phonolite-server profile_ids_are_explicit_and_unknown_profiles_are_rejected` |
| Check codec builds on both sides of the feature gate | `cargo check --locked -p codecs_ffi --no-default-features` and `cargo check --locked -p codecs_ffi --features ffi-opus` |

The server enables `ffi-opus`. Its build needs the Opus submodule, CMake, and a native compiler. Windows server builds also compile an icon resource. For cross-target or packaging changes, consult the target build instructions. [Codec build](crates/codecs_ffi/build.rs), [server build](crates/server/build.rs), and [Linux build guide](packaging/linux/BUILDING.md)

During automated work, use compilation and focused headless checks. Leave launching the application, starting a server, and checks that require a running service to the developer. Feature and protocol behavior is documented in the [server documentation](docs/).
