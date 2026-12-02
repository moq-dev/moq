# [S] Confirm pruned archive objects via list on 403 and other read failures

## Goal

When `moq-archive` reads a pruned object from prefix-scoped object storage (such as Backblaze B2) that returns HTTP 403 instead of 404, the reader reconciles via `list(...)` and confirms the prune cleanly without dropping live objects on transient GET errors or matching on specific error variants.

Non-goals: changing the `moq-archive` on-disk object format or public APIs.

## Plan

Found by retroactive Codex review of [moq-dev/moq#9918](https://github.com/moq-dev/moq/pull/9918) in [moq-dev/moq#10288](https://github.com/moq-dev/moq/pull/10288), tracked in [moq-dev/moq#10298](https://github.com/moq-dev/moq/issues/10298).

Today `load` and `serve_stored` (`rs/moq-archive/src/consumer/track.rs`) only reconcile `Err(Error::NotFound(_))`, so 403 maps to `StreamError::Internal` and keeps the stale index entry forever. Meanwhile `index::pruned` (`rs/moq-archive/src/consumer/index.rs`) removes `missing` from `index.objects` *before* calling `list(...)` and never re-adds it, so generalizing to any read error without fixing `pruned` would evict live objects on transient GET failures.

Steps:
- Update `index::pruned` to check presence of the failed object using a bounded query that can return the exact object key (do **not** use `ObjectStore::list(Some(key))`, because the pinned `object_store` S3 client appends `/` to the prefix and searches under `key/`, returning empty for a live object). Use a bounded exact-key presence check (for example, listing the parent prefix with `list_with_offset` starting just before the key and matching exact path equality, or a raw-prefix query) and remove the object from `index.objects` **only** when that check positively confirms its absence; preserve the index entry whenever absence cannot be confirmed (such as transient GET or list errors), leaving full track reconciliation to the track refresh.
- Trigger that bounded exact-key presence check on any object read failure in `load` and `serve_stored` (avoiding error-variant matching per `AGENTS.md`).
- Add unit tests using `rs/moq-archive/src/mock.rs`'s existing `deny_missing` (403) support for both pruned objects and transient read failures on live objects (verifying a failed GET on a still-present object does not evict it from `index.objects`, does not assume `list(Some(key))` works on S3, and does not issue a full track listing).

Public API: none. Wire: none.

## Closes

- [#10298](https://github.com/moq-dev/moq/issues/10298)
