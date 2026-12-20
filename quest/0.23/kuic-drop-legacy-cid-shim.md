# [XS] Remove legacy 3+5 hashed CID validation shim in kuic

## Goal

Remove the temporary legacy 3-byte nonce + 5-byte tag CID key derivation and validation shim from `HashedConnectionIdGenerator` and `EndpointConfig` in `rs/kuic` once `0.22` rolling upgrades complete in `0.23`, leaving only the 5-byte nonce + 3-byte tag SipHash layout.

## Plan

Imported 2026-12-18 from [#12548](https://github.com/moq-dev/moq/issues/12548).

Context: [moq-dev/moq#12546](https://github.com/moq-dev/moq/pull/12546) (`ada49990e3`) added a temporary rolling-upgrade shim accepting both the legacy 3+5 FxHasher layout and the new 5+3 SipHash-2-4 layout. Per `AGENTS.md`'s side-by-side relay rollout rule, this shim stays through `0.22` and drops in `0.23`.

Steps:

- In `rs/kuic/src/config/endpoint.rs:186-196`: remove the `legacy_cid_key` HKDF expansion (`b"moq-quic cid key"`) and construct `HashedConnectionIdGenerator` from `sip_cid_key` alone.
- In `rs/kuic/src/cid_generator.rs:240-364`: remove `legacy_key` from `HashedConnectionIdGenerator`, simplify `from_reset_keys` / `from_key` / `from_sip_key`, delete the legacy validation branch in `validate()`, delete `legacy_signature()`, `LEGACY_NONCE_LEN`, and `LEGACY_SIGNATURE_LEN`, and update `validate_legacy_keyed_cid_during_rollout` to assert legacy 3+5 CIDs are rejected.
- Update `rs/kuic/README.md` (line 137) to remove the rollout shim note.

Public API: none (`from_reset_keys` is `pub(crate)`). Wire: drops stateless-reset CID acceptance for pre-`0.22.1` 3+5 CIDs once `0.22` rolling upgrades complete.

## Closes

- [#12548](https://github.com/moq-dev/moq/issues/12548)
