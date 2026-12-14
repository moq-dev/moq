# [M] Centralize shared vectors/, fix moq-interop paths, and group test/

## Goal

Put active cross-language wire, catalog, and audio-jitter test fixtures in one top-level `vectors/` directory (keeping `sh/rs/reads.sh` and JS relative-path detection intact for non-vector cross-tree reads), move `rs/moq-interop`'s Rust client binaries inside `rs/moq-interop/src/bin/`, and group `test/`'s 26 flat directories into clear tiers (`lib/`, `interop/`, `scenarios/`, `quality/`, `smoke/`) while moving `test/route-bench.sh` into `bench/`.

Non-goals: moving `rs/` or `js/` library crates, moving E2EE fixtures (scheduled for deletion in [delete-e2ee](/quest/0.23/delete-e2ee.md)), deleting `sh/rs/reads.sh` or `sh/js/workspace.py`'s relative-input scanner (which still protect non-vector reads such as `packaging/moq-relay/moq-relay.service`, `nix/modules/moq-relay.nix`, cross-crate `test_data/`, `verify/route-algebra`, and `stream-credit` harness imports), extracting `test/smoke/`, or changing any test assertions or protocol semantics.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ do all three together: top-level `vectors/`, in-crate `rs/moq-interop` sources, and grouped `test/` tiers (rejected: fixtures and `moq-interop` only; keeping current flat layout).

Steps:

1. **Centralize shared cross-language fixtures in `vectors/`**:
   - Audit active cross-language fixtures reported by `sh/rs/reads.sh` and `sh/js/workspace.py` (such as `doc/concept/audio-jitter/*.json`, `rs/hang/fixtures/*.json`, `rs/moq-json/tests/*.json`, `rs/moq-auth/tests/corpus.json`).
   - Skip `drafts/moq-e2ee-01.json` and any E2EE fixtures (already deleted by [delete-e2ee](/quest/0.23/delete-e2ee.md)), and keep crate-private media fixtures and non-vector config/proof files (`packaging/`, `nix/`, `verify/`) where they belong.
   - Move the shared cross-language fixtures into `vectors/` (grouped by domain, e.g. `vectors/audio-jitter/`, `vectors/catalog/`, `vectors/json/`, `vectors/auth/`), keeping any `vectors/resume-model/` or `vectors/json/*-regressions.json` files already created by [shared-resume-model-fixtures](/quest/0.22.0/shared-resume-model-fixtures.md) and [shared-json-property-fixtures](/quest/0.22.0/shared-json-property-fixtures.md) in place, update Rust and JS readers, and keep `sh/rs/reads.sh` and `sh/js/workspace.py`'s relative-input detection in place so remaining non-vector climbs stay covered and [rs-select-non-build-paths](/quest/m4/rs-select-non-build-paths.md) remains compatible.
2. **Fix `rs/moq-interop` paths**:
   - Move `test/interop/clients/rust/*.rs` into `rs/moq-interop/src/bin/` and update `rs/moq-interop/Cargo.toml` so it no longer uses `../../` target paths.
   - Simplify `sh/rs/select.sh` and `sh/dispatch.sh` to drop the `test/interop/clients/rust/` special case while keeping general out-of-crate target resolution if any other manifest uses it.
3. **Group `test/`**:
   - Organize `test/` into `test/lib/`, `test/interop/` (checkout interop including its existing `compat/` wire-compat suite, plus `qmux`, `ietf-conformance`, `quic-interop`), `test/scenarios/` (fold `cc608`, `datagram-tracks`, `drain`, `max-age`, `native-play`, `portrait`, `receive-credit`, `relay-fill`, `steady`, `stream-credit`, `stream-limits`, `video`, `worklet`, `json-properties.*`, `resume-model.sh`, `route-race.sh`, `route-sweep.sh`), `test/quality/` (`audio-quality`, `video-quality`, `ts`, `drill`, `mesh-replay`), and `test/smoke/` (unchanged internally).
   - Move `test/route-bench.sh` into `bench/` alongside the other benchmark scripts.
   - Update `package.json` workspaces, `test/justfile`, `test/README.md`, `.github/workflows/`, `sh/dispatch.sh` / `quest.toml`, and `doc/`.
4. Run `just ci` and `just test harness`.

Public API: none. Wire: none.

## Related

- [Share minimized resume_model failure histories across Rust and JS](/quest/0.22.0/shared-resume-model-fixtures.md) - creates `vectors/resume-model/` and wires `vectors/` into `sh/dispatch.sh`
- [Share json-properties regression fixtures and failure export across Rust and JS](/quest/0.22.0/shared-json-property-fixtures.md) - creates `vectors/json/*-regressions.json` and wires `vectors/` into `sh/dispatch.sh`
- [Delete experimental moq-e2ee crates and packages](/quest/0.23/delete-e2ee.md) - deletes `drafts/moq-e2ee-01.json`, so E2EE fixtures stay untouched here
- [Keep proof-only edits from rebuilding Rust dependents in the merge queue](/quest/m4/rs-select-non-build-paths.md) - extends `sh/rs/reads.sh`, which stays intact
