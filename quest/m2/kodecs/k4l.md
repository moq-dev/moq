# [XS] moq-v4l points at k4l, and k4l publishes through OIDC

## Goal

`moq-v4l`'s final pointer release (0.1.1) is on crates.io, naming `k4l` as
its replacement, and `k4l` has a crates.io trusted publisher for
moq-dev/kodecs's `release.yml`.

## Plan

`rs/moq-v4l` moved to moq-dev/kodecs as `k4l` with its history
([moq-dev/kodecs#11](https://github.com/moq-dev/kodecs/pull/11)), and
moq-video depends on `k4l` by version
([moq-dev/moq#10052](https://github.com/moq-dev/moq/pull/10052)). k4l's vivid
tests run in kodecs's hosted Nightly; moq's Nightly `rs v4l2` job keeps only
moq-video's.

The pointer patch lands on `release`, where `rs/moq-v4l` still holds the
published 0.1.0 code: only its README and package description change, so
every released `moq-video` that depends on `moq-v4l` keeps building.
release-plz on `release` then proposes 0.1.1 and publishes it once its
release PR lands. Confirm with `cargo info moq-v4l` naming `k4l`.

## Waiting

- Maintainer (action): add the crates.io trusted publisher for `k4l`
  (repository moq-dev/kodecs, workflow `release.yml`, environment `publish`)
  at https://crates.io/crates/k4l/settings; it needs a crates.io login.
  Verify with a kodecs `Release` run that publishes a `k4l` version through
  OIDC.
