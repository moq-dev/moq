# [M] Expose per-token live grants and peer verdicts for configured tokens (Rust and JS)

## Goal

Callers in `rs/moq-net` and `@moq/net` can observe the live grant and peer refusal/revocation verdict for any configured token they already hold (including a token carried in `SETUP` or a retiring token while its grant is held), without breaking the existing configured-token set shape.

Non-goals: replacing the token-set input shape with named credential slots or changing `moq-lite` wire formats.

## Plan

Tracked in [moq-dev/moq#10331](https://github.com/moq-dev/moq/issues/10331); partial checkpoint is open in [moq-dev/moq#10353](https://github.com/moq-dev/moq/pull/10353) (which already fixed the Rust `SETUP` credential close race and waited on this API choice).

Decided 2026-12-02 (maintainer, `/quest-import` of `#10331`, settling `#10353`'s `## Waiting` item): ✅ **watch by configured token**: the caller passes a token it already holds and receives a live read-only view of that token's grant and peer verdict (including when carried in `SETUP` and while a retiring token's grant is held), keeping the configured token set's current shape (rejected: named credential slots).

Steps:
- Build on (or take over) [moq-dev/moq#10353](https://github.com/moq-dev/moq/pull/10353) to implement the mirrored watch-by-token API across `rs/moq-net` (`auth` / `reconnect`) and `js/net` (`js/net/src/auth.ts`, `connection/tokens.ts`, `connection/pool.ts`), surfacing post-answer revocations as well as initial refusals without opening duplicate `AUTH` streams.
- Add the two-token reproducer tests in both Rust and JS verifying per-token refusal and revocation visibility when another token grants the same path.

Public API: additive watch-by-token API in `moq-net` and `@moq/net`. Wire: none.

## Related

- [Seamless credential switch on reconnect](/quest/m3/connection-credential-switch.md) - session handover when replacing credentials

## Closes

- [#10331](https://github.com/moq-dev/moq/issues/10331)
