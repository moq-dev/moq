# [S] Verify the first public-async runs of the moved x86 Linux CI jobs

## Goal

Every job that https://github.com/moq-dev/moq/pull/13478 routed to the self-hosted `public-async` runners completes there on `main`, with its before and after durations reported on [#11420](https://github.com/moq-dev/moq/issues/11420). A job that cannot run there goes back to its hosted runner, with the reason in its workflow. `ts.yml`'s `coverage` job then takes the same runners.

## Plan

The routed jobs are the ones whose `runs-on` names `public-async`; `sh/gh/queue.test.ts` lists their workflow files. `TS validation` (`ts.yml`) and the Android emulator (`android.yml`) stayed hosted by maintainer decision until their wall-clock deadlines were fixed, which [#13603](https://github.com/moq-dev/moq/pull/13603) and [#13593](https://github.com/moq-dev/moq/pull/13593) did; [#13589](https://github.com/moq-dev/moq/issues/13589) moves them, so they are not part of this quest.

Decided 2026-12-24 (maintainer): ✅ only this tree, code its lock files pin, and moq's own releases run on `public-async`, because those runners share the merge queue's build cache. That keeps three jobs hosted: Smoke's `cloudflare`, `smoke-toolchain.yml`, and all of `interop.yml` until [#13594](https://github.com/moq-dev/moq/issues/13594) splits out its `wire-compat` step. The rest of `smoke.yml` stays hosted because it needs root or Docker.

Decided 2026-12-24 (advisor): ✅ `ts.yml`'s `coverage` job moves in this quest, after #13603 stopped its `--srt` steps grading arrival on the wall clock (rejected: routing it first and relying on landing order).

For each routed job, read its first scheduled run on `main` since the PR landed (`gh run view <id> --json jobs`, then the job's `runner_name` through `gh api`).

1. A job still queued means the `public-async` runner group's allowlist lacks its workflow file (kixel-ai/dotfiles `nixos/modules/ci-public-workflows.nix`).
2. Compare a failure with the last hosted runs first: the IETF conformance JS FETCH cases ([#13578](https://github.com/moq-dev/moq/issues/13578)) were already red.
3. Hosted durations before the move, in minutes: `rs tsan` core 16, relay 17, media 15; `c sanitize` 5; `cpp sanitize` 5; Android cross-build 4; C 6; C++ 5; IETF conformance 22; runner VM 3; Video 1.
4. Route `coverage` (12 minutes hosted) with the same `runs-on` guard. First add `ts.yml` to that allowlist and the live runner group, then add it to the lists in `alert.yml`, `sh/gh/alert.test.ts` and `sh/gh/queue.test.ts`. #13589 covers its neighbour, `TS validation`.

## Scheduled

- 2026-12-28 - after the first nightly runs

## Closes

- [#11420](https://github.com/moq-dev/moq/issues/11420)

## Related

- [20-minute release checks](/quest/0.24/release-checks-fast.md) - signal-only nightly batching (#10164)
- [Daily signal-only batches](/quest/0.24/nightly-batch.md) - cadence and batching for scheduled workflows
