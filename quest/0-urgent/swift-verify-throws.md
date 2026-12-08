# [XS] Fix sh/swift/verify.sh smoke call for throwing Client.init

## Goal

`sh/swift/verify.sh`'s SwiftPM smoke consumer compiles cleanly against `Client.init() throws` so `Release Swift Lib` passes on `main`, without changing Swift SDK APIs.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11040](https://github.com/moq-dev/moq/issues/11040). Placed in `0-urgent` because `Release Swift Lib` is a release-check suite ([quest/README.md](/quest/README.md)).

Culprit PR: [moq-dev/moq#10689](https://github.com/moq-dev/moq/pull/10689) (`ac1a3fc2a0`) made `Client.init()` throwing (`throws`) in `swift/Sources/Moq/Client.swift`, leaving `sh/swift/verify.sh:123` (`let client = Client()`) failing `swift build` in run [47877727959](https://github.com/moq-dev/moq/actions/runs/47877727959).

Steps:
- Update `sh/swift/verify.sh:123` to call `let client = try Client()` (or `do { ... }` with error handling so the smoke executable compiles cleanly under Swift 5.9+).
- Verify locally on macOS (or via `just swift verify`) that the staged Swift package builds and links cleanly.

Public API: none. Wire: none.

## Hosts

- macos - SwiftPM verification runs on macOS

## Related

- [Backport the sh/swift/verify.sh throws fix to release](/quest/0.22.x/swift-verify-throws-port.md) - ports this fix onto `release` and closes [#11040](https://github.com/moq-dev/moq/issues/11040)
