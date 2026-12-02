# [XS] Delete committed .github audit JSON snapshots

## Goal

Delete the ~44k lines of committed historical audit JSON blobs under `.github/` (`ci-selection-audit.json`, `compile-time-audit.json`, `relay-cpu-bisect.json`, `release-perf.json`, `btree-build-audit.json`) and clean their remaining references so large generated audit snapshots no longer bloat the git working tree. Keep `nix/Cargo.nix` (already marked `linguist-generated`), since it provides the only pure-flake per-crate Nix binary cache.

Non-goals: deleting the human-readable `.md` audit summaries (unless a summary only points to the deleted JSON and is obsolete); replacing `nix/Cargo.nix` with `crane`; removing live test fixtures under `test/audio-quality/traces/`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Committed blobs and demos: ✅ keep demos (`demo/carla`, `moq-boy`/`moq-cade`) and `moq-e2ee`, keep `nix/Cargo.nix` (only pure-flake per-crate Nix cache, already `linguist-generated`), and delete `.github/*audit*.json` (~44k lines) (rejected: deleting `demo/carla`; cancelling `moq-cade`/`moq-e2ee`; replacing `nix/Cargo.nix` with `crane`, because Nix sandboxes cannot call `mbx` and `crane` rebuilds all deps on every `Cargo.lock` bump; keeping the audit JSONs).

Files to delete (44,174 lines total on 2026-11-28):

- `.github/ci-selection-audit.json` (17,876 lines)
- `.github/compile-time-audit.json` (9,685 lines)
- `.github/relay-cpu-bisect.json` (8,026 lines)
- `.github/release-perf.json` (7,883 lines)
- `.github/btree-build-audit.json` (704 lines)

Update every reference found by `git grep`:

- Sibling `.md` summaries (`.github/btree-build-audit.md`, `.github/ci-selection-audit.md`, `.github/relay-cpu-bisect.md`, `.github/release-perf.md`): drop dead links to the deleted JSON files (or note git history holds the raw data).
- [audit-cost](/quest/m3/audit-cost.md) and [bench-loaded-cells](/quest/m4/perf/bench-loaded-cells.md): remove dead links to `.github/compile-time-audit.json` / `.github/relay-cpu-bisect.json`.
- `sh/dispatch-query.test.py`: check why it references one of these JSON filenames and update the test fixture/case accordingly.

Run `just check` and verify `sh/dispatch-query.test.py` passes.

Public API: none. Wire: none.
