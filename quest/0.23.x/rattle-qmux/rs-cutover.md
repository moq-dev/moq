# [M] Cut rs/qmux over to rattle/qmux and deprecate kuic::connection::mux

## Goal

Cut `rs/qmux` (and `rs/moq-tokio` / `rs/moq-uring` QMux integration) over to the proven single-source `rattle/qmux` core via `snek rs emit` / `snek rs materialize` (matching [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)), preserve `rs/qmux`'s and `rs/kuic`'s published `0.23.x` public APIs (`just api-diff --deny`) and frozen `qmux-00`/`01`/`02` wire behavior, and mark `rs/kuic`'s superseded `pub mod mux` (`rs/kuic/src/connection/mod.rs:59`) `#[deprecated]` for deletion in `0.24` ([kuic-delete-deprecated-mux.md](/quest/0.24/kuic-delete-deprecated-mux.md)) so Rust and JS execute the exact same proven Rattle QMux core.

Non-goals: cutting `js/qmux` over (handled in [js-cutover.md](/quest/0.23.x/rattle-qmux/js-cutover.md)); removing `pub mod mux` from published `kuic` during `0.23.x` `phase = "additive"` (handled in [kuic-delete-deprecated-mux.md](/quest/0.24/kuic-delete-deprecated-mux.md)); changing QUIC-specific `rs/kuic` recovery, crypto, or congestion control; breaking QMux wire formats.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit & PR review): ✅ retire `rs/kuic/src/connection/mux/*` onto `rattle/qmux` alongside [js-cutover.md](/quest/0.23.x/rattle-qmux/js-cutover.md) so `rattle/qmux` is genuinely single-source across Rust and JS with zero coexisting hand-written QMux engine (rejected: keeping `kuic::connection::mux` in Rust alongside a Rattle JS core).

Updated 2027-01-01 (maintainer, `/quest-plan` vision backlog audit): ✅ promote this cutover to `0.23.x` while keeping it strictly additive (`just api-diff --deny` passes because `rs/kuic/src/connection/mod.rs:59` exports `pub mod mux` and `rs/qmux/src/lib.rs:78` re-exports `kuic::connection::mux::Version`): mark `kuic::connection::mux` `#[deprecated]` here and delete it in `0.24`'s breaking [kuic-delete-deprecated-mux.md](/quest/0.24/kuic-delete-deprecated-mux.md).

### Steps

1. **Wire `snek rs emit` & self-contained packaging in `rs/qmux`:**
   - Reuse the std-only zero-`build-dep` `build.rs` pattern (`src/generated/` under `rattle_packaged`, registered in `snek rs materialize` and `snek rs verify-package` in `rs/manual.just` and release workflows).
2. **Swap `rs/qmux` onto `rattle/qmux` and deprecate `rs/kuic/src/connection/mux/*`:**
   - Supersedes the QMux-inside-`kuic` placement in retired `qmux-kuic-core.md` and [quic-sansio-driver.md](/quest/0.23.x/quic-sansio-driver.md): `rs/kuic` keeps the QUIC engine while QMux protocol state moves to single-source `rattle/qmux` across both Rust and JS.
   - Keep `rs/qmux`'s public `Session`/`Stream`/transport driver APIs (including the `Version` re-export) and `rs/kuic`'s `pub mod mux` semver-compatible for `0.23.x` (`just api-diff --deny`), marking `kuic::connection::mux` `#[deprecated(note = "use qmux; removed in 0.24")]` with no internal workspace callers left. Rust gains the `qmux-00..02` legacy zero-`final_size` `RESET_STREAM` tolerance from `rattle/qmux` (matching `js/qmux`).
   - Add `rs/qmux/benches/mux.rs` comparing before/after instruction/throughput counts against `rs/kuic/benches/mux.rs` (verifying no regression), and migrate `kuic::mux` fuzz targets (`mux_wire`, `qmux`) and `klaw` driver tests onto `rs/qmux` / `rattle/qmux`.
3. **Verify:**
   - Run `snek prove --check`, `snek rs verify-package`, `just rs fast qmux`, `just rs fast kuic`, before/after `mux` bench comparison, `just api-diff --deny`, `just test interop --all`, and `just ci`.

Public API: additive/compatible in `0.23.x` (`kuic::connection::mux` deprecated, deleted in `0.24` by [kuic-delete-deprecated-mux.md](/quest/0.24/kuic-delete-deprecated-mux.md)). Wire: none.

## Role

- advice - native Rattle cutover and `snek` packaging integration

## Required

- [Build and prove rattle/qmux sans-IO core in Rattle MIR](/quest/0.23.x/rattle-qmux/core.md) - provides the proved Rattle core this cutover consumes

## Related

- [Cut js/qmux over to rattle/qmux wasm32 and delete hand-written TypeScript protocol mirror](/quest/0.23.x/rattle-qmux/js-cutover.md) - JS counterpart completing single-source QMux
- [Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance](/quest/0.23.x/rattle-qmux/verify.md) - driver `klaw` verification and Rust/JS wire conformance suite
- [Delete deprecated kuic::connection::mux module after rattle/qmux cutover](/quest/0.24/kuic-delete-deprecated-mux.md) - removes deprecated `kuic::connection::mux` in `0.24` breaking phase

## Hosts

- linux - `snek prove --check`, `snek rs verify-package`, and full interop verification run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
