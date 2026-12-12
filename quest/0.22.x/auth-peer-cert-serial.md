# [S] Carry leaf client certificate serial on moq_auth::Peer and @moq/auth

## Goal

Add an optional `serial` field (leaf certificate serial number as lowercase hex without leading zeros, `"0"` for zero, `#[serde(default)]`) to `moq_auth::Peer` and `@moq/auth`'s `PeerSchema`, populated from `moq_tokio::tls::PeerIdentity` across all `moq-relay` mTLS handlers so auth servers can match connecting client certificates against CA serial revocation lists directly.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11155](https://github.com/moq-dev/moq/issues/11155). Placed in `0.22.x-later` as a Wave 2 patch-safe additive Cross-Package Sync feature (`rs/moq-auth`, `js/auth`, `rs/moq-tokio`, `rs/moq-relay`).

Verified state on `main`:
- `rs/moq-auth/src/request.rs:296-336`: `moq_auth::Peer` is `#[non_exhaustive]` with `#[serde_with::skip_serializing_none]` and carries `name`, `fingerprint`, `chain`, `expires`, and `issuer` (no `serial`).
- `js/auth/src/contract.ts:100-115` and `js/auth/api/index.api.md:718-724`: `PeerSchema` is a `ZodMiniObject<{...}, $strip>`; verified against `sh/api-diff/breaks.awk`'s zod-object rule that adding optional `serial` is classified as strictly additive (`just api-diff --deny` passes).
- `rs/moq-crypto/src/tls/mod.rs`: `PeerIdentity` already parses the leaf cert with `x509_parser::parse_x509_certificate` for `name()`, `issuer()`, and `expiry()`.
- `rs/moq-relay/src/auth.rs:1211-1224`: all relay mTLS paths (QUIC/WebTransport/`tls://` at `auth.rs:1157`, WebSocket at `websocket.rs:60`, HTTPS `/announced`/`/fetch` at `web.rs:966`, and `io_uring` at `uring.rs:808`) flow through `auth::peer(&identity)`.
- Note: open PR [moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696) also touches `rs/moq-auth/src/request.rs`, `js/auth/src/contract.ts`, `js/auth/api/index.api.md`, and `rs/moq-relay/src/auth.rs`; rebase/merge cleanly if it lands first.

Implementation guidance:
- Add `#[serde(default)] pub serial: Option<String>` to `moq_auth::Peer` (`rs/moq-auth/src/request.rs`) and optional `serial: z.optional(z.string())` to `PeerSchema` (`js/auth/src/contract.ts`), regenerating `js/auth/api/index.api.md` (Cross-Package Sync in the same PR).
- Add `pub fn serial(&self) -> Option<String>` on `moq_crypto::tls::PeerIdentity` (re-exported as `moq_tokio::tls::PeerIdentity`; `rs/moq-crypto/src/tls/mod.rs`), formatting the leaf X.509 certificate's serial bytes as lowercase hex with leading zero bytes/nibbles stripped (and `"0"` if all bytes are zero; handle DER positive-integer leading `0x00` sign padding cleanly).
- Populate `peer.serial = identity.serial()` in `rs/moq-relay/src/auth.rs:1211-1224` (`auth::peer`), covering every mTLS transport in one place.
- Add unit tests in `rs/moq-crypto/src/tls/test.rs`, where `PeerIdentity` lives (multi-byte serials, leading `0x00` DER sign byte, single-nibble leading zero, zero serial), `moq-auth` / `js/auth` (serde round-trip and missing-field backward compatibility with older relays), and `moq-relay` mTLS admission.
- Run `just api-diff --deny` to confirm additive-only compatibility across Rust and JS.

Public API: additive `serial: Option<String>` on `moq_auth::Peer`, `PeerIdentity::serial(&self) -> Option<String>` in `moq-crypto` (re-exported by `moq-tokio`), and optional `serial?: string` on `@moq/auth`'s `PeerSchema`. Wire: none (auth JSON contract addition with `#[serde(default)]`).

## Closes

- [#11155](https://github.com/moq-dev/moq/issues/11155)
