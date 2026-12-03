# [L] Add ML-DSA JWS signing to moq-auth in Rust and JS

## Goal

`moq-auth` in Rust (`rs/moq-auth`) and JS (`js/auth`) supports `ML-DSA-44`, `ML-DSA-65`, and `ML-DSA-87` JWS signing, key generation, JWK serialization, and verification (per `draft-ietf-cose-dilithium` / JOSE ML-DSA), with cross-language interop tests between Rust and JS. Non-goals: adding a relay algorithm-denylist config knob (relays already verify only against keys loaded in their configured `KeySet`).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10444](https://github.com/moq-dev/moq/issues/10444)): ✅ split the immediate [ES384 doc default](/quest/m3/auth-docs-es384.md) into `m3` and implement ML-DSA signing across Rust (`aws-lc-rs`) and JS (`@noble/post-quantum`, pure audited JS without WASM bundling), with no relay algorithm-denylist config flag (rejected: parking ML-DSA in `m5` until WebCrypto ships it; using a WASM build of `moq-auth` on JS; adding an optional relay `ES256`/`EdDSA` refusal flag).

Placed in `m4` (additive feature behind the `0.22.0` cut).

Guidance:

- Check the current JWS/JWK algorithm identifiers and key encodings (`kty: "AKP"`, `alg: "ML-DSA-44" | "ML-DSA-65" | "ML-DSA-87"`) in the latest IETF JOSE/COSE ML-DSA specification before finalizing the JWK representation.
- Rust (`rs/moq-auth`): implement ML-DSA signing/verification via `aws-lc-rs` (or `rind-jsonwebtoken` if it exposes it) alongside existing algorithms; update CLI `moq auth generate`.
- JS (`js/auth`): implement matching ML-DSA support via `@noble/post-quantum` (newest stable version, keeping WebCrypto for existing algorithms).
- Add Rust-to-JS and JS-to-Rust JWK import/export and token sign/verify interop tests, and document ML-DSA in `doc/bin/relay/auth.md` and `doc/lib/rs/moq-auth.md`.

Public API: additive `Algorithm` variants (`ML-DSA-44`, `ML-DSA-65`, `ML-DSA-87`) and corresponding JWK key material in Rust (`moq-auth`) and JS (`@moq/auth`). Wire: none (JWT header/JWK format only).

## Closes

- [#10444](https://github.com/moq-dev/moq/issues/10444)

## Related

- [Document ES384 as the asymmetric default for moq-auth](/quest/m3/auth-docs-es384.md) - immediate `m3` doc update from `#10444`
