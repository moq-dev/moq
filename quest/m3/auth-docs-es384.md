# [XS] Document ES384 as the asymmetric default for moq-auth

## Goal

User documentation for `moq-auth` (`doc/bin/relay/auth.md` and `doc/bin/cli.md`, plus any other asymmetric key-generation examples) steers users to `ES384` instead of `ES256`, noting that `ES256` and `EdDSA` rely on 256-bit curves. Non-goals: removing `ES256`/`EdDSA` support, adding a relay algorithm denylist flag, or implementing ML-DSA signing (handled separately).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10444](https://github.com/moq-dev/moq/issues/10444)): ✅ split `#10444` into an immediate `m3` doc update to `ES384` and a separate [ML-DSA signing quest](/quest/m4/auth-ml-dsa.md), with no relay algorithm-denylist config flag since relays already verify only against keys configured in their `KeySet` (rejected: parking ML-DSA in `m5`; adding a relay `ES256`/`EdDSA` refusal config knob).

Guidance:

- Update `doc/bin/relay/auth.md:157`, `doc/bin/cli.md:484`, and any other docs recommending `ES256` for asymmetric JWT keys to use `ES384`.
- Briefly note why `ES384` is preferred over `ES256` and `EdDSA` (256-bit curve advisory; `ES384` and `RS384`/`PS384` avoid 256-bit curves).

Public API: none. Wire: none.

## Related

- [Add ML-DSA JWS signing to moq-auth in Rust and JS](/quest/m4/auth-ml-dsa.md) - owns closing [#10444](https://github.com/moq-dev/moq/issues/10444)
