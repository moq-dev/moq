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

Decided 2026-12-14 (afk, /quest-afk): Dispatch `release-cpp.yml` on the
ref to be tagged with `prebuilt-test` off. This exercises the shared C/C++
release pin in `cpp/moq/FFI_VERSION` (or a source build after a minor cut)
and checks all four packaged archives without publishing. Nightly uses
same-run inputs. This quest owns the dry run, tagging, and verification
of the published downloads.
