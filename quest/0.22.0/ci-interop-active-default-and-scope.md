# [S] Scope local just test interop to active bindings and diff-affected clients

## Goal

Cut local `just test interop` CPU and wall-clock burn (658 `just test` runs / 99.2h wall / 9m avg / 16.7m p90 in 7 days) by aligning `test/interop/run.sh --changed` with the active-vs-frozen binding split established in `AGENTS.md` and `#15029`:

1. **Active-only default for `--changed` on shared wire/`moq-ffi`/`libmoq` diffs:** When `just test interop --changed BASE` sees a change inside the wire surface or the Cargo dependency closure of `rs/moq-ffi` and `rs/libmoq` (which includes `rs/moq-audio`, `rs/moq-video`, `rs/moq-mux`, `rs/moq-net`, `rs/hang`, `rs/kuic`, `rs/moq-tokio`, `rs/qmux`, etc.), run the active client matrix (`rust,python,js,c,cpp`) instead of falling back to `--all` (which compiles and runs frozen `go`, `kt`, `swift`, and `gst` clients in an O(N^2) real-time matrix). Still include any frozen client (`go`, `kt`, `swift`, `gst`) whenever the diff directly touches that client's directory.
2. **Add an explicit `--active` flag:** Let contributors and agents run `just test interop --active` (active bindings + Rust/JS, skipping frozen `go,kt,swift` and `gst`), while keeping `just test interop --all` unchanged for Nightly `interop.yml` and explicit full-matrix verification.
3. **Derive non-FFI/gateway-only crates mechanically from `cargo metadata`:** In `test/interop/run.sh --changed`, map Rust crates outside the `moq-ffi`/`libmoq` dependency closure and wire surface (e.g. `rs/moq-hls/`, `rs/moq-rtmp/`, `rs/moq-rtsp/`, `rs/moq-srt/`, `rs/moq-webrtc/`, `rs/moq-archive/`, `rs/moq-transcode/`) cleanly to Rust-only (or Rust+JS where container/relay behavior applies) instead of triggering the full 9-client binding matrix, while keeping every crate inside `moq-ffi`/`libmoq`'s closure (including `rs/moq-audio` and `rs/moq-video`) on `--active`.

Non-goals: weakening Nightly `interop.yml` (which continues running `just test interop --all` across all 9 clients including frozen Go, Kotlin, Swift, and GStreamer); editing `AGENTS.md` directly in this quest (that policy update is tracked for maintainer approval in [move heavy strict checks async](/quest/0.22.0/ci-move-heavy-strict-checks-async.md)).

## Plan

Prioritized 2027-01-01 (dev-cycle CPU audit, CPU-hours first): `just test` is the #3 local gate command at 99.2h wall (avg 543s, p90 1,001s). `test/interop/run.sh:21-46` currently falls back to `--all` (9 clients including Go, Gradle/Kotlin, Swift, and GStreamer) on any change outside single-client directories - including every `rs/moq-ffi/`, `rs/moq-net/`, and gateway edit - even though `#15029` already moved frozen bindings to Nightly.

### Steps

1. **Add `--active` support in `test/interop/interop.sh` and `test/interop/run.sh`:**
   - Define the active client sets in one place: publishers `rust,python,js,cpp` and subscribers `rust,python,js,c,cpp` (plus `js-native` if `--all` includes it; verify exact client names in `test/interop/interop.sh`).
   - Accept `--active` in `test/interop/run.sh` and `test/interop/interop.sh` (running active publishers/subscribers + wire preflight + finite track tails for active clients, skipping `go`, `kt`, `swift`, and `gst`).
2. **Tighten `test/interop/run.sh --changed BASE` scoping (grounded in `cargo metadata`):**
   - Keep direct per-client selection for `py/`, `go/`, `kt/`, `swift/`, `cpp/`, `js/watch|publish|browser`, `rs/libmoq/`, `rs/moq-gst/` (so touching `go/`, `kt/`, `swift/`, or `rs/moq-gst/` still tests that client against Rust!).
   - Derive the FFI dependency closure from `cargo metadata` (normal + build deps of `moq-ffi` and `libmoq`, covering `rs/moq-audio`, `rs/moq-video`, `rs/moq-mux`, `rs/hang`, `rs/moq-net`, `rs/kuic`, `rs/moq-tokio`, `rs/qmux`, `rs/kio`, etc.), plus shared wire paths (`rs/moq-relay/`, `js/net/`, `js/hang/`, `vectors/`, `cpp/moq/FFI_VERSION`, `cpp/moq/cmake/moq-ffi.cmake`, `rs/libmoq/native-libs/`): any diff touching these selects `--active` (plus any frozen client also touched in the same diff) instead of `--all`, running the wire preflight as before.
   - For Rust crates strictly outside that `moq-ffi`/`libmoq` closure and relay/wire surface (such as `rs/moq-hls/`, `rs/moq-rtmp/`, `rs/moq-rtsp/`, `rs/moq-srt/`, `rs/moq-webrtc/`, `rs/moq-archive/`, `rs/moq-transcode/`): run Rust-only (`--publishers rust --subscribers rust`) instead of falling back to `--all` (keeping `rs/moq-cli/` on `--active` or Rust+JS since CLI is the native interop client).
3. **Tests & verification:**
   - Add unit tests (e.g. `test/interop/run.test.py` via a `--print-scope` flag, registered in `sh/gh/tooling-tests.py`) covering:
     - Every crate in `cargo metadata`'s `moq-ffi` + `libmoq` dependency closure (explicitly including `rs/moq-audio` and `rs/moq-video`) maps to `--active` (never skipped or Rust-only), so a new FFI dependency cannot silently drift out of `--active`.
     - `rs/moq-ffi/` diff selects active bindings only (no `go`, `kt`, `swift`, `gst`).
     - `go/` diff selects `rust,go`, and `rs/moq-ffi/` + `go/` selects active bindings + `go`.
     - `rs/moq-hls/` diff does not trigger the full 9-client matrix.
     - `just test interop --all` still selects all 9 clients unchanged.
   - Update `test/justfile` comments for `interop`, and verify with `just gh test` and a real `just test interop --active` run.

Public API: none. Wire: none.

## Related

- [Move heavy strict checks async out of just ci to Nightly and release checks](/quest/0.22.0/ci-move-heavy-strict-checks-async.md) - maintainer choice to point `AGENTS.md` at `just test interop --changed origin/main`
- [Move Interop's interop job to public-async runners](/quest/0.23.x/ci-interop-public-async.md) - offloads Nightly full-matrix Interop off hosted runners
- [moq-dev/moq#15029](https://github.com/moq-dev/moq/pull/15029) - moved frozen Go, Kotlin, and Swift bindings to Nightly
