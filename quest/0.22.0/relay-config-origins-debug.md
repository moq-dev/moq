# [XS] Stop moq-relay Config::Debug from printing secrets via Config::origins

## Goal

Stop `moq_relay::Config`'s `Debug` output (and `Config::load`'s final-config trace) from printing resolved secret values through `Config::origins`, with a regression test asserting redacted `cluster.connect` tokens/JWTs and `auth.url` userinfo never appear in `format!("{config:?}")`.

Non-goals: removing `Config::source(&self, key: &str)` or changing `usage_rs`'s public API.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11229](https://github.com/moq-dev/moq/issues/11229)): ✅ fix `Config`'s `Debug` redaction in `0.22.0` so both `Config::load`'s `tracing::trace!(?config, "final config")` and embedders formatting `?config` stay redacted (rejected: closing as trace-only).

- In `rs/moq-relay/src/config.rs:19,133-136,227`, `Config` derives `Debug` and stores private `origins: Option<usage_rs::config::Resolved>`, whose derived `Debug` prints every resolved value verbatim, bypassing the hand-written redacting `Debug` impls on `cluster::Peer` (`rs/moq-relay/src/cluster.rs:107-121`) and `auth::Config` (`rs/moq-relay/src/auth.rs:94-106`).
- `origins` is only read by `Config::source(&self, key: &str)` (`config.rs:340-345`) to return `Origin::describe`. Either replace `origins` with a map of key -> origin description (dropping raw secret copies from memory too) or implement `Debug` for `Config` omitting `origins` (or wrap `origins` in a small redacting newtype).
- Audit `cluster::api::Config::url` (`rs/moq-relay/src/cluster/api.rs:8,27`) and any other URL/credential fields on `Config` for redaction consistency while touching this.
- Add a unit test constructing a `Config` through `Config::merge` with a `cluster.connect` JWT/token URL and an `auth.url` containing userinfo (`--listen-secret`), verifying `format!("{config:?}")` contains none of those secrets while `Config::source` still reports the setting origin.

Public API: none (`origins` is private). Wire: none.

## Closes

- [#11229](https://github.com/moq-dev/moq/issues/11229)
