# [M] Spike: single-source moq-json codec and state machine in Rattle

## Goal

Deliver a measured keep/drop verdict on replacing the hand-maintained Rust (`rs/moq-json`) and TypeScript (`js/json`) JSON-track codecs and state machines with one proven sans-IO Rattle crate (`rattle/moq_json`, ~500-800 LOC) emitting both Rust (`mir2rs`) and JavaScript (`snek js` WasmGC). The spike proves `#![never_panics]`, `#![total]`, duplicate-key refusal, 128-level nesting and 32 MiB frame bounds, and work/memory linear in payload size in 64-bit MIR, passes both `rs/moq-json` and `js/json` conformance vector suites against the single generated core, and measures WasmGC bundle size and encode/decode/merge throughput before committing to any cutover or expanding to `hang`.

Non-goals: cutting shipped `rs/moq-json` or `js/json` over in this spike; tackling `hang` catalog or container wire framing here (deferred to a follow-up if this spike succeeds); changing published Rust or JS public APIs or JSON-track wire formats (`version.json` `phase = "additive"`).

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` rewrite spike audit):

- ✅ Plan as a time-boxed keep/drop evaluation spike in `0.23.x` (rejected: full cutover epic now; holding in `0.24`).
- ✅ Scope narrowly to `moq-json` alone first (~500-800 LOC pure state machine with existing cross-language vectors) for a fast `mir2rs` + `snek js` WasmGC verdict before considering `hang` catalog and container framing (rejected: combining `moq-json` and `hang` into one larger spike).

### Problem baseline (verified on `main`)

`rs/moq-json` (7.5k prod / 11k total LOC) and `js/json` (3.1k prod / 7.6k total LOC), plus `rs/moq-ffi/src/json.rs` (918 LOC), hand-mirror identical sans-IO JSON-track semantics: snapshot/window/stream diffing, RFC 7396 merge-patch application, strict duplicate-key/depth/double-range/byte limits, rollover, and lost-group rejoin (e.g. `#14763` had to be implemented and vector-tested in both languages). Meanwhile `#14820` already hid Zod internals behind opaque JS schemas, and [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md) targets `mir2rs` + `snek js` WasmGC (with a pure-TS contingency if `snek js` lags `0.23.0`).

### What to prototype and measure

1. **Isolated sans-IO Rattle core (`rattle/moq_json`, ~500-800 LOC):**
   - Implement the pure snapshot, window, and stream diff/merge/codec/rollover state machines (`diff`, `merge`, `limits`, `snapshot`, `window`, `stream`) as a single-owner `#![never_panics]` `#![total]` Rattle crate with zero transport/I/O dependencies.
   - Prove in 64-bit Rattle MIR: `#![never_panics]`, `#![total]`, duplicate-key refusal, 128-level nesting limit, IEEE-754 finite double-range validation, 32 MiB frame limit, work and memory linear in payload size, and lossless snapshot/window rollover invariants. Do **not** add a new cap on distinct keys per object (neither shipped `rs/moq-json` nor `js/json` imposes one, so adding one would silently change the accepted format).
   - Document the proven-vs-tested trust boundary explicitly (64-bit MIR proven; `mir2rs`, `snek js`, and host JSON boundary adapters tested).
2. **Dual-target parity and performance evaluation:**
   - **If `cutover-js.md` took the pure-TS contingency** (so no `snek js` WasmGC packaging pipeline exists in `rattle/` yet): do not build WasmGC packaging from scratch inside this spike; either park the JS half behind `snek js` availability or record a Rust-only verdict and file the JS evaluation as a follow-up.
   - Compile via both `mir2rs` and `snek js` (WasmGC, when available) and run the existing `rs/moq-json` and `js/json` vector, property, and lost-group test suites against the single core.
   - Measure:
     - Gzipped/brotli WasmGC bundle size delta for `@moq/json` (and whether shared WasmGC runtime overhead amortizes cleanly alongside `@moq/net` if `cutover-js.md` shipped WasmGC).
     - Encode, diff, merge, and decode throughput vs current Rust (`serde_json`) and JS (TypeScript + Zod) implementations, noting JS <-> Wasm string/object boundary marshaling costs explicitly.
     - Estimated net LOC deleted across `rs/moq-json` and `js/json`.
3. **Keep/drop verdict and closeout:**
   - Record a clear **keep** or **drop** verdict in the PR body, explicitly noting whether JS <-> Wasm JSON marshaling cost makes Rattle a net win for JSON-heavy tracks (which also informs whether `hang` catalog/framing should follow).
   - Do not merge prototype edits into shipped `rs/moq-json` or `js/json` in this quest: land only the verdict (deleting this quest) and, on a **keep** verdict, file follow-up GitHub issue(s) for the `rs/moq-json` / `js/json` cutover (and optionally a `hang` follow-up spike).

Public API: none (spike). Wire: none.

## Related

- [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) - establishes the `mir2rs` + `snek js` WasmGC pipeline in `moq-dev/moq`
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - precedent single-source Rattle Rust + WasmGC graduation
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - parallel native Rattle sans-IO track

## Hosts

- linux - proving Rattle MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
