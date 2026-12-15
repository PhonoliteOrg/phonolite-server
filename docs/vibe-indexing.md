# VIBE indexing

VIBE shuffle picks songs by how they sound. Before it can do that, the server
indexes each track's sound as two vectors of 72 numbers: one for the opening
12 seconds and one for the body of the track. The VIBE v1 model
(`vibe-small-v1`) is built into the server binary; nothing is downloaded.

VIBE is off by default. Indexing runs only after an administrator turns VIBE on
and presses **Index VIBE embeddings** on the console's settings page.

## Console controls

| Control | Effect |
| --- | --- |
| Enable VIBE shuffle | Saved to `vibe_enabled` and applied at once. Turning it off stops indexing and clears `vibe_indexing`; stored vectors are kept. |
| Index VIBE embeddings | Sets `vibe_indexing` and starts a pass that also retries files that could not be read before. |
| Stop indexing | Clears `vibe_indexing` and stops the running pass after storing the tracks already embedded. |
| Indexing processes while nobody is listening | `vibe_index_workers`, 1 to 8, default 2. Saved with the other settings. |

While `vibe_indexing` is set, every finished library scan and every startup
runs an automatic pass over new and changed tracks. Automatic passes skip files
recorded as unreadable until the file changes or the index button is pressed.

The settings page polls `GET /settings/vibe/status`. The console endpoints
`POST /settings/vibe/toggle` (form field `enabled`), `POST /settings/vibe/index`
and `POST /settings/vibe/stop` each answer with the same status object:

| Field | Meaning |
| --- | --- |
| `enabled`, `indexing` | The two saved switches |
| `running` | A pass is in progress |
| `model_name`, `model_label` | `vibe-small-v1`, `VIBE v1` |
| `summary` | `tracks`, `indexed`, `unreadable` and `waiting` counts, or `null` while the library is unavailable |
| `progress` | `total`, `indexed` and `unreadable` for the running pass, and `remaining_seconds` at the pace of the last five minutes (`null` until three tracks have finished), or `null` |

## Keeping the server responsive

Each track is embedded in a separate worker process at background CPU and disk
priority, with the same timeout and cleanup as tag readers. Indexing runs one
process while anyone has listened in the last 15 seconds or a library scan is
running, and up to `vibe_index_workers` otherwise. Sign-in, likes, playlists,
resume and statistics live in other database files and never wait for it.

Vectors are written 32 tracks per transaction. Writing them does not change the
catalogue revision, so apps do not reload their catalogue while indexing runs.

## Storage

Vectors live in `library.redb`, table `track_vectors_v1`, keyed by track ID.

| Bytes | Content |
| --- | --- |
| 1 | Model number; VIBE v1 is 1 |
| 4 | Low 32 bits of the track's file size when it was read, little-endian |
| 72 | Opening vector, each number times 127 as a signed byte |
| 72 | Body vector, the same way |

A file the model could not read has a 5-byte row that stops after the file-size
stamp. A row whose model or stamp does not match the current track counts as
waiting and is computed again. Scans and reindexing never clear the table. Each
pass first removes rows for tracks no longer in the catalogue; with an empty
catalogue, which can mean an unavailable music folder, it removes nothing.

## Using the vectors

Apps use the vectors through VIBE sessions and through offline metadata; see
[VIBE sessions](vibe-sessions.md).

## Rebuilding the model blob

The weights blob, its provenance and licence are described in
`crates/server/resources/vibe/README.md`.
