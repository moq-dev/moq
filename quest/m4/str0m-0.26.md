# [XS] Bump str0m to 0.26

## Goal

The workspace builds against str0m 0.26, and `.github/dependabot.yml` no longer ignores
`str0m >= 0.26`, so dependabot's grouped cargo update can move str0m again.

## Plan

Decided 2026-12-02 (maintainer, [moq-dev/moq#10131](https://github.com/moq-dev/moq/pull/10131)):
✅ hold str0m at 0.25 there and bump it here once rind-str0m 0.26 exists (rejected: waiting
on rind-str0m 0.26 before landing that PR's other bumps).

- moq-webrtc passes rind-str0m's crypto provider into str0m types
  (`rs/moq-webrtc/src/session.rs` `rtc_config()`, `rs/moq-webrtc/src/server/mux.rs`), so the two
  crates must share a str0m minor.
- Bump `str0m` and `rind-str0m` together in the root `Cargo.toml`, port any str0m 0.26 API
  breaks in moq-webrtc, and delete the str0m entry from the cargo `ignore` list.
- Run `cargo hakari generate` and `just rs cargo-nix`.

## Waiting

- kixel-ai/rind: release `rind-str0m` 0.26 on crates.io, built against str0m 0.26; check
  `cargo search rind-str0m`.
