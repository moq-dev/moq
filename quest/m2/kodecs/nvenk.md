# [XS] moq-nvenc points at kodecs-nvenc

## Goal

`moq-nvenc`'s final pointer release (`0.1.3`) is on crates.io, naming
`kodecs-nvenc` as its replacement, and `kodecs-nvenc` has a crates.io trusted publisher for
moq-dev/kodecs's `release.yml`.

## Plan

kodecs-nvenc moved to moq-dev/kodecs with its history in
[moq-dev/kodecs#12](https://github.com/moq-dev/kodecs/pull/12), and moq-video
depends on it by version since [moq-dev/moq#10055](https://github.com/moq-dev/moq/pull/10055).
What remains:

- The pointer patch lands on `release` (not `main`, which no longer has the
  crate): it keeps moq-nvenc 0.1.2's code and API, since Cargo picks it for
  every released `moq-video`, and changes only its README and description.
  release-plz then proposes `0.1.3` and publishes it through moq-nvenc's
  existing trusted publisher for `release-rs.yml`. Check: `cargo info
  moq-nvenc` shows `0.1.3` and names kodecs-nvenc.
- The maintainer adds kodecs-nvenc's trusted publisher (crates.io settings need a
  login): repository moq-dev/kodecs, workflow `release.yml`, environment
  `publish`. Check: https://crates.io/crates/kodecs-nvenc/settings lists it.

Public API: `moq-nvenc` is replaced by `kodecs-nvenc`, with the same API under the
new crate name. Wire: none.
