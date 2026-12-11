# [XS] Fix MOQT namespace-count TOCTOU, solicit overlap, and timestamp tie guard

## Goal

Fix the Rust `moq-namespace-count` auth-permit TOCTOU race, stop overloading `SOLICIT` for overlapping `SUBSCRIBE_NAMESPACE` prefixes in Rust and JS by keeping `exclusive` mode enabled on `moq-transport`, and guard `tie > 0` in `ietf::object::own_properties`.

Non-goals: touching `moq-cluster` (scheduled for deletion in `/quest/m3/kixel-net/drop-moq-cluster.md`), adding strict `NAMESPACE_COUNT` receiver `PROTOCOL_VIOLATION` enforcement on `moq-transport`, or adding a new setup option for overlapping MOQT namespace subscriptions.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11187](https://github.com/moq-dev/moq/issues/11187)): ✅ fix the Rust `moq-namespace-count` permit race, the `SOLICIT` overlap bug, and the `TIMESTAMP_TIE` guard in `0.22.0` (always keeping `exclusive` mode on `moq-transport` instead of overloading `SOLICIT`), and drop the doomed `moq-cluster` cleanup and low-value IETF receiver `NAMESPACE_COUNT` strictness per `AGENTS.md` (rejected: adding receiver `NAMESPACE_COUNT` validation; adding a new setup option for overlapping `SUBSCRIBE_NAMESPACE`).

1. **Rust `moq-namespace-count` permit TOCTOU (`rs/moq-net/src/ietf/publisher.rs:6263-6281,5784-5790`)**: Keep the advertised `NAMESPACE_COUNT` tied to the pre-flush snapshot, and revalidate the current `permit_now` grant in `ForwardNamespaces::poll` before sending each remaining snapshot name, resetting the request instead of sending any namespace the current grant no longer covers (so a mid-flush grant revocation neither discloses revoked namespaces nor desyncs the sent count from `NAMESPACE_COUNT`).
2. **Stop overloading `SOLICIT` (`rs/moq-net/src/ietf/subscriber/namespaces.rs:72-75`, `js/net/src/ietf/connection.ts:246-248`)**: Always keep `exclusive` mode enabled on `moq-transport` regardless of whether the peer advertised `SOLICIT`, so third-party `moq-solicit` peers never reject our `SUBSCRIBE_NAMESPACE` with `PREFIX_OVERLAP`.
3. **Timestamp tie guard (`rs/moq-net/src/ietf/object.rs:173-178`)**: Guard `tie > 0` inside `own_properties` so passing `Some(0)` cannot emit `TIMESTAMP_TIE = 0`.
- Add regression tests for the permit-change TOCTOU, `SOLICIT`-present `exclusive` mode (Rust and JS), and `own_properties(Some(0))`.

Public API: none. Wire: conforms to published `moq-namespace-count`, `moq-solicit`, and `moq-timestamp` extensions.

## Closes

- [#11187](https://github.com/moq-dev/moq/issues/11187)

## Related

- [Drop moq-cluster](/quest/m3/kixel-net/drop-moq-cluster.md) - removes `moq-cluster` in `0.23`
