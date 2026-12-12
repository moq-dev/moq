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

The nightly C++ release check passes: the
[2026-10-20 Nightly](https://github.com/moq-dev/moq/actions/runs/39421743227),
which failed only in unrelated lanes, checked the installed consumers of all
four packaged archives. It packages this run's prebuilt moq-ffi input,
while a tag with `cpp/moq/FFI_VERSION` unset builds moq-ffi from source, a
path no nightly checks. So if the pin is still unset, first dispatch
`release-cpp.yml` on the ref to be tagged without `prebuilt-test`: it runs
the tag's source build and archive check on all four hosts, and publishes nothing.
This quest owns that dry run, tagging, and verifying the published downloads.

## Required

- [Breaking release cut](/quest/m3/release/cut.md) - prepared code reaches release before artifact publication and installed proof
