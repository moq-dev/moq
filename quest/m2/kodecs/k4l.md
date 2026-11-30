# [S] moq-v4l points at k4l, and k4l publishes through OIDC

## Goal

`moq-v4l`'s final pointer release (0.1.1) is on crates.io, naming `k4l` as
its replacement, and `k4l` has a crates.io trusted publisher for
moq-dev/kodecs's `release.yml`, which publishes through OIDC.

## Plan

`rs/moq-v4l` moved to moq-dev/kodecs as `k4l` with its history
([moq-dev/kodecs#11](https://github.com/moq-dev/kodecs/pull/11)), and
moq-video depends on `k4l` by version
([moq-dev/moq#10052](https://github.com/moq-dev/moq/pull/10052)).

- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): ✅ move
  in m2 with hardware tests `#[ignore]`d. k4l's vivid tests need no GPU, so
  [GPU CI](/quest/m3/gpu-ci.md) leaves them ignored and kodecs's hosted
  Nightly (`.github/workflows/nightly.yml`) runs them with `CI_STRICT=1`, so a
  missing vivid node fails instead of skipping. moq's Nightly `rs v4l2` job
  keeps only moq-video's.
- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/kodecs/pull/11#issuecomment-7293234787): ✅
  kodecs#11 lands by admin merge with a merge commit, bypassing the squash
  merge queue, once `just ci` passes on its head, so the moved history
  survives (rejected: switching the queue to merge commits for the move
  period; squashing, which loses the history).
- The libv4l-rs vendor sync (last checked through `30f6dbae`) moved to
  kodecs's `quest/m1/vendor-sync-v4l.md`.

The pointer patch lands on `release`, where `rs/moq-v4l` still holds the
published 0.1.0 code: only its README and package description change, so
every released `moq-video` that depends on `moq-v4l` keeps building.
release-plz on `release` then proposes 0.1.1 and publishes it once its
release PR lands. Confirm with `cargo info moq-v4l` naming `k4l`.

kodecs's `release.yml` still passes `CARGO_REGISTRY_TOKEN` and lacks
`id-token: write`, so a trusted publisher alone changes nothing. Once it
exists, switch the job to `rust-lang/crates-io-auth-action` with
`id-token: write` (for every kodecs crate, so coordinate with the other
kodecs moves) and confirm a publish without the static token.

## Waiting

- Maintainer (action): add the crates.io trusted publisher for `k4l`
  (repository moq-dev/kodecs, workflow `release.yml`, environment `publish`)
  at https://crates.io/crates/k4l/settings; it needs a crates.io login.
  Verify with a kodecs `Release` run that publishes a `k4l` version through
  OIDC.
