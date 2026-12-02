# [S] Cache warms once per batch, not on every push

## Goal

`.github/workflows/cache.yml` runs as a `batch`-tier suite of moq's nightly entry workflow ([nightly batch](/quest/m3/ci/nightly-batch.md)), in a 6-hour batch whose range changed its inputs, instead of on every push to `main`. Every reader of what it publishes keeps a cache hit: Smoke's nix channel, and the dev shell that CI jobs and developer hosts substitute from `nix.moq.dev`. A batch's Cache run fails only on a real build or publish break.

## Plan

Decided 2026-11-30 (maintainer, cross-repo CI planning): heavy suites run on `main` every 6 hours when `main` changed. Cache should warm once per batch, or be deleted if nothing reads it.

Decided 2026-12-01 (maintainer, cross-repo release model): batches are signal only, and each suite runs only when its inputs changed. Releases gate on [moq's release checks](/quest/m0/release-checks.md) on their own candidate, so no release waits on Cache.

Something reads it, so warm per batch (agent finding, 2026-11-30):

- Smoke's nix channel (`.github/workflows/smoke.yml`) builds `moq-relay` and `moq` at `just gh cache-rev`, the newest `main` commit whose Cache run succeeded, so its closures substitute instead of compiling for 43 minutes.
- `flake.nix`'s `nixConfig` names `nix.moq.dev`, so every `./.github/actions/nix` job and every developer's `nix develop` substitutes the dev shell `sh/gh/cache.sh` publishes.
- `sh/gh/cache-runtime.sh` also publishes `moq-boy`, which no workflow in this tree builds. Before keeping it, find its deploy reader; if there is none, drop it.

Measured 2026-11-24 to 11-30: 443 runs (43 to 84 a day), 136 of them (31%) failed or cancelled. The cancellations are the `Runtime` job's concurrency group (`cancel-in-progress: false`), where each new push replaces the pending run. The failures are B2 refusing the cache's own traffic, not build breaks:

- [46499462682](https://github.com/moq-dev/moq/actions/runs/46499462682) `Warm (macos-latest)`: `refresh` got `503 SlowDown` ("Your account has made too many requests") on a narinfo, eight times.
- [46573845914](https://github.com/moq-dev/moq/actions/runs/46573845914) and [46395117240](https://github.com/moq-dev/moq/actions/runs/46395117240) `Runtime`: narinfo reads timed out after 15 s during `refresh` and `push`. [moq-dev/moq#10121](https://github.com/moq-dev/moq/pull/10121) has since lifted Nix's 15 s connect cap, which leaves the request volume.

Every run re-signs and re-uploads roots and refreshes the age of the whole closure (`just infra nix roots` and `refresh`), so the request volume grows with the push rate. The same B2 account serves mbx, and Nightly's `Features` job saw `503 SlowDown` from the `mbx-moq-dev` bucket on 11-30 ([Features finishes inside its job limit](/quest/m0/nightly/features-limit.md)). Count `SlowDown` lines per Nightly before and after, as [mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md) does, as the second check that the change helps.

Guidance:

- Cache's inputs are what its closures build from: `flake.nix`, `flake.lock`, `nix/`, `Cargo.lock`, `js/libav/`, and the crates `moq-relay`, `moq`, and `moq-boy` build from, plus its own workflow and scripts. It runs first in a batch that changed them, keeping `workflow_dispatch`. Smoke's nix channel in a batch should wait for that batch's Cache run, so it pins the commit the batch tests rather than the one before.
- In a batch, pass the commit the Cache job published to Smoke as an input, since a lookup of completed runs would find an older batch or an idle tick while this one is still running. When a batch selects Smoke but skips Cache, because no Nix input changed, Smoke falls back to `cache-rev`. `cache-rev`, which filters `--event push` today, also stays for a standalone Smoke dispatch: it finds the newest successful Cache publication, whether it ran in a batch or by dispatch, and keeps failing loudly when there is none.
- With one run per batch, the `Runtime` concurrency group cancels nothing. Keep a group so a manual dispatch cannot overlap a batch.
- The `nix-ci-moq-dev` bucket's lifecycle hides objects 14 days after their last upload (`infra/nix/lifecycle.json`), and a scoped Cache may not run for that long. Run its `refresh` in the weekly tier too, so the newest published closures never expire while their readers still pin them.
- Trade-off (agent recommendation, for review): `nix run github:moq-dev/moq#moq-relay` at a `main` commit newer than the last batch builds from source, and so does a dev-shell change until the next batch. The merge queue's landing workers keep their own local caches.

Public API: none. Wire: none.

## Required

- [Nightly batches scoped to what changed](/quest/m3/ci/nightly-batch.md) - the batch Cache moves into

## Related

- [Retire infra/nix](/quest/m3/ci/retire-infra-nix.md) - switches the same jobs to `quest cache push`. Whichever lands second merges in the other's change.
- [The cache check reads a typed throttled verdict](/quest/m3/ci/mbx-doctor-throttled.md) - the mbx side of the same B2 throttling
