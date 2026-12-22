# [S] CI jobs post their kixel-metrics results with quest ci post

## Goal

Every moq job that uploads a `kixel-metrics*` artifact (`suite-bench.yml` and `instructions.yml`, which `nightly.yml` calls, and moq's own `.github/workflows/platform.yml`) also posts its status, JUnit results, and benchmark points to the self-hosted visibility server with `quest ci post`, which replaces the legacy Kixel Quest Worker. The artifact uploads, except the [batch count](/quest/0.22.0/landing-counts/batch-count.md) report, go once the Worker retires.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3's ci epic (rejected: close until the Worker retires).

Once `flake.lock` pins a quest release with `quest ci post`:
- In each job that uploads a `kixel-metrics*` artifact, grant `permissions: id-token: write` and add a `quest ci post` step (`if: always()`, `continue-on-error: true`), as quest's README section "Post CI results" shows.
- Give moq's `platform.yml` the same post step as quest's own copy.
- Keep the artifact uploads until the legacy Worker retires ([kixel-ai/quest's retire-cf-worker quest](https://github.com/kixel-ai/quest/blob/main/quest/m0/visibility/retire-cf-worker.md)), then delete them, except the [batch count](/quest/0.22.0/landing-counts/batch-count.md) report, which the red-suites filer reads. If the Worker hasn't retired when this lands, file an issue for the deletion.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: [kixel-ai/quest#1311](https://github.com/kixel-ai/quest/pull/1311) (`quest ci post`) merges and ships in a quest release that `nix flake update quest` can pin; check the PR state and quest's tags

## Closes

- [#10456](https://github.com/moq-dev/moq/issues/10456)
