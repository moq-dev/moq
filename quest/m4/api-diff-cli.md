# [M] Include operator-facing CLI flags, env vars, and config keys in just api-diff

## Goal

`just api-diff` (`sh/api-diff/run.sh`) includes a CLI/config backend comparing `moq-relay` and `moq-cli` flags, environment variables, and config keys against `origin/release` (ignoring help-text-only changes and flagging deprecated migration-error-only spellings as breaks), so `just api-diff --deny` catches operator breaks automatically.

Non-goals: covering GStreamer plugin properties (tracked in [api-diff-gst](/quest/m5/api-diff-gst.md)).

## Plan

Tracked in [moq-dev/moq#10250](https://github.com/moq-dev/moq/issues/10250).

`RELEASE.md` treats CLI flags, env vars, and config keys as public API, and both `rs/moq-relay/src/config.rs` (`spec()`/`registry()`) and `rs/moq-cli/src/args.rs` (`usage_rs::Cli`) already carry structured definitions, yet `sh/api-diff/run.sh` checks only `rust`, `js`, and `ffi`, leaving `migrate-audit.md` and `released_cli.rs` to diff binary surfaces by hand.

Steps:
- Design how the baseline CLI/env/config schema is extracted from `origin/release` under matching Cargo features (preferring a direct spec dump built from the baseline ref rather than stale hand-maintained lists).
- Add the `cli` backend to `sh/api-diff/run.sh`, ignoring help-text edits, catching removed/renamed/retyped flags, env vars, and config keys (including spellings kept only to print migration errors), and wiring unit tests under `just gh test`.

Public API: none. Wire: none.

## Related

- [Migration audit](/quest/m3/release/migrate-audit.md) - currently diffs CLI/env/config manually
- [API diff for GStreamer plugin](/quest/m5/api-diff-gst.md) - separate GStreamer surface

## Closes

- [#10250](https://github.com/moq-dev/moq/issues/10250)
