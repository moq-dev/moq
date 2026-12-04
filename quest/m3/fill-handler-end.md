# [S] A track's fill handler ends when nothing can ask it for a fill again

## Goal

A `track::Requests` fill handler, and the `requested_fill` loops every binding builds on it, ends on its own once no reader can ask it for a fill again, instead of waiting until its caller cancels it.

## Plan

Found while finishing the pre-0.22 FFI audit (moq-dev/moq#9920): `MoqTrackRequests::requested_fill` returns `Result<Option<_>>` like the other request handlers, but `None` is unreachable today.

[moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) split the handler's lifetime from the track's: a `track::Requests` handle keeps no track open, and `requested_fill()` returns `Ok(None)` (JS `undefined`, bindings `None`) once the last producer drops, finished or not. The bullets below predate it; check what remains (a moq-ffi handler on a request never accepted still ends with `Cancelled` at broadcast close) before working this.

- `moq_net::track::Requests` holds a `kio::Producer<TrackState>`, so the track state never closes while the handler lives, and `fill::poll_requested` reports only an abort.
- A released or finished track keeps its handler waiting even after its broadcast closes (only a track still open at the close is aborted), so a serving loop leaks until the caller cancels it.
- Decide where the clean end comes from. Recommended: the broadcast's close (or its last producer leaving) ends every remaining fill handler of its tracks, and `poll_requested_fill` reports it as `Ok(None)` rather than an error. That also removes moq-ffi's `Err(Dropped)` match (see [error-matches](/quest/m3/error-matches.md)).
- Update the Rust, JS (`requestedFill`), and binding docs that now say the handler holds the track open until `cancel()`.
