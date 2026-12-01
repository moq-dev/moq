# [XS] moq-nvenc points at kodecs-nvenc

## Goal

`moq-nvenc`'s final pointer release (`0.1.3`) is on crates.io, naming
`kodecs-nvenc` as its replacement.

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

Public API: `moq-nvenc` is replaced by `kodecs-nvenc`. Its API matches this
repository's last in-tree moq-nvenc; against the published moq-nvenc 0.1.2 it
also carries moq-dev/moq#9363's and moq-dev/moq#8693's breaks, listed in kodecs-nvenc's
[MIGRATE.md](https://github.com/moq-dev/kodecs/blob/main/kodecs-nvenc/MIGRATE.md),
and moq-dev/moq#8461's dropped Windows support, which the 0.22 release notes carry.
Wire: none.
