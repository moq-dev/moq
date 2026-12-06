# [S] Cache auth keys via file watch in moq-auth and CryptoKey cache in js/auth

## Goal

`moq-auth`'s server reloads key files via OS file-watching and an atomic `Arc<KeySet>` swap instead of issuing a blocking-pool `tokio::fs::metadata` `stat()` syscall on every verify, and `@moq/auth` caches imported WebCrypto `CryptoKey`s per JWK/`kid` instead of calling `jose.importJWK` on every `sign()` and `verify()`.

Non-goals: adding local stateless JWT verification inside `moq-relay` (explicitly skipped in favor of keeping relay auth delegation simple) or changing public `moq-auth` / `@moq/auth` APIs.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ fix `moq-auth` per-verify `stat()` and `js/auth` uncached `importJWK` (and `moq-webrtc` startup RTT) while skipping local stateless JWT verification in `moq-relay` (rejected: adding local stateless JWT verification in `moq-relay`; skipping auth key caching).

Items:
1. **`rs/moq-auth/src/serve.rs:235-263` (`KeyCache::load`)**: Replace per-request `tokio::fs::metadata(path).await` with a background file watcher (`notify`, matching the local-file watch pattern in `rs/moq-relay/src/cluster.rs`) updating an `ArcSwap` / `RwLock<Arc<KeySet>>` so the verify hot path performs zero filesystem syscalls and zero blocking-pool hops, while still reloading rotated key files promptly.
2. **`js/auth/src/key.ts:212, 484-490` (`importJoseKey`)**: Memoize the imported `CryptoKey` per key instance / JWK material so repeated `sign()` and `verify()` calls skip WebCrypto `importKey`.

Verify with unit tests covering live key-file rotation in `moq-auth` and repeated `sign`/`verify` in `js/auth`, plus before/after numbers on `moq-auth`'s verify benchmark.

Public API: none. Wire: none.

## Related

- [The auth server's session caps cost O(1) per connect](/quest/m4/auth-session-index.md) - removes O(N) session scans under `moq-auth`'s mutex
