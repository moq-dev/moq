# [S] Release FFI never drops a pending tag run

## Goal

Every `moq-ffi-v*` tag runs Release FFI to completion, however many tags are
pushed while one run is in progress, so no language's release for a tag is
silently skipped.

## Plan

`release-shared-ffi.yml` (and `release-go-ffi.yml` and `release-dart-ffi.yml`,
which share the pattern) groups tag runs as `<workflow>-publish` with the
default single-entry queue, so a third tag pushed while one run is active
cancels the second's pending run. A cancelled run raises no alert
(`alert.yml` skips `cancelled`), and the cancelled tag's Go, Kotlin, Swift,
Dart and C++ packages never publish. Tags have landed hours apart
(`moq-ffi-v0.4.4` through `moq-ffi-v0.4.6` within about ten hours), so a slow
run makes this reachable.

`queue: max` cannot sit beside the current `cancel-in-progress: ${{
github.ref_type != 'tag' }}`: GitHub rejects `queue: max` with
`cancel-in-progress: true`, and `queue` takes no expression. Split the
concurrency so tag runs queue (`queue: max`, `cancel-in-progress: false`)
while branch and Nightly calls keep cancelling, for example by moving the tag
group onto the coordinator's jobs or by giving each tag its own group and
serializing only the publishers that write shared state (Swift's mirror and
maven.moq.dev already queue). Then add the coordinator to `alert.yml`'s
cancelled exceptions, as the package-repo publishers are.

Found reviewing [moq-dev/moq#9905](https://github.com/moq-dev/moq/pull/9905),
which makes Kotlin publish on every tag through this coordinator.
