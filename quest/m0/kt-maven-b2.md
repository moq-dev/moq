# [XS] maven.moq.dev serves Kotlin, from 0.4.28 on

## Goal

`https://maven.moq.dev` serves the public `maven-moq-dev` Backblaze B2 bucket
through Cloudflare, and `dev.moq:moq-ffi` 0.4.28 with its `dev.moq:moq` 0.5.3
wrapper is on it: `curl -sI https://maven.moq.dev/dev/moq/moq-ffi/0.4.28/moq-ffi-0.4.28.pom`
answers 200, a Gradle project whose only `dev.moq` repository is maven.moq.dev
resolves both, and Smoke's Kotlin cell passes.

## Plan

The publisher, the bucket, its write key, and maven.moq.dev's Cloudflare
records landed with [moq-dev/moq#9905](https://github.com/moq-dev/moq/pull/9905)
(`kt/README.md`, Publishing; `infra/README.md`, Bootstrapping the Maven
repository). What is left:

1. Once the backport of the publisher reaches `release`, backfill 0.4.28:
   `gh workflow run release-kt-ffi.yml --repo moq-dev/moq --ref release -f tag=moq-ffi-v0.4.28`.
2. Check the `curl` above, resolve both artifacts from a scratch Gradle project
   using only maven.moq.dev for `dev.moq`, and dispatch Smoke.

## Waiting

- moq-dev/moq: the backport of the maven.moq.dev publisher, [moq-dev/moq#9910](https://github.com/moq-dev/moq/pull/9910), merges into `release`, since only `release` and the release tags reach the `publish` Environment's write key; check `git show origin/release:.github/workflows/release-kt-ffi.yml` names `maven.moq.dev`.

## Related

- [Shrink moq-ffi's native libraries](/quest/m2/ffi-size.md) - smaller downloads; no longer a cut gate, since maven.moq.dev has no publishing limit
