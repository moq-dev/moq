Generic Rust rules live in `quest context rust`.

# Crates

- A crate does one thing: component crates are `moq-<component>` (`hang` is the exception).
- In public APIs, define our own types instead of re-exporting or naming types from third-party dependencies that often break compatibility (first-party workspace crates are exempt).
- kuic runs `kio` and `kongest` per packet, so a change to either that kuic can run is measured under `kuic/AGENTS.md`'s Performance rule.
- `moq-cli` builds the `moq` binary and owns the CLI surface for gateway crates.
- `moq-tokio` and `moq-uring` hold runtime plumbing only (dialing, reconnect loops); shared logic belongs in `moq-net`.
- A change spanning another repository (such as moq-dev/kodecs) lands there first; then this workspace bumps to the published version.
- `kio` is published on its own and used outside moq: keep it free of MoQ names, epochs, and protocol rules.
- In `kio`, every `unsafe` block has tests exercising the ordering or lifetime rule it relies on.
- Any file with `verus_spec`, `verus!`, `proof!`, `#[kani::proof]`, or Agda route-algebra coverage carries a formal proof: read its `verify*/README.md` when present, update the proof in the same PR, and verify it locally on Linux (`nix develop .#verus --command just rs verify`, `nix develop .#kani --command just rs kani <crate>`, or `just test route-proof`).

# Producer / Consumer & Async (`kio`)

- A `Producer` writes and any number of `Consumer`s read via `kio` (clones share state, last drop closes: cleanly once finished, as dropped otherwise; a group's `abort()` gives it up with `Cancel`, and nothing public closes a track or group with a custom error). A consumer never keeps its producer or parent alive; a parked clone keeping something alive is a bug.
- A track dropped unfinished ends its readers with `Dropped` by design (a request-served one may renew instead), or `Unroutable` once its broadcast closed, and a group left open by that teardown reads `Dropped` too. Otherwise group/frame consumers seeing `Dropped` is a bug (find the unfinished producer drop); lifecycle watchers like `track::Demand` return `Dropped` after `close()` by design.
- New logic is `poll_*(&kio::Waiter) -> Poll<...>` with `#[kio::wrapper]` where both it and its `async fn` are exposed (document what it resolves to, not registration). `poll_x` and its async `x` behave the same.
- Fixed-order multi-wait `poll_*` uses `#[kio::machine]` with `wait!`; hand-write when waits sit in loops/branches or yield multiple times. Libraries use `kio`, never `select!`, `tokio::sync`, or `pin!` inside `kio::wait` (single-value channels are a smell).

# MoQ-Specific Conventions & Testing

- Never hardcode struct byte budgets (`size_of::<T>() <= N` or `== N`). They break unrelated PRs. Keep only structural zero-overhead checks such as `size_of::<OnlyPath>() == 0` or `size_of::<A>() == size_of::<B>()`.
- Flushing, cutting, and expiry advance on `max(wall clock, pts)` through a timer (peer timestamps are untrusted and sparse tracks may stall).
- In `breaking`, delete renamed or removed CLI flags, config keys, and `MOQ_*` env vars outright instead of keeping permanent hidden `moq_tokio::cli::Deprecated` args (`usage_rs`, `deny_unknown_fields`, and `unknown_env(prefix = "MOQ_")` fail closed at startup).
- Default tests never sleep or wait on host wall time: use `#[kio::test]` or `kio::clock::Manual` (selecting no congestion control on real sockets when timing isn't under test), or `moq_tokio::quic::driver::sim` when network timing is under test (`just rs test` sets `KIO_DENY_HOST_TIMERS=1` and `KIO_DENY_HOST_WALL=1`); add no new `kio::clock::host_time()` calls.
- Local checks build host-only; nightly covers `just rs features` and Windows/macOS.
