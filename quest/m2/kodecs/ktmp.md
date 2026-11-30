# [XS] moq-rtmp depends on the published ktmp

## Goal

moq-rtmp depends on `ktmp` by crates.io version, with no git pin or
`deny.toml` git allowance for moq-dev/kodecs left in this repository, so
packaging moq-rtmp and moq-cli for the cut resolves `ktmp` from crates.io.

## Plan

[moq-dev/moq#10053](https://github.com/moq-dev/moq/pull/10053) moved the
vendored `rs/moq-rtmp/src/rml` into kodecs as `ktmp`
([moq-dev/kodecs#13](https://github.com/moq-dev/kodecs/pull/13)) and pins it
to that PR's commit, marked TEMPORARY in the root `Cargo.toml` and `deny.toml`.
The swap: set `ktmp = "0.1.0"`, drop deny.toml's moq-dev/kodecs allowance,
then `cargo update -p ktmp`, `cargo hakari generate`, and `just rs cargo-nix`.
moq-dev/moq#10053 deletes this quest itself if it makes the swap before
landing.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#13](https://github.com/moq-dev/kodecs/pull/13)
  lands and its `release.yml` publishes `ktmp` 0.1.0; check
  `https://crates.io/crates/ktmp`.
