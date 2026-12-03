# [XS] Release FFI on the release branch passes its secrets to the Kotlin publish

## Goal

The next `moq-ffi-v*` tag publishes its Kotlin bindings and wrapper to maven.moq.dev from its own Release FFI run, because `release`'s `.github/workflows/release-shared-ffi.yml` calls `release-kt-ffi.yml` with `secrets: inherit`, as `main` does since the 12-02 triage PR.

## Plan

Found 2026-12-02 by the triage of Smoke [46817590453](https://github.com/moq-dev/moq/actions/runs/46817590453), whose Kotlin cells failed with "the newest moq-ffi release is not fully on maven.moq.dev". The `moq-ffi-v0.4.29` Release FFI run [46723149928](https://github.com/moq-dev/moq/actions/runs/46723149928) failed `Release Kotlin FFI / Publish to maven.moq.dev` on `MAVEN_B2_ACCESS_KEY_ID is required`. The keys live in the `publish` Environment, and a called workflow sees a caller's secrets only through `secrets` on the call. [moq-dev/moq#9905](https://github.com/moq-dev/moq/pull/9905) made the call publish but gave it no `secrets: inherit`, unlike the Go and Swift calls beside it. The 11-29 publish of 0.4.28 worked only because it was a direct `workflow_dispatch` of `release-kt-ffi.yml`.

The fix landed on `main` in the 12-02 triage PR. Port the same one-line change onto `release` as a backport PR, per [RELEASE.md](/RELEASE.md), naming "the next release". 0.4.29 itself was republished on 12-02 by dispatching `release-kt-ffi.yml` on `release` with `tag=moq-ffi-v0.4.29` (maintainer decision in the triage), so this port is only for later tags.

Verify on the real surface: the next tag's Release FFI run passes `Release Kotlin FFI / Publish to maven.moq.dev`, and maven.moq.dev's `dev/moq/moq-ffi/maven-metadata.xml` lists the new version.

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks](/quest/m3/ci/release-checks.md) - [moq-dev/moq#10311](https://github.com/moq-dev/moq/pull/10311) rewrites this coordinator; its Kotlin call needs the same `secrets: inherit`
