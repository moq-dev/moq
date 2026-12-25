# [M] Default JSON snapshot max_size to 32 MiB and enforce size check incrementally in moq-json and @moq/json

## Goal

Bound Rust, JS, FFI, and C JSON snapshot consumers by default at the producer's `MAX_GROUP_BYTES` ceiling (`32 MiB`) so incremental deltas cannot grow subscriber memory without bound while preserving compatibility with every valid `0.22.0` snapshot, and eliminate the redundant per-delta full-document re-serialization during `max_size`/`maxSize` enforcement (plus per-delta root shallow-copying in JS `Decoder`) so `Decoder::push` and `latest()` size-checking runs in $O(\text{delta})$ rather than re-serializing the full document on every frame.

Non-goals: adding new fields to `moq-ffi` `uniffi::Record` structs or changing `libmoq` C function signatures in `0.22.x` (tracked for `0.23` in [Expose JSON consumer max_size limits in moq-ffi and libmoq](/quest/0.23/ffi-json-consumer-max-size.md)), changing the single-pass order-preserving `object.retain` in `rs/moq-json/src/merge.rs:129` (kept intentionally from `#13733`), or changing the per-yielded-state deserialization (`T` in Rust) / `structuredClone` (JS) cost of `next()`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` and review): ✅ default `moq-json` and `@moq/json` snapshot consumer `max_size`/`maxSize` to `32 MiB` (matching `MAX_GROUP_BYTES` at `rs/moq-json/src/lib.rs:71` so zero valid `0.22.0` FFI/C snapshots silently break on patch upgrade while closing unbounded delta growth) and compute the size budget incrementally during merge-patch in `0.22.0`, deferring explicit FFI/C override fields to `0.23` (rejected: `4 MiB` default in `0.22.0` without FFI overrides; additive `0.22.x` FFI shims; leaving default unbounded until `0.23`).

Verified state on `main` (`ca356acb19`):
- `rs/moq-json/src/lib.rs:71` defines `MAX_GROUP_BYTES = 32 * 1024 * 1024` (32 MiB) as the producer's group ceiling.
- `rs/moq-json/src/snapshot/consumer.rs:16-24` and `rs/moq-json/src/snapshot/decoder.rs:31-113`: `Config::default().max_size` is `None` (unbounded growth across sequential deltas). When `max_size` is set, every delta frame runs `serde_json::to_writer(Budget(limit), self.current.as_ref().unwrap())`, re-serializing the entire accumulated JSON document on every frame.
- `rs/moq-json/src/merge.rs:125-129`: `object.retain` is deliberately used instead of `Map::remove` (which swap-removes under `preserve_order`, scrambling order) or `shift_remove` (quadratic on many-key deletions) per commit `c5aab39664` (`#13733`). Do NOT replace `retain`.
- `js/json/src/snapshot/decoder.ts:71` and `js/json/src/snapshot/consumer.ts:346-352`: `#maxSize` defaults to `undefined`, and when set, every delta runs `utf8.encode(JSON.stringify(value)).byteLength` (allocating two full-document copies per delta), and `merge` in `js/json/src/diff.ts` shallow-copies touched objects on every delta even when `latest()` skips intermediate frames.

Implementation:
- **Finite default (`32 MiB`) in Rust and JS**:
  - Set `Config::default().max_size` to `Some(crate::MAX_GROUP_BYTES as usize)` (`32 MiB`) in `rs/moq-json/src/snapshot/consumer.rs` and mirror `DEFAULT_MAX_SIZE = 32 * 1024 * 1024` in `js/json/src/snapshot/consumer.ts` / `decoder.ts` (keeping `max_size: Option<usize>` in Rust so callers can still opt into `None` or a tighter limit without breaking `just api-diff --deny`). Update doc comments in both crates.
- **Incremental byte-size accounting in Rust (`rs/moq-json/src/snapshot/decoder.rs`, `rs/moq-json/src/merge.rs`)**:
  - Measure the exact compact JSON UTF-8 byte length of the initial snapshot once on group start (using a counting writer with no allocation).
  - Track the signed byte delta (`isize`) as `merge` inserts, replaces, or deletes keys/values (computing compact JSON byte length only for touched/replaced/removed subtrees and delimiter/key overhead, while keeping the existing single-pass `object.retain` for order-preserving deletions).
  - Check the updated total against `max_size` without running `serde_json::to_writer` over untouched siblings.
- **Incremental byte-size accounting + in-place decoder merge in JS (`js/json/src/snapshot/decoder.ts`, `js/json/src/diff.ts`)**:
  - Mirror exact incremental UTF-8 compact-JSON byte accounting inside `Decoder`'s merge path so `#checkValue` does not call `utf8.encode(JSON.stringify(value))` on every delta.
  - Perform in-place object mutation inside `Decoder`'s private accumulated state (since `decode()` already returns a `structuredClone` copy to callers), eliminating per-delta root/parent object shallow-copying during `push()` / `latest()` catch-up while keeping public `diff.merge` immutable if callers rely on immutability.
  - Document clearly that `Decoder::push` and `Consumer::latest()` skip intermediate frames without re-serializing or cloning the full state, whereas `Consumer::next()` still deserializes `T` (Rust) or `structuredClone`s the state (JS) for each yielded update.

Verification:
- Differential/property tests in both `rs/moq-json` and `js/json` verifying incremental byte size equals exact compact-JSON UTF-8 length (`serde_json::to_vec(value).len()` / `utf8.encode(JSON.stringify(value)).byteLength`) across randomized merge-patch sequences (nested objects, empty objects, key deletions, array replacements, unicode/escaped strings), keeping `deletion_preserves_remaining_member_order` and `a_patch_deletes_many_members_in_one_pass` green.
- Regression tests confirming:
  - Default `Consumer` rejects incremental delta growth past `32 MiB` without configuring `max_size`.
  - Pushing thousands of tiny deltas onto a ~1 MiB snapshot through `Decoder::push` (and reading the final state once via `decode()` / `latest()`) avoids full-document re-serialization per delta.
- Run `quest gate cargo test -p moq-json -p moq-ffi`, `quest gate just js test`, and `quest gate just api-diff --deny --changed=origin/main`.

Public API: behavior default change only (`max_size` default `None` -> `Some(32 MiB)`, matching `MAX_GROUP_BYTES` and still overridable to `None`; no signature breaks). Wire: none.

## Related

- [Expose JSON consumer max_size limits in moq-ffi and libmoq](/quest/0.23/ffi-json-consumer-max-size.md) - `0.23` FFI/C explicit override API
