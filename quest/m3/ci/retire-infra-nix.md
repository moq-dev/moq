# [M] Hand off infra/nix and infra/mbx to shared nix.kixel.quest and public B2 mbx cache

## Goal

`moq-dev/moq` stops maintaining its own Nix binary cache Worker (`infra/nix/`) and per-repo `mbx` bucket config (`infra/mbx/`), moving onto the shared cross-repo `nix.kixel.quest` binary cache (which keeps `nix.moq.dev` aliased for external users) and the shared public Backblaze B2 `mbx` Rust cache:

- `flake.nix`, `.github/workflows/cache.yml`, `.github/workflows/cache-warm.yml`, and `.github/workflows/release-nix.yml` push through `quest cache push` (replacing `sh/gh/cache.sh`, `sh/gh/cache-runtime.sh`, and `infra/nix/justfile`), and `infra/nix/` is deleted once `nix.kixel.quest` serves `nix.moq.dev` with all existing release paths verified.
- Hosted cross-platform and Nightly `mbx` jobs switch from `mbx-moq-dev` to the shared public B2 `mbx-public` bucket so `moq` shares compiled crate artifacts across repositories, and `infra/mbx/` is retired.
- External `nix run github:moq-dev/moq/<tag>#moq-relay --accept-flake-config` continues substituting cleanly from `nix.moq.dev` and `nix.kixel.quest`.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan`):

- ✅ Consolidate the Backblaze B2 Nix binary cache (already moved to B2 in [moq-dev/moq#9625](https://github.com/moq-dev/moq/pull/9625)) and public B2 `mbx` Rust cache (moved to B2 in [moq-dev/moq#9624](https://github.com/moq-dev/moq/pull/9624)) into shared cross-repo infrastructure hosted by `kixel.quest` rather than maintaining per-repo Workers and cache config inside `moq`.
- ✅ Scope this quest to the shared cache handoff and `infra/nix` / `infra/mbx` retirement only; leave migrating `moq`'s workflows and `sh/dispatch.sh` to `quest.toml` until smaller pilot repos prove the contract first (rejected: planning full `moq` `quest.toml` migration right away).

Implementation notes:

- Carry forward the ranged `If-Match` NAR resume fix (`moq-dev/moq#9604`, `#9625`) when `kixel.quest` takes over `nix.moq.dev`, and verify every existing release tag closure substitutes from `nix.moq.dev` and `nix.kixel.quest` in a clean container before deleting `infra/nix/`.
- Keep `nix.moq.dev` aliased to the shared cache Worker so existing pinned release flakes and user docs continue working with zero breakage.
- If `quest cache push` writes through Nix's HTTP or S3 store, carry over `infra/nix/justfile`'s `--option connect-timeout 0`: Nix 2.36 never retries a timed-out request, and its default 15 s cap failed about 1 in 10 Cache runs against B2 (Nightly triage of 2026-12-01).

Changed 2026-11-27 upstream ([kixel.quest's shared Nix cache](https://github.com/kixel-ai/kixel.quest/blob/main/quest/m0/nix-cache.md)): CI writes to the shared caches through a GitHub Actions OIDC exchange at `kixel.quest`, and the org signing and B2 write secrets are being deleted from `moq-dev`, so nothing here may come to depend on them.

- `cache.yml`, `cache-warm.yml`, and `release-nix.yml` get `id-token: write` and hold no signing or B2 secrets: `quest cache push` exchanges the job's OIDC token, and the Worker signs each `.narinfo`. Their `NIX_SIGNING_KEY` and `NIX_B2_*` inputs go.
- `release-nix.yml` runs only on package tags (`moq-relay-v*`, `moq-cli-v*`, `libmoq-v*`, `moq-gst-v*`), so the exchange must admit those admin-protected tag patterns, not only `v*` tags; a real package-tag run must upload to the release cache before the workflow switches (found re-reviewing [moq-dev/moq#9727](https://github.com/moq-dev/moq/pull/9727)).
- Each job names its own push targets, since `quest cache push` reads one `[repo].cache` list from `quest.toml`: the `cache-warm.yml` jobs push the dev shell plus libav, wasm, and sources (`sh/gh/cache.sh`); the runtime job pushes the dependency roots before `moq-relay`, `moq`, and `moq-boy` (`sh/gh/cache-runtime.sh`); the release job pushes the tag's package. Add a cache-only `quest.toml` or file upstream support for per-run targets. Keep the per-commit roots that keep the closures `just gh cache-rev` picks for Smoke substitutable (found re-reviewing [moq-dev/moq#9727](https://github.com/moq-dev/moq/pull/9727)).
- `.github/actions/rust-cache/action.yml` takes its `mbx-public` key from the same exchange ([kixel.quest's shared public mbx cache](https://github.com/kixel-ai/kixel.quest/blob/main/quest/m0/mbx-public.md)), so every job using it drops the `MBX_B2_*` inputs. `id-token: write` goes on each hosted job in the chain, including the callers of reusable workflows (Nightly's `platform` and `features` jobs), since a called workflow cannot raise its caller's `contents: read` ceiling. The self-hosted queue build stays local-only (found re-reviewing [moq-dev/moq#9727](https://github.com/moq-dev/moq/pull/9727) and [#9766](https://github.com/moq-dev/moq/pull/9766)).
- The action takes its read or write mode from the exchange's returned `mode`, lowered by `write: false`: the exchange grants write only to `main` push and schedule events, while the action today treats a `workflow_dispatch` run on `main` as a writer (found re-reviewing [moq-dev/moq#9727](https://github.com/moq-dev/moq/pull/9727)).
- New pushes are signed by `nix.kixel.quest-2`, while the release paths copied from `nix-moq-dev` keep their `nix.moq.dev-1` signatures, so `flake.nix`'s `nixConfig` trusts both keys.
- Roll out in two phases, since kixel.quest moves the `nix.moq.dev` alias only after `moq` pushes through the exchange and trusts `nix.kixel.quest-2`. Phase 1: switch `cache.yml`, `cache-warm.yml`, and `release-nix.yml` to `quest cache push`, trust both keys, add `nix.kixel.quest` as a substituter beside `nix.moq.dev` in every reader (the flake `nixConfig` and the Smoke and CI cache setup), and verify that Smoke substitutes a closure published only to `nix.kixel.quest`, so a revision `cache-rev` picks is never rebuilt from scratch. Phase 2, after kixel.quest copies the release paths and moves the alias: verify old tags through `nix.moq.dev` with only `nix.moq.dev-1`, then delete `infra/nix/` (found re-reviewing [moq-dev/moq#9727](https://github.com/moq-dev/moq/pull/9727) and [#9766](https://github.com/moq-dev/moq/pull/9766)).
- `release` ships its own `release-nix.yml`, which still signs with `NIX_SIGNING_KEY` and writes `nix-moq-dev`. Land the writer and `flake.nix` trust changes on `release` (through the cut or an infrastructure backport) before phase 2, or a patch tag published after the alias move misses both hostnames (found re-reviewing [moq-dev/moq#9727](https://github.com/moq-dev/moq/pull/9727)).
- Once nothing on `main` or `release` reads them, delete the `NIX_SIGNING_KEY`, `NIX_B2_*`, and `MBX_B2_*` secrets (repository and `cache-write` Environment), the B2 application keys behind them, and the `mbx-moq-dev` bucket; then delete the `cache-write` Environment once it holds no secret, with each workflow's `environment: cache-write`.

Decided 2026-12-04 (maintainer, `/quest-import` of [#10585](https://github.com/moq-dev/moq/issues/10585)): ✅ build caches leave the Backblaze B2 account a media service shares, since that service mints per-object keys there with an account-wide `writeKeys` key, which could mint a write key for any cache bucket. They move to a new B2 account holding only build caches (separate from the media account and from the ops backup account), folded into this quest (rejected: a separate quest):

- Any cache bucket `moq` still owns after the handoff moves to that account with the same privacy, encryption, and lifecycle rules, its consumers switch without downtime, and the old buckets and keys are deleted.
- ✅ The public Maven repository (`maven-moq-dev`, behind `maven.moq.dev`) moves to the same account under a new bucket name, since B2 bucket names are global (rejected: a separate release account; leaving it exposed to the minter). Pause `release-kt-*.yml` publishing (no Kotlin release runs) from the final copy until the cutover, so nothing lands in the old bucket after it. Copy every file version, hidden files included, and verify a restore of an older metadata version from the new bucket; repoint `BUCKET` and the `/file/` rewrite in `infra/maven/cloudflare.sh`, the default in `infra/maven/upload.py`, `infra/README.md`, `kt/README.md`, and the `concurrency` group and secrets in `release-kt-*.yml`; check `https://maven.moq.dev` serves every published `dev.moq` version from the new bucket; only then delete the old bucket.
- Confirm the shared `nix.kixel.quest` and `mbx-public` buckets are not on the media account; if they are, file it in [kixel-ai/kixel.quest](https://github.com/kixel-ai/kixel.quest) and link it under Waiting.
- Check what the new account bills before moving.

Tests: clean container test substituting both the current `devShells.default` and a released `moq-relay` tag from `nix.moq.dev` and `nix.kixel.quest`; a package-tag `release-nix.yml` run uploads through the exchange; a scheduled Nightly writes and a manually dispatched one only reads the shared `mbx` cache; confirm a Nightly macOS/Windows run hits the shared public `mbx` B2 cache; `just check` passes after deleting `infra/nix/` and `infra/mbx/`.

## Waiting

- kixel-ai/kixel.quest: `nix.kixel.quest` is live with its OIDC exchange, which admits `moq`'s package release tags ([its quest](https://github.com/kixel-ai/kixel.quest/blob/main/quest/m0/nix-cache.md)); check once `https://nix.kixel.quest/nix-cache-info` responds 200. Phase 1 needs only this; the `nix.moq.dev` alias move follows it.
- kixel-ai/kixel.quest: the shared public B2 `mbx-public` bucket and the exchange's scoped keys for it are live ([its quest](https://github.com/kixel-ai/kixel.quest/blob/main/quest/m0/mbx-public.md)); check once that quest's file is deleted on kixel.quest's `main`.
- Maintainer (action): create the caches-only B2 account (it needs the account owner's signup and billing) and add its master key to Bitwarden Secrets Manager; check that `bws` lists it.
- kixel-ai/quest: `quest cache push` ships on `main`; check once `quest cache push --help` is available in `moq`'s pinned `quest` flake input.

## Closes

- [#10585](https://github.com/moq-dev/moq/issues/10585)

## Related

- [Confirm nix.moq.dev no longer drops NAR streams](/quest/m3/ci/nix-nar-stream.md) - verifies the B2 Worker's NAR resume behavior carried into `nix.kixel.quest`
- [R2's Rust cache is torn down](/quest/m3/ci/mbx-b2.md) - finishes tearing down the older R2 `mbx` bucket
- [Verify the B2 Rust cache](/quest/m3/ci/mbx-b2-verify.md) - measures B2 `mbx` hit rates and egress
