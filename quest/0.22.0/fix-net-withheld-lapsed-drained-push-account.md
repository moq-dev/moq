# [M] Fix moq-net and js/net audit bugs (#14272, #13987-JS, #14304, #14325, #14462-JS, #14482)

## Goal

Fix five verified correctness and Rust/JS parity bugs introduced or left open by recent `moq-net` / `js/net` merges without adding new state-machine side-tables:

1. `#14272`: replace `SubStream::withheld`'s broken `answered > id` ordering heuristic (`rs/moq-net/src/lite/subscriber/subscribe.rs:375-379`) with direct tracking of unplaced ranges, and mirror in `js/net`.
2. `#13987`: fix the missed 1-line off-by-one mirror in `js/net/src/resume.ts:2482` (`floor + 1n` matching Rust `Reader::lost_below`).
3. `#14304`: fix `mark_lapsed(u64::MAX)` breaking early on the first live slot (`rs/moq-net/src/model/track/state/expiry.rs:12-56` and `js/net/src/track.ts:2331-2340`).
4. `#14325` and `#14462`: fix `DrainedFrom` capped-copy asymmetry (`rs/moq-net/src/model/resume/reader.rs:1877-1884`), mirror `DrainedFrom` in `js/net/src/track.ts` + `resume.ts`, and mirror `#14462`'s full-cache livelock guard in `js/net/src/lite/fills.ts`.
5. `#14482`: fix duplicate-key premature eviction in `rs/moq-net/src/link/push/account.rs:43-79` and drop the dead `_now: Instant` arguments from `push::Switch::attach` and `push::Driver::poll`.

Non-goals: changing public non-`_kixel` APIs or frozen wire formats, or reworking `Writer::drop` (already tracked by `/quest/0.22.x/writer-closing-typestate.md`).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ keep surgical `0.22.0` fixes for `#14272`, `#13987`-JS, `#14304`, `#14325`, `#14462`-JS, and `#14482` while reverting `#14351` separately.

Verified root causes and fixes:

1. **`SubStream::withheld` (`rs/moq-net/src/lite/subscriber/subscribe.rs:458-462, 599-601`, `js/net`)**:
   - `self.starts.last_key_value().is_some_and(|(&answered, _)| answered > id)` fails whenever an unplaced `Time`/`Live` range joins *after* an existing placed range (`id > answered`), and misfires when a higher-ID `Absolute` range answers ahead of a lower-ID `Time`/`Live` range in a batch.
   - Keep `fed()`'s contract intact: a lone unanswered `Live`/`Time` join must stay in `fed()` so history reads wait for the feed instead of issuing redundant upstream fills. Treat a `Live`/`Time` range as withheld only when `!self.starts.contains_key(&id)` **and** another currently active demand range in `self.live` that `self.feeds(other_id)` accepts has already been answered (`self.live.iter().any(|(other_id, _)| other_id != id && self.feeds(other_id) && self.starts.contains_key(&other_id))`) - do not check `!self.starts.is_empty()`, because `starts` also retains answers from retired, fill, and probe ranges (`subscribe.rs:607-608`).
   - Mirror the fix in `js/net/src/track.ts` and `js/net/src/lite/subscriber.ts`, and add regression tests covering both (a) an unplaced `Time`/`Live` range joining *after* an answered demand range (must not stall or hide held groups), and (b) a lone unanswered `Live`/`Time` join - including one that replaces a retired, previously answered range - staying in `fed()` without triggering redundant fills.
2. **JS `resume.ts` off-by-one (`js/net/src/resume.ts:2474-2482`)**:
   - Change `min(last.floor ?? 0n, below)` to match Rust `Reader::lost_below` (`rs/moq-net/src/model/resume/reader.rs:2460`: `last.floor !== undefined ? min(last.floor + 1n, below) : 0n`) and port the matching Rust regression test to JS.
3. **`mark_lapsed(u64::MAX)` early break (`rs/moq-net/src/model/track/state/expiry.rs:12-56`, `js/net/src/track.ts:2331-2340`)**:
   - When `set_fed_beside` / `startTrack` calls `mark_lapsed(u64::MAX)` on a new feed, do not stop at the first `slot.succeeds()` (or explicitly mark all previously unfed slots that sat past `max_age`), so older cached groups below a newer cached group do not stay `lapsed = false` while the newer one becomes `lapsed = true`. Add a Rust + JS regression test with two cached groups `[G0, G1]` past `max_age` when a new feed attaches.
4. **`DrainedFrom` capped-copy asymmetry & JS parity (`rs/moq-net/src/model/resume/reader.rs:1877-1884`, `js/net/src/{track,resume,lite/fills}.ts`)**:
   - Handle `TailState::DrainedFrom` consistently when a late read is bounded (`self.window.end().is_some()`) or switched routes (`copy.end().is_some()`), mirror `DrainedFrom` in `js/net/src/track.ts:1153,5619` and `resume.ts:2194`, and mirror `#14462`'s full-cache `RangeFills` livelock prevention in `js/net/src/lite/fills.ts:217,366`.
5. **Pushed-track `Counted::past` duplicate-key eviction (`rs/moq-net/src/link/push/account.rs:43-79`)**:
   - Store a monotonic generation counter per key in `known` and `past: VecDeque<(u64, u64)>` so popping an older entry for a key that was dropped, arrived, and later closed cannot evict the fresh `known` entry early. Add a unit test reproducing `dropped(0) -> dropped(1..1024) -> arrived(0) -> closed(0)` and verifying `0` stays known for `RECENT` steps.
   - Remove the unused `_now: Instant` parameter from `push::Switch::attach` (`rs/moq-net/src/link/push/switch.rs:229`) and `push::Driver::poll` (`rs/moq-net/src/link/push/driver.rs:330`) (both behind `_kixel`).

Validation:

- Run `just rs fast moq-net`, `just js fast net`, `just test interop --all`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: removes unused `_now` parameter on `_kixel`-private `push::Switch::attach` and `push::Driver::poll` (exempt from semver). Wire: none.
