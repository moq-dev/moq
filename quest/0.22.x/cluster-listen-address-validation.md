# [M] Address validation and bounded per-source admission on the cluster QUIC listener

## Goal

Protect `moq-relay`'s cluster QUIC listener (`--cluster-listen`) before TLS handshakes by wiring `Incoming::validate_address()` and built-in bounded per-source admission fairness on `cluster::listen::Config` (default-on safe path), keeping established connections, outbound dials, and the public listener independent, verified across unvalidated, validated, and independent second-peer connections.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12393](https://github.com/moq-dev/moq/issues/12393).

Decided 2026-12-17 (maintainer, /quest-import): ✅ Built-in declarative QUIC address validation (`Incoming::validate_address`) + bounded per-source pre-handshake admission fairness on `cluster::listen::Config` (default-on safe path for `--cluster-listen`, no embedder callback) (rejected: general embedder pre-accept admission hook on `moq_tokio::listen::Config`, Close).

Today `rs/moq-tokio/src/quic/driver/incoming.rs` already implements `Incoming::validate_address()`, while `rs/moq-tokio/src/quic/backend.rs` calls `conn.accept()?` directly and `rs/moq-relay/src/cluster/listen.rs` exposes no pre-handshake admission policy. The cluster listener's TLS provider hook only runs after the server has already committed handshake work and sees neither peer address nor address-validation state.

Guidance:

- Add declarative pre-handshake admission policy configuration (address validation and bounded per-source concurrency/rate fairness) on `moq_relay::cluster::listen::Config` (and the internal `moq-tokio` listener plumbing it consumes), defaulting `--cluster-listen` onto the safe path without exposing an embedder callback or `allow-*` opt-out flags.
- Enforce validation (`Incoming::validate_address()`) and per-source fairness before accepting cluster TLS handshakes in `rs/moq-tokio/src/quic/backend.rs`, leaving established connections, outbound dials, and the public `--listen` listener unaffected.
- Add tests covering a new unvalidated source address (Retry/validation flow), an already-validated address, and independent handshake progress for a second peer while a first source saturates its pre-handshake budget, plus confirming existing sessions, outbound dials, and the public listener remain independent.

Public API: declarative pre-handshake admission policy fields on `moq_relay::cluster::listen::Config` (and matching CLI/TOML settings if surfaced). Wire: none (standard QUIC Retry / address validation).

## Closes

- [#12393](https://github.com/moq-dev/moq/issues/12393)
