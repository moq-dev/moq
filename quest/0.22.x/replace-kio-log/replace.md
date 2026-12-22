# [L] Switch moq-net group frame storage off kio::log and deprecate kio::log

## Goal

Replace `kio::log::Writer<Entry>` / `kio::log::Reader<Entry>` in `rs/moq-net/src/model/group.rs` (and `prefetch.rs`, `pace.rs`) with an inline first frame plus fixed segments behind one `RwLock`, and mark `kio::log` `#[deprecated]` for deletion in `0.23`, eliminating per-group `kio::log` and `crossbeam_epoch` heap/flush overhead on `moq-net`'s hot path without regressing 16-worker fanout.

Non-goals: removing the public `kio::log` module from `kio` while `version.json` `phase = "additive"` (owned by [0.23](/quest/0.23/delete-kio-log.md)); changing wire formats or `moq-net` public APIs.

## Plan

### Storage

Chosen by the measurements below. All of it is private to `moq-net` and has no `unsafe`:

- One `RwLock` holds the base index, `Option<Entry>` for the first frame, and a list of segments. It lives in the group's existing `Arc<Pace>`, which its writer and every cursor already share, so a one-frame group allocates no storage.
- Segments hold 4, 8, 16, 32, then 64 entries each. A segment's buffer never grows. Eviction drops a segment's entries in place and frees the segment once all of them are gone.
- Only the writer takes the write lock, and only under the group's write guard. So a state-side read under any group guard never meets a waiting writer, and holding several read guards at once cannot deadlock.
- A cursor takes the read lock once per prefetch batch and holds nothing between batches.
- The writer mirrors the base, the end, and each segment's capacity and end, so accounting takes no lock. Keep the summed capacity cached: summing segments on every write is quadratic and timed out three tests.
- Allocate a new segment before taking the write lock, and drop evicted entries after releasing it, partly evicted segments included (the prototype dropped those under the lock).

Rejected:

- Everything under the group's lock (inline first frame plus `VecDeque`): cheapest on one thread, but 16-thread reads cost 69% to 112% more.
- One growing `VecDeque<Entry>` behind the `RwLock`: doubling near the 32 MiB tail cap charges the empty slots, so the group sheds to 16.8 MB. `frames_shed_only_what_a_growing_log_needs` catches it.
- `Arc` chunks of `OnceLock` slots: 0.8% to 1.4% more instructions than `kio::log` at 64 frames per group, 18% to 68% slower on 4 threads, and a partly evicted chunk has to be copied to drop its frames.
- The `RwLock` on its own cache line: no measurable gain, and larger groups.

### Steps

1. Implement the storage as a submodule of `rs/moq-net/src/model/group.rs`. Derive `CACHE_OVERHEAD`, `admit`, `Entry::cost`, and `Pace::snapshot` from its own `HEAP` (zero, since the first slot sits inside `Pace`), `SEGMENT_HEAP`, and `ENTRY_HEAP`. Reserve before trimming in every build, and drop the `feature = "unsafe"` split that only the two `kio::log` backends needed.
2. Verify all `moq-net` cache-pool accounting invariants, eviction/shedding tests, `warm` head tests, and `klaw` / Verus pool proofs remain green.
3. Mark `pub mod log` in `rs/kio/src/lib.rs` `#[deprecated(note = "...")]` (strictly additive so `just api-diff --deny` passes in `0.22.x`), and update the `unsafe` feature comment in `rs/moq-net/Cargo.toml`.
4. Update [SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) to remove its `kio::log` reference in favor of its own track-level ring design.
5. Re-run `session_group_open`, `group_contended`, and `session_fanout_threads`, and `just bench-profile instructions` on `chat`, `fanout`, `video`, and `fanout-heavy` with 60-frame groups at 1, 4, and 16 workers, and record the numbers in the PR `## Validation`. Run `just bench-profile lock` on a quiet x86 host with `kernel.perf_event_paranoid=-1`, which the spike could not: perf refuses it on this arm64 CPU, and the reachable x86 hosts set 1.

### Measurements

Measured 2026-12-21 on `azure-arm` (64-core Neoverse-V3, shared, load 13 to 23) against `main` at [6ab68cfb83](https://github.com/moq-dev/moq/commit/6ab68cfb83a5a3f5cd25a007054c67795bdf624b), prototypes built from it. The prototype passed all 4,445 `moq-net` library tests with all features. Changes are the prototype against `main`.

`session_group_open`, timed, per delivered frame. Instructions (`instructions:u`) and allocations are counts. Wall is the median paired change of 16 interleaved rounds:

| viewers | frames per group | instructions | allocations | allocated bytes | wall |
|---|---|---|---|---|---|
| 1 | 1 | 323,814 to 318,148 (-1.7%) | 109.1 to 103.1 | 20,986 to 16,730 (-20%) | -0.9% |
| 1 | 64 | 55,821 to 55,939 (+0.2%) | 13.9 to 13.8 | 1,444 to 1,378 (-5%) | -0.2% |
| 16 | 1 | 266,504 to 263,217 (-1.2%) | 93.6 to 90.4 | 16,480 to 14,174 (-14%) | -8.8% |
| 16 | 64 | 50,449 to 50,320 (-0.3%) | 12.7 to 12.6 | 1,173 to 1,136 (-3%) | -0.7% |

Threaded reads, wall clock only, median paired change (12 rounds for `group_contended`, 24 at 1,024 subscribed readers, 16 for `session_fanout_threads`):

| benchmark | 1 thread | 4 threads | 16 threads |
|---|---|---|---|
| `group_contended` subscribed, 1 frame per wake, 256 readers | -5.7% | -6.7% | -3.2% |
| `group_contended` subscribed, 8 frames per wake, 256 readers | -4.7% | -3.5% | +3.3% (within noise) |
| `group_contended` subscribed, 1 frame per wake, 1,024 readers | -13.2% | -8.1% | +1.8% (within noise) |
| `group_contended` subscribed, 8 frames per wake, 1,024 readers | -5.0% | +1.4% (within noise) | +1.1% (within noise) |
| `group_contended` bare, 1 frame per wake, 256 readers | -11.9% | +13.5% (within noise) | +10.4% |
| `group_contended` bare, 1 frame per wake, 1,024 readers | -13.8% | +28.7% | +16.0% |
| `group_contended` bare, 8 frames per wake, 1,024 readers | -9.0% | -3.7% (within noise) | +0.2% (within noise) |
| `session_fanout_threads`, lite-07 | -0.9% (within noise) | - | -2.8% |
| `session_fanout_threads`, lite-06 | +3.4% | - | -0.9% (within noise) |

Bare readers do nothing but read one shared group, so they bound the lock's cost. The regression is gone once each reader holds a subscription, as a relay's do.

Relay over QUIC on `tokio-workers`, thousands of instructions per delivered frame (user and kernel counts, median [range] of 3 rotated rounds, 5 for `fanout-heavy`, no groups lost):

| workload | workers | `main` | prototype | change |
|---|---|---|---|---|
| `chat` | 1 | 170.0 [159.8-181.0] | 177.7 [166.8-189.9] | inconclusive, the one worker was saturated |
| `chat` | 4 | 180.9 [180.9-181.2] | 181.2 [157.4-181.7] | +0.2% |
| `chat` | 16 | 258.7 [257.7-262.1] | 257.6 [144.8-261.1] | -0.4% |
| `fanout` | 1 | 168.5 [167.9-168.7] | 169.1 [167.9-169.4] | +0.4% |
| `fanout` | 4 | 188.0 [187.8-188.5] | 186.6 [186.4-189.5] | -0.7% |
| `fanout` | 16 | 276.2 [231.3-277.2] | 277.5 [241.8-285.5] | +0.5% |
| `video` | 1 | 86.3 [85.4-88.3] | 87.7 [85.7-89.6] | +1.6% |
| `video` | 4 | 101.7 [97.5-107.8] | 103.6 [103.2-106.8] | +1.9% |
| `video` | 16 | 116.2 [112.3-125.3] | 111.5 [106.1-115.7] | -4.0% |
| `fanout-heavy`, 60-frame groups | 4 | 72.5 [71.1-72.7] | 72.3 [71.8-72.6] | -0.3% |
| `fanout-heavy`, 60-frame groups | 16 | 123.8 [103.9-132.9] | 122.3 [115.8-133.5] | -1.2% |

The last workload is the contention case: 256 viewers of one broadcast read the same live group (`fanout-heavy.toml` with `group_size = 59`). It ran at a host load of 7 to 19, quiet enough to compare cycles: 51.8k to 47.3k per frame at 4 workers and 94.8k to 97.5k at 16, with overlapping ranges.

Every range overlaps, so the relay shows neither a gain nor a regression in the shapes measured: group-open storage is too small a share of a relayed frame to see here. Cycles for `chat`, `fanout`, and `video` are inconclusive, since host load moved the same binary by up to 2.3x between rounds.

Public API: additive deprecation of `kio::log` only; no `moq-net` API changes. Wire: none.
