# [S] Delete deprecated kio::log and crossbeam-epoch

## Goal

Remove `rs/kio/src/log.rs` (3,060 lines of `unsafe` + Verus proof hooks), its `crossbeam-epoch` dependency and `unsafe` feature plumbing if no other `kio` module needs them, `rs/kio/benches/contended.rs`'s `kio::log` cases, and `/quest/parked/crossbeam-pin-fence.md`, bumping `kio` to `0.8` once `moq-net` no longer uses `kio::log`.

Non-goals: changing `moq-net` behavior (already migrated in [Switch moq-net off kio::log](/quest/0.22.x/replace-kio-log/replace.md)); changing wire protocols.

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan`): ✅ delete `kio::log` and its `crossbeam-epoch` + `unsafe` machinery once the `0.22.x` safe replacement lands and `phase = "breaking"` opens for `0.23` / `kio 0.8` (split from `0.22.x` so `just api-diff --deny` passes during `phase = "additive"`, mirroring [Drop kio's deprecated model feature](/quest/0.23/kio-drop-model.md)).

Steps:

1. Confirm nothing in the workspace still imports `kio::log`.
2. Delete `rs/kio/src/log.rs`, `rs/kio/src/log/` submodules/specs, and `kio::log`'s Verus proof wiring in `rs/kio/verify/` and `justfile` (preserving `moq-net` cache-pool Verus proofs).
3. Remove `crossbeam-epoch` from `rs/kio/Cargo.toml` (and check whether `rs/kio` still needs the `unsafe` feature at all; drop it if unused), update `sh/rs/net-tree.sh` and `rs/justfile`'s `no-async` storage matrix to match the removed `crossbeam-epoch`/`unsafe` log contract, regenerate `rs/Cargo.nix`, and update `rs/kio/src/lib.rs`, `rs/kio/README.md`, and `rs/kio/benches/contended.rs`.
4. Delete `/quest/parked/crossbeam-pin-fence.md` and remove its stale reference from `/quest/parked/miri-genmc.md`.
5. Record the `kio 0.8` removal in the PR `Impact` section (leaving `rs/kio/MIGRATE.md` to the release cut) and verify `just rs no-async`, `just verify`, and `just ci`.

Public API: breaking removal of `kio::log` in `kio 0.8`. Wire: none.

## Related

- [Switch moq-net group frame storage off kio::log and deprecate kio::log](/quest/0.22.x/replace-kio-log/replace.md) - `0.22.x` migration off `kio::log`
- [Drop kio's deprecated model feature and src/model.rs](/quest/0.23/kio-drop-model.md) - sibling `kio 0.8` breaking cleanup
- [Drop kio's epoch fence once crossbeam fixes pin](/quest/parked/crossbeam-pin-fence.md) - deleted alongside `kio::log`
