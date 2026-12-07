# [M] Keep moq-net's model in rust2-ts's subset

## Goal

moq-net's model, and the kio (clock included) code it calls, stay inside the
subset [rust2-ts](https://github.com/kixel-ai/rust2/blob/main/ts/README.md) translates,
so the [source-translator route](/quest/m5/rs2ts-js.md) can be measured on the model
with no hand-written stand-ins for moq's own logic.

## Plan

[moq-dev/moq#10624](https://github.com/moq-dev/moq/pull/10624) landed everything but
kio's lock-free `log`: ids in place of address keys, `ptr::eq` for `FrameContent`, the
safe `[Option<Frame>; 8]` frame batch, and std-backed `Ordered` and `Slots` in place of
`hashlink` and the listing's `slab`. `frame.rs`'s `Segment` stays `unsafe` for rust2-ts to
translate as it is. `group::Expiry` stays a trait object, which rust2-ts translates as
`Arc<dyn Trait>`: as an enum, proving `Send` for every crate using the model overflowed
rustc's recursion limit. What remains is the log.

Standing decisions:

- Decided with the rust2 maintainer on 2026-10-27 and 2026-11-07, in
  [rust2's model epic](https://github.com/kixel-ai/rust2/blob/main/quest/m2/ts-model/README.md):
  rust2-ts stays general and refuses `unsafe` needing a new pointer form, so the change is
  made here; ✅ no `cfg(rust2_ts)` twins, the same code in native and translated builds
  (rejected: twins until rust2-ts translates the `unsafe`).
- Decided 2026-12-04 (maintainer, [moq-dev/moq#10624](https://github.com/moq-dev/moq/pull/10624#issuecomment-7431126884)):
  ✅ kio's lock-free `log` gets a better safe design, landed only within noise of the
  current log (rejected: the measured `RwLock` + `Arc` log; mapping `kio::log` in
  rust2-ts).
- Decided 2026-12-05 (maintainer, [moq-dev/moq#10624](https://github.com/moq-dev/moq/pull/10624)):
  ✅ land #10624 without a safe log, keep the current lock-free log, and keep the safe
  log open here (rejected: taking candidate B now, at 5 to 12% slower group writes and up
  to 64 frames per group held past eviction; trying B with 8-slot segments first).
- Decided 2026-12-06 (maintainer, [moq-dev/moq#10624](https://github.com/moq-dev/moq/pull/10624#issuecomment-7461348908)):
  ✅ keep `group::Expiry` behind a dyn boundary, so no crate needs a raised
  `recursion_limit` (rejected: raising `#![recursion_limit]` in moq-hls and the other
  overflowing crates; `/quest-advice`).

Candidates measured in #10624 against the current log, natively on a shared Windows host
(noise about ±5%, up to ±12%). Each keeps the log's API: `Arc` segments of write-once
`OnceLock` slots, doubling from 1 to 64, published through an atomic `end`, with the
oldest segment behind a `Mutex<Weak>`. Candidate B's source is on
[`rs2ts-safe-log-candidate`](https://github.com/moq-dev/moq/commit/eb041b0a88caf0b4ed491cb1c92df5906ff989b0)
(`STRONG_HINT` false gives A); it doesn't port the log's tests or Verus proof.

- A, `Weak` hint (a reader upgrades a `Weak` to its last segment once per `Read`):
  `group_write_frames` 8 to 23% slower; `group_read_frames` 15 to 25% slower on 4- and
  5-frame groups, up to 18% faster on 8192; `group_contended/burst_8/threads_4/16` +25%;
  `contended_log_lockfree/threads_4/4096` +21%.
- B, strong hint (a reader keeps its last segment between reads): `group_write_frames`
  5 to 12% slower on every write bench; `group_read_frames` up to 17% faster;
  `group_contended` and `group_stream_read` within noise except the 4-thread, 16-frame
  cases (+6 to 8%); `contended_log_lockfree` up to 29% faster.
- A2 and B2, one allocation per segment (slots unsized from a fixed array): writes 8 to
  12% slower for both.

What a design must beat:

- Every candidate pays about 5% or more on writes in `OnceLock::set`, std's only safe
  write-once cell.
- Every candidate frees an evicted entry only when its whole segment drops, so up to 63
  evicted frames' payloads outlive `trim`'s `MAX_CACHE_BYTES` bound per group; under B an
  idle (congested) reader also pins its segment's entries. The current log frees evicted
  entries whatever readers do.
- Unmeasured: B with 8-slot segments, which bounds the memory held past eviction to 8
  frames at more allocation on writes.

Landing a safe log deletes the log's `unsafe`, its Verus proof, `crossbeam-epoch`, and
Miri's epoch pass.

Public API: none.
