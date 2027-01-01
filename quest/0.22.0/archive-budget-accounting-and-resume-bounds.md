# [S] Tighten archive budget accounting and streaming resume bounds

## Goal

Enforce retained `Vec` capacity charging and O(1)-decoded-memory streaming
resume in `rs/moq-archive` (including exact LIST-vs-GET size conflict checks,
streaming >32 MiB legacy table resume, `Mock` multipart completion timestamp
and abort coverage, and documented multipart lifecycle cleanup) without
changing public APIs or wire formats.

Non-goals: changing `moq-archive`'s public API or wire format, relaxing
`Consumer`'s 32 MiB `CEILING` clamp or full `Table::validate`, or spawning
detached async abort tasks in `Drop`.

## Plan

Imported 2027-01-01 from
[moq-dev/moq#15152](https://github.com/moq-dev/moq/issues/15152), following up
on [moq-dev/moq#15137](https://github.com/moq-dev/moq/pull/15137) (`moq-archive`
shared producer memory budget).

Decided 2027-01-01 (orchestrator, `/quest-import` of `#15152`): ✅ plan `[S]` in
`0.22.0` covering all five `#15137` follow-ups with no public API or wire
change, unifying items 2 and 3 into an O(1)-decoded-memory streaming resume
reader and documenting S3/R2 `AbortIncompleteMultipartUpload` bucket lifecycle
rules for item 5 (rejected: inline `XS` fix, deferring to `0.23.x`, and
spawning detached async abort tasks in `Drop`).

### Verified locations on `origin/main`

- `rs/moq-archive/src/producer/track.rs:168-215, 706-762, 896-945`:
  `Building::bytes()`, `Building::growth()`, and `push()` track `len`
  (`size_of::<Frame>()` and `size_of::<Entry>()`) rather than `Vec::capacity()`.
- `rs/moq-archive/src/layout.rs:207-213` and
  `rs/moq-archive/src/producer/budget.rs:46-48`:
  `OBJECT_CEILING = 32 MiB + size_of::<Object>() + size_of::<Entry>() + size_of::<Frame>()`
  and `MIN = CEILING as u64`.
- `rs/moq-archive/src/producer/tests/memory.rs:110-130`:
  `the_largest_frame_fits_the_smallest_share` proves a single 32 MiB frame fits
  within `MIN`.
- `rs/moq-archive/src/producer/resume.rs:126-138, 270-288`:
  DVR skip resume calls `SkipRecord::decode`, and `load_track` calls
  `object::table(store.inner(), &path, timed, false, u64::MAX)`.
- `rs/moq-archive/src/consumer/object.rs:176-207`:
  `object::table` clamps reads at `CEILING` and collects into `Table::decode`.
- `rs/moq-archive/src/layout.rs:384-595`:
  `Table::decode`/`Table::validate` (including v3 inline skip overlap checks at
  `:514-530`) and `SkipRecord::decode`.
- `rs/moq-archive/src/store.rs:154-161, 172-206`:
  `Store::read` rejects `stored.meta.size != size` with `Error::Conflict`
  before reading body bytes; `Store::rewrite` performs multipart copy/abort on
  errors.
- `rs/moq-archive/src/mock.rs:55-81, 122, 472-478, 490-500`:
  `Upload::complete` logs `Op::Put` before `self.inner.complete().await` and
  never updates `State.uploaded`; `Upload::abort` records no abort op/counter.
- `rs/moq-archive/src/producer/tests/memory.rs:331-395`:
  `objects_over_the_ceiling_resume_and_refresh_in_parts` tests legacy >32 MiB
  resume and mid-upload failure recovery.
- `rs/moq-archive/src/producer/mod.rs:95-120`:
  `Config::info_refresh` documents multipart rewrites of legacy >32 MiB objects.

### Implementation steps

1. **Charge retained `Vec` capacity slack (`producer/track.rs`)**:
   - Keep `Building::bytes()` O(1) via the running `Building::table` counter
     (do not rescan `entries` on every `bytes()` call). Instead, track retained
     capacity in `building.table` (`entries.capacity() * size_of::<Entry>()`
     plus the sum of each `entry.frames.capacity() * size_of::<Frame>()`) by
     adding the exact capacity delta of whichever `Vec` grew inside `push()`,
     so geometric `Vec` growth on dense tiny-frame objects cannot leave ~2x
     allocated slot memory uncharged between polls.
   - Update `Building::growth()` to return a conservative upper bound `>=` the
     actual `Vec` capacity increase on `push()` (or use `reserve_exact`),
     reconciling any slack back in `recharge()`.
   - **Critical `MIN`/`OBJECT_CEILING` invariant**: on the first frame of a
     32 MiB object, `entries: Vec::new()` followed by `entries.push(...)`
     allocates capacity 4 (+144 B over `OBJECT_CEILING`), which would violate
     `the_largest_frame_fits_the_smallest_share` (`tests/memory.rs:110-130`)
     and `debug_assert!(self.held.bytes() >= cost)` (`track.rs:756`).
     Initialize `entries` with exact capacity 1 (`vec![Entry { ... }]`) so a
     single-entry, single-frame 32 MiB object stays within `OBJECT_CEILING`.
2. **Stream O(1)-decoded-memory resume (`producer/resume.rs`, `layout.rs`)**:
   - Replace full `Table::decode` via `object::table(..., u64::MAX)` in
     `load_track` (`resume.rs:270-288`) with a chunked/streaming
     O(1)-decoded-memory table summary reader for producer resume:
     - Verify `got.meta.size == listed_size` and return `Error::Conflict`
       before collecting body bytes (matching `Store::read` at
       `store.rs:156-161`).
     - Retain only `start`, `flushed_high`, and `next` while streaming
       validation of version, `frame_start`, monotonic entry sequences, `end`,
       frame timestamps, `validate_skips`, and exact payload length.
     - Stream legacy objects with >32 MiB encoded tables in bounded chunks
       without failing at `consumer/object.rs`'s `CEILING` clamp, while keeping
       `consumer/object.rs`'s `CEILING` clamp and full `Table::validate`
       intact for playback `Consumer`.
     - Trade-off note: an O(1)-memory streaming summary reader cannot retain
       all entry sequences to check v3 mid-table inline-skip overlap
       (`layout.rs:514-530`); verify no resume test requires mid-table
       skip-overlap rejection while playback `Consumer` continues to run full
       `Table::validate`.
   - Replace `SkipRecord::decode` in DVR skip resume (`resume.rs:126-138`, up
     to 8x RAM amplification) with a zero-alloc `SkipRecord::decode_high`
     validator that streams/validates the skip runs and returns only the
     highest skipped sequence (`run.end - 1`).
3. **Update `Mock` multipart timestamp and abort tracking (`mock.rs`, `tests/memory.rs`)**:
   - Record `State.uploaded` (storing `location: Path` on `Upload`) and log
     `Op::Put` in `Upload::complete` *after* `self.inner.complete().await?`
     succeeds.
   - Record multipart aborts (`Op::Abort` or an abort counter) in
     `Upload::abort` and assert both the abort on mid-upload failure and
     refreshed expiration timestamps in
     `objects_over_the_ceiling_resume_and_refresh_in_parts`
     (`tests/memory.rs:331-395`).
4. **Document cancelled multipart refresh cleanup (`store.rs`, `producer/mod.rs`)**:
   - Document the S3/R2 `AbortIncompleteMultipartUpload` bucket lifecycle rule
     requirement on `Config::info_refresh` (`producer/mod.rs:95-120`) and
     `Store::rewrite` (`store.rs:172-206`) instead of spawning detached async
     abort tasks in `Drop` (which cannot run reliably on shutdown/crash and
     breaks structured concurrency).
5. **Verify**:
   - Add regression tests covering: `Vec` capacity growth/recharge accounting
     on dense tiny-frame objects alongside `the_largest_frame_fits_the_smallest_share`;
     GET-vs-LIST size mismatch rejected with `Error::Conflict` before body
     collection; dense 1-byte-frame and >32 MiB legacy table streaming resume
     within a `MIN` budget; zero-alloc `SkipRecord::decode_high` validation;
     and `Mock` multipart completion timestamp + abort assertions.
   - Run `just rs fast moq-archive` and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15152](https://github.com/moq-dev/moq/issues/15152)

## Related

- [moq-dev/moq#15137](https://github.com/moq-dev/moq/pull/15137) - shared producer memory budget that this quest follows up on
- [Resume an archive from object tables alone](/quest/0.24/archive-resume.md) - superseded by `#15137` (which met its table-only resume Goal) and this quest's producer-only streaming summary reader; left for separate retirement (carrying over its `ANT-2026-PID1SMTJ` attribution if still uncredited)
