# [S] Move frozen Go, Kotlin, and Swift FFI lanes off per-PR dispatch to nightly

## Goal

Remove `rs/moq-ffi/` and `rs/uniffi-bindgen/` triggers from the frozen `go`, `kt`, and `swift` modules in `sh/dispatch.d/ffi.sh` so PRs changing `moq-ffi` no longer pay Gradle/Java (`kt`), Go (`go`), and Swift (`swift`) build tax on every local `just check` and merge-queue run, while keeping active `py`, `c`, and `cpp` gated on every `rs/moq-ffi/` PR, keeping `go`/`kt`/`swift` gated on direct edits to their own trees (`go/`, `kt/`, `swift/`), and adding `just go check` and `just kt check` matrix jobs to `.github/workflows/suite-native.yml` so Nightly (`suite-native.yml` for Go/Kotlin + `platform.yml` for macOS Swift) and `just gate` (`weekly-release.yml`, `release` queue) catch any frozen-wrapper compile break within 24 hours.

Non-goals: deleting `go/`, `kt/`, `swift/`, or their release workflows (waits on [snek-ffi-v2](/quest/parked/snek-ffi-v2.md) / retirement decisions), changing active `py`/`c`/`cpp` per-PR gating, or changing any public API or binding output.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit):
- ✅ Decouple frozen `go`, `kt`, and `swift` FFI lanes from per-PR `rs/moq-ffi/` dispatch onto Nightly + `just gate` so active FFI development iterates faster without Gradle/Go/Swift latency on every PR (rejected: keeping frozen wrappers in per-PR `ffi.sh` dispatch).

### Steps

1. **Narrow `sh/dispatch.d/ffi.sh` scopes for frozen wrappers:**
   - Keep `py`, `c`, and `cpp` triggered on `rs/moq-ffi/` (and `rs/uniffi-bindgen/` for `py`) unchanged.
   - Remove `rs/moq-ffi/` and `rs/uniffi-bindgen/` from `kt`, `swift`, and `go`'s `module` regexes so they select only when `sdk/`, `.cargo/config.toml`, `flake.lock` (for `swift` formatter), or files under `kt/`, `swift/`, `go/`, `sh/{kt,swift,go}/`, `doc/lib/{kt,swift,go}/`, `doc/lib/samples.sh` (the shared sample extractor), or `test/interop/clients/go/` change (plus `--all` / `just gate`).
2. **Add Go and Kotlin Nightly jobs in `.github/workflows/suite-native.yml`:**
   - Currently `.github/workflows/suite-native.yml` runs only `pub check-bbb` and `rs c-tests` (and `.github/workflows/platform.yml` checks `swift` on macOS and `c`/`cpp` on Windows, with no Nightly job running `just go check` or `just kt check`).
   - Add two matrix entries to `.github/workflows/suite-native.yml` using `shell: .#ffi`: `go check` (`Go bindings`) and `kt check` (`Kotlin bindings`), so Nightly catches any `moq-ffi` rename breaking Go, Kotlin, or Swift (via `platform.yml`) within 24 hours, alongside `weekly-release.yml` (`just gate`) and the `release` queue.
   - Update `sh/dispatch.d/ffi.sh` comments explaining active vs frozen wrapper dispatch, and verify `sh/gh/workflow-security.test.ts` passes on the updated workflow.
3. **Update dispatcher and quest-task tests:**
   - Update `sh/dispatch-query.test.py` and `sh/quest-tasks.test.py` (and `quest.toml` `paths` if checked against `sh/dispatch.d/ffi.sh`) so `rs/moq-ffi/` edits select `py`/`c`/`cpp` (not `go`/`kt`/`swift`), while direct `go/`/`kt/`/`swift/` edits still select their respective modules and `doc/lib/samples.sh` selects all three.
   - Run `just gh test` and `just ci`.

Public API: none. Wire: none.

## Related

- [Migrate moq-ffi off UniFFI to rattle2 snek ffi v2](/quest/parked/snek-ffi-v2.md) - future single-source FFI generator replacing UniFFI wrappers
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - sibling legacy C crate retirement
