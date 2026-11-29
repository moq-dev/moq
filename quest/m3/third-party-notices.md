# [M] Native artifacts ship every linked dependency's license notice

## Goal

Every binary artifact we publish (moq-ffi's Go, Swift, Python, Kotlin, Dart, C, and C++
packages, the OBS plugin, and the `moq`/`moq-relay` CLI archives and images) carries one
generated notices file with the license text of every crate and vendored source it links, so
redistribution meets MIT's and BSD's notice terms without a hand-kept list.

## Plan

Found 2026-11-29 while shipping `rs/moq-opus/LICENSE` as `LICENSE-OPUS`
([moq-opus-release-config](https://github.com/moq-dev/moq/pull/9974)): moq-ffi also links
vendored code with its own notices that no artifact ships, namely `rs/moq-congestion/src/gcc/LICENSE`
(WebRTC, BSD), `rs/moq-nvenc/LICENSE`, and `rs/moq-vaapi/LICENSE{,.cros-codecs,.libva}`
(ChromiumOS BSD, libva MIT), plus every crates.io dependency under MIT or BSD, whose notices
binary redistributions must carry too.

- Generate one `THIRD-PARTY-NOTICES` per artifact from `cargo metadata` for the exact
  features and target it builds, so a feature that adds a dependency adds its notice.
  Recommended: `cargo about` with a template, its config next to `deny.toml`; it reads each
  crate's license files, which the vendored crates' `license-file`/`LICENSE*` already provide.
- Replace the hand-kept `LICENSE-OPUS` copies (`sh/go/package-ffi.sh`, `sh/swift/package-ffi.sh`,
  `c/moq/build.sh`, `cpp/moq/build.sh`, `cpp/obs/build.sh`, `sh/kt/package.sh`,
  `sh/dart/package.sh`, `pyproject.toml`) with the generated file.
- Fail the package step when a linked crate has no license text the generator can find.

Public API: none. Wire: none.
