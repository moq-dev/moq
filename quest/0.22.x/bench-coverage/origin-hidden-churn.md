# [S] Benchmark ephemeral broadcast churn and hidden-prefix scoping on swole

## Goal

`rs/moq-net/benches/origin.rs` measures ephemeral broadcast create, announce,
subscribe, and teardown churn alongside active hidden-prefix (`with_hidden`)
scoped consumers, reporting timing and `retained_bytes` on `swole` in the
existing `rust-bench` Nightly leg.

Non-goals: optimizing `origin::Producer` or changing hidden-path semantics.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): extend `rs/moq-net/benches/origin.rs`
on `swole` in `0.22.x`, wired into Nightly.

Production overlays (one platform broadcast per ingested broadcast under a
leading-`.` prefix) and short-lived request/response control broadcasts create
and tear down thousands of hidden broadcasts under `origin.scope(..., with_hidden(true))`
while unrelated public and hidden cursors stay attached.

Add `swole::bench` cases to `rs/moq-net/benches/origin.rs`:

- **Hidden-prefix isolation (`origin_hidden_churn`):** sweep background
  announced broadcasts (100, 1000, 4000, half under hidden `.` prefixes) x
  scoped consumers (1, 16, 64, mixing `with_hidden(false)` and
  `with_hidden(true)` cursors). Each call publishes an ephemeral hidden
  broadcast, subscribes one short track, delivers a group, and withdraws it.
  Verify non-hidden cursors receive zero wakeups/events and hidden cursors
  observe exact present/absent transitions.
- **Teardown retention (`origin_ephemeral_retained`):** run a wave of
  ephemeral publish/subscribe/teardown cycles and return the origin so
  `swole`'s `retained_bytes` guards against leaked trie nodes, route entries,
  or dead cursors.
- Keep existing bench IDs in `origin.rs` stable for Nightly history.

Public API: none. Wire: none.
