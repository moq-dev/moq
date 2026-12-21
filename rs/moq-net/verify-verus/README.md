# Verus proofs in moq-net

Nightly runs `just rs verify`. Locally use `nix develop .#verus --command just rs verify`
(or insert `quest gate` before `just` on a shared host)
on Linux. This standalone package builds the production sources with the unsafe backend.
Only the verifier resolves `vstd`. The attribute syntax and erased proof macros follow
[kio's log](../../kio/verify/README.md).

[Model time](../src/model/time.rs), [cache accounting](../src/model/cache.rs), and
[lite groups](../src/lite/group.rs) prove timestamp rescaling, bounds, accounting,
and delta arithmetic.

## Frame storage

- [Handoff](../src/model/frame/handoff.rs) pairs the creator and publication lock with
  separate ghost permissions. Both flags can be true while the attacher waits. The
  invariant excludes an active creator once the lock has reached shared mode, and fixes
  the admission value the first attacher counts. This is a safety proof. A suspended
  creator can delay attachment indefinitely.
- [Write dispatch](../src/model/frame/write.rs) takes the unique writer permission
  constructed with the handoff and atomic length. The creator withdraws it on
  successful entry and returns it on exit. A failed entry supplies evidence of
  attachment. The shared path borrows the permission under the publication mutex
  and returns it before unlocking, including on validation failure.
- [Publication](../src/model/frame/publish.rs) checks that the single writer advances
  the initialized prefix before publishing its length with Release. [Segments](../src/model/frame.rs)
  carries the open allocation's permission around the loop. Each iteration consumes
  input and ends at or before the segment boundary, including a short final segment.
- [Segment](../src/model/frame/segment.rs) checks append at the exact initialized end,
  doubling and clamping, copying the prefix on growth, and the lengths passed to
  owners on sealing and sharing. An Acquire observation bounds a new reader's slice.
  Published bytes stay below all subsequent writes.
- [Written](../src/model/frame/written.rs) ties the atomic length to the writer and a
  monotone history of observations. For fixed storage the invariant keeps an immutable
  snapshot of the writer's prefix. For movable storage the mutex lends the initialized
  length and unique tail. Only a checked return of the tail advances that length.
  The writer keeps a matching receipt until it publishes, so readers can acquire the
  old length while the writer accounts for a completed copy.
- `FrameContent::slice` checks the chain index, sealed lengths, open tail and segment
  base against a previous observation and the locked state. `share` checks both a
  retained owner's length and the initialized range of a fresh owner.

## Cache accounting

[`cache.rs`](../src/model/cache.rs) and
[`cache/accounting.rs`](../src/model/cache/accounting.rs) prove the pure arithmetic
used by the shared byte pool. The contracts cover wrapping counter deltas, checked
access means, debt accrual against a sampled target, reclaimable-byte saturation,
carried debt, and the access-moment frontier. Ghost lemmas model owner replacement
and signed atomic publication modulo the counter width. Production-backed `klaw`
histories exercise the corresponding charge, pin, floor, live-edge, expiry, and
spare-encoder paths.

The boundary is deliberate. Verus checks only the arithmetic functions. The capacity
target, byte classification, Rust atomics, lock ordering, sequential call histories,
and ownership plumbing are covered by `klaw` and the safe Rust implementation. Concurrent
footprint races remain outside this model. Relaxed snapshots
of access moments remain intentionally approximate, so eviction uses them only as
a frontier.

## Trust boundaries

The proofs check individual production operations under their contracts. The outer delivery
code supplies the creator token through the producer borrow and pairs each frame with
its gate and ledger. A fork has already attached. The publication mutex lends the
shared lock token after attachment. Overlap comparison, input conversion, delivery
counters and successful whole-buffer installation are trusted. Callers
supply a range bounded by a prior Acquire observation on the same frame. Verus does not
check that outer plumbing, billing, the safe backend or the Rust memory model.

The `TRUSTED` functions specify the following library effects.

- Atomic operations access the indicated flag or length. SeqCst imposes a common order,
  and a load acquiring a Release observes preceding writes. Yielding has no direct effect.
- OnceLock selects one backing, supplies the first fixed allocation's zero-length
  permission, and projects the same frame identity and size on subsequent accesses.
  A kio guard pins the matching open allocation or chain, lends its resources once
  and returns them on drop. Accounting leaves those bytes alone.
- Box supplies the requested allocation. The raw copy initializes exactly its destination
  range. Snapshots duplicate read access only. Raw slice construction uses the requested length and the Arc keeps it alive.
- Bytes retains the owner's slice and bounds its subslices. Vector reservation preserves
  existing owners and pushing a sealed segment appends it in order.
