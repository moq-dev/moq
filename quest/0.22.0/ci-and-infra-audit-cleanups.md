# [M] Clean up temporary CI workflows, B2 worker errors, Nix pins, bench builds, and infra docs

## Goal

Small infra and CI loose ends surfaced by the 2026-11-28 audit and the retroactive review of PRs merged under quest v0.27.0 to v0.29.0 are cleaned up:
1. Temporary `.github/workflows/central-check.yml` (which runs `kixel-ai/rust2:main` code with `SIGNING_KEY` and `MAVEN_CENTRAL_*`) is deleted once Maven Central validation is no longer needed.
2. `infra/nix/src/worker.ts` distinguishes B2 cap/signature `401`/`403` errors instead of disabling the cache for 60 s on any 403, and the first `0.22` tag's `Release Nix` B2 push is verified.
3. `sh/rs/instructions.sh` drops its hardcoded `"moq-pattern matching"` entry once `delete-moq-pattern` lands, and `flake.nix`'s frozen `rust2` pin (`cda8fc3e`) is reconciled with `kixel-ai/swole`.
4. `infra/README.md:45-48` reflects the narrowed `moq-sh` token scope instead of the old account-wide `Workers Editor` role.
5. The `nix.moq.dev` Worker never turns a B2 throttle into a cached miss, and its NAR resume survives Cloudflare's subrequests.
6. `flake.lock`'s `nixpkgs` node stays on the rev the pinned `quest` input locks, and the Nightly route benchmarks build their release tests once.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ batch these four non-blocking infra/CI cleanups in `m3`.

Caused by [moq-dev/moq#9519](https://github.com/moq-dev/moq/pull/9519), [moq-dev/moq#9520](https://github.com/moq-dev/moq/pull/9520), [moq-dev/moq#9625](https://github.com/moq-dev/moq/pull/9625), [moq-dev/moq#9632](https://github.com/moq-dev/moq/pull/9632), [moq-dev/moq#9555](https://github.com/moq-dev/moq/pull/9555), [moq-dev/moq#9755](https://github.com/moq-dev/moq/pull/9755), and [moq-dev/moq#9517](https://github.com/moq-dev/moq/pull/9517).

- **Delete `central-check.yml` (`#9519`, `#9520`):** `.github/workflows/central-check.yml:28-75` and `.github/justfile:141-144` run `ffi/release/central.sh` from `kixel-ai/rust2:main` inside `moq-dev/moq`'s `publish` Environment with `SIGNING_KEY`, expanding the GPG signing key's trust boundary with no tracking quest to remove it. Delete once Maven Central validation is finished.
- **`nix.moq.dev` B2 Worker (`#9625`, `#9632`):** inspect B2 XML error codes in `infra/nix/src/worker.ts:179-182` before returning 500, and verify the first `0.22` release tag's `Release Nix` upload to B2 succeeds (`#9632` closed `nix-b2` without exercising a real tag push).
- **Instruction benchmarks (`#9555`, `#9755`):** remove `"moq-pattern matching"` from `sh/rs/instructions.sh:44` after delete-moq-pattern lands, and move off the frozen `rust2` pin `cda8fc3e` once the `swole` bench harness migration lands.
- **Docs (`#9517`):** update `infra/README.md:45-48` to match `quest/0.22.0/release/moq-sh-deploy.md:20-22` (`Workers Scripts Write`, `Account Settings Read`, `Workers Routes Write`).

Found by the retroactive review of PRs merged under quest v0.27.0 to v0.29.0; the fixing PR lists each under `## Caused by`:

- **B2 throttling becomes a one-hour miss (`#9625`):** `infra/nix/src/worker.ts:172-175` and `:189-192` set `failed` on a 429, 5xx, or fetch error, but `:222-224` still answers 404 (adding only `no-store`). Nix caches that as a negative narinfo for `narinfo-cache-negative-ttl` (1 h) whatever `Cache-Control` says, and a CI-only path misses the release bucket, so one throttled CI-bucket read forces source builds for an hour. Answer 503 with a short `Retry-After` when any lookup was inconclusive, keep 404 for a definite miss in every bucket, and update the comments at `:65-66` and `:185-188`. Caused by [moq-dev/moq#9625](https://github.com/moq-dev/moq/pull/9625) (found by reviewer).
- **The signed NAR resume fails through Cloudflare (`#9625`):** `worker.ts:120` signs `If-Match` with aws4fetch, which exempts only `range`. Cloudflare does not forward conditional headers on Worker subrequests, so B2 rejects every resume's signature with 403 and the loop exhausts its resumes, undoing [moq-dev/moq#9604](https://github.com/moq-dev/moq/pull/9604)'s fix. Send the resume as a ranged GET without `If-Match`, then require a 206 whose ETag equals the first response's and whose `Content-Range` starts at the bytes sent with the first response's total; on a mismatch, error the stream as an object changed mid-read. [Hand off infra/nix](/quest/0.22.0/ci/retire-infra-nix.md) carries this resume forward, so fix it before that handoff. Caused by [moq-dev/moq#9625](https://github.com/moq-dev/moq/pull/9625) (found by reviewer).
- **Dependabot moves quest's nixpkgs (`#9773`):** `flake.nix:27` sets `nixpkgs.follows = "quest/nixpkgs"` so every repository's dev shell shares one C compiler and mbx shares build scripts and proc macros across them, but the Dependabot `nix` group (pattern `*`, `.github/dependabot.yml:14-23`) moved the `nixpkgs` lock node from 9996594 to 93a9ed0 while the pinned quest rev still locks 9996594 ([moq-dev/moq#9926](https://github.com/moq-dev/moq/pull/9926)). Re-lock the node from quest's lock, keep Dependabot off it (an ignore, so quest bumps are its only source), and have `just check` fail when the node differs from the pinned quest rev's lock. Caused by [moq-dev/moq#9773](https://github.com/moq-dev/moq/pull/9773) (found by reviewer).
- **The route benchmarks build release tests twice (`#9751`):** `test/route-bench.sh:14` and `test/route-sweep.sh`'s ignored-sweep step both run `just rs test -p moq-net --release`, and `rs/justfile:386` adds `--tests`, so two parallel Nightly jobs each build and fat-LTO link the library and its `group_charge`, `send`, and integration targets while their filters select only `route::tests::` library tests. Pass `--lib` to both, or build one `cargo nextest archive --lib` both run from. Caused by [moq-dev/moq#9751](https://github.com/moq-dev/moq/pull/9751) (found by reviewer).

Public API: none. Wire: none.
