# [M] Run scheduled and push-to-main x86 Linux CI on public-async runners

## Goal

Move `moq`'s trusted async x86_64 Linux CI jobs (`nightly`'s x86_64 legs: `ietf-conformance`, `quic-interop`, `runner-vm`, `android`, `c`, `cpp`; the daily `smoke`, `interop`, `ts`, `video`, and `instructions` workflows; and the weekly `smoke-toolchain` workflow) from GitHub's hosted runners to the self-hosted `public-async` runners on upstream `main`, keeping releases, publishing, benchmark/timing measurement jobs, non-x86 legs, and branch/fork dispatches on hosted runners.

## Plan

Decided 2026-12-12 (maintainer, [kixel-ai/dotfiles#993](https://github.com/kixel-ai/dotfiles/pull/993)): ✅ move trusted async x86_64 Linux CI jobs onto `azure-ci`'s low-priority `public-async` slots; keep releases, publishing, measurement jobs, and ARM/macOS/Windows legs on hosted runners; keep GitHub `schedule:` triggers while leaving batching to `kixel-ai/quest`'s `nightly-batch`.

Implementation:
1. **Routing guard:** The `public-async` runner group admits only main-pinned top-level workflows listed in `kixel-ai/dotfiles`'s `nixos/modules/ci-public-workflows.nix` (`nightly`, `smoke`, `interop`, `ts`, `video`, `instructions`, `smoke-toolchain`). Guard every switched job so only upstream `main` uses `public-async` and `workflow_dispatch` on branches or forks stays on hosted runners (otherwise those runs sit queued for 24 hours):
   ```yaml
   runs-on: ${{ github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq' && fromJSON('["self-hosted","public-async"]') || 'ubuntu-latest' }}
   ```
   (Substitute `'ubuntu-24.04'` where the workflow currently uses `ubuntu-24.04`.)
2. **Reusable workflows called by `nightly.yml`:** `ietf-conformance.yml`, `quic-interop.yml`, `runner-vm.yml`, `android.yml`, `c.yml`, and `cpp.yml` are not themselves in `public-async`'s allowlist, and `quic-interop.yml` and `runner-vm.yml` also accept direct `workflow_dispatch`. Pass `runs-on` (or a boolean `self-hosted-async` / runner JSON input) from `nightly.yml` into each reusable workflow, defaulting to `ubuntu-24.04` when invoked directly, rather than switching unconditionally inside the reusable workflow.
3. **Scope boundaries:**
   - Switch only x86_64 Linux legs in `nightly.yml` (keep its ARM legs and benchmark/measurement rows hosted), plus the x86_64 Linux jobs in `smoke.yml` (keeping its non-Linux matrix legs hosted), `interop.yml`, `ts.yml`, `video.yml`, `instructions.yml`, and `smoke-toolchain.yml`.
   - Jobs that only read with a secret (such as R2 corpus downloads) may move; jobs that publish, deploy, or push stay hosted.
   - Any workflow not in the seeded allowlist also needs a matching entry in `kixel-ai/dotfiles`'s `nixos/modules/ci-public-workflows.nix`.
4. **Verify privileges and durations:** Check each switched workflow's first run on `main` after landing. Any job requiring a kernel module, `/dev` device, or container privilege unavailable on `public-async` stays on its hosted runner with the reason documented. Report before/after durations and any jobs kept hosted.
5. Run `quest gate just ci origin/main` (covering `just gh check`, `actionlint`, `zizmor`, and workflow tests).

## Waiting

- kixel-ai/dotfiles: the `public-async` runners come online on `azure-ci` (`quest/m0/azure-compute/public-async-slots.md`, [kixel-ai/dotfiles#994](https://github.com/kixel-ai/dotfiles/pull/994)). Check with `gh api orgs/moq-dev/actions/runner-groups --jq '.runner_groups[] | select(.name == "public-async") | .runners_url'` and confirm its runners report `status == "online"`.

## Closes

- [#11420](https://github.com/moq-dev/moq/issues/11420)

## Related

- [20-minute release checks](/quest/m3/ci/release-checks-fast.md) - signal-only nightly batching (#10164)
- [6-hour signal-only batches](/quest/m3/ci/nightly-batch.md) - cadence and batching for scheduled workflows
