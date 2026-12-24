# [S] Cache auth keys via file watch in moq-auth and CryptoKey cache in js/auth

## Goal

`moq-auth`'s server reloads key files and key directories via a removal-aware file/directory watcher into a bounded in-memory index (with immediate invalidation when a key file disappears or fails to reload) instead of issuing a blocking-pool `tokio::fs::metadata` `stat()` syscall on every verify, and `@moq/auth` caches imported WebCrypto `CryptoKey`s keyed by JWK material and operation (`sign` vs `verify`) instead of calling `jose.importJWK` on every call.

Non-goals: adding local stateless JWT verification inside `moq-relay` (explicitly skipped in favor of keeping relay auth delegation simple) or changing public `moq-auth` / `@moq/auth` APIs.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ fix `moq-auth` per-verify `stat()` and `js/auth` uncached `importJWK` (and `moq-webrtc` startup RTT) while skipping local stateless JWT verification in `moq-relay` (rejected: adding local stateless JWT verification in `moq-relay`; skipping auth key caching).

Items:
1. **`rs/moq-auth/src/serve.rs:243-274, 468-472` (`KeyCache::load` and `Keys::Dir`)**:
   - Replace per-request `tokio::fs::metadata(path).await` with OS file watching modeled on `moq_tokio::watch::Files` (`rs/moq-relay/src/cluster.rs:1518, 2638`, `rs/moq-tokio/src/watch.rs`: parent-directory watching, symlink/K8s `..data` rotation support, and ignoring `Access(Read/Open)` events to avoid reload loops), publishing snapshots into an atomic `Arc` / `RwLock` so the verify hot path performs zero filesystem syscalls and zero blocking-pool hops.
   - **Revocation / deletion safety (must report standalone removals)**: `moq_tokio::watch::Files` intentionally drops `EventKind::Remove(_)` (`rs/moq-tokio/src/watch.rs:180, 193-195, 231`) because TLS cert rotation waits for a replacement. The auth watcher must explicitly report standalone `EventKind::Remove(_)` events (either via a removal-aware mode/helper or dedicated auth watcher) and immediately evict/invalidate a cached `--key`, `--key-set`, or `Keys::Dir` key when its file is deleted or can no longer be loaded, so deleting a signing key revokes trust immediately.
   - **Bounded `Keys::Dir` index**: For `Keys::Dir` (where the token's `kid` selects the filename at `rs/moq-auth/src/serve.rs:468-472`), watch the directory itself and maintain one bounded index of existing key files in that directory, answering `kid` lookups solely from that index. Never allocate a cache entry or watcher per peer-supplied `kid` (preserving `REVIEW.md` Bounds against random-`kid` floods while still doing zero syscalls for unknown `kid`s).
2. **`js/auth/src/key.ts:212, 484-490` (`importJoseKey`)**: Memoize the imported `CryptoKey` keyed by the current JWK material and operation (`sign` vs `verify`), since signing imports the private half of an asymmetric JWK while verification imports only the public half and `kid` can collide across key sets or rotations.

The index holds one entry per existing key file, never one per spelling of a `kid` (ANT-2026-Y9BEN09J).

Verify with unit tests covering live key-file rotation, including one that keeps the file's mtime and size (ANT-2026-V34ZDVBT), key-file deletion revoking trust, `Keys::Dir` unknown-`kid` lookups performing zero syscalls/allocations, asymmetric JWK `sign` + `verify` caching in `js/auth`, and before/after numbers on `moq-auth`'s verify benchmark.

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-Y9BEN09J.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-V34ZDVBT.
```

## Related

- [The auth server's session caps cost O(1) per connect](/quest/0.24/auth-session-index.md) - removes O(N) session scans under `moq-auth`'s mutex
