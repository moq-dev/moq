# [L] Make unaccounted producer groups impossible and unify local and relay cache parity

## Goal

A `moq-net` (Rust and `@moq/net`) publisher can never leave groups unaccounted for, and local, cold-relayed, and warmed-relayed readers deliver identical content and gaps regardless of what a copy happens to hold in cache.

Non-goals: removing or restricting `Producer::create_group` (public API stays non-breaking); changing the `moq-lite-07` wire format; changing non-`07` legacy anchor emulation (handled separately by [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md)).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes):

- ✅ Keep `Producer::create_group` and make `handlers == 0` (no `Requests` handle grabbed) immediately resolve any unheld or missing historical key as `NotFound` everywhere identically, while making `append_group` skip from `0` on the first append even if `create_group` ran earlier (rejected: breaking API restricting `Producer` to monotonic `append_group`/`write_frame` only and moving out-of-order creation onto `FillGroups`).
- ✅ Place in `m2` gating [lite07-wire-invariants](/quest/m2/lite07-wire-invariants.md) and [lite07-finalize](/quest/m2/lite07-finalize.md) so formal verification checks the fixed state machine before `lite-07` freezes (rejected: parallel in `m2`; `m3`).
- ✅ Absorb and replace `quest/m1/created-first-group-relay-parity.md` and `quest/m1/relayed-refused-fill-gap.md`, and close [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830) (which left the no-handler case hanging and added legacy `lite-06` `Owed` workarounds).

Caused by:
- [moq-dev/moq#9534](https://github.com/moq-dev/moq/pull/9534) - made only `append_group` skip below the first group while `create_group` left `0..K` unaccounted, causing local vs warmed-relay divergence.
- [moq-dev/moq#9639](https://github.com/moq-dev/moq/pull/9639) - left direct local readers skipping over holes that relayed readers asked a history handler for, and left `handlers == 0` open tracks hanging indefinitely.

Scope and root causes to fix in Rust (`rs/moq-net/src/model/track.rs`, `rs/moq-net/src/model/track/{miss,fill}.rs`, `rs/moq-net/src/model/subscription/window.rs`, `rs/moq-net/src/lite/publisher.rs`) and JS (`js/net/src/track.ts`, `js/net/src/window.ts`, `js/net/src/lite/publisher.ts`):

1. **No `Requests` handle (`handlers == 0`) auto-resolves misses as `NotFound` immediately:**
   - On an open local track with `handlers == 0`, `immediate_misses()` (`miss.rs:2115`) is currently `false`, `miss_grace()` is `Duration::MAX`, and `Misses::judge` parks missing keys in `self.deferred` forever waiting for `fills.has_handlers()` (`miss.rs:1368-1373`). That hangs both direct and relayed readers on ranges before the first group (or any unproduced gap below the live edge).
   - Change `handlers == 0` so any unheld key below the live edge or in an asked historical range resolves immediately as `NotFound` (never deferring for a fill handler the publisher never grabbed). When a publisher grabs `Requests` (`handlers > 0`), every missed key goes to `Requests` for both local and relayed readers, and dropping `FillGroups` (or dropping the last `Requests` handle) resolves unanswered keys as `NotFound`.
2. **`append_group` / `write_frame` always accounts from `0`:**
   - `TrackState::appended()` (`track.rs:2283-2307`) currently computes `from = self.appended.or(first_produced).or(own_0)`, so a `create_group(K)` followed by `append_group(M)` leaves `0..K` unskipped. Skip unproduced keys from `0` on the first append even if `create_group` was called earlier.
3. **Eliminate local vs remote and cache-state divergence:**
   - Remove local-only read bypasses where `TrackState::owed()` (`track.rs:4512`) returns `None` on `!anchors.received()` and `Cursor::passes()` (`track.rs:11896`, `12044`) lets local ordered readers skip over holes and evicted groups that relayed readers report as gaps.
   - Fix warmed vs cold relay parity: when a relay's `SubFillRun` receives `SUBSCRIBE_DROP(NotFound)` upstream, record the drop consistently rather than dropping it via `req.reject(NotFound)` (`fill.rs:1691`), and ensure `Window::found` (a floor-zero empty lookup starts at `time + 1`) and `TrackRun::history_start` (answering a history range at its own start whenever it has drops to name, never empty) match across direct, cold-relay, and warmed-relay readers in Rust and JS.
   - Remove cache-eviction dependence in `Holdings::containing()` (`track.rs:1409`, which falls back to an older cached group when the containing group was evicted and toggles `Unknown` vs `Before` on `lookup.is_empty()`) and `TrackState::reached_end()` (`track.rs:1859`, which shrinks when `newest` is evicted from `lookup`). Only answer from cache when confident the cache proves what upstream would answer; otherwise ask/fill.

Validation:
- Differential tests in Rust and JS comparing direct, cold-relay, and warmed-relay readers (both arrival and ordered, with and without a `Requests` handler, with `create_group`, `append_group`, eviction, and ranges before the first group) asserting identical delivered groups and gaps (coalescing adjacent identical gaps).
- `just check` and `just test interop --all`.

Public API: none (behavior fix making `handlers == 0` immediately report `NotFound` instead of hanging, and aligning local/relay parity). Wire: none (`lite-07` already specifies that a publisher accounts for every start in an asked range; update `drafts/draft-lcurley-moq-lite.md` only if a range-start clarification is needed).

## Related

- [A front's ordered reader reports a drop that lands with the group above it](/quest/m2/front-drop-with-next-group.md) - unblocked once direct and relayed readers report the same gaps
- [Enforce proven lite-07 accounting, unified non-07 wait timer, and sound idle and live-join completion](/quest/m2/moq-net-proven-tail-and-idle.md) - sibling `TrackState` root-cause fix
- [Test an oldest reader behind a relay copy a latest reader filled first](/quest/m4/time-keyed-warmed-relay-test.md) - appended-group parity test
