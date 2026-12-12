# [S] kuic signs stateless reset tokens from a precomputed HMAC key

## Goal

kuic's reset-token key (`crypto::provider::HmacKey`) keeps HMAC-SHA256's inner and outer padded-key midstates from when it is built, when the endpoint runs on moq-crypto's rind provider (the default), so signing a connection ID's stateless reset token hashes two SHA-256 blocks rather than four. Every connection ID such an endpoint issues costs half the hashing it does now, and the four-path negotiated handshake budget tightens to what that measures. An endpoint on another provider, such as aws-lc-rs in FIPS mode, keeps signing through that provider. No public API or wire change: tokens stay byte-identical, which endpoints of two releases sharing a reset secret need to recognize each other's resets.

## Plan

Decided 2026-12-10 (maintainer, through the coordinator session, on [the path lifecycle](https://github.com/moq-dev/moq/pull/11240)): ✅ the four-path negotiated handshake budget is 35% for now, and this quest precomputes the midstates and then tightens the budget from its measured result (rejected: 32% now; issuing unopened paths' connection IDs lazily).

- `HmacKey::sign` (`rs/kuic/src/crypto/provider.rs`) calls `Sha256::hmac(&self.key, data)`, which derives the padded key and hashes it for every token. On the path lifecycle's head, `endpoint_handshake::plaintext_negotiated4` read +30.77% over the one-path handshake, and 58% of the extra was `sha256_block_data_order_avx2` for the three extra connection IDs each end issues, one per unopened path ID (about 8,000 instructions a token, four blocks).
- A rustls provider offers HMAC-SHA256 to kuic only as `Hkdf::hmac_sign` from the raw key (`moq_crypto::provider::Sha256::hmac`), with no precomputed key to hold, so the midstates come from rind, which the provider boundary allows only where rind is the provider. When `EndpointConfig::resolve` (`rs/kuic/src/config/endpoint.rs`) picked moq-crypto's rind provider, `HmacKey::new` builds a precomputed `rind::hmac` key once and signs with it; with any other provider, `HmacKey` signs through `Sha256::hmac` as now. Extend `rs/kuic/Cargo.toml`'s note limiting direct rind use (the Retry tag) to name this case.
- Test: extend `hmac_matches_rind` (`rs/kuic/src/crypto/provider.rs`), which already checks the provider's HMAC against rind's, so both signers give the same tokens for a fixed key and connection IDs.
- Count with `nix develop --command just bench-kuic count`: every row that issues connection IDs should fall; then set `NEGOTIATED_FOUR_HANDSHAKE_BOUND` in `bench/kuic.py` (and its test, `bench/README.md`, and `rs/kuic/README.md`'s Multipath section) to the new measure with the same headroom the 35% left over +30.8% (an estimate puts it near +24%), recording the figures under the PR's Validation.

Public API: none. Wire: none.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Waiting

- moq-dev/moq: wait for [the path lifecycle PR](https://github.com/moq-dev/moq/pull/11240) to merge into `main`, which lands `NEGOTIATED_FOUR_HANDSHAKE_BOUND`, the `plaintext_negotiated4` row, and `rs/kuic/README.md`'s Multipath section this quest tightens; check via `gh pr view 11240 -R moq-dev/moq --json state`

## Related

- [kuic moves traffic off a silent path and opens multipath to its users](/quest/m3/quic-multipath/failover-and-api.md) - holds the negotiated rows to their budgets
