# [S] One rind (0.5) in every binary, and str0m 0.26

## Goal

Every binary links one `rind`, 0.5, so release (fat-LTO) builds link: `cargo build --release
-p moq-relay`, `moq-cli`, and kuic's benches succeed, and `cargo deny check bans` (run by `just rs
lint`) refuses a lockfile that links two rinds. str0m is on 0.26 with rind-str0m 0.26, and
`.github/dependabot.yml` no longer ignores `str0m >= 0.26`.

## Plan

Decided 2026-12-05 (maintainer, for [moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551)):
✅ this quest, broadened from the str0m bump, moves every rind crate to 0.5 and str0m to 0.26 as
a prerequisite PR; #10551 then merges main and keeps only kuic's code (reverses 2026-12-04's
pick that #10551 carries the rind-rustls bump; rejected: carrying the whole bump in #10551, and
asking rind for per-version assembly labels so two rinds link side by side).

Decided 2026-12-02 (maintainer, [moq-dev/moq#10131](https://github.com/moq-dev/moq/pull/10131)):
✅ hold str0m at 0.25 there and bump it here once rind-str0m 0.26 exists (rejected: waiting
on rind-str0m 0.26 before landing that PR's other bumps).

- moq-webrtc passes rind-str0m's crypto provider into str0m types
  (`rs/moq-webrtc/src/session.rs` `rtc_config()`, `rs/moq-webrtc/src/server/mux.rs`), so the two
  crates must share a str0m minor.
- Bump `rind`, `rind-rustls`, `rind-rcgen`, `rind-jsonwebtoken`, `rind-object-store`,
  `rind-str0m`, and `str0m` together in the root `Cargo.toml`, port any API breaks, and delete
  the str0m entry from the cargo `ignore` list.
- `deny.toml` denies multiple versions of `rind`
  ([moq-dev/moq#10724](https://github.com/moq-dev/moq/issues/10724)).
- Run `cargo hakari generate` and `just rs cargo-nix`.

## Waiting

- moq-dev/kodecs: release kodecs-rtmp on rind 0.5,
  [moq-dev/kodecs#161](https://github.com/moq-dev/kodecs/issues/161); then bump `kodecs-rtmp` in
  the root `Cargo.toml`. Check that `cargo tree -i rind@0.4.0` prints nothing.

## Closes

- [#10724](https://github.com/moq-dev/moq/issues/10724)
