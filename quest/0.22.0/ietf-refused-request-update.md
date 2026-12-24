# [S] Re-subscribe on moq-transport when a peer refuses REQUEST_UPDATE

## Goal

When a `moq-transport` publisher refuses a `REQUEST_UPDATE` that widens an active subscription and ends the subscription with `PUBLISH_DONE` status `UPDATE_FAILED` (`0x8`) while the update is unanswered, `rs/moq-net` keeps the shared upstream copy alive and opens one new `SUBSCRIBE` with the combined requested ranges instead of failing every reader on the track, and remembers that the peer refuses range updates so it cannot loop.

Non-goals: changing JS (`js/net/src/ietf/subscriber.ts:1563` updates only priority and session token, not ranges); changing public API or wire format; matching on `Error` values.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13637](https://github.com/moq-dev/moq/issues/13637).

### Code context

- `rs/moq-net/src/ietf/subscriber.rs:5666-5671` (`ReadPublishDone::poll`): calls `msg.end(version)?` on every `PUBLISH_DONE` before returning. `PublishDone::end` (`rs/moq-net/src/ietf/publish.rs:188`) maps `PublishDoneStatus::UpdateFailed` (`0x8`) to `Err(Error::Remote(8))`, so `UPDATE_FAILED` currently reaches `ServeEnd::Done(Err(_))` (`:5204`) and aborts the shared copy (`tracks::listing_end` at `rs/moq-net/src/ietf/subscriber/tracks.rs:33` only runs on `Ok(done)`); cleanup runs in `finish` (`rs/moq-net/src/ietf/subscriber.rs:5277`).
- `rs/moq-net/src/ietf/publisher.rs:3811`: publisher refuses unsupported `REQUEST_UPDATE` parameters with `Served::UpdateFailed`, emitting `PUBLISH_DONE` with `ietf::PublishDoneStatus::UpdateFailed` (`0x8`, defined in `rs/moq-net/src/ietf/publish.rs:131`).
- `js/net/src/ietf/subscriber.ts:1563` (`#runUpdates`): JS only sends `REQUEST_UPDATE` for priority changes and session credential renewal, so only Rust needs this fix.

### Approach

1. In `rs/moq-net/src/ietf/subscriber.rs`, surface the raw `PublishDone` status before `msg.end(version)` turns it into an `Error` (either by returning the parsed `PublishDone` from `ReadPublishDone::poll` and calling `end(version)` after checking `UpdateFailed`, or by adding a dedicated `ServeEnd` variant). When `PUBLISH_DONE` carries `ietf::PublishDoneStatus::UpdateFailed.code()` (branching directly on the wire status code, never matching on `Error` values per `AGENTS.md`) while our range-widening `REQUEST_UPDATE` is unanswered, keep the shared copy alive instead of aborting it and open one fresh `SUBSCRIBE` with the combined requested ranges.
2. Clean up the ended upstream request state (including listed-track entry state when applicable) and record on the session that this peer refuses range updates so subsequent range widenings skip `REQUEST_UPDATE` and cannot loop.
3. Add a regression test reproducing a live-edge reader followed by a `Range::ALL` reader against a publisher that rejects `REQUEST_UPDATE` with `PUBLISH_DONE(UPDATE_FAILED)`, verifying both readers keep receiving groups and a follow-up widening does not loop.

Public API: none. Wire: none.

## Closes

- [#13637](https://github.com/moq-dev/moq/issues/13637)

## Related

- [moq-transport requests end through one lease](/quest/0.24/ietf-request-lease.md)
