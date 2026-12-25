# [M] Speed up moq-net stale_model and moq-tokio connection::handover klaw searches

## Goal

The two wide `moq-net` stale-recovery `klaw` searches (`rs/moq-net/src/model/resume/test/stale_model.rs:869,876`) and the three `moq-tokio` handover `klaw` liveness searches (`rs/moq-tokio/src/connection/handover.rs:396,401,431`) finish comfortably under `.config/nextest.toml`'s ~9 s honest-test ceiling (and never time out under loaded runs) with every explored state and property preserved.

Non-goals: raising `.config/nextest.toml`'s 60 s kill limit; pruning states or weakening liveness/safety properties in a way that could miss bugs; duplicating `[profile.dev.package.klaw] opt-level = 3` (already planned in [dev-profile-windows-and-js-install](/quest/0.22.0/dev-velocity/dev-profile-windows-and-js-install.md)); changing public APIs or wire behavior.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ add a `test-flakes-9` child quest to profile and speed up `stale_model` and `moq-tokio::connection::handover` now rather than waiting to re-measure after `klaw` `opt-level = 3` lands (rejected: waiting on `dev-profile-windows-and-js-install.md` first).

### Evidence & code context

- Measured local baseline (`azure-arm`, `quest gate sh/rs/select.sh test --all`, `nextest-1`):
  - `rs/moq-net/src/model/resume/test/stale_model.rs:876` (`a_wide_reader_missing_the_head_ends_as_its_upstream_would`): **17.22 s** (#3 slowest Rust test; timed out 4x in `azure-x64` agent transcripts).
  - `rs/moq-net/src/model/resume/test/stale_model.rs:869` (`a_wide_reader_ends_as_its_upstream_would`): **15.55 s** (#5 slowest Rust test).
  - `rs/moq-tokio/src/connection/handover.rs:401,431,396` (`handoff` **11.08 s**, `dials` **10.57 s**, `redial` **10.44 s** = **32.09 slot-s**; all three timed out in `azure-arm` agent transcripts).
- `dev-profile-windows-and-js-install.md` compiles `klaw` itself at `opt-level = 3` (speeding `klaw`'s non-generic Tarjan/SCC loop in `liveness.rs`), whereas each test's own `Machine::step` / `Explore::events` / `canonical` key allocation runs unoptimized inside `moq-net` and `moq-tokio`.

### Approach

1. **Profile first**: profile `a_wide_reader_missing_the_head_ends_as_its_upstream_would` and `connection::handover::handoff` on debug builds (noting whether `dev-profile-windows-and-js-install.md`'s `klaw` `opt-level = 3` is already on `main`) to measure time spent inside `Machine::step`, `canonical`, cloning/allocations, and `klaw::checker`.
2. **Optimize the profiled bottleneck while keeping coverage identical**:
   - Eliminate per-step heap allocations, redundant cloning, or avoidable witness/checker re-runs in `stale_model.rs` and `handover.rs` (following the single-pass pattern from [PR #13552](https://github.com/moq-dev/moq/pull/13552)).
   - Keep `every_fault_breaks_its_rule` (`stale_model.rs:881`) and `handover.rs`'s `HandoverCompletes` / `RestartCompletes` liveness properties and witness checks passing.
3. **Verify**:
   - Report before/after timings and explored state/transition counts in `## Validation`, confirming identical explored counts and comfortable headroom under 9 s.
   - Verify seeded fault checks still fail their target rules.

Public API: none. Wire: none.

## Related

- [Optimize hot test deps, align moq-audio to windows 0.62, narrow js install key](/quest/0.22.0/dev-velocity/dev-profile-windows-and-js-install.md) - adds `[profile.dev.package.klaw] opt-level = 3`
- [Speed up exhaustive kixel-net and moq-net model searches](/quest/0.22.0/test-flakes-9/exhaustive-model-search-speed.md) - sibling `klaw` search speedup quest
- [Speed up moq-relay shutdown model test replacement_and_drain](/quest/0.22.0/test-flakes-9/relay-shutdown-model-speed.md) - sibling `klaw` search speedup quest
- [kixel-ai/klaw#61](https://github.com/kixel-ai/klaw/issues/61) - upstream de-genericization of `Wide` visited tables
