# [S] Cache auth keys via file watch in moq-auth and CryptoKey cache in js/auth

## Goal

`moq-auth`'s server reloads key files and key directories via `moq_tokio::watch::Files` / directory watching into a bounded in-memory index (with immediate invalidation when a key file disappears or fails to reload) instead of issuing a blocking-pool `tokio::fs::metadata` `stat()` syscall on every verify, and `@moq/auth` caches imported WebCrypto `CryptoKey`s keyed by JWK material and operation (`sign` vs `verify`) instead of calling `jose.importJWK` on every call.

Non-goals: adding local stateless JWT verification inside `moq-relay` (explicitly skipped in favor of keeping relay auth delegation simple) or changing public `moq-auth` / `@moq/auth` APIs.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ fix `moq-auth` per-verify `stat()` and `js/auth` uncached `importJWK` (and `moq-webrtc` startup RTT) while skipping local stateless JWT verification in `moq-relay` (rejected: adding local stateless JWT verification in `moq-relay`; skipping auth key caching).

Items:
1. **`rs/moq-auth/src/serve.rs:235-263, 457-460` (`KeyCache::load` and `Keys::Dir`)**:
   - Replace per-request `tokio::fs::metadata(path).await` with file watching matching `moq_tokio::watch::Files` (`rs/moq-relay/src/cluster.rs:1323`), publishing snapshots into an atomic `Arc` / `RwLock` so the verify hot path performs zero filesystem syscalls and zero blocking-pool hops.
   - **Revocation / deletion safety**: Unlike cluster-token reload (which retains the prior token on transient read error), immediately invalidate/remove a cached key when its file is deleted or can no longer be loaded so revoking a signing key by deleting its file takes effect immediately.
   - **Bounded `Keys::Dir` index**: For `Keys::Dir` (where the token's `kid` selects the filename at `rs/moq-auth/src/serve.rs:457-460`), watch the directory itself and maintain one bounded index of existing key files in that directory, answering `kid` lookups solely from that index. Never allocate a cache entry or watcher per peer-supplied `kid` (preserving `REVIEW.md` Bounds against random-`kid` floods while still doing zero syscalls for unknown `kid`s).
2. **`js/auth/src/key.ts:212, 484-490` (`importJoseKey`)**: Memoize the imported `CryptoKey` keyed by the current JWK material and operation (`sign` vs `verify`), since signing imports the private half of an asymmetric JWK while verification imports only the public half and `kid` can collide across key sets or rotations.

Verify with unit tests covering live key-file rotation, key-file deletion revoking trust, `Keys::Dir` unknown-`kid` lookups performing zero syscalls/allocations, asymmetric JWK `sign` + `verify` caching in `js/auth`, and before/after numbers on `moq-auth`'s verify benchmark.

Public API: none. Wire: none.

## Related

- [The auth server's session caps cost O(1) per connect](/quest/m4/auth-session-index.md) - removes O(N) session scans under `moq-auth`'s mutex
