# [M] Open the newest archived group on demand instead of downloading its payload upfront

## Goal

Reading one stored group downloads only that group's payload, and time lookups still resolve correctly.

Non-goals: adding new `moq-net` public API, changing the archive layout, or adding extra store round trips to live readers that actually consume the newest group.

## Plan

Decided (triage of [#13577](https://github.com/moq-dev/moq/issues/13577)): ✅ open the newest group on a payload copy from its stored table via `Requests::create_frame` and download its payload only once `frame::Producer::group().demand()` reports a reader, avoiding any `moq-net` API addition (rejected: adding a contentless group-start API to `moq-net`; closing as minor one-group cost).

### 1. Table-only startup and lazy refresh stage (`rs/moq-archive/src/consumer/mod.rs`)

- On `Stage::Starting(_)` in `next` / `object`, fetch only the table(s) of the object(s) holding the newest group (`object::open(..., whole = false)`), skipping `object::read` for the payload.
- Distinguish an unread lazy newest group in `Stage` (e.g. `Stage::Following { lazy: bool }`, true while `Live` holds an unread `Feed::Pending` group): while `lazy` is true, `next` / `object` also reads newly listed objects (continuations of the pending group or newer groups arriving while nobody reads the live edge) table-only (`whole = false`, skipping `object::read`) so continuations of an unread pending group are never downloaded in full. Once a reader demands the newest group and it materializes into `Feed::Open` (or `Closed`), `Stage::Following { lazy: false }` stays eager (`whole = true` when `start.0 >= from`), preserving single-GET live tailing in `a_live_read_downloads_from_the_newest_group_on`.
- If `object::open` already brought the newest group's payload along (a small object fitting inside `0..PREFIX`, or an existing cache hit in `object.payloads`), feed it eagerly via `requests.create_group` as today with no extra state or round trip.

### 2. Lazy newest-group lifecycle in `Live` (`rs/moq-archive/src/consumer/track.rs`)

Model the newest group's lazy state directly in `Feed` (alongside `Unopened`, `Open`, `Refused`):
- **`Feed::Pending { frame: frame::Producer, demand: group::Demand, objects: Vec<(Object, usize)>, end: Option<u64> }`**:
  - When `Live::entry` opens the newest group on a `payload == true` copy without its payload bytes fetched yet, validate frame 0's timestamp (`timestamp.value() == sequence`) and remaining table headers (`decreases`) from `object.table`, then call `requests.create_frame(frame::Info { size: first.size, timestamp })` (`rs/moq-net/src/model/track/producer.rs:1944`), grab `demand = frame.group().demand()` (`rs/moq-net/src/model/frame.rs:1191`, `rs/moq-net/src/model/group.rs:3824`), and record `(object.clone(), position)` (table + path + entry index, zero payload bytes) so `Feed::Pending` knows the exact objects and frames already ingested up to `open.next`.
  - `Requests::create_frame` stamps the group, binds its span, marks it started in `TrackState`, and sets the track's live edge (`largest()`) immediately without allocating payload storage (`FrameBuf::admitted` allocates lazily on first write), so `Reach::started()` becomes `true` and fills/time lookups (`a_time_past_a_fetched_group_reads_its_own`) resolve past filled history without waiting for payload bytes.
  - Represent this in `Reach` (e.g. a `Pending(u64)` variant with `started() == true`, `next() == Some(seq + 1)`, `settled(s) == (s < seq)`, `supplying(..) == None`) so `serve_group` treats older groups as settled history and waits on `reach` if a mid-group fill targets the pending newest group.
- **Demand wakeup & race-free materialization**:
  - Poll `demand.poll_wanted_changed(waiter)` alongside `Live::poll_wanted` in `Consumer::serve` (`rs/moq-archive/src/consumer/mod.rs`), including while `listing` is `Listing::Ended` (a finished archive whose newest group has not been read yet).
  - **Do NOT load from `index.holding(sequence, 0)`**: `index::refresh` calls `index.add` before `Live::push` receives new continuations, so loading from `index.holding` during an in-flight refresh would write a continuation ahead of `Live::push` and later trigger `Error::Sequence` (closing the whole broadcast). Instead, download payload bytes strictly for the `(Object, usize)` slices recorded on `Feed::Pending` (exact frames `0..open.next`), using `object::read`, and serialize materialization with refreshes (via `Listing::Feeding` or by leaving any continuation with `first >= open.next` to `Live::push`).
  - Once those payload bytes arrive, write frame 0's payload into `frame::Producer::write`, call `frame.finish()` to obtain `group::Producer`, write frames `1..open.next`, and either:
    - call `finish(group, end)` and settle `Reach` to `Closed(sequence)` / `Ended` if the group already closed (`end.is_some()` or the archive ended), or
    - transition to `Feed::Open(group, progress)` and `Reach::Open(sequence, progress.consume())` if the group is still open on a growing archive.
  - If retention pruned any recorded object before demand arrived, drop `frame::Producer` (aborting/reclaiming the slot cleanly) and call `requests.drop_groups(sequence..sequence + 1)`.
- **Continuations, superseding groups, `Live::end`, and `Live::pause` while `Feed::Pending`**:
  - **Continuation of the pending group**: when `Live::entry` receives a table-only continuation object while `Feed::Pending`, validate its headers, append `(object.clone(), position)` to `Feed::Pending.objects`, advance `open.next`, and record `entry.end` without fetching payload.
  - **Newer group arrives (`M > sequence`)**: if `!demand.wanted()`, drop the unread `frame::Producer` (which calls `frame_abort()` -> `TrackState::reclaim_abandoned`, freeing the slot so later reads fill `sequence` via `serve_stored`) before opening `M` (lazily if `M` was also fetched table-only). If `demand.wanted()` already raced to `true`, materialize `sequence` from its recorded `objects` (`0..open.next`) instead of aborting the waiting reader.
  - **`Live::end` on a finished archive**: call `self.producer.finish_at(at)` while keeping an unread `Feed::Pending` group in `self.open` (do **not** abandon it during `Live::end`, since `TrackState::newest()` scans `lookup` and removing the newest group would drop `largest()` back to a filled older group) and keep polling its `demand` in `Consumer::serve` so any later reader of the newest group materializes and finishes it cleanly (settling `largest_settled()`).
  - **`Live::pause`**: dropping `self.open` abandons the unread `frame::Producer` and resets `Reach` to `Paused`, matching existing behavior.

### 3. Tests and docs

- **Update traffic assertions (`rs/moq-archive/src/consumer/tests/traffic.rs`)**:
  - `a_fetch_downloads_only_its_group`: assert `media(&archive)` contains only `[0..PREFIX, 0..PREFIX, second]` (no `newest` payload download).
  - `a_history_read_downloads_neighbours_together`: drop `newest` from `expected` (only the newest object's `0..PREFIX` table read remains).
  - Confirm `a_live_read_downloads_from_the_newest_group_on` and `a_time_past_a_fetched_group_reads_its_own` keep passing unchanged (live start downloads `[0..PREFIX, newest]` then `0..size` per new object; time lookups past a fetched group still resolve to their own group).
- **Add new regression tests (`rs/moq-archive/src/consumer/tests/traffic.rs` / `tests.rs`)**:
  - Fetching an older group on a finished archive downloads no newest-group payload, and a subsequent fetch or subscription of the newest group then downloads and serves its payload cleanly.
  - Growing archive: fetching an older group opens newest lazily, a continuation of that unread newest group downloads only its table (zero payload bytes), a newer group supersedes the unread newest without ever downloading the superseded group's payload, and a later fetch of the superseded group serves it via `serve_stored`.
  - Materializing a pending newest group while a refresh concurrently lists a new continuation delivers all frames cleanly without `Error::Sequence` or duplicate writes.
  - Retention pruning a lazy newest group before demand arrives drops it cleanly.
- **Docs**: update the module doc in `rs/moq-archive/src/consumer/mod.rs` (lines 13-15 currently state a payload reader downloads "the track's newest group once, which places its live edge").

Public API: none. Wire: none.

## Closes

- [#13577](https://github.com/moq-dev/moq/issues/13577)

## Related

- [Look up archive times and tracks without walking them all](/quest/0.24/archive-scan.md) - both edit `rs/moq-archive/src/consumer`
- [Stream stored archive groups at the reader's pace](/quest/0.24/archive-stream.md) - edits `rs/moq-archive/src/consumer/track.rs` newest-group feeding
