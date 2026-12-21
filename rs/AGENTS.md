The `/rs` Cargo workspace. Generic Rust rules live in `quest context rust`.

# Crates

- A crate does one thing: component crates are `moq-<component>` (`hang` is the exception).
- In public APIs, define our own types instead of re-exporting or naming types from third-party dependencies that often break compatibility (first-party workspace crates like `kio`, `kuic`, and `kongest` are exempt).
- `kuic` (our quinn fork) is the only QUIC stack we develop (also powers qmux and WebTransport). Don't add or deepen deps on `web-transport`, `noq`, or `quinn`.
- kuic runs `kio` and `kongest` per packet, so a change to either that kuic can run is measured under `kuic/AGENTS.md`'s Performance rule.
- `moq-cli` builds the `moq` binary and owns the CLI surface for gateway crates.
- `moq-tokio` and `moq-uring` hold runtime plumbing only (dialing, reconnect loops); shared logic belongs in `moq-net`.
- A change spanning another repository (such as moq-dev/kodecs) lands there first; then this workspace bumps to the published version. `just check` rejects any tracked `[patch]` or `.cargo/config.toml` `paths` override; check an unpublished change with an untracked `cargo --config 'patch.crates-io.<crate>.path="..."'`.
- `kio` is published on its own and used outside moq. Keep `kio` free of MoQ assumptions: no MoQ names, epochs, or protocol rules. Those live in `moq-net`.
- In `kio`, every `unsafe` block states its safety invariant inline and has tests exercising the ordering or lifetime rule it relies on.
- `kio`'s `src/log.rs` and `moq-net`'s `src/model/time.rs`, `src/model/cache.rs`, `src/model/cache/accounting.rs`, and `src/lite/group.rs` carry Verus proofs that only nightly checks: read `rs/kio/verify/README.md` and `rs/moq-net/verify-verus/README.md` before editing them.

# Producer / Consumer & Async (`kio`)

- A `Producer` writes and any number of `Consumer`s read via `kio` (clones share state, last drop closes: cleanly once finished, as dropped otherwise; a group's `abort()` gives it up with `Cancel`, and nothing public closes a track or group with a custom error). A consumer never keeps its producer or parent alive; a parked clone keeping something alive is a bug.
- A track dropped unfinished ends its readers with `Dropped` by design (a request-served one may renew instead), or `Unroutable` once its broadcast closed, and a group left open by that teardown reads `Dropped` too. Otherwise group/frame consumers seeing `Dropped` is a bug (find the unfinished producer drop); lifecycle watchers like `track::Demand` return `Dropped` after `close()` by design.
- New logic is `poll_*(&kio::Waiter) -> Poll<...>` with `#[cfg_attr(feature = "async", kio::wrapper)]` (document what it resolves to, not registration). `poll_x` and its async `x` behave the same. Builds without `async` compile no coroutines (`just rs coroutines`).
- Fixed-order multi-wait `poll_*` uses `#[kio::machine]` with `wait!`; hand-write when waits sit in loops/branches or yield multiple times. Libraries use `kio`, never `tokio::spawn`, `select!`, `tokio::sync`, or `pin!` inside `kio::wait` (single-value channels are a smell).

# MoQ-Specific Conventions & Testing

- Never hardcode struct byte budgets (`size_of::<T>() <= N` or `== N`). They break unrelated PRs. Keep only structural zero-overhead checks such as `size_of::<OnlyPath>() == 0` or `size_of::<A>() == size_of::<B>()`.
- Flushing, cutting, and expiry advance on `max(wall clock, pts)` through a timer (peer timestamps are untrusted and sparse tracks may stall).
- Apply `#[non_exhaustive]` to returned event/item types (including struct variants) as well as extensible enums/configs.
- Renamed flags/env vars stay as hidden args reported via `deprecated()` into `moq_tokio::cli::Deprecated` (failing startup naming the replacement).
- Time-dependent async tests use `#[kio::test]`, or `#[tokio::test]` with `tokio::time::pause()` only when they need a real tokio runtime and no socket I/O races a timer. Real-socket tests call `kio::clock::host_time()` (`just rs test` sets `KIO_DENY_HOST_TIMERS=1` and `KIO_DENY_HOST_WALL=1`) and assert lower bounds.
- A SLOW nextest test is a bug to fix, not a threshold to raise. Local checks build host-only; nightly covers `just rs features` and Windows/macOS.
