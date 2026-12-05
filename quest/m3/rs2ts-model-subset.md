# [M] Keep moq-net's model in rust2-ts's subset

## Goal

moq-net's model, and the kio (clock included) code it calls, stay inside the
subset [rust2-ts](https://github.com/kixel-ai/rust2/blob/main/ts/README.md) translates,
so the [source-translator route](/quest/m5/rs2ts-js.md) can be measured on the model
with no hand-written stand-ins for moq's own logic.

## Plan

Decided 2026-12-04 (maintainer, `/quest-run`): ✅ moved from `m5` to `m3` and started
now, because rust2's model epic is blocked until this lands (rejected: splitting out only
the explicit ids; leaving it blocked in `m5`). This supersedes the 2026-10-27 wait for
rust2's epic to reach the model.

Decided with the rust2 maintainer on 2026-10-27, from a census of the model in
[rust2's model epic](https://github.com/kixel-ai/rust2/blob/main/quest/m2/ts-model/README.md):
rust2-ts stays general, translating safe dependencies from source and refusing `unsafe`
and trait objects, so the moq-specific changes are made here. None of these changes
behavior.

- `Track` takes a unique id at construction, a `u64` from a counter, and keys `cache.rs`'s
  deadlines by it in place of its address (`Arc::as_ptr(..) as usize`). `FrameContent`'s
  `Drop` matches its row in `frame.rs`'s per-group frames with `ptr::eq` against the row's
  weak handle instead of `ptr::from_ref(self) as usize`. rust2-ts refuses every address
  read, while `ptr::eq` and `Arc::ptr_eq` translate.
- The internal `unsafe`: `model/group.rs`'s `MaybeUninit` frame ring, `NonNull` in
  `track.rs` and `track/demand/ranges.rs`, `frame.rs`'s `Segment`, and kio's lock-free
  `log`. Each is either rewritten in safe Rust for both builds, at measured native cost, or
  left for rust2-ts to translate as is where its
  [unsafe policy](https://github.com/kixel-ai/rust2/blob/main/quest/m3/README.md) allows,
  which refuses any `unsafe` needing a new pointer form.
- `group.rs`'s `dyn Expiry` becomes an enum of its two implementations.
- Drop `hashlink` and `slab` from the model's path where a std type does the
  job at measured cost, or bind them to hand-written TS through rust2-ts's config.
  `smallvec` stays: rust2-ts maps it into its runtime instead
  ([rust2's smallvec quest](https://github.com/kixel-ai/rust2/blob/main/quest/m2/ts-model/smallvec.md),
  decided with the rust2 maintainer on 2026-11-07).

Decided with the rust2 maintainer on 2026-11-07, in
[rust2's model epic](https://github.com/kixel-ai/rust2/blob/main/quest/m2/ts-model/README.md),
after rust2-ts's designs for addresses as identity
([kixel-ai/rust2#596](https://github.com/kixel-ai/rust2/pull/596)) kept leaking:

- ✅ Explicit ids for the two address keys, the same in both builds (rejected: a
  `cfg(rust2_ts)` twin; rust2-ts translating `Arc` addresses).
- ✅ No `cfg(rust2_ts)` twins anywhere: every change here is the same in native and
  translated builds (rejected: twins until rust2-ts translates the `unsafe`).
- ✅ Whether each `unsafe` item is rewritten or waits on rust2-ts is decided per item when
  this quest starts (rejected: deciding now).

Decided 2026-12-04 (maintainer, [moq-dev/moq#10624](https://github.com/moq-dev/moq/pull/10624#issuecomment-7431126884)),
per item:

- ✅ The group reader's `MaybeUninit` frame batch becomes safe `[Option<Frame>; 8]`
  slots, which measured faster (rejected: waiting for rust2-ts).
- ✅ `frame.rs`'s `Segment` stays `unsafe` for rust2-ts to translate as it is (rejected:
  prototyping a safe version, which adds a copy or a lock to streaming reads).
- ✅ `hashlink` and the listing's `slab` give way to std-backed `Ordered` and `Slots`,
  accepting 3 to 16% on listing and announce control paths (rejected: mapping both crates
  in rust2-ts).
- ✅ kio's lock-free `log` gets a better safe design, landed only within noise of the
  current log (rejected: the measured `RwLock` + `Arc` log; mapping `kio::log` in
  rust2-ts). Open: no safe candidate measured within noise yet; see the PR's `## Waiting`.

Public API: none.
