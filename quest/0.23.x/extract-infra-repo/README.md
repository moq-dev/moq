# [S] Extract infra/{apt,rpm,go,maven,moq-sh,corpus} to moq-dev/infra

## Goal

Move the six package/release-distribution and corpus directories (`infra/apt/`, `infra/rpm/`, `infra/go/`, `infra/maven/`, `infra/moq-sh/`, and `infra/corpus/`) out of `moq-dev/moq` into a dedicated, locked-down `moq-dev/infra` repository with zero downtime on `apt.moq.dev`, `rpm.moq.dev`, `go.moq.dev`, `maven.moq.dev`, `moq.sh`, and `corpus.moq.dev`, leaving `moq-dev/moq`'s release workflows calling thin cross-repo dispatch interfaces against `moq-dev/infra`.

Keep `infra/nix/` and `infra/mbx/` in `moq-dev/moq` for [retire-infra-nix](/quest/0.24/retire-infra-nix.md) (do not block this extraction on `0.24`), and keep `moq-dev/moq`'s read-only `corpus` Environment (`CORPUS_R2_*`) for `test/video-quality` and `suite-weekly.yml`.

Non-goals: changing live public endpoint URLs or package layouts; migrating `infra/nix/` or `infra/mbx/`; performing the `maven.moq.dev` Backblaze B2 to Cloudflare R2 cutover here (owned by [retire-infra-nix](/quest/0.24/retire-infra-nix.md)); moving these Workers into `moq-dev/moq.dev` (rejected when [moq-dev/moq.dev#347](https://github.com/moq-dev/moq.dev/issues/347) closed); tracking ongoing `moq-dev/infra` work as quests in `moq-dev/moq` once `moq-dev/infra` is bootstrapped (track follow-up work there via issues in `moq-dev/infra`).

## Plan

Decided 2026-12-27 (maintainer, `/quest-import` of [#14623](https://github.com/moq-dev/moq/issues/14623)): ✅ plan in `quest/0.23.x/extract-infra-repo/` to extract `infra/{apt,rpm,go,maven,moq-sh,corpus}` into a dedicated `moq-dev/infra` repository without waiting on `quest/0.24/retire-infra-nix.md` (rejected: gating on `0.24` `retire-infra-nix.md`; keeping the six configs permanently in `moq-dev/moq`; moving them into `moq-dev/moq.dev`, which was already rejected when [moq-dev/moq.dev#347](https://github.com/moq-dev/moq.dev/issues/347) closed).

Shared cross-repo trust boundary across this epic:

- **One-way dispatch (`moq-dev/moq` -> `moq-dev/infra`)**: `moq-dev/moq` release jobs running in the `bot` Environment mint a short-lived `moq-bot` token scoped to `owner: moq-dev`, `repositories: infra`, `permission-actions: write` (keeping `contents: write` off `bot`-credentialed jobs) and dispatch `moq-dev/infra`'s `main`-only workflows. Because GitHub App permissions are App-wide (`moq-bot` receives its full permission set on `moq-dev/infra`), `moq-dev/infra`'s `main` ruleset must grant `moq-bot` **no bypass** so it cannot push workflow changes to `main`.
- **Zero write access back to `moq-dev/moq`**: `moq-dev/infra` never receives `moq-bot`'s write key or write permissions on `moq-dev/moq`. For `apt`, `rpm`, and `moq.sh`, `moq-dev/infra` reads public GitHub Releases on `moq-dev/moq` unauthenticated/read-only. For `go-proxy` and `maven-repo`, `moq-dev/infra` reads Actions artifacts from `moq-dev/moq` using a strictly read-only credential (`actions: read` + `metadata: read` on `moq-dev/moq` only) after verifying the run's workflow path, event, ref, and commit SHA (exact match on protected `moq-ffi-v*` tags; ancestor-or-equal via compare API on `refs/heads/release` so publish retries survive newer `release` commits). The post-apt `smoke.yml` trigger stays in `moq-dev/moq`.
- **Bucket and Cloudflare write secrets move to `moq-dev/infra`**: `CLOUDFLARE_API_TOKEN`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`, `R2_ACCOUNT_ID`, and `MAVEN_B2_*` move to `moq-dev/infra`'s protected `publish` Environment (admitting `main` only). `SIGNING_KEY` and `SIGNING_PASSWORD` are provisioned in `moq-dev/infra`'s `publish` Environment for apt/rpm signing and remain in `moq-dev/moq`'s `publish` Environment for Gradle Kotlin artifact signing.
- **Interaction with [retire-infra-nix](/quest/0.24/retire-infra-nix.md)**: `infra/nix/` and `infra/mbx/` stay in `moq-dev/moq` until `retire-infra-nix.md` retires them, while `infra/maven/` moves to `moq-dev/infra`. Whichever quest lands second updates `maven.moq.dev`'s B2->R2 cutover and repo path accordingly (if this epic lands first, `retire-infra-nix.md`'s Maven B2->R2 cutover updates `maven/` in `moq-dev/infra` via an issue there).

This README's own final task, once all children merge:

1. **Delete the six extracted directories from `moq-dev/moq`**: remove `infra/apt/`, `infra/rpm/`, `infra/go/`, `infra/maven/`, `infra/moq-sh/`, and `infra/corpus/` while keeping `infra/nix/` and `infra/mbx/`.
2. **Trim remaining `infra/` files in `moq-dev/moq`**:
   - Update `infra/justfile` to keep only `mod mbx`, `mod nix`, and `deploy: just nix deploy`.
   - Trim `infra/README.md` to what stays in `moq-dev/moq` (`infra/nix`, `infra/mbx`, `pages-moq-dev`, the landing gate, the Rust build cache, and `moq-dev/moq`'s remaining Environments including read-only `corpus`), replacing the six extracted service runbooks with links to `moq-dev/infra` and the cross-repo dispatch contract.
3. **Remove stale CI, tooling, and doc pointers in `moq-dev/moq`**:
   - `sh/dispatch.d/gh.sh`: remove `infra/maven/|infra/go/` from `module tooling` and delete `module moq_sh` + `check_moq_sh`.
   - `sh/gh/tooling-tests.py` and `sh/gh/tooling-tests.test.py`: remove `"infra/maven"` from `TREES` and `"infra/go"` from `FLAT` (and update their test fixtures).
   - `quest.toml`: remove `"infra/go/"` and `"infra/maven/"` from `[tests.tooling] paths`.
   - `js/common/no-double-cast.allow`: remove `infra/go/src/worker.test.ts`.
   - `sh/js/workers.sh`: update the comment mentioning `infra/corpus`; keep checking `infra/nix` and `demo/pub`.
   - Confirm `.github/dependabot.yml` (`/infra/*`) continues covering `infra/nix` automatically.
   - Update path references in `doc/setup/repository.md`, `test/video-quality/README.md`, `test/video-quality/run.py`, `kt/moq/build.gradle.kts`, `kt/moq-ffi/build.gradle.kts`, `sh/kt/package.sh`, and `sh/gh/release.sh` to point to `moq-dev/infra` where appropriate.
4. **Sync `0.24` quest pointers**: update [retire-infra-nix](/quest/0.24/retire-infra-nix.md) (if still open, confirming `infra/maven/` now lives in `moq-dev/infra`) and [repo-layout](/quest/0.24/repo-layout/README.md) (if still open, noting the six `infra/` directories are extracted).
5. **Keep `release`-branch workflows and secrets until cutover**: do **not** delete `.github/workflows/{apt-repo,rpm-repo,moq-sh}.yml` (or their `alert.yml` entries) or `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`, `R2_ACCOUNT_ID`, `MAVEN_B2_ACCESS_KEY_ID`, `MAVEN_B2_SECRET_ACCESS_KEY`, or `CLOUDFLARE_API_TOKEN` from `moq-dev/moq`'s `publish` Environment while the `release` branch still runs pre-extraction workflows (`workflow_dispatch --ref release` requires those workflow files to remain on `main`). Retire those workflow files and secrets only after the rewired workflows reach `release` and publish cleanly (tracked alongside [retire-infra-nix](/quest/0.24/retire-infra-nix.md)'s post-cutover cleanup, leaving `SIGNING_KEY` and `SIGNING_PASSWORD` in place for Gradle Kotlin signing).
6. **Verify**: run `just ci` (`just gh check`, `just gh test`, `just js workers`, `just quest check`, `just md check`) and confirm `infra/nix` and `infra/mbx` recipes still work untouched.

Public API: none. Wire: none.

## Closes

- [#14623](https://github.com/moq-dev/moq/issues/14623)

## Related

- [Hand off infra/nix and infra/mbx to shared R2 caches and move Maven to R2](/quest/0.24/retire-infra-nix.md) - owns `infra/nix/`, `infra/mbx/`, `maven.moq.dev` B2->R2 cutover, and post-`release`-cut secret cleanup
- [Repository layout, tooling, and boundary cleanup](/quest/0.24/repo-layout/README.md) - umbrella repository cleanup
