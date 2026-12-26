# [S] First C++ package release

## Goal

The first `cpp-v<version>` tag is pushed and `release-cpp.yml` publishes one
`moq-cpp-<version>-<target>` archive per target to its GitHub release. A
maintainer cuts it by hand once `main` reaches `release`; check with
`gh release list --repo moq-dev/moq | grep cpp-v`.

## Plan

The version is `cpp/moq/VERSION`. Delete this quest once the release exists.
[moq-dev/obs](https://github.com/moq-dev/obs) builds and releases its OBS
plugin against these archives once they publish.

The [first dry run](https://github.com/moq-dev/moq/actions/runs/50960716386)
on `release` failed on all four targets: the consumer probe uses
`Tokens::watch`, which the pinned `moq-ffi` 0.22.3 lacks. `main` now pins
0.22.5, the first release with it. Remaining:

- Get the 0.22.5 pin (`cpp/moq/FFI_VERSION` and `cpp/moq/FFI_SHA256.json`)
  onto `release` with the next release cut (maintainer, 2026-12-22; rejected:
  a backport).
- Dispatch `release-cpp.yml` on `release` with `prebuilt-test` off. This
  checks all four packaged archives against the pin without publishing.
  Nightly uses same-run inputs, so it does not test the pin.
- If all four pass, push the `cpp-v<version>` tag matching `cpp/moq/VERSION` on
  the commit the dry run tested, currently `cpp-v0.22.2`, then
  download each published archive, verify it against `SHA256SUMS`, and build
  a consumer on its own platform.

## Waiting

- The next release cut: `release` still pins 0.22.3. Check that
  `git show origin/release:cpp/moq/FFI_VERSION` prints 0.22.5 or later.
