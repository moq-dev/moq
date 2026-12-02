# [XS] moq-v4l points at kodecs-v4l

## Goal

`moq-v4l`'s final pointer release (0.1.1) is on crates.io, naming `kodecs-v4l` as
its replacement.

## Plan

`rs/moq-v4l` moved to moq-dev/kodecs as `kodecs-v4l` with its history
([moq-dev/kodecs#11](https://github.com/moq-dev/kodecs/pull/11)), and
moq-video depends on `kodecs-v4l` by version
([moq-dev/moq#10052](https://github.com/moq-dev/moq/pull/10052)).
`kodecs-v4l` 0.1.0 is on crates.io, published by kodecs's Release run
46597602940 with the static `CARGO_REGISTRY_TOKEN` once the publish hold
lifted.

- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): ✅ move
  in m2 with hardware tests `#[ignore]`d. kodecs-v4l's vivid tests need no GPU, so
  [GPU CI](/quest/m3/gpu-ci.md) leaves them ignored and kodecs's hosted
  Nightly (`.github/workflows/nightly.yml`) runs them; per kodecs's rule for
  ignored hardware tests, a missing vivid node fails them instead of
  skipping (no `CI_STRICT` needed). moq's Nightly `rs v4l2` job keeps only
  moq-video's.
- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/kodecs/pull/11#issuecomment-7293234787): ✅
  kodecs#11 lands by admin merge with a merge commit, bypassing the squash
  merge queue, once `just ci` passes on its head, so the moved history
  survives (rejected: switching the queue to merge commits for the move
  period; squashing, which loses the history).
- Decided 2026-12-01 (maintainer, /quest-run,
  https://github.com/moq-dev/moq/pull/10052#issuecomment-7297614574): ✅ every
  kodecs crate is named `kodecs-<codec>` before it publishes, so `k4l`
  becomes `kodecs-v4l` (lib `kodecs_v4l`, tags `kodecs-v4l-v<version>`) and
  starts at 0.1.0; the publish hold lifts once the renamed crates are ready
  (rejected: other naming schemes).
- The libv4l-rs vendor sync (last checked through `30f6dbae`) moved to
  kodecs's `quest/m1/vendor-sync-v4l.md`.

The pointer patch lands on `release`, where `rs/moq-v4l` still holds the
published 0.1.0 code: only its README and package description change, so
every released `moq-video` that depends on `moq-v4l` keeps building.
release-plz on `release` then proposes 0.1.1 and publishes it once its
release PR lands. Confirm with `cargo info moq-v4l` naming `kodecs-v4l`.

`kodecs-v4l` already has its verified trusted publisher (moq-dev/kodecs
`release.yml`, environment `publish`), and switching kodecs's `release.yml` to
OIDC is kodecs's own `quest/m1/release-oidc.md`
([moq-dev/kodecs#22](https://github.com/moq-dev/kodecs/pull/22)), per
[moq-dev/moq#10163](https://github.com/moq-dev/moq/issues/10163): a first
publish's trusted-publisher work lives in kodecs, not here.
