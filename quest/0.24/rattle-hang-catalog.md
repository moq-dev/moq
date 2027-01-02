# [M] Consolidate hang catalog validation and frame framing into single-source rattle/hang_catalog

## Goal

Replace the duplicated hand-maintained catalog validation, path/root containment, codec/color/audio-layout/projection/timeline rules, container frame header framing, and viewer health classification across `rs/hang` (`rs/hang/src/{catalog,container/frame.rs,health.rs}`) and `@moq/hang` (`js/hang/src/{catalog,container/format.ts,health.ts}`) with a single proven `#![never_panics]` `#![total]` Rattle core (`rattle/hang_catalog`) compiled to Rust (`mir2rs` + `snek rs materialize`) and `wasm32`/JS (`snek js` `mir2llvm`, ESM top-level `await load()`), preserving published `rs/hang` and `@moq/hang` public APIs (or documenting any breaking `0.24` runtime-floor / API cleanups) and deleting the duplicated validation code.

Non-goals: moving `js/hang`'s `cmaf/` decoder or async `container/consumer.ts` streaming loop into Rattle (playout/jitter belongs to [rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)); changing `moq-hang-05` JSON catalog or frame wire formats; duplicating `rattle/moq_msf` ([rattle-moq-msf.md](/quest/0.23.x/rattle-moq-msf.md)).

## Plan

Planned 2027-01-01 (maintainer, `/quest-plan` vision backlog audit).

### Steps

1. **Build and prove `rattle/hang_catalog` (`<= ~1,200` LOC per crate, split if needed):**
   - Implement `#![never_panics]` `#![total]` Rattle modules covering:
     - Catalog field bounds, version/timescale/window (`start`/`end`) invariants, root-containment path resolution, hex/binary helpers, and priority/mode validation.
     - Audio (`aac`, `opus`, channel layout), video (`av1`, `h264`, `h265`, `vp9`, `color`, `projection`, `stereo`), text, thumbnail, stats, and feedback section validation rules.
     - Hang container frame timestamp/keyframe header encode/decode (`rs/hang/src/container/frame.rs` / `js/hang/src/container/format.ts`) and `health` viewer classification (`rs/hang/src/health.rs` / `js/hang/src/health.ts`).
   - Prove total non-panicking bounds, root-containment safety (no parent-path escape), and frame-header encode/decode round-trip invariants in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/hang` and `js/hang` over and delete duplicated mirrors:**
   - Wire std-only zero-`build-dep` `rs/hang/build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package` for crates.io/offline Nix) and route `rs/hang/src/{catalog,container/frame.rs,health.rs}` through `rattle/hang_catalog`.
   - Wire `snek js` (`mir2llvm` `wasm32` + `"workerd"` static-module export + ESM top-level `await load()`, matching [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)) into `js/hang`, routing `js/hang/src/{catalog,container/format.ts,health.ts}` through `rattle/hang_catalog` and deleting the duplicated TS validation/framing logic.
   - Update `sh/dispatch.d/{rust,js,rattle}.sh` and `quest.toml` inputs, document the proven-vs-tested trust boundary in `rs/hang/README.md` and `js/hang/README.md`, and keep every `rs/hang` (`limits_test.rs`, fuzzers) and `js/hang` (`parity.test.ts`, `fuzz.test.ts`) test green.
3. **Verify:**
   - Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast hang`, `just js fast hang`, `just test interop --changed origin/main`, and `just ci`.

Public API: potentially breaking ESM top-level `await` runtime requirement in `@moq/hang` if not already carrying it in `0.24`; no wire format changes. Wire: none.

## Role

- advice - native Rattle core design, 64-bit MIR proofs, and Rust/`wasm32` cutover

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
