# [M] One encrypted consumer shape for every player

## Goal

Encrypted playback has one consumer shape, the mirror of the protected
producer, that the browser and the CLI share, so each player does not
reinvent decryption and physical-name mapping.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): the speculative `net-wrap` generic-trait epic was deleted; how `moq_e2ee::broadcast::Consumer` and `@moq/e2ee` connect to Rust players, the CLI, and `@moq/watch` (especially given async WebCrypto in `js/e2ee` vs synchronous `@moq/net`) is gated on the integration design in [e2ee README](/quest/m5/e2ee/README.md) (`## Waiting`).

What remains here:

- Resolve the opaque path, take the identity from its route (or the
  instance from the application on a wire whose session mints one), and
  bind it with `credential.consume(semantic, instance)` in one call each
  player shares, in Rust and JS with matching names.
- Keep that generation while the route keeps the same Instance, across
  re-announcements, so keys are not derived again on every announce. The
  AEAD budget that used to make this a security rule is gone with
  one key per group ([#10184](https://github.com/moq-dev/moq/pull/10184), decided 2026-11-16).
- `credential.consume` takes the semantic broadcast name with the Instance
  (decided 2026-11-16, landed in the same PR), so the shared call cannot bind one
  broadcast's keys to another's route.
- Decrypt the protected catalog before the existing selection.
- Rust and JS only (decided 2026-10-20, maintainer): the e2ee publisher has
  no moq-ffi half either, so an FFI consumer waits for a quest that adds both.

Public API: an e2ee consumer entry point in `moq-e2ee` and `@moq/e2ee` (exact player integration shape TBD in [e2ee README](/quest/m5/e2ee/README.md)).
Wire: none.

## Waiting

- Maintainer (action): run the dedicated `/quest-plan` session tracked on [e2ee README](/quest/m5/e2ee/README.md) to settle how `moq-e2ee` / `@moq/e2ee` connects to Rust players, the CLI, and `@moq/watch` now that `net-wrap` was deleted (verify: integration shape and `Public API:` are recorded here and this wait is deleted).

## Required

- [Rust protected publisher seams](/quest/m5/e2ee/rust-publish.md) - the producer this mirrors
