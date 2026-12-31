Generic Rust rules live in `quest context rust`.

# Crates

- In public APIs, define our own types instead of re-exporting or naming types from third-party dependencies that often break compatibility (first-party workspace crates are exempt).
- Prefer `kodecs-*` crates in `moq-dev/kodecs` for media protocols.
- kuic runs `kio` and `kongest` per packet, so a change to either that kuic can run is measured under `kuic/AGENTS.md`'s Performance rule.
- `moq-tokio` and `moq-uring` hold runtime plumbing only (dialing, reconnect loops); shared logic belongs in `moq-net`.
- `kio` is published on its own and used outside moq: keep it free of MoQ names, epochs, and protocol rules.
- Every pure-Rust `unsafe` block (including `kio`) has tests (under Miri where applicable) exercising the aliasing, ordering, or lifetime invariant it relies on; platform/hardware FFI `unsafe` blocks carry an accurate `// SAFETY:` comment.
- Any file with `verus_spec`, `verus!`, `proof!`, `#[kani::proof]`, or Agda route-algebra coverage carries a formal proof: read its `verify*/README.md` when present, update the proof in the same PR, and verify it locally on Linux (`just ci` runs diff-scoped proofs).

# Producer / Consumer & Async (`kio`)

- A `Producer` writes and any number of `Consumer`s read via `kio` (clones share state, last drop closes: cleanly once finished, as dropped otherwise; a group's `abort()` gives it up with `Cancel`, and nothing public closes a track or group with a custom error). A consumer never keeps its producer or parent alive; a parked clone keeping something alive is a bug.
- A track dropped unfinished ends its readers with `Dropped` by design (a request-served one may renew instead), or `Unroutable` once its broadcast closed, and a group left open by that teardown reads `Dropped` too. Otherwise group/frame consumers seeing `Dropped` is a bug (find the unfinished producer drop); lifecycle watchers like `track::Demand` return `Dropped` after `close()` by design.
- New logic is `poll_*(&kio::Waiter) -> Poll<...>` with `#[kio::wrapper]` where both it and its `async fn` are exposed (document what it resolves to, not registration). `poll_x` and its async `x` behave the same.
- Fixed-order multi-wait `poll_*` uses `#[kio::machine]` with `wait!`; hand-write when waits sit in loops/branches or yield multiple times. Libraries use `kio`, never `pin!` inside `kio::wait` (single-value channels are a smell).

# MoQ-Specific Conventions & Testing

- Flushing, cutting, and expiry advance on `max(wall clock, pts)` through a timer (peer timestamps are untrusted and sparse tracks may stall).
- In `breaking`, delete renamed or removed CLI flags, config keys, and `MOQ_*` env vars outright instead of keeping hidden args (`usage_rs`, `deny_unknown_fields`, and `unknown_env(prefix = "MOQ_")` fail closed at startup).
- Default tests never sleep or wait on host wall time: use `#[kio::test]` or `kio::clock::Manual` (selecting no congestion control on real sockets when timing isn't under test), or `moq_tokio::quic::driver::sim` when network timing is under test; add no new `kio::clock::host_time()` calls.
