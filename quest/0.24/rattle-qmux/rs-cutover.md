# [M] Cut rs/qmux over to rattle/qmux and delete hand-written kuic::connection::mux

## Goal

Cut `rs/qmux` (and `rs/moq-tokio` / `rs/moq-uring` QMux integration) over to the proven single-source `rattle/qmux` core via `snek rs emit` / `snek rs materialize` (matching [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)), preserve `rs/qmux`'s public API and frozen `qmux-00`/`01`/`02` wire behavior, and delete the superseded hand-written `rs/kuic/src/connection/mux/*` engine so Rust and JS execute the exact same proven Rattle QMux core.

Non-goals: cutting `js/qmux` over (handled in [js-cutover.md](/quest/0.24/rattle-qmux/js-cutover.md)); changing QUIC-specific `rs/kuic` recovery, crypto, or congestion control; breaking QMux wire formats.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit & PR review): ✅ retire `rs/kuic/src/connection/mux/*` onto `rattle/qmux` alongside [js-cutover.md](/quest/0.24/rattle-qmux/js-cutover.md) so `rattle/qmux` is genuinely single-source across Rust and JS with zero coexisting hand-written QMux engine (rejected: keeping `kuic::connection::mux` in Rust alongside a Rattle JS core).

### Steps

1. **Wire `snek rs emit` & self-contained packaging in `rs/qmux`:**
   - Reuse the std-only zero-`build-dep` `build.rs` pattern (`src/generated/` under `rattle_packaged`, registered in `snek rs materialize` and `snek rs verify-package` in `rs/manual.just` and release workflows).
2. **Swap `rs/qmux` onto `rattle/qmux` and delete `rs/kuic/src/connection/mux/*`:**
   - Supersedes the QMux-inside-`kuic` placement in [qmux-kuic-core.md](/quest/0.23.x/qmux-kuic-core.md) and [quic-sansio-driver.md](/quest/0.23.x/quic-sansio-driver.md): `rs/kuic` keeps the QUIC engine (and shared timer/param abstractions for QUIC) while QMux protocol state moves to single-source `rattle/qmux` across both Rust and JS.
   - Keep `rs/qmux`'s public `Session`/`Stream`/transport driver APIs and `qmux-00`/`01`/`02` compatibility intact (`just api-diff --deny` unless `0.24` opens a breaking phase for removing `kuic::connection::mux` internals); Rust gains the `qmux-00..02` legacy zero-`final_size` `RESET_STREAM` tolerance from `rattle/qmux` (matching `js/qmux`).
   - Delete `rs/kuic/src/connection/mux/*`, move `rs/kuic/benches/mux.rs` into `rs/qmux/benches/mux.rs` comparing before/after instruction/throughput counts (verifying no regression), and migrate any `kuic::mux` fuzz targets (`mux_wire`, `qmux`) and `klaw` driver tests onto `rs/qmux` / `rattle/qmux`.
3. **Verify:**
   - Run `snek prove --check`, `snek rs verify-package`, `just rs fast qmux`, `just rs fast kuic`, before/after `mux` bench comparison, `just test interop --all`, and `just ci`.

Public API: none on `rs/qmux` (internal `kuic::connection::mux` retirement). Wire: none.

## Role

- advice - native Rattle cutover and `snek` packaging integration

## Required

- [Build and prove rattle/qmux sans-IO core in Rattle MIR](/quest/0.24/rattle-qmux/core.md) - provides the proved Rattle core this cutover consumes

## Related

- [Cut js/qmux over to rattle/qmux wasm32 and delete hand-written TypeScript protocol mirror](/quest/0.24/rattle-qmux/js-cutover.md) - JS counterpart completing single-source QMux
- [Consolidate QMux and kuic state machines and verify them](/quest/0.24/qmux-consolidation/README.md) - earlier Rust QMux consolidation epic

## Hosts

- linux - `snek prove --check`, `snek rs verify-package`, and full interop verification run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
