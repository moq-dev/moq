# [M] Prove lite-07 peer-reachable wire bounds or fix counterexamples

## Goal

In `rs/moq-net`, every `moq-lite-07` peer-supplied length, count, path, identity, and control or route update is bounded by design, so no peer can force unbounded memory or state per message. Each bound is proved at code level with `kio::model` or Verus, or refuted with a concrete counterexample that is fixed (when small and non-breaking) or tracked in a reproducible fix quest before [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire.

Non-goals: the other three wire-invariant families (sibling quests in this epic); varint Kani proofs ([codec-kani](/quest/m4/codec-kani.md)); `moq-relay` and `moq-auth` token logic ([relay-and-auth](/quest/m4/formal-invariants/relay-and-auth.md)); `moq-transport` codecs under `src/ietf/`.

## Plan

Unblocked per the epic's 2026-11-30 split: [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) changes none of `coding/` or the `lite/` control codecs in scope here; its `lite/{publisher,subscriber}.rs` edits (`TrackRun` history starts and `SubFillRun` drop forwarding) fall outside this family and belong to the per-range accounting sibling.

Scope: `src/lite/{setup,auth,announce,tracks,subscribe,group,identity}.rs` and `src/coding/`. Follow the epic's [shared decisions and guidance](/quest/m2/lite07-wire-invariants/README.md) (tools, counterexample handling, `kio::model`/Verus setup; the group span and timestamp sibling owns creating the shared setup, so add a module to it; if this child needs it before that sibling lands, hand ownership over by editing the sibling's Plan in the same PR), and reuse the existing `src/fuzz` targets as the second, independent check of any bound proved here.

Checks to state and prove:
- Every decoded length or count is checked against a bound before it allocates or loops, and the bound follows from the message's own limits (stream credit, path depth, frame size) rather than an arbitrary constant.
- Per-message state a peer can grow (announce prefixes, route updates, identities, auth tokens, track listings) is bounded per session, and a message over the bound fails the stream or session loudly instead of truncating.

Public API: none expected. Wire: none unless a counterexample requires a `lite-07` fix before freeze.

## Related

- [Prove implicit security, isolation, and lifecycle invariants in moq-auth and moq-relay](/quest/m4/formal-invariants/relay-and-auth.md) - post-0.22 auth and relay logic above this framing
