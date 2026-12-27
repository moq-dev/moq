# [L] Add ML-DSA JWS signing to moq-auth in Rust and JS

## Goal

`moq-auth` in Rust (`rs/moq-auth`) and JS (`js/auth`) supports `ML-DSA-44`, `ML-DSA-65`, and `ML-DSA-87` JWS signing, key generation, JWK serialization, and verification (per `draft-ietf-cose-dilithium` / JOSE ML-DSA), with cross-language interop tests between Rust and JS. Non-goals: adding a relay algorithm-denylist config knob (relays already verify only against keys loaded in their configured `KeySet`).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10444](https://github.com/moq-dev/moq/issues/10444)): ✅ split the immediate ES384 doc default (shipped) into `m3` and implement ML-DSA signing across Rust and JS (`@noble/post-quantum`, pure audited JS without WASM bundling), with no relay algorithm-denylist config flag (rejected: parking ML-DSA in `m5` until WebCrypto ships it; using a WASM build of `moq-auth` on JS; adding an optional relay `ES256`/`EdDSA` refusal flag).

Changed 2026-12-03 (maintainer, review of [moq-dev/moq#10453](https://github.com/moq-dev/moq/pull/10453)): ✅ Rust uses `rind`'s `ml-dsa` feature, the crypto library `moq-auth` already runs on (rejected: `aws-lc-rs`, which left the workspace in the move to pure-Rust crypto; RustCrypto `ml-dsa`, a second crypto stack beside rind).

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ move ML-DSA out of `0.23` into `parked/` so post-quantum JWS signing does not gate `0.23` or `moq-auth-rattle` (`rs-cutover.md` keeps crypto hand-written outside `rattle/moq_auth`).

Placed in `parked/` (formerly `0.23`). Even though Rust `KeyMaterial` is `#[non_exhaustive]` since [moq-dev/moq#10684](https://github.com/moq-dev/moq/pull/10684) (`Algorithm` already carries `#[non_exhaustive]`), adding `ML-DSA-*` values to TypeScript's exported `Algorithm` and `Key` unions breaks exhaustive TS callers (`Record<Algorithm, ...>`), so this quest still lands in a cycle's API-break phase once unparked unless TS unions are also made extensible first.

Guidance:

- Check the current JWS/JWK algorithm identifiers and key encodings (`kty: "AKP"`, `alg: "ML-DSA-44" | "ML-DSA-65" | "ML-DSA-87"`) in the latest IETF JOSE/COSE ML-DSA specification before finalizing the JWK representation.
- Rust (`rs/moq-auth`): implement ML-DSA signing/verification with `rind`'s `ml-dsa` feature (through `rind-jsonwebtoken` if it exposes it) alongside existing algorithms, adding no C crypto; update CLI `moq auth generate`.
- JS (`js/auth`): implement matching ML-DSA support via `@noble/post-quantum` (newest stable version, keeping WebCrypto for existing algorithms).
- Add Rust-to-JS and JS-to-Rust JWK import/export and token sign/verify interop tests, and document ML-DSA in `doc/bin/relay/auth.md` and `doc/lib/rs/moq-auth.md`.

Public API: additive in Rust, since `KeyMaterial` and `Algorithm` are `#[non_exhaustive]`; breaking in JS (`@moq/auth`) for exhaustive TypeScript consumers of `Algorithm` / `Key` unions (mark `!` unless TS unions are made extensible beforehand). Wire: none (JWT header/JWK format only).

## Closes

- [#10444](https://github.com/moq-dev/moq/issues/10444)
