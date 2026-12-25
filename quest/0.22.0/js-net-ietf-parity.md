# [S] Add ascending multi-group FETCH and TRACK_STATUS fallback in @moq/net IETF

## Goal

`@moq/net`'s IETF `moq-transport` implementation (`js/net/src/ietf/`) serves ascending multi-group `FETCH` ranges and falls back to `FETCH_OK` when a third-party relay refuses `TRACK_STATUS`, matching Rust `moq-net` on the two remaining high-payoff IETF gaps documented at `rs/moq-net/INTEROP.md:24` with zero public API changes.

Non-goals: adding public API for IETF-only features (per `AGENTS.md`), forwarding opaque object/track properties in JS (an explicit deliberate deviation in `rs/moq-net/INTEROP.md:75-80`), adding `SUBSCRIBE_TRACKS` decode validation or bare-FIN forwarding without a named failing peer, supporting out-of-scope IETF features (unsolicited `PUBLISH`, serving `SUBSCRIBE_TRACKS`, non-zero subgroups, descending `FETCH`), or promoting `moq-transport-23` to default negotiation.

## Plan

Decided 2026-12-25 (maintainer, IETF interop audit & PR review): ✅ scope JS-vs-Rust IETF parity strictly to ascending multi-group `FETCH` serving and `TRACK_STATUS` -> `FETCH_OK` fallback (rejected: also forwarding opaque properties, decoding refused `SUBSCRIBE_TRACKS`, or preserving bare-FIN in JS with no named consumer; finishing `moq-transport-23` now).

Steps:

1. **Ascending multi-group `FETCH` serving (`js/net/src/ietf/fetch_serve.ts`, `js/net/src/ietf/publisher.ts`)**:
   - Replace the single-group rejection (`if (start.group !== end) return multiple;` at `js/net/src/ietf/fetch_serve.ts:22,67`) with ascending multi-group serving mirroring `rs/moq-net/src/ietf/publisher/fetch.rs` (keeping descending ranges, relative group counts `> 1`, and unknown live-edge fetches refused with `not_supported` just like Rust).
   - Bound group iteration cleanly by track state and stream cancellation.
2. **`TRACK_STATUS` -> `FETCH_OK` fallback (`js/net/src/ietf/subscriber.ts`)**:
   - Mirror Rust's behavior in `rs/moq-net/INTEROP.md:24`: when a fetch-only JS reader sends `TRACK_STATUS` alongside a `FETCH` and the relay refuses `TRACK_STATUS` (common on third-party relays that implement `FETCH` but not `TRACK_STATUS`), learn the track from `FETCH_OK` instead of failing the read immediately, failing only if every companion fetch ends unanswered.
3. **Docs & verification (`rs/moq-net/INTEROP.md`, tests)**:
   - Update the JS single-group FETCH and `TRACK_STATUS` fallback sentences in `rs/moq-net/INTEROP.md:24`.
   - Add unit tests in `js/net/src/ietf/` covering ascending multi-group `FETCH` serving and `TRACK_STATUS` refusal fallback to `FETCH_OK`.
   - Run `just js check`, `just js test`, `just test interop --all`, and `just ci`.

Public API: none. Wire: IETF `moq-transport` compatibility fixes only (no `moq-lite` wire change).

## Related

- [Enable Moxygen FETCH conformance, Cloudflare moq-relay datagrams, and runner baseline gating](/quest/0.22.0/ietf-conformance-and-runner-gates.md) - exercises FETCH conformance and guards third-party interop regressions
- [Interop audit](/quest/0.24/audit-interop.md) - weekly third-party runner audit
