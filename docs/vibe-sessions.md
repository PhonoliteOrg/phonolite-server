# VIBE sessions

Apps play VIBE shuffle through per-device sessions. A session picks each next
song from how the listener treated the songs before it, using the indexed
vectors described in [VIBE indexing](vibe-indexing.md). The picking rules live
in the `vibe_picker` crate, which the app also runs for offline playback.

`GET /api/server/capabilities` reports `vibe_shuffle: "1"` while an
administrator has VIBE turned on, and `"0"` otherwise. While it is off, the
session endpoints answer 409.

## Endpoints

All paths are under `/api` and need a signed-in account.

| Call | Body | Purpose |
| --- | --- | --- |
| `GET /library/vibe/status` | | Whether VIBE is on, the model, indexed and waiting counts, and indexing progress |
| `POST /library/vibe/sessions` | `client_id`, optional `start_track_id` | Start a session from the song playing now, or explore when there is none |
| `POST /library/vibe/sessions/:id/next` | `client_id`, `step`, `track_id`, `outcome`, `heard_ms`, `liked` | Report how the current song ended and get the next one |
| `POST /library/vibe/sessions/:id/restart` | `client_id`, `step`, `track_id` | Start again from a song the listener tapped |
| `DELETE /library/vibe/sessions/:id?client_id=` | | End the session |

`outcome` is `finished`, `repeated` (playback moved on after repeat-one) or
`skipped`. A skip needs `heard_ms`: the audio actually heard, not the position,
so seeking forward does not count as listening. `liked` is whether the song is
liked when it ends.

Every answer has the same shape:

| Field | Meaning |
| --- | --- |
| `session_id` | The session's ID |
| `step` | The step the next request about this session must carry |
| `pick` | A track view of the song to play next |
| `after_finish` | A track view of the song after `pick` if `pick` plays through, or `null` |

## Playing a session

1. Start a session. With a song playing, `pick` follows it; otherwise `pick`
   plays now. The starting song counts as a like and is never judged again.
2. When `pick` starts, prepare `after_finish` for gapless playback.
3. When the song ends, report it with `next`. After `finished`, the answer's
   `pick` is the `after_finish` already offered, which a gapless player is
   already playing. After any other outcome the session picks again, so discard
   the prepared song.
4. When the listener taps a song, call `restart` with it. The taste starts over
   from that song, songs already played stay out, and the interrupted song is
   not judged. A tapped song that is not indexed keeps the taste so far.
5. Previous and replays from history are handled in the app and reported to
   nobody; a song is judged once per session.

Each request carries the `step` from the latest answer. Repeating a request
with the same step and body returns the same answer without applying it again,
so a lost response is safe to retry. Any other request with an old step gets
409.

## Lifetimes and limits

| Limit | Value |
| --- | --- |
| Sessions per device | 1; starting another replaces it |
| Sessions per account | 8; the least recently used ends first |
| Sessions on the server | 256; the least recently used ends first |
| Idle expiry | 2 hours |
| Picks computed at once | 4 |

A missing session answers 404. The app then starts a new session from its
current song. A session that picks a song which has since left the library also
answers 404 and ends.

Sessions share one snapshot of the indexed tracks. A new snapshot is built in
the background once the catalogue or the stored vectors change, at most every
five minutes while indexing runs. A running session keeps the snapshot it
started with. Turning VIBE off ends every session.

## Offline vectors

Offline metadata is schema 7. While VIBE is on, each track's metadata carries
`vibe` when the built-in model has indexed the track's current file:

```json
"vibe": {"model": "vibe-small-v1", "vectors": "<192 base64 characters>"}
```

`vectors` is 144 signed bytes: the opening vector, then the body vector, each
number 127 times its value. `vibe` is `null` otherwise. Schema 6 records read
as having no vectors.
