# [S] Verify the first public-async runs of the moved x86 Linux CI jobs

## Goal

Every job that https://github.com/moq-dev/moq/pull/13478 routed to the self-hosted `public-async` runners completes there on `main`, with its before and after durations reported on [#11420](https://github.com/moq-dev/moq/issues/11420). A job that cannot run there goes back to its hosted runner, with the reason in its workflow. Both `ts.yml` jobs (`TS validation` and `coverage`) then take the same runners, while the Android emulator stays on GitHub-hosted runners.

## Plan

The routed jobs are the ones whose `runs-on` names `public-async`; `sh/gh/workflow-security.test.ts` holds each to `main`, no secret, and no write token. `TS validation` (`ts.yml`) and the Android emulator (`android.yml`) originally stayed hosted until their wall-clock deadlines were fixed, which [#13603](https://github.com/moq-dev/moq/pull/13603) and [#13593](https://github.com/moq-dev/moq/pull/13593) did.

Decided 2026-12-24 (maintainer): ✅ only this tree, code its lock files pin, and moq's own releases run on `public-async`, because those runners share the merge queue's build cache. That keeps three jobs hosted: Smoke's `cloudflare`, `smoke-toolchain.yml`, and all of `interop.yml` until [#13594](https://github.com/moq-dev/moq/issues/13594) splits out its `wire-compat` step. The rest of `smoke.yml` stays hosted because it needs root or Docker.

Decided 2026-12-24 (advisor): ✅ `ts.yml`'s `coverage` job moves in this quest, after #13603 stopped its `--srt` steps grading arrival on the wall clock (rejected: routing it first and relying on landing order).

Decided 2026-12-24 (maintainer): ✅ fold `TS validation` (`.github/workflows/ts.yml`, job `ts`, lines 22-24) into this quest alongside `coverage` (lines 335-337), and keep the Android emulator (`.github/workflows/android.yml:81`, job `emulator`) on GitHub-hosted runners (rejected: moving the Android emulator to `public-async`, which would require `/dev/kvm` verification and porting off hosted `rustup`/`cargo install`).

Promoted from `0.23.x` to `0.22.0` (2026-12-28, maintainer): ✅ move this pure-CI velocity quest to `0.22.0` now that its scheduled date arrived so moved x86 CI jobs are verified and `ts.yml` leaves hosted runners during `0.23` (rejected: holding behind `0.23.0`).

For each routed job, read its first scheduled run on `main` since the PR landed (`gh run view <id> --json jobs`, then the job's `runner_name` through `gh api`).

1. A job still queued means the `public-async` runner group's allowlist lacks its workflow file (kixel-ai/dotfiles `nixos/modules/ci-public-workflows.nix`).
2. Compare a failure with the last hosted runs first: the IETF conformance JS FETCH cases ([#13578](https://github.com/moq-dev/moq/issues/13578)) were already red.
3. Hosted durations before the move, in minutes: `rs tsan` core 16, relay 17, media 15; `c sanitize` 5; `cpp sanitize` 5; Android cross-build 4; C 6; C++ 5; IETF conformance 22; runner VM 3; Video 1.
4. Route both `ts` (`TS validation`, `.github/workflows/ts.yml:22-24`) and `coverage` (`TS codecs, captures and SRT`, 12 minutes hosted, `.github/workflows/ts.yml:335-337`) with the same `runs-on` guard, and drop both hosted-until comments. First add `ts.yml` to `kixel-ai/dotfiles` `nixos/modules/ci-public-workflows.nix` and the live runner group, then add `ts.yml` to the lists in `alert.yml` and `sh/gh/alert.test.ts`. Leave `.github/workflows/android.yml:81` (`emulator`) on `ubuntu-24.04`.

## Scheduled

- 2026-12-28 - after the first nightly runs

## Closes

- [#11420](https://github.com/moq-dev/moq/issues/11420)
- [#13589](https://github.com/moq-dev/moq/issues/13589)

## Related

- [20-minute release checks](/quest/0.24/release-checks-fast.md) - signal-only nightly batching (#10164)
- [Daily signal-only batches](/quest/0.24/nightly-batch.md) - cadence and batching for scheduled workflows
