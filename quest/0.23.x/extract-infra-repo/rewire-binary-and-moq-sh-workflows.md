# [S] Rewire binary apt/rpm and moq.sh triggers to moq-dev/infra

## Goal

Rewire `moq-dev/moq`'s binary release workflows (`release-binary.yml`, `moq-cli.yml`, `moq-relay.yml`, `moq-gst.yml`, and `sh/gh/trigger-repo-publish.sh`) to dispatch `apt-repo.yml`, `rpm-repo.yml`, and `moq-sh.yml` in `moq-dev/infra` using a scoped `moq-bot` token, keep the post-apt `smoke.yml` barrier inside `moq-dev/moq` so `moq-dev/infra` needs zero write permissions back into `moq-dev/moq`, and remove `moq-sh` dry-run/CI hooks from `platform.yml` and `weekly-release.yml` while keeping `.github/workflows/{apt-repo,rpm-repo,moq-sh}.yml` and their `alert.yml` entries on `main` until the rewired callers reach `release`.

Non-goals: deleting `infra/{apt,rpm,moq-sh}/` from `moq-dev/moq` yet (handled by the epic README once all rewire children merge); rewiring Go FFI or Kotlin Maven publishers (handled in parallel by [rewire-go-and-maven-publishers](/quest/0.23.x/extract-infra-repo/rewire-go-and-maven-publishers.md)); deleting `.github/workflows/{apt-repo,rpm-repo,moq-sh}.yml` or `publish` Environment secrets from `moq-dev/moq` before `release` carries the rewired workflows.

## Plan

1. **Separate same-repo and cross-repo dispatches with strict privilege boundaries**:
   - In `.github/workflows/release-binary.yml` and `.github/workflows/moq-gst.yml`, keep the `release` job (`contents: write`, `actions: write`, no `environment:`) creating the GitHub Release and dispatching only same-repo package managers (`release-brew.yml` and, for `moq-cli-v*` / `moq-relay-v*`, `release-winget.yml`).
   - Add a separate `dispatch-infra` job (`needs: [release]`, `if: github.ref_type == 'tag'`, `environment: bot`, `permissions: { contents: read }`) that mints a short-lived `moq-bot` token via `actions/create-github-app-token` scoped exclusively to `owner: moq-dev`, `repositories: infra`, `permission-actions: write`, and dispatches on `moq-dev/infra`'s `main`:
     - `apt-repo.yml` with `-f "tag=$TAG"` and `-f "dispatch_id=$DISPATCH_ID"`,
     - `rpm-repo.yml` with `-f "tag=$TAG"`, and
     - `moq-sh.yml` (for `moq-cli-v*` and `moq-relay-v*` tags only).
   - Add a lightweight `dispatch-smoke` job (`needs: [dispatch-infra]`, `if: github.ref_type == 'tag'`, `permissions: { contents: read, actions: write }`, no `environment:`) that dispatches `.github/workflows/release-smoke.yml` on `main` with `tag=$TAG` and `dispatch_id=$DISPATCH_ID`, keeping `actions: write` off `dispatch-infra` and ensuring `release-smoke.yml` starts only after `apt-repo.yml` is queued.
   - Add `secrets: inherit` to `.github/workflows/moq-cli.yml` and `.github/workflows/moq-relay.yml` (matching `release-shared-ffi.yml`) so tag pushes pass the `bot` Environment secrets into `release-binary.yml`'s `dispatch-infra` job, while `.github/workflows/weekly-release.yml` continues calling `moq-cli.yml` and `moq-relay.yml` without `secrets: inherit` (and `dispatch-infra` stays gated on `github.ref_type == 'tag'`).
   - Split or parameterize `sh/gh/trigger-repo-publish.sh` cleanly between same-repo package-manager dispatches (`--local`) and `moq-dev/infra` dispatches (`--infra`) so neither job holds tokens it does not use.
2. **Preserve the post-apt `smoke.yml` barrier inside `moq-dev/moq`**:
   - Extract the `smoke` job from `.github/workflows/apt-repo.yml` into a thin `.github/workflows/release-smoke.yml` (`name: Release smoke`, `on: workflow_dispatch` with `tag` and `dispatch_id`, `permissions: { contents: read, actions: write }`).
   - First locate and wait for `moq-dev/infra`'s `apt-repo.yml` run matching `dispatch_id` (or `tag`) via `gh run list --repo moq-dev/infra` + `gh run watch --repo moq-dev/infra --exit-status` (read-only against public `moq-dev/infra`, failing loud if `apt-repo.yml` failed or was cancelled), then run the existing `moq-dev/moq` package-publisher wait loop and `gh workflow run smoke.yml --ref main -f "tag=$TAG"`.
3. **Remove `moq-sh` dry-run/CI hooks while preserving `release`-branch compatibility**:
   - Keep `.github/workflows/apt-repo.yml`, `.github/workflows/rpm-repo.yml`, and `.github/workflows/moq-sh.yml` (plus their existing `alert.yml`, `sh/gh/alert.test.ts`, and `.github/actionlint.yaml` entries) on `main` until the rewired callers reach `release`: GitHub Actions only allows `workflow_dispatch` on `--ref release` while the workflow file exists on the default branch (`main`), so deleting them from `main` early would break `0.22.x` patch releases cut from `release` (and drop alert coverage for those runs). In `main`'s copy of `.github/workflows/moq-sh.yml`, drop the `on.push` trigger (and the then-unused `workflow_call`), keeping only `workflow_dispatch`, so merging `main` into `release` after `infra/moq-sh/` is deleted does not fire a failing `moq-sh.yml` push run (`release` keeps its own `on.push` trigger until the cut). Mark each of the three files with a short deprecation comment pointing to `moq-dev/infra` and the post-`release`-cut cleanup in [retire-infra-nix](/quest/0.24/retire-infra-nix.md).
   - Remove the `release-moq-sh` job from `.github/workflows/weekly-release.yml`.
   - Remove `infra/moq-sh/**` from `on.push.paths` and remove the `Installer fixtures` and `Installer smoke` steps from `.github/workflows/platform.yml` (macOS coverage now lives in `moq-dev/infra`'s CI).
   - Add `Release smoke` to `.github/workflows/alert.yml` (and `.github/actionlint.yaml` if needed) and update `.github/workflows/smoke.yml` comments.
4. **Verify**: run `just gh check` (`actionlint`, `zizmor`, `alert.sh check-coverage`), `just gh test` (including `sh/gh/alert.test.ts`), and `just shell check` on `sh/gh/trigger-repo-publish.sh`.

Public API: none. Wire: none.

## Required

- [Bootstrap moq-dev/infra with Workers, publishers, and protected deploy workflows](/quest/0.23.x/extract-infra-repo/bootstrap-infra-repo.md) - `apt-repo.yml`, `rpm-repo.yml`, `moq-sh.yml`, and the `moq-bot` `actions: write` grant must exist in `moq-dev/infra` first

## Related

- [#14623](https://github.com/moq-dev/moq/issues/14623) - umbrella issue
- [Rewire Go FFI and Kotlin Maven publishers to moq-dev/infra](/quest/0.23.x/extract-infra-repo/rewire-go-and-maven-publishers.md) - parallel sibling rewiring Go and Kotlin publishers
