# [S] Reload moq-auth keys via removal-aware OS file watch

## Goal

`moq-auth`'s server reloads key files and key directories via a removal-aware OS file/directory watcher into a bounded in-memory index (with immediate invalidation when a key file disappears or fails to reload) instead of issuing a blocking-pool `tokio::fs::metadata` `stat()` syscall on every verify, pushing token verification to 0 filesystem syscalls and 0 blocking-pool hops per verify.

Non-goals: adding local stateless JWT verification inside `moq-relay` (explicitly skipped in favor of keeping relay auth delegation simple); adding a global `CryptoKey` memoization cache in `js/auth` (trimmed 2027-01-01 because `SigningKey.fromJwk` and `VerifyingKey.fromJwk` in `js/auth/src/key.ts:391-395, 464-469` already import and hold `this.#cryptoKey` on construction so `sign()`/`verify()` never call `importJoseKey`); changing public `moq-auth` APIs.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ fix `moq-auth` per-verify `stat()` while skipping local stateless JWT verification in `moq-relay` (rejected: adding local stateless JWT verification in `moq-relay`).

Updated 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ trimmed the stale `js/auth` global `CryptoKey` memoization item (`SigningKey`/`VerifyingKey` already hold `#cryptoKey`, so a global cache would only mask callers re-parsing JWKs per call) while keeping `moq-auth`'s OS file-watch root-cause I/O fix.

### Work

1. **`rs/moq-auth/src/serve.rs:312, 363-405` (`KeyCache` and `Keys::Dir`)**:
   - Replace per-request `tokio::fs::metadata(path).await` with OS file watching modeled on `moq_tokio::watch::Files` (`rs/moq-relay/src/cluster/token.rs`, `rs/moq-relay/src/cluster/sources.rs`, `rs/moq-tokio/src/watch.rs`: parent-directory watching, symlink/K8s `..data` rotation support, and ignoring `Access(Read/Open)` events to avoid reload loops), publishing snapshots into an atomic `Arc` / `RwLock` so the verify hot path performs zero filesystem syscalls and zero blocking-pool hops.
   - **Revocation / deletion safety (must report standalone removals)**: `moq_tokio::watch::Files` intentionally drops `EventKind::Remove(_)` (`rs/moq-tokio/src/watch.rs:180, 193-195, 231`) because TLS cert rotation waits for a replacement. The auth watcher must explicitly report standalone `EventKind::Remove(_)` events (either via a removal-aware mode/helper or dedicated auth watcher) and immediately evict/invalidate a cached `--key`, `--key-set`, or `Keys::Dir` key when its file is deleted or can no longer be loaded, so deleting a signing key revokes trust immediately.
   - **Bounded `Keys::Dir` index**: For `Keys::Dir` (where the token's `kid` selects the filename), watch the directory itself and maintain one bounded index of existing key files in that directory, answering `kid` lookups solely from that index. Never allocate a cache entry or watcher per peer-supplied `kid` (preserving `REVIEW.md` Bounds against random-`kid` floods while still doing zero syscalls for unknown `kid`s).

The index holds one entry per existing key file, never one per spelling of a `kid` (ANT-2026-Y9BEN09J).

Verify with unit tests covering live key-file rotation, including one that keeps the file's mtime and size (ANT-2026-V34ZDVBT), key-file deletion revoking trust, `Keys::Dir` unknown-`kid` lookups performing zero syscalls/allocations, and before/after numbers on `moq-auth`'s verify benchmark against the crypto-only verify floor.

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-Y9BEN09J.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-V34ZDVBT.
```
