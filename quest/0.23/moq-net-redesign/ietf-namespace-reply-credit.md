# [M] Bound Rattle moq-transport namespace replies by stream write credit

## Goal

Ensure namespace replies in Rattle `moq-transport` (`rattle/moq_wire_ietf_names`) never queue more bytes than the request stream's write credit allows, resuming deterministically by path across removals, the update reply, and new additions while preserving exact ordering and releasing all pending state and credit cleanly on cancel, FIN, or close.

Non-goals: changing `moq-transport` wire framing or adding new IETF-only public APIs; altering unrelated track-subscription credit work in [rattle-protocol-bounds-and-liveness.md](/quest/0.23/moq-net-redesign/rattle-protocol-bounds-and-liveness.md).

## Plan

Imported 2027-01-02 from [#15251](https://github.com/moq-dev/moq/issues/15251), required before [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) so the Rattle `moq-transport` adapter satisfies `AGENTS.md`'s peer-bounded queue invariant on namespace watches and updates.

### Verified baseline on `main`

- `rattle/moq_wire_ietf_names/src/namespaces.rt:18,246,265-291,307,394`: `update`, `watch`, `tell_all`, `change`, and `pump` write straight through `session.tell(...)` and `session.updated(...)` without checking stream write credit (`out.is_full(stream)`), allowing a peer that stalls a namespace request stream while toggling prefixes or receiving up to 65,536 namespaces to queue unbounded bytes and immediately recover update credit.
- `rattle/moq_wire_ietf_session/src/session.rt:708,732`: `Session::updated` and `Session::tell` emit directly onto the request stream.
- `rattle/moq_wire_ietf_session/src/transport.rt:47`: `Transport::is_full(&self, stream: u64) -> bool` already exposes per-stream write-credit backpressure.

### Implementation steps

1. **Resumable credit-bounded namespace state machine in `rattle/moq_wire_ietf_names`:**
   - Replace eager `tell_all` loops in `watch`, `update`, `change`, and `pump` with a bounded per-watch resumable cursor keyed by path, stopping emission as soon as the stream reports full (`is_full`) and resuming when stream write credit returns.
   - Preserve exact wire ordering across prefix updates:
     1. Emit removals for previously matched namespaces under the old prefix, resuming by path across credit windows.
     2. Emit the `update` reply only once all removals have been written and credit allows; keep the outstanding update credit held until the reply is actually written so the peer cannot pile up unbounded queued updates.
     3. Switch to the new prefix and emit additions for matched namespaces under the new prefix, resuming by path across credit windows.
   - **Prevent lost removals while credit-blocked (`namespaces.rt:337-344`):** Because `change` removes withdrawn paths from `ours` immediately, a path-only cursor over `ours` alone would lose `NAMESPACE_DONE` for an already-told path removed while a watch stream is full. Keep each watch's resumable path cursor plus a bounded per-watch pending-removals set of only the already-told paths withdrawn while blocked (avoiding O(watches × `ours`) full told-path copies); if a stalled peer's pending-removals set hits its documented bound, cancel that watch request stream (`stream::CANCELLED` / error reset) cleanly so one stalled watch cannot consume unbounded memory or block healthy watches or `Msg::Ask`.
   - Cover the publish-only acknowledgement path (`self.published.contains_key(&id)` in `namespaces.rt:266-269`) so its `updated` reply also obeys stream credit and holds update credit until written.
   - Release cursors, pending update state, and held credit cleanly across every terminal path: request cancel, stream FIN/reset, watch drop, and session close.
2. **Proofs, deterministic tests, and negative controls:**
   - Update Rattle specs/proofs for `rattle/moq_wire_ietf_names` (and any touched session/host crates) so credit-bounded resumption and teardown invariants prove cleanly.
   - Add deterministic test cases in `rattle/ietf_cases`:
     - Stalling the namespace request stream during initial `watch`, prefix `update` across multiple credit windows, and publish-only `update`, asserting queued bytes stay strictly bounded by stream credit, resuming credit completes in exact removal -> reply -> addition order, and mid-walk insertions/removals are neither lost nor duplicated.
     - Cancelling/closing the request in every phase (during removals, before update reply, during additions, and during publish-only ack) and verifying zero leaked cursor state or stranded credit.
     - Negative control confirming an unbounded eager `tell_all` fails the credit-bound assertion.
   - Run `snek prove --write`, `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - Rattle MIR state-machine and proof work in `rattle/moq_wire_ietf_names`

## Required

- [Fix Rattle protocol deadlines, bounds, route settle, Origin IDs, and StreamSlab leaks](/quest/0.23/moq-net-redesign/rattle-protocol-bounds-and-liveness.md) - establishes shared `moq_wire_ietf` session/transport bounds and liveness fixes first

## Closes

- [#15251](https://github.com/moq-dev/moq/issues/15251)

## Hosts

- linux - `snek prove --write` / `--check`, `snek upload --check`, and `just rattle` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
