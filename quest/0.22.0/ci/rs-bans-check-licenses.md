# [XS] Check Rust workspace and third-party licenses in just rs bans

## Goal

Catch both missing workspace crate licenses and unapproved third-party licenses on every Rust PR by widening `just rs bans` to `cargo deny --locked --log-level error check bans licenses`.

## Plan

Caused by [moq-dev/moq#11447](https://github.com/moq-dev/moq/pull/11447), which added unpublished helper `rs/xtask` without license metadata: it passed `just rs bans` and failed only later in weekly `just rs audit` (reproduced in [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817)).

Decided during `/quest-import` triage (maintainer): ✅ widen `just rs bans` (`rs/justfile:248`) to `cargo deny --locked --log-level error check bans licenses` so one check catches both missing workspace licenses and unapproved third-party licenses with zero custom Python (rejected: adding custom workspace-license scanning in `sh/rs/arch.py` and leaving third-party license scanning to weekly audit).

Steps:
- Update the `bans` recipe in `rs/justfile:247-248` to run `cargo deny --locked --log-level error check bans licenses`, and update the comments in `rs/justfile:245-246`, `deny.toml:3-4`, and `sh/dispatch.sh:314-315`.
- Verify `check:deny` (`sh/dispatch.sh:597`) works in CI and offline environments once registry sources are fetched (no network dependency).
- Verify locally (without committing scratch edits) that both a workspace member missing `license` / `license-file` and an unapproved third-party license fail `just rs bans`, then run `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: wait for [PR #11817](https://github.com/moq-dev/moq/pull/11817) (`audit-deps`) to merge so workspace crate licenses pass on `main`

## Required

- [Account for jpeg-encoder's IJG license in deny.toml and binary distributions](/quest/0.22.0/jpeg-encoder-ijg-license.md) - allows `jpeg-encoder`'s `IJG` license term so `cargo deny check licenses` passes on `main`

## Closes

- [#12064](https://github.com/moq-dev/moq/issues/12064)
