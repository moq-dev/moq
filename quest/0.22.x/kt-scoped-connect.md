# [S] Add a draining scoped Moq.connect overload in Kotlin

## Goal

Kotlin callers have an additive suspending scoped `Moq.connect(url, config) { moq -> ... }` helper that drains finished tracks before returning on normal exit, matching Python's `async with moq.connect(...)` and Go's `client.Close()`. `Moq.close()` stays instant and non-blocking so `AutoCloseable` disposal remains safe on a UI thread, and the Kotlin samples use the scoped helper.

Non-goals: making `Moq.close()` block; the other small SDK and binding fixes in [#12941](https://github.com/moq-dev/moq/issues/12941), which [moq-dev/moq#12985](https://github.com/moq-dev/moq/pull/12985) already fixes.

## Plan

Decided 2026-12-22 (maintainer): ✅ add an additive suspending scoped `Moq.connect` overload in Kotlin that drains before returning (leaving `Moq.close()` instant), and update Kotlin samples (rejected: docs only; closing [#12941](https://github.com/moq-dev/moq/issues/12941) without a Kotlin fix).

- **Scoped `connect` overload (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Moq.kt:123-163`).** Keep the existing `Moq.connect(url, config): Moq` and the instant `Moq.close()`. Add an additive overload `suspend fun <T> connect(url: String, config: ClientConfig = ClientConfig(), block: suspend (Moq) -> T): T` on `Moq.Companion`:
  - Connect, run `block(moq)`, and on normal completion (unless `block` already closed `moq`) call `moq.shutdown()` and await `moq.session.closed()`, propagating any drain failure.
  - On an exception or coroutine cancellation in `block`, skip the drain so the original failure is neither delayed nor masked by a drain error, and cancel immediately in `finally`.
  - Release the handle in `finally` via `moq.close()` (already idempotent).
  - Document the distinction between scoped `Moq.connect(...) { ... }` (drains on normal exit) and `Moq.connect(...).use { ... }` / `Moq.close()` (cancels immediately, safe on a UI thread).
- **Samples and docs.** Update `kt/README.md:43` and `doc/lib/kt/index.md:71,90` from `Moq.connect(...).use { moq -> ... }` to `Moq.connect(...) { moq -> ... }`, dropping the manual `moq.shutdown(); moq.session.closed()` tail in the publish sample (`doc/lib/kt/index.md:117-118`) and updating the surrounding prose in `kt/README.md:60`. Coordinate `doc/lib/kt/index.md` edits with [moq-dev/moq#12752](https://github.com/moq-dev/moq/pull/12752) if it is still open.

Add JVM tests in `kt/moq/src/jvmAndAndroidTest/kotlin/dev/moq/SmokeTest.kt` verifying that normal exit drains a finished track tail to the peer before returning, that a throwing or cancelled block skips the drain and propagates its own failure, and that `Moq.close()` stays instant and idempotent. Run `just kt check` (which also compiles the Kotlin doc samples via `doc/lib/samples.sh`).

Public API: additive suspending scoped `Moq.connect(url, config) { ... }` overload in `dev.moq:moq`. Wire: none.

## Closes

- [#12941](https://github.com/moq-dev/moq/issues/12941)

## Related

- [moq-dev/moq#12985](https://github.com/moq-dev/moq/pull/12985) - fixes every other item in #12941
