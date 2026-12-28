# [S] Rewire Go FFI and Kotlin Maven publishers to moq-dev/infra

## Goal

Rewire `release-go-ffi.yml`, `sh/go/publish-ffi.sh`, `release-kt-ffi.yml`, and `release-kt-lib.yml` so `moq-dev/moq` stages Go module proxy and signed Maven bundles locally and dispatches `moq-dev/infra`'s `go-proxy.yml` and `maven-repo.yml` workflows via a scoped `moq-bot` token (waiting synchronously for completion), removing `moq-dev/moq`'s runtime and dry-run dependency on `infra/go/` and `infra/maven/`.

Non-goals: deleting `infra/go/` or `infra/maven/` from `moq-dev/moq` yet (handled by the epic README once all rewire children merge); rewiring apt/rpm/`moq.sh` workflows (handled in parallel by [rewire-binary-and-moq-sh-workflows](/quest/0.23.x/extract-infra-repo/rewire-binary-and-moq-sh-workflows.md)); migrating `maven.moq.dev` from Backblaze B2 to Cloudflare R2 (owned by [retire-infra-nix](/quest/0.24/retire-infra-nix.md)); deleting `R2_*` or `MAVEN_B2_*` secrets from `moq-dev/moq` before `release` carries these workflows.

## Plan

1. **Decouple `sh/go/publish-ffi.sh` from `infra/go/` and stage `go-proxy-bundle`**:
   - Refactor `sh/go/publish-ffi.sh` (or add a dedicated `--out <dir>` staging mode alongside `--dry-run`) so building the GOPROXY `.zip`/`.mod`/`.info` tree and `sums.txt` uses only `sh/go/modzip` (already in `moq-dev/moq`) and never resolves or sources `infra/go/`.
   - In `.github/workflows/release-go-ffi.yml`, have `package` (or `stage-proxy`) run `just go publish-ffi --dry-run --out go-proxy-bundle` and upload the `go-proxy-bundle` artifact (keeping `publish-dry-run` on non-tag runs exercising the exact same staging codepath with zero secrets).
   - Switch `release-go-ffi.yml`'s `publish` job from `environment: publish` (`R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`) to `environment: bot` (`APP_CLIENT_ID`, `APP_PRIVATE_KEY`), mint a short-lived `moq-bot` token via `actions/create-github-app-token` scoped exclusively to `owner: moq-dev`, `repositories: infra`, `permission-actions: write`, dispatch `moq-dev/infra`'s `go-proxy.yml` on `main` with `tag=${{ github.ref_name }}`, `run_id=${{ github.run_id }}`, and a unique `dispatch_id`, and **wait synchronously** (`gh run list` + `gh run watch --repo moq-dev/infra`) for the dispatched run to succeed. Failing loud on non-success guarantees `release-shared-ffi.yml`'s downstream `go-wrapper` job (`release-go.yml`) never runs before `go.moq.dev` serves the new version.
2. **Rewire Kotlin Maven publishing (`release-kt-ffi.yml` and `release-kt-lib.yml`)**:
   - Keep Gradle GPG signing in each workflow's `package` job (`environment: publish`, `SIGNING_KEY`, `SIGNING_PASSWORD`), producing the signed `kotlin-package` and `kotlin-wrapper` artifacts unchanged.
   - Switch each workflow's `publish` job from `environment: publish` (`MAVEN_B2_ACCESS_KEY_ID`, `MAVEN_B2_SECRET_ACCESS_KEY`) to `environment: bot` (`APP_CLIENT_ID`, `APP_PRIVATE_KEY`), mint a short-lived `moq-bot` token scoped exclusively to `owner: moq-dev`, `repositories: infra`, `permission-actions: write`, dispatch `moq-dev/infra`'s `maven-repo.yml` on `main` with `ref`, `run_id=${{ github.run_id }}`, `artifact` (`kotlin-package` or `kotlin-wrapper`), `reuse=dev.moq:moq`, and `dispatch_id`, and **wait synchronously** (`gh run watch --repo moq-dev/infra`) for the upload to succeed so failures still alert through `moq-dev/moq` and retry-on-publish still reuses the already-signed artifact.
   - Preserve the manual `release`-branch backfill path (`gh workflow run release-kt-ffi.yml --ref release -f tag=moq-ffi-v...`): `package` stages `kotlin-package` under the dispatched run's `github.run_id`, and `publish` passes `ref=release` + `run_id=${{ github.run_id }}` to `moq-dev/infra`'s `maven-repo.yml`.
   - Confirm `.github/workflows/release-shared-ffi.yml`'s `go` and `kotlin` caller jobs keep `secrets: inherit` (needed for both `publish` signing and `bot` dispatch) and update its comments.
3. **Update local recipes and docs**:
   - Update `sdk/justfile`: keep `go-publish-ffi` staging/dry-running locally via `sh/go/publish-ffi.sh` without `infra/go/`, and update `kt-publish` (remove the `infra/maven/upload.py` invocation or point manual uploads to `moq-dev/infra`'s `maven/upload.py`).
   - Update `go/ffi/README.md` and `kt/README.md` to reference `moq-dev/infra` for `go.moq.dev` and `maven.moq.dev` publishing and `bot` Environment dispatch.
4. **Verify**: run `just go publish-ffi --dry-run` against a test tarball (confirming zero dependency on `infra/go/`), `just gh check` (`actionlint`, `zizmor`, `alert.sh check-coverage`), `just gh test`, and `just shell check`.

Public API: none. Wire: none.

## Required

- [Bootstrap moq-dev/infra with Workers, publishers, and protected deploy workflows](/quest/0.23.x/extract-infra-repo/bootstrap-infra-repo.md) - `go-proxy.yml`, `maven-repo.yml`, the read-only artifact token, and the `moq-bot` `actions: write` grant must exist in `moq-dev/infra` first

## Related

- [#14623](https://github.com/moq-dev/moq/issues/14623) - umbrella issue
- [Rewire binary apt/rpm and moq.sh triggers to moq-dev/infra](/quest/0.23.x/extract-infra-repo/rewire-binary-and-moq-sh-workflows.md) - parallel sibling rewiring binary and installer workflows
- [Hand off infra/nix and infra/mbx to shared R2 caches and move Maven to R2](/quest/0.24/retire-infra-nix.md) - owns the `maven.moq.dev` B2->R2 cutover
