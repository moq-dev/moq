# [S] Keep connection credentials out of moq-bench config traces

## Goal

Keep URL credentials and connection tokens out of `moq-bench`'s final config trace.
Add a regression test that formats a merged config with a JWT query and a
connection token, checks that neither secret appears, and verifies that
`Config::source` still reports where the setting came from.

## Plan

[Relay review](https://github.com/moq-dev/moq/pull/11519) identified two
paths through the derived `Debug` in `rs/moq-bench/src/config.rs`.
`origins` stores every resolved value and `client.target.url` formats the
original URL through `moq_tokio::connect::Target`. Cover both paths when
redacting the config that `Config::load` traces.
