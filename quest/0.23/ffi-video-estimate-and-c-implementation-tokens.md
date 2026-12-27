# [M] Expose video playout delay estimation in moq-ffi

## Goal

`moq-ffi` video consumers estimate playout delay by default (`MoqVideoDecoderOutput.estimate = true` and `MoqVideoConsumer::delay()`), matching Rust `moq-video` and `MoqAudioDecoderOutput`.

Non-goals: auto-appending `moq-c` / `moq-cpp` implementation tokens (wrapper-free `c/moq` and `cpp/moq` have no hand-written client wrapper and report `moq-ffi/<ver>` plus any caller-supplied token), patching hand-written `rs/libmoq`, or working around UniFFI's lack of `Duration` defaults on C/C++ records (the latter two are superseded by [parked/c/](/quest/parked/c/README.md) and [snek-ffi-v2](/quest/parked/snek-ffi-v2.md)).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Expose `MoqVideoDecoderOutput.estimate` (default `true`) + `MoqVideoConsumer::delay()`, while skipping `libmoq` `deltas` and UniFFI C/C++ `Duration` default workarounds (rejected: also patching retiring `libmoq` / UniFFI `Duration` records; leaving FFI unchanged). Placed in `0.23` because adding a field to an exported UniFFI record changes its generated C/C++ struct layout (`sh/api-diff/breaks.test.sh:406`, `sh/api-diff/ffi.sh:104`).

Decided 2026-12-17 (maintainer, `/quest-import` of [#12439](https://github.com/moq-dev/moq/issues/12439)):
- ✅ Drop C/C++ implementation-token auto-append from this quest, keeping video `estimate` + `delay()` (wrapper-free `c/moq` and `cpp/moq` report `moq-ffi/<ver>` plus any caller-supplied token; rejected: moving C/C++ token injection into the binding generator).

Steps:
- `rs/moq-ffi/src/video.rs`: add `#[uniffi(default = true)] pub estimate: bool` to `MoqVideoDecoderOutput`, remove the hardcoded `options.estimate = false` (line 1316) in `MoqVideoConsumer::subscribe`, and expose `delay(&self) -> Option<Duration>` (matching `MoqAudioConsumer::delay()`).
- Mirror `estimate` and `delay()` across active wrappers (`py/moq-rs`, `cpp/moq`, `c/moq`) per `AGENTS.md` Cross-Package Sync, keeping frozen `swift/`, `kt/moq`, and `go/wrapper` compiling cleanly without adding new wrapper APIs there. In frozen `go/wrapper/video/video.go`, the keyed `DecoderOutput.ffi()` literal deliberately keeps `Estimate: false` (preserving Go's current fixed delay without adding new Go API); because Swift and Kotlin alias the FFI record and inherit `estimate: true` without exposing `delay()`, note in `## Impact` / `MIGRATE.md` that Swift/Kotlin callers wanting the previous fixed delay can pass `estimate: false`.
- Add tests covering video `estimate` (default on and opt-out `false`) and `delay()`, and run `just test interop --all` plus language checks.
- Mark PR with `!` and document the breaking UniFFI record layout addition under `## Impact` for `MIGRATE.md`.

Public API: breaking UniFFI record field addition (`MoqVideoDecoderOutput.estimate` with default `true`) and additive `MoqVideoConsumer::delay()`. Wire: none.
