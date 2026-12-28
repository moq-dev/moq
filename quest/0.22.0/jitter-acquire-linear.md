# [S] Make jitter buffer clock-acquisition polls sub-linear in held frames

## Goal

Eliminate per-poll O(n) scans of `Acquire::frames` during jitter-buffer clock acquisition (`Acquire::freshest`, `Acquire::end`, and `Engine::ends` for `Opened::Lag`) in `rs/moq-mux/src/jitter.rs` while preserving exact anchor, deadline, and tie-breaking semantics, verified by differential tests and 5k/20k burst scaling tests.

## Plan

Found during [moq-dev/moq#14631](https://github.com/moq-dev/moq/pull/14631): while `MAX_BYTES` (`32 * 1024 * 1024`, `rs/moq-mux/src/jitter.rs:33`) and `Arrival::cost` (`rs/moq-mux/src/jitter.rs:559-561`) bound held bytes per track, bursts of small frames (e.g. private PES frames in an MPEG-TS export with a 1 s delay) can accumulate 5k-20k frames before the clock is set, making one-poll-per-frame reads O(n^2) (5k frames: 2.5 s, 10k: 9.6 s, 20k: 38 s in debug).

Every per-poll (and per-push) linear scan of `Acquire::frames` must be eliminated; fixing `Acquire::freshest` alone is insufficient:

1. **`Acquire::fresh` / `Acquire::freshest`** (`rs/moq-mux/src/jitter.rs:1001-1018`): currently scans `self.frames` and rebuilds a `BTreeMap` on every poll. Maintain each track's freshest frame candidate incrementally in `Acquire::tracks` (`Held`, lines 987-995) as frames arrive in `Engine::hold` (`rs/moq-mux/src/jitter.rs:1779-1815`), so `fresh()` inspects only the held tracks (`O(T)` instead of `O(N)`) with identical tie-breaking (`behind(frame) < behind(best)` on per-track update, and `max_by_key` over `BTreeMap` track order for `fresh()`).
2. **`Acquire::end`** (`rs/moq-mux/src/jitter.rs:1117-1129`, called via `Engine::acquired_by` at lines 2454-2462 and `Engine::ends` at lines 2518-2520): rescans `self.frames` on every poll to compute `min(due(frame) where due(frame) >= frame.read)`. Replace the per-poll scan with an incremental or sub-linear structure updated on push (e.g., keying/indexing frames by `behind = since(since, read) - decode.as_nanos()` or maintaining a prefix-minimum envelope so the minimum qualifying `due(frame)` is queried in O(log n) or O(1), while matching `offset(fresh.read.saturating_add(delay), frame.decode - fresh.decode)` overflow and saturation edge cases bit-for-bit).
3. **`Engine::ends` for `Opened::Lag(_)`** (`rs/moq-mux/src/jitter.rs:2508-2520`): rescans `acquire.frames` on every poll to find the minimum `(self.deadline(&clock, frame.decode).max(frame.deadline_floor)).filter(|due| *due >= frame.arrived)`. Note that while one track holds `Opened::Lag(_)`, an on-time sibling track bypasses the hold and can call `self.steer(...)` (`rs/moq-mux/src/jitter.rs:1605-1606`, mutating `self.clock`'s `anchor`, `base`, and `drift` from line 2125 onward), which changes every held frame's due time and whether `due >= frame.arrived`. Key the cached minimum to the clock (`anchor`, `base`, `drift`) and recompute it only when `steer` changes the clock (or index held frames by decode time and query with the current clock) so ordinary polls remain O(1) / O(log n) without going stale on steering.
4. **`Engine::moved` provisional lookup** (`rs/moq-mux/src/jitter.rs:1702-1708`): also checks `acquire.frames.iter().rev().find(|(held, _)| held == key)` during `Opened::Lag(_)`. Record `arrived: Instant` on `Held` alongside `decode: Decode` (lines 987-995) so this lookup is O(1) instead of scanning `acquire.frames` on every push.

Constraints:

- Keep the existing per-track byte budget (`MAX_BYTES` / `Arrival::cost`) intact; do **not** hard-cap `Acquire::frames.len()` arbitrarily.
- Preserve exact anchor selection, deadline computation, `deadline_floor`, saturating/overflow behavior, and tie-breaking semantics. Confirm no other per-poll or per-push linear scan over `Acquire::frames` remains (`Acquire::judge` runs only when the hold deadline fires).

Validation:

- Add a differential test comparing the incremental implementation against the full-scan reference semantics across randomized multi-track arrivals, equal-`behind` ties, `Opened::Start`/`Move`/`Lag`, mid-hold clock steering from a co-occurring on-time track during `Opened::Lag`, `deadline_floor`, and boundary timestamps.
- Add 5,000- and 20,000-frame burst scaling tests (polling after each push, covering both initial acquisition and `Opened::Lag`) verifying sub-quadratic runtime and bounded memory under `MAX_BYTES`.
- Run `just rs fast moq-mux jitter`.

Public API: none. Wire: none.

## Closes

- [#14642](https://github.com/moq-dev/moq/issues/14642)
