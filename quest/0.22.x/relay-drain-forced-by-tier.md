# [S] Report forced drain sessions by grant tier on shutdown::Observer

## Goal

An embedder can read exactly how many sessions of each grant `Tier` the drain deadline cut, via a new `shutdown::Observer` accessor that preserves `Copy` on `shutdown::Drained` and reads each session's live tier at the moment it is cut.

Non-goals: breaking `Copy` on `shutdown::Drained`, changing `Drained::forced` or `Drained::forced_links`, or counting sessions that closed before the drain deadline.

## Plan

Decided 2026-12-24 (maintainer): ✅ expose forced-session counts by grant `Tier` through a new accessor on `shutdown::Observer` (without breaking `Copy` on `shutdown::Drained`), reading each session's current tier at the drain cut since revalidation can change tiers mid-session (rejected: adding a non-`Copy` map field to `shutdown::Drained`; capturing only the initial grant tier at connect).

Context: [moq-dev/moq#12673](https://github.com/moq-dev/moq/pull/12673) added `Drained::forced_links` to `rs/moq-relay/src/shutdown.rs:137-150`, but `Drained` derives `Copy` and `Draining` (`rs/moq-relay/src/shutdown.rs:795-806`) tracks only `Role`. Meanwhile `rs/moq-relay/src/auth.rs:711-714` updates a session's `Tier` mid-session on revalidation (`self.stats.retag(fresh.tier.clone(), &fresh.label)`), and `moq_net::stats::Tier` (`rs/moq-net/src/stats.rs:940-949`) is an owned `Path` wrapper (`Clone`, `Eq`, `Hash`, not `Copy`).

1. **Carry each session's live tier into drain accounting (`rs/moq-relay/src/connection.rs`, `rs/moq-relay/src/auth.rs`, `rs/moq-relay/src/shutdown.rs`)**:
   - From `connection::hold` (`rs/moq-relay/src/connection.rs:557`), give `Serving` (`rs/moq-relay/src/shutdown.rs:621`) access to the session's live `moq_net::stats::Tier` (either via a shared handle updated alongside `self.stats.retag` in `rs/moq-relay/src/auth.rs:711-714`, or via a crate/relay-feature accessor on `moq_net::stats::Session`).
   - Pass that tier source into `Observer::draining` and `Draining` (`rs/moq-relay/src/shutdown.rs:456`, `:795-806`). When `Draining::drop` observes `Instant::now() >= self.deadline`, read the session's current `Tier` at that cut and increment its counter.
   - Count every forced accepted session under its live grant `Tier` (including `Tier::default()` when unset). Dialed cluster links have no auth grant tier and remain accounted for in `Drained::forced_links`.

2. **Keep `Drained` and `State` `Copy`; add `Observer` accessor (`rs/moq-relay/src/shutdown.rs`)**:
   - Leave `shutdown::Drained` (`:137-150`) and `State` (`watch::Sender<State>`) `Copy` and unchanged.
   - Store the per-tier forced counts on `Observer` (for example in an `Arc<Mutex<HashMap<moq_net::stats::Tier, usize>>>`, since `Tier` already implements `Eq + Hash` at `rs/moq-net/src/stats.rs:946`).
   - Add a public accessor on `shutdown::Observer` (for example `pub fn forced_by_tier(&self) -> HashMap<moq_net::stats::Tier, usize>`) returning the forced-session counts by tier, consistent with `Drained` once `Observer::drained().await` resolves.

3. **Verification**:
   - Add mocked-clock tests in `rs/moq-relay` covering: (a) forced sessions across multiple grant tiers (including the default empty tier), (b) a session whose tier changes on revalidation before the drain deadline (verifying the cut is attributed to the updated tier, not the initial one), (c) sessions that close before the deadline (not counted), and (d) `Drained` remaining `Copy`.
   - Run `just check` and `just api-diff --deny --changed=origin/main` to confirm the public API change is strictly additive.
   - Public API: additive (`shutdown::Observer` accessor returning per-`Tier` forced counts). Wire: none.

## Closes

- [#13550](https://github.com/moq-dev/moq/issues/13550)

## Related

- [Drain HTTP media and stats requests](/quest/0.22.0/relay-drain-http-media-stats.md) - also extends `rs/moq-relay/src/shutdown.rs`
