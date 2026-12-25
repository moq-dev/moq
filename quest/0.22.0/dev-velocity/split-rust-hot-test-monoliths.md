# [M] Split top Rust merge-conflict test and fuzz files (moq-net track, moq-ffi, moq-mux TS export, moq-net fuzz)

## Goal

Split the four hottest Rust test and fuzz merge-conflict magnets (`rs/moq-net/src/model/track/test.rs`, `rs/moq-ffi/src/test.rs`, `rs/moq-mux/src/container/ts/export_test.rs`, and `rs/moq-net/src/fuzz.rs`) into topic-focused submodule files (`mod.rs` + cohesive sibling modules) so concurrent PRs stop colliding in single multi-hundred-KB files, with zero dropped tests and zero public API changes.

Non-goals: pruning or rewriting test assertions (owned by `/quest/0.24/prune-tests/moq-net.md`); moving black-box tests out of `lib (test)` into integration harnesses (owned by `/quest/0.22.0/dev-velocity/shard-net-mux-tests.md`); widening visibility (`pub`) or changing production logic.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` merge-conflict audit): ✅ include Rust monolith and test splits in full decoupling scope (rejected: skipping Rust splits; build/tooling only).

Current sizes on `origin/main`: `rs/moq-net/src/model/track/test.rs` (~1.2 MB), `rs/moq-mux/src/container/ts/export_test.rs` (~607 KB), `rs/moq-ffi/src/test.rs` (~424 KB), and `rs/moq-net/src/fuzz.rs` (~93 KB).

Implementation:

1. **Split `rs/moq-net/src/model/track/test.rs` -> `rs/moq-net/src/model/track/test/`**:
   - Move shared fixtures/helpers into `test/mod.rs` (or `test/helpers.rs`) and split white-box test groups into cohesive topic modules (e.g., publish/append, subscribe/cursors, range/anchor resolution, cache/eviction/max-age, resume/switch, limits/errors).
2. **Split `rs/moq-ffi/src/test.rs` -> `rs/moq-ffi/src/test/`**:
   - Group FFI unit tests into topic submodules (e.g., helpers, session/connection, publish, subscribe, media/tracks, errors/cancellation) under `rs/moq-ffi/src/test/mod.rs`.
3. **Split `rs/moq-mux/src/container/ts/export_test.rs` -> `rs/moq-mux/src/container/ts/export_test/`**:
   - Group MPEG-TS export tests by concern (e.g., helpers, muxing/tables, audio, video, discontinuities/timing, edge cases) under `rs/moq-mux/src/container/ts/export_test/mod.rs`.
4. **Split `rs/moq-net/src/fuzz.rs` -> `rs/moq-net/src/fuzz/`**:
   - Split fuzz harness entry points/helpers into cohesive submodules under `rs/moq-net/src/fuzz/mod.rs` while keeping all `fuzz/` target imports intact.
5. **Preserve test filters, sanitizers, and coverage**:
   - Audit `sh/rs/miri.sh`, `sh/rs/miri-seeds.sh`, `sh/rs/tsan.sh`, `.config/nextest.toml`, and `sh/rs/sweep.py` for any module-path filters referencing moved tests and update them if a submodule path changes.
   - Verify exact test counts before and after via `cargo nextest list` for `moq-net`, `moq-ffi`, and `moq-mux`, confirm `fuzz/` still compiles (`just rs lint`), and run `just ci`.

Public API: none. Wire: none.

## Related

- [Shard black-box tests out of moq-net and moq-mux lib (test)](/quest/0.22.0/dev-velocity/shard-net-mux-tests.md) - moves black-box test files into integration harnesses
- [Prune redundant moq-net tests](/quest/0.24/prune-tests/moq-net.md) - trims redundant `moq-net` tests in `0.24`
