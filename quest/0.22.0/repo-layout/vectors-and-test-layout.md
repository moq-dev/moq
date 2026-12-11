# [M] Centralize shared vectors/, fix moq-interop paths, and group test/

## Goal

Put all cross-language wire, catalog, E2EE, and audio-jitter test fixtures in one top-level `vectors/` directory (deleting `sh/rs/reads.sh` and JS relative-path scraping), move `rs/moq-interop`'s Rust client binaries inside `rs/moq-interop/src/bin/`, and group `test/`'s 26 flat directories into clear tiers (`lib/`, `interop/`, `scenarios/`, `quality/`, `smoke/`) while moving `test/route-bench.sh` into `bench/`.

Non-goals: moving `rs/` or `js/` library crates, extracting `test/smoke/`, or changing any test assertions or protocol semantics.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ do all three together: top-level `vectors/`, in-crate `rs/moq-interop` sources, and grouped `test/` tiers (rejected: fixtures and `moq-interop` only; keeping current flat layout).

Steps:

1. **Centralize `vectors/`**:
   - Audit every path `sh/rs/reads.sh` and `sh/js/workspace.py`'s `RELATIVE` scanner report (`drafts/moq-e2ee-01.json`, `doc/concept/audio-jitter/*.json`, shared JSON/media fixtures under `rs/*/test_data/`, etc.).
   - Move cross-language fixtures into `vectors/` (grouped by domain, e.g. `vectors/e2ee/`, `vectors/audio-jitter/`, `vectors/catalog/`, `vectors/media/`). Keep crate-private Rust-only fixtures inside their crate.
   - Update Rust and JS test readers to read from `vectors/` and replace `sh/rs/reads.sh` + `sh/js/workspace.py`'s `RELATIVE` regex scraping with a clean `vectors/**` input rule in `sh/rs/select.sh` and `quest.toml` (updating `sh/rs/select.test.py`, `sh/dispatch-query.test.py`, and `sh/js/workspace.test.py`).
2. **Fix `rs/moq-interop` paths**:
   - Move `test/interop/clients/rust/*.rs` into `rs/moq-interop/src/bin/` and update `rs/moq-interop/Cargo.toml` so it no longer uses `../../` target paths.
   - Remove the out-of-crate target path resolution workaround in `sh/rs/select.sh` and `sh/dispatch.sh`.
3. **Group `test/`**:
   - Organize `test/` into `test/lib/`, `test/interop/` (checkout interop, `wire-compat`, `qmux`, `ietf-conformance`, `quic-interop`), `test/scenarios/` (fold `cc608`, `datagram-tracks`, `drain`, `max-age`, `native-play`, `portrait`, `receive-credit`, `relay-fill`, `steady`, `stream-credit`, `stream-limits`, `video`, `worklet`, `json-properties.*`, `resume-model.sh`, `route-race.sh`, `route-sweep.sh`), `test/quality/` (`audio-quality`, `video-quality`, `ts`, `drill`, `mesh-replay`), and `test/smoke/` (unchanged internally).
   - Move `test/route-bench.sh` into `bench/` alongside the other benchmark scripts.
   - Update `package.json` workspaces, `test/justfile`, `test/README.md`, `.github/workflows/`, `sh/dispatch.sh` / `quest.toml`, and `doc/`.
4. Run `just ci` and `just test harness` (and confirm `sh/rs/reads.sh` is deleted with zero remaining references).

Public API: none. Wire: none.

## Related

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - simplifies cross-tree input declarations once `vectors/` replaces `../` reads
- [Delete stale demo/vr and demo/sub directories](/quest/0.22.0/delete-vr-and-sub-demos.md) - deletes `test/vr/` independently
