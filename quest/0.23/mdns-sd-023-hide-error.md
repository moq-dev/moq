# [S] Upgrade mdns-sd to 0.23 and hide mdns_sd::Error from moq_tokio::mdns::Error

## Goal

LAN discovery uses `mdns-sd` 0.23's subtype-query and stale-reply fixes and stops leaking `mdns_sd::Error` in `moq_tokio::mdns::Error`'s public API in `0.23`.

## Plan

Follow-up from [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817): [mdns-sd v0.23.0](https://github.com/keepsimple1/mdns-sd/releases/tag/v0.23.0) fixes subtype queries and stale replies, but `rs/moq-tokio/src/mdns.rs:95-99` exposes `impl From<mdns_sd::Error> for Error`, coupling `moq-tokio`'s public semver to `mdns-sd`'s 0.x bumps.

Decided during `/quest-import` triage (maintainer, for `0.23` `phase = "breaking"`): ✅ upgrade workspace `mdns-sd` from `0.22` to `0.23` and remove `impl From<mdns_sd::Error> for moq_tokio::mdns::Error` so future `mdns-sd` bumps never break `moq-tokio`'s public API again (rejected: keeping the public `From<mdns_sd::Error>` impl and breaking callers on every `mdns-sd` 0.x upgrade).

Steps:
- Keep Dependabot from proposing this breaking dependency bump during the
  additive phase. Remove the `mdns-sd >=0.23` ignore in `.github/dependabot.yml`
  when this quest lands.
- Upgrade `mdns-sd` from `"0.22"` to `"0.23"` in root `Cargo.toml:144` and regenerate `Cargo.lock` and `rs/Cargo.nix`.
- Remove `impl From<mdns_sd::Error> for Error` in `rs/moq-tokio/src/mdns.rs:95-99`, keeping `ErrorKind::Mdns` private and converting internal `mdns_sd::Error` values explicitly inside `mdns.rs`.
- Keep browsing the application's subtype directly. Verify same-app discovery, isolation from other subtypes, and withdrawal in `moq-tokio`'s mDNS tests (including old and new responder compatibility where applicable).
- Mark the PR title with `!`, document the removal of `From<mdns_sd::Error> for moq_tokio::mdns::Error` in `## Impact` for the `0.23` migration guide, and run `just api-diff`.

Public API: breaking removal of `impl From<mdns_sd::Error> for moq_tokio::mdns::Error` in `0.23`. Wire: none.

## Closes

- [#12068](https://github.com/moq-dev/moq/issues/12068)
