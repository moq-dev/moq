# [S] moq-opus keeps its own version line and ships its license notice

## Goal

The `0.22.0` cut leaves `moq-opus` on its own version line, as the maintainer decided, and every
release artifact that links `moq-opus` carries its BSD notice (`rs/moq-opus/LICENSE`).

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive review of PRs merged under quest v0.27.0 to v0.29.0. Both are release
configuration the cut needs; the fixing PR lists each culprit under `## Caused by`.

- **The recorded exemption is missing.** [m2's README](/quest/m2/README.md) records `moq-opus` as
  exempt from the shared `0.22.0` minor while [opus-safe](/quest/m3/opus-safe/README.md) replaces
  its c2rust surface, but `version.json` lists only `kio`, `kio-macros`, and `qmux` under
  `exemptions.rust`. `moq-opus` is at 0.1.0 (`rs/moq-opus/Cargo.toml:3`), so `sh/version.py`'s
  `eligible` selects it and `just version 0.22.0` moves it onto the shared minor. Add
  `moq-opus` to `exemptions.rust`, list its independent line beside kio and qmux in
  [RELEASE.md#versions](/RELEASE.md#versions), and add it to the exempt-package registry check in
  [the cut](/quest/m3/release/cut.md) (that file has open PRs touching it, so add the line in
  this PR's own edit of it). `version.json` is high risk under `RISK.md`. Caused by
  [moq-dev/moq#9797](https://github.com/moq-dev/moq/pull/9797) (found by reviewer).
- **Native packages omit the vendored Opus notice.** moq-ffi depends on moq-audio
  (`rs/moq-ffi/Cargo.toml:36`), which always pulls in moq-opus (`rs/moq-audio/Cargo.toml:71`),
  yet `sh/go/package-ffi.sh:116`, `sh/go/package-wrapper.sh:116`, `sh/swift/package-ffi.sh:178`,
  and `sh/swift/package.sh:119` ship only `LICENSE-MIT` and `LICENSE-APACHE`. The BSD-3-Clause
  license requires its notice with binary redistributions. Copy `rs/moq-opus/LICENSE` (as
  `LICENSE-OPUS`) into every artifact that links moq-opus, failing when it is missing as the
  existing loop does; check the `moq` CLI archives (`sh/rs/package-binary.sh`,
  `sh/rs/package-windows.sh`), the Python wheels, and the Kotlin and npm binding artifacts with
  `cargo tree -i moq-opus` too. Caused by
  [moq-dev/moq#9578](https://github.com/moq-dev/moq/pull/9578) (found by reviewer).

Decided 2026-11-29 (maintainer, /quest-run): moq-opus stays BSD-3-Clause and ships its notice (rejected:
relicensing it to MIT/Apache). A c2rust translation is a derivative of libopus, so relicensing
needs a clean-room rewrite or the copyright holders' consent; BSD-3-Clause is permissive and
compatible with the workspace's MIT/Apache licenses.

Public API: none. Wire: none.
