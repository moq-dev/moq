# [XS] Retire the web-transport Rust qmux

## Goal

moq-dev/web-transport stops publishing `qmux` before the first `qmux` crate
built from this repository's `rs/qmux` is on crates.io. Web-transport sets
`release = false` in its release-plz config, and its README points at
moq-dev/moq, so one repository owns the crate name.

Check crates.io's published `qmux` (`cargo info qmux` run outside this
workspace, which otherwise reports the local package; its repository names moq-dev/moq) and the
web-transport release-plz config.

## Plan

Found by the 2026-11-07 API shape audit (transport); mirrors
[qmux-js-retire](/quest/0.22.0/release/qmux-js-retire.md) for the Rust crate.
web-transport still carries `qmux`, publishing 0.7.0 on 2026-11-23, and live quests that change it;
move or close them there.

Decided 2026-11-08 (maintainer, /quest-unblock): ✅ freeze at the cut
(rejected: freeze now; skip). web-transport still lands qmux work, such as
[moq-dev/web-transport#498](https://github.com/moq-dev/web-transport/pull/498), and a freeze today would strand it unpublished.
The freeze is a PR an agent opens; only merging it needs the maintainer.

## Waiting

- moq-dev/moq: the next breaking cut starts. As the cut's first step, an
  agent opens a moq-dev/web-transport PR that sets `release = false` for
  `qmux` in its `release-plz.toml`, points its `rs/qmux` README at
  moq-dev/moq, and moves web-transport's open qmux quests here; the
  maintainer merges it before the cut publishes `qmux` from this repository.
  Done when crates.io's published `qmux` names moq-dev/moq and web-transport
  can no longer publish `qmux`.
