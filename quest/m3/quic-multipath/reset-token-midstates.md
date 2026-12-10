# [S] kuic signs stateless reset tokens from a precomputed HMAC key

## Goal

kuic's reset-token key (`crypto::provider::HmacKey`) keeps HMAC-SHA256's inner and outer padded-key midstates from when it is built, so signing a connection ID's stateless reset token hashes two SHA-256 blocks rather than four. Every connection ID an endpoint issues costs half the hashing it does now, and the four-path negotiated handshake budget tightens to what that measures. No public API or wire change: tokens stay byte-identical.

## Plan

Decided 2026-12-10 (maintainer, through the coordinator session, on [the path lifecycle](https://github.com/moq-dev/moq/pull/11240)): ✅ the four-path negotiated handshake budget is 35% for now, and this quest precomputes the midstates and then tightens the budget from its measured result (rejected: 32% now; issuing unopened paths' connection IDs lazily).

- `HmacKey::sign` (`rs/kuic/src/crypto/provider.rs`) calls `Sha256::hmac(&self.key, data)`, which derives the padded key and hashes it for every token. On the path lifecycle's head, `endpoint_handshake::plaintext_negotiated4` read +30.77% over the one-path handshake, and 58% of the extra was `sha256_block_data_order_avx2` for the three extra connection IDs each end issues, one per unopened path ID (about 8,000 instructions a token, four blocks).
- Build a `rind::high::hmac::Key` once in `HmacKey::new` (rind 0.5's precomputed key, whose `Context::with_key` starts from the stored midstates) and sign with a `Context` from it, keeping `sign`'s output byte-identical; test that tokens match the current ones for a fixed key and CIDs.
- Count with `nix develop --command just bench-kuic count`: every row that issues connection IDs should fall; then set `NEGOTIATED_FOUR_HANDSHAKE_BOUND` in `bench/kuic.py` (and its test, `bench/README.md`, and `rs/kuic/README.md`'s Multipath section) to the new measure with the same headroom the 35% left over +30.8% (an estimate puts it near +24%), recording the figures under the PR's Validation.

Public API: none. Wire: none.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Related

- [kuic moves traffic off a silent path and opens multipath to its users](/quest/m3/quic-multipath/failover-and-api.md) - holds the negotiated rows to their budgets
