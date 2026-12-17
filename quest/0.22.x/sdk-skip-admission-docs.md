# [XS] Document bounded skip-admission window and history-handler responsibility across SDKs

## Goal

Update `skip` and `skip_groups` documentation across Rust (`moq-net`), JS (`@moq/net`), `moq-ffi`, and every language wrapper (`py/moq-rs`, `go/wrapper`, `swift`, Kotlin/C/C++ docs, and generated bindings) to state the bounded skip-admission window and history-handler responsibility once [PR #11882](https://github.com/moq-dev/moq/pull/11882) settles and lands.

## Plan

Follow-up from [moq-dev/moq#11882](https://github.com/moq-dev/moq/pull/11882) (`/quest/0.22.0/publisher-skip-boundary.md`, `#10300`): the maintainer settled the revised bounded-admission design in [PR #11882 comment 7753703159](https://github.com/moq-dev/moq/pull/11882#issuecomment-7753703159) (protecting fresh skips through their original finite publisher `Max Age`, retaining up to 1,024 retired skip runs outside that protection, and failing open once both indexes forget a skip), so a sufficiently long archive history handler remains authoritative for retired read verdicts and preserving skipped keys across replay.

Current docstrings in `rs/moq-net/src/model/group.rs:3263-3268`, `rs/moq-net/src/model/track/producer.rs`, `js/net/src/group.ts:1059-1065`, `js/net/src/fill.ts`, `rs/moq-ffi/src/producer.rs:682,1369`, and wrappers (`py/moq-rs/moq/publish.py`, `go/wrapper/publish.go`, `swift/Sources/Moq/Track.swift`, `swift/Sources/Moq/Requests.swift`) still promise unconditional permanent refusal.

Steps:
- Verify the exact landed bounded-admission and fresh-`Max Age` semantics from merged [PR #11882](https://github.com/moq-dev/moq/pull/11882) before editing docstrings.
- Update the `skip` / `skip_groups` (`skipGroups` / `SkipGroups`) docstrings across Rust (`moq-net`), JS (`@moq/net`), `moq-ffi`, `rs/libmoq`, and every language wrapper (`py/moq-rs`, `go/wrapper`, `swift`, Kotlin/C/C++ docs where documented) plus regenerated binding/API docs (`just fix` / API snapshots if doc-only updates affect generated bindings).
- Run `just ci` to confirm docs, rustdoc, TSDoc, and binding checks pass.

Public API: documentation-only updates (no signature or behavior changes). Wire: none.

## Required

- [Retain a publisher's skip boundary past cache eviction (Rust and JS)](/quest/0.22.0/publisher-skip-boundary.md) - settles and lands the bounded skip-admission semantics ([PR #11882](https://github.com/moq-dev/moq/pull/11882))

## Closes

- [#12078](https://github.com/moq-dev/moq/issues/12078)
