# [M] Run scheduled and push-to-main x86 Linux CI on public-async runners

## Goal

Move `moq`'s trusted async x86_64 Linux CI jobs (`nightly`'s six x86_64 reusable workflows: `ietf-conformance`, `quic-interop`, `runner-vm`, `android`, `c`, `cpp`, plus `nightly`'s `rs tsan` matrix rows; the daily `smoke`, `interop`, `ts`, and `video` workflows; and the weekly `smoke-toolchain` workflow) from GitHub's hosted runners to the self-hosted `public-async` runners on upstream `main`, keeping releases, publishing, benchmark/timing and `instructions` measurement jobs, non-x86 legs, and branch/fork dispatches on hosted runners.

## Plan

Decided 2026-12-12 (maintainer, [kixel-ai/dotfiles#993](https://github.com/kixel-ai/dotfiles/pull/993)): ✅ move trusted async x86_64 Linux CI jobs onto `azure-ci`'s low-priority `public-async` slots; keep releases, publishing, measurement jobs, and ARM/macOS/Windows legs on hosted runners; keep GitHub `schedule:` triggers while leaving batching to `kixel-ai/quest`'s `nightly-batch`.

Implementation:
1. **Allowlist the reusable workflows upstream first:** GitHub runner-group workflow restrictions match the workflow file that defines each job (`job_workflow_ref`, as `public.moq-dev` already does by allowlisting `queue-build.yml` rather than `queue.yml`). Before switching `nightly`'s six reusable workflows (`ietf-conformance.yml`, `quic-interop.yml`, `runner-vm.yml`, `android.yml`, `c.yml`, `cpp.yml`), add those six main-pinned paths to `kixel-ai/dotfiles`'s `nixos/modules/ci-public-workflows.nix` and update the live `public-async` runner group's `selected_workflows` (and remove `instructions.yml` from that list).
2. **Routing guard:** Guard every switched job so only upstream `main` uses `public-async` and `workflow_dispatch` on branches or forks stays on hosted runners (otherwise those runs sit queued for 24 hours):
   ```yaml
   runs-on: ${{ github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq' && fromJSON('["self-hosted","public-async"]') || 'ubuntu-latest' }}
   ```
   (Substitute `'ubuntu-24.04'` where the workflow currently uses `ubuntu-24.04`.)
   - For `suite-tests.yml`'s `rs tsan core`, `rs tsan relay`, and `rs tsan media` matrix rows (`runner: ubuntu-24.04` at `runs-on: ${{ matrix.runner || 'ubuntu-24.04-arm' }}`), switch only when `matrix.runner == 'ubuntu-24.04'` on upstream `main`:
     ```yaml
     runs-on: ${{ matrix.runner == 'ubuntu-24.04' && github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq' && fromJSON('["self-hosted","public-async"]') || matrix.runner || 'ubuntu-24.04-arm' }}
     ```
   - For the six reusable workflows called by `nightly.yml` (two of which, `quic-interop.yml` and `runner-vm.yml`, also support direct `workflow_dispatch`), pass a runner input from `nightly.yml` (defaulting to `ubuntu-24.04` when invoked directly) or apply the same `github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq'` guard after allowlisting all six.
3. **Scope boundaries:**
   - Switch `nightly`'s six x86_64 reusable workflows and `rs tsan` matrix rows (keeping its ARM legs and benchmark/measurement rows hosted), plus the x86_64 Linux jobs in `smoke.yml` (keeping its non-Linux matrix legs hosted), `interop.yml`, `ts.yml`, `video.yml`, and `smoke-toolchain.yml`.
   - Keep `instructions.yml` on `ubuntu-24.04`: it is a measurement workflow whose Kixel Quest `kixel-bisect/*` branch dispatches cannot run on main-only `public-async` and must match nightly `main` runs' runner class, fingerprint, path length, and host load (`bench/README.md`, `.github/workflows/instructions.yml`), consistent with the measurement-job exclusion from [kixel-ai/dotfiles#993](https://github.com/kixel-ai/dotfiles/pull/993).
   - Jobs that only read with a secret (such as R2 corpus downloads) may move; jobs that publish, deploy, or push stay hosted.
4. **Verify privileges and durations:** Check each switched workflow's first run on `main` after landing. Any job requiring a kernel module, `/dev` device, or container privilege unavailable on `public-async` stays on its hosted runner with the reason documented. Report before/after durations and any jobs kept hosted.
5. Run `quest gate just ci origin/main` (covering `just gh check`, `actionlint`, `zizmor`, and workflow tests).

## Waiting

- kixel-ai/dotfiles: the `public-async` runners come online on `azure-ci` (`quest/m0/azure-compute/public-async-slots.md`, [kixel-ai/dotfiles#994](https://github.com/kixel-ai/dotfiles/pull/994)). Check with `gh api orgs/moq-dev/actions/runner-groups --jq '.runner_groups[] | select(.name == "public-async") | .runners_url'` and confirm its runners report `status == "online"`.

## Closes

- [#11420](https://github.com/moq-dev/moq/issues/11420)

## Related

- [20-minute release checks](/quest/0.22.0/ci/release-checks-fast.md) - signal-only nightly batching (#10164)
- [6-hour signal-only batches](/quest/0.22.0/ci/nightly-batch.md) - cadence and batching for scheduled workflows
