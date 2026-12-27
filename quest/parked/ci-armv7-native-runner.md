# [M] Run targeted Rust tests and armv7 CLI smoke natively on public-aarch32

## Goal

Execute targeted Rust tests and a real publish/subscribe smoke test of the cross-compiled `armv7-unknown-linux-gnueabihf` `moq` binary natively on the trusted-ref `public-aarch32` Raspberry Pi runner on Nightly/post-land runs.

Non-goals: running untrusted pull-request code on self-hosted runners, wiring `public-aarch32` into the `release-gate` tier immediately, testing `v4l2` H.264 hardware encode (Pi 5 lacks an H.264 encoder), or Android `armeabi-v7a` chroot execution (separate follow-up).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [#12424](https://github.com/moq-dev/moq/issues/12424)):
- ✅ Trusted-ref nightly/post-land workflow on `[self-hosted, public-aarch32]` running targeted Rust tests + real `armv7` binary publish/subscribe smoke test (never on untrusted PRs), gated on [kixel-ai/dotfiles#1225](https://github.com/kixel-ai/dotfiles/pull/1225) registering `public-aarch32` in `moq-dev` (rejected: binary smoke only, wiring into `release-checks.yml` immediately).

Context: `.github/workflows/moq-cli.yml` and `.github/workflows/release-binary.yml` cross-compile `armv7-unknown-linux-gnueabihf` on arm64 without ever executing it, so 32-bit `usize`/alignment/atomics/glibc link regressions go undetected. GitHub's arm64 runners lack AArch32 execution support.

Steps:
- Add a trusted-ref workflow (triggered from Nightly / `push: [main]` / `workflow_dispatch` with read-only `GITHUB_TOKEN`, never `pull_request` or `pull_request_target`) targeting `[self-hosted, public-aarch32]` with strict repository and ref guards matching our self-hosted runner policy.
- Run targeted 32-bit-sensitive Rust unit/integration tests natively on `armv7` (covering `kio`, `kixel-net`, `moq-net`, `kuic`, `moq-mux`, `moq-cli`, etc.) to catch `usize`/alignment/atomic assumptions.
- Download/consume the cross-compiled `armv7-unknown-linux-gnueabihf` `moq` release binary (from `release-binary.yml` or an upstream build job) and run a real local publish/subscribe smoke loop (beyond `--version`) proving the shipped binary starts, connects, and transfers media cleanly on 32-bit ARM Linux.
- Update `sh/gh/` workflow policy and alert coverage tests (`alert.test.ts`, etc.) so the new workflow is checked by `just gh test` and alerts on Nightly/post-land failure.

Public API: none. Wire: none.

## Waiting

- kixel-ai/dotfiles: [kixel-ai/dotfiles#1225](https://github.com/kixel-ai/dotfiles/pull/1225) merges and registers the `public-aarch32` Raspberry Pi runner in `moq-dev`; check the PR is merged and the runner is online in `moq-dev`'s `public-aarch32` group.

## Closes

- [#12424](https://github.com/moq-dev/moq/issues/12424)
