# Verifying kio

## Append and read

`../src/log.rs` carries a Verus proof of its append and read paths, in Verus's attribute syntax so the file stays plain Rust. Only Verus sets the `verus_keep_ghost` cfg that turns the proof on, and only this package, which builds kio's sources for `just rs verify`, depends on `vstd`. Plain builds and downstream crates compile no Verus crate, and editing the log needs no Verus. Nightly proves it; to run it locally, `nix develop .#verus --command just rs verify` (Linux only).

- Contracts sit in `#[cfg_attr(verus_keep_ghost, verus_spec(...))]`; proof steps in `proof!`, ghost `let`s in `proof_decl!`, and a call's ghost arguments in `proof_with!` just before it, so inside the `unsafe` block of a call to an `unsafe fn` (inside `open_atomic_invariant!`, a `verus_spec(with ...)` attribute on the statement instead). Ghost types, spec functions, and lemmas live in `verus!` blocks under `#[cfg(verus_keep_ghost)]`, and ghost fields under `#[cfg(verus_keep_ghost_body)]`. Plain builds expand all of these to nothing (`../src/log/erased.rs`).
- Every atomic the proof tracks goes through `../src/log/atomic.rs` and is accessed inside `open_atomic_invariant!`, one atomic operation per block.
- A change that publishes `filled` before writing its slot, passes an order weaker than `Release` to a tracked store, reads a slot past `filled`, or skips a ghost update fails `verify`, not the merge gate. Verus does not check the bodies of the `external_body` atomic wrappers in `../src/log/atomic.rs`, so weakening an ordering inside one passes `verify`. The proof also covers visibility: every index from `base` to `end` lies in a live segment whose `filled` covers it, so storing `end` before `filled`, or retiring a segment that still holds an index at or above `base`, fails `verify`. `Read::get` reports `Evicted` only if the index was below `base`, and `None` only if it was at or past `end`, at a step of the log's ghost history no earlier than the `since` stamp its caller passes; returning `Evicted` for a live committed index fails `verify`. Fix the code or extend the proof; never add an `assume`, and mark any new trusted (`external_body`) function `TRUSTED` with why.

## Publication and registration

The same command verifies the production arithmetic and predicates in
[`channel/version.rs`](../src/channel/version.rs). For every 64-bit word, one
publication changes its version and preserves closure, including across wrap.
The registration proof composes that step with the actual recheck and watch
fast path. It assumes a drain before registration makes the publication
visible and proves the recheck then requests a wake. For the opposite order
the klaw schedules check that the registered waiter is in the next drain.
A fresh watch and a watch that judged the previous version must both run
their predicate.

This argument relies on the value mutex serializing writers, a release store
before unlocking it, and the waiter mutex ordering registration against drain.
The proof covers one publication. An open watch must be judged again before
a full cycle of 2^63 publications can make the same open version reappear.
The compiler checks every field behind the manual Send and Sync impls for
an arbitrary Send payload, including payloads that lack Sync. The remaining
clock FFI trusts the platform to fill a valid timespec on success.

## Runtime schedules

Run the fast checks from the repository root on Linux with
`just rs test -p kio -p moq-uring -p moq-tokio --lib --tests -E 'test(invariants::) | test(shutdown_wakes_socket)'`.
Each `invariants.rs` sits beside the implementation it exercises.

[`Scenario`](../../test-env/src/schedule.rs) replays exact histories on fresh
objects. External actions have a finite supply. After an initial poll, a
pending task needs a signal to run again. Weak fairness requires some enabled
action to run. When none remains the state can stutter forever, so a stranded
obligation violates `settles`. Each check also searches for concrete witness
histories. These are exhaustive schedules within the stated bounds, with
operations atomic between the indicated cuts. They assume the Rust
synchronization contracts and do not explore weak-memory executions.

| Code | Obligation and bounds |
| --- | --- |
| kio channel and handles | One publication split from its drain crosses a fresh or already tagged registration. One weak upgrade competes with close and final producer and consumer drops. Passive observers distinguish closure, demand and consumers still draining. |
| kio queue, lock, park and tasks | Two ordered items cross one slot with reader cancellation and close. Two nested holds defer weak wakes across waiter replacement. A stale and a current task waker compete for one reused slot. |
| kio simulator | One spawned task can finish, abort before or after parking, or lose its runtime. Joining observes exactly one result. An inline joiner can drop the handle. |
| io_uring park | The cyclic machine runs the production compare-exchange and notification swap. Worker turns and requested futex kicks are weakly fair. Remote arrivals and unrelated completions are optional. A queued wait can span arbitrarily many turns. The kernel atomically compares and queues or posts a mismatch completion. |
| io_uring timer and QUIC | One earlier rearm crosses owner registration and competes with cancellation. Only the selected timeout advances time. One driver end and one external kill preserve the first reason and wake both classes of observer. Worker drop also wakes socket and accept calls with no operation in flight. |
| io_uring slab and pools | A cancel, a receive with at most one nonterminal result and two sends sharing one slot complete in any legal order. Probe immediate key reuse. Grow a receive pool across release and completion at tail wrap. Enumerate every u16 tail at every supported power-of-two capacity. |
| Tokio drivers | Two close events cross receiver cancellation and sender exit. Three previous-socket batches and two current batches compete with one deadline under a one-item budget. A loopback datagram checks the forwarding socket's registration and service after budget exhaustion. |
| Tokio lifetime | Two group waiters cross member exit and explicit shutdown, with separate steps for creating the notification, checking the shutdown flag and polling the notification. One retry, abort, loop end and drop compete with monitor reads. Two dials succeed or fail in either order. Both task guards release their future before and after first poll. |

### Kernel handoffs

- A staged SQE owns a slab key before publication. A failed push rolls it
  back. A cancel has its own key. Only a CQE without MORE retires a multishot
  receive. The tests inject completions into a private slab, separate from the
  real kernel operations exercised in the socket and teardown suites.
- The operation keeps the socket and its heap allocations alive. Oneshot
  receive headers contain pointers into their own box and a claimed buffer.
  Provided buffers return only after kernel and packet ownership end. A
  registered ring survives failed unregistration until the io_uring drops.
  The buffer group ID stays unavailable for that entire interval.
- Each staged send gets a distinct header and a slice within the leased
  payload. The slot counts outstanding operations, including restaged segments
  before the original GSO operation drops. Moving a pool moves only the
  allocation handles. A stuck teardown retains the operations, including the
  futex word. Enter arguments and socket options are borrowed synchronously.
- These checks trust the Linux ABI, the kernel's completion, cancellation and
  buffer-selection contracts, and the C layouts used for addresses and control
  messages. Existing control-message tests exercise malformed lengths and
  both address families. No checker here models kernel code, pointer
  provenance, executor internals or clock progress after a worker has stopped.
