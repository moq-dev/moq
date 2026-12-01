# [XS] moq-rtmp depends on the published kodecs-rtmp

## Goal

moq-rtmp depends on `kodecs-rtmp` by crates.io version, with no git pin or
`deny.toml` git allowance for moq-dev/kodecs left in this repository, so
packaging moq-rtmp and moq-cli for the cut resolves `kodecs-rtmp` from crates.io, and
kodecs-rtmp's sessions read the same kio as the rest of the workspace.

## Plan

Decided 2026-12-01 (maintainer, on [moq-dev/moq#10053](https://github.com/moq-dev/moq/pull/10053#issuecomment-7297614873)):

- ✅ Rename every kodecs crate to `kodecs-<codec>` before it is published, so
  `ktmp` is `kodecs-rtmp` from its first release, 0.1.0, tagged
  `kodecs-rtmp-v0.1.0` (rejected: other naming schemes). The kodecs publishing
  hold lasts until the renamed crates are ready.

Decided 2026-11-30 (maintainer, on [moq-dev/moq#10053](https://github.com/moq-dev/moq/pull/10053#issuecomment-7295051593)):

- ✅ Publish kio's clock ahead of the 0.22.0 cut and have the crate (then
  `ktmp`) depend on kio; moq keeps one kio through a `[patch]` on `rs/kio`
  (rejected: a
  `ktmp::time::Clock` in the session config; reading `std::time::Instant` as
  upstream rml does). kio 0.7.0 publishes from `release` through
  [moq-dev/moq#10064](https://github.com/moq-dev/moq/pull/10064); until then
  kodecs-rtmp pins kio by git to that PR, marked TEMPORARY.
- ✅ The review finding that the git pin blocks packaging moq-rtmp is not
  accepted: the swap to the published kodecs-rtmp closes it.
- kodecs publishing is on hold
  ([moq-dev/kodecs#11](https://github.com/moq-dev/kodecs/pull/11#issuecomment-7293532000)),
  so kodecs-rtmp 0.1.0 waits for the maintainer to lift it.

What moved with the crate in
[moq-dev/kodecs#13](https://github.com/moq-dev/kodecs/pull/13): the AMF0 fuzz
target, its seeds, and its regressions (fuzzed nightly by kodecs's `fuzz.yml`),
the `chunk_interleaving` bench (nightly timing planned in kodecs's
`quest/m1/bench-nightly.md`), and the rml upstream record, last checked through
`953fc41d` on 2026-10-31, in kodecs-rtmp's crate doc and kodecs's
`quest/m1/kodecs-rtmp-upstream.md`.

[moq-dev/moq#10053](https://github.com/moq-dev/moq/pull/10053) moved the
vendored `rs/moq-rtmp/src/rml` into kodecs as `kodecs-rtmp`
([moq-dev/kodecs#13](https://github.com/moq-dev/kodecs/pull/13)) and pins it
to that PR's commit, marked TEMPORARY in the root `Cargo.toml` and `deny.toml`.
The swap: set `kodecs-rtmp = "0.1.0"`, drop deny.toml's moq-dev/kodecs allowance,
turn the root `[patch."https://github.com/moq-dev/moq"] kio` into
`[patch.crates-io] kio = { path = "rs/kio" }`, then `cargo update -p kodecs-rtmp`,
`cargo hakari generate`, and `just rs cargo-nix`. `moq_rtmp::tests::sessions_stamp_kio_time`
fails if two kio copies split the clock.
moq-dev/moq#10053 deletes this quest itself if it makes the swap before
landing.

## Waiting

- moq-dev/moq: [moq-dev/moq#10064](https://github.com/moq-dev/moq/pull/10064)
  lands on `release` and publishes kio 0.7.0, and kodecs-rtmp switches its kio pin to
  `kio = "0.7.0"`; check `https://crates.io/crates/kio`.
- Maintainer (action): lift the kodecs publishing hold
  ([moq-dev/kodecs#11](https://github.com/moq-dev/kodecs/pull/11#issuecomment-7293532000)),
  recorded as a maintainer comment there, once the renamed `kodecs-<codec>`
  crates are ready.
- moq-dev/kodecs: [moq-dev/kodecs#13](https://github.com/moq-dev/kodecs/pull/13)
  lands and its `release.yml` publishes `kodecs-rtmp` 0.1.0; check
  `https://crates.io/crates/kodecs-rtmp`.
