# [L] Upgrade workspace to klaw 0.9.0 and adopt new 0.9 APIs

## Goal

Upgrade the root workspace `klaw` dependency directly from `0.7.0` to `0.9.0` across all surviving workspace crates after `0.23`'s [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) deletes legacy `rs/moq-net` pull models (`rs/moq-net/src/{model,lite}`), migrating every `Machine`, `History`, `Tasks`, property, `Report`, and `.fingerprint()`/`.quotient()` audit gate cleanly without losing state counts or silently silencing vacuous properties.

Non-goals: public API or wire changes (`klaw` is a dev-dependency across 13 crates and an internal dependency of `publish = false` `rs/test-env`; workspace MSRV is `1.96` in `Cargo.toml:55` with `rust-toolchain.toml:8` at `1.98.1`, well above `klaw`'s `1.88`), an intermediate `0.8.0` step, touching legacy `rs/moq-net/src/{model,lite}` files deleted by `0.23`'s `cutover-rs.md`, or upgrading the independent standalone `rattle/*_cases` Cargo workspaces (handled in parallel by [Upgrade standalone rattle/*_cases harnesses to klaw 0.9.0](/quest/0.23.x/rattle-cases-klaw-0-9.md)).

## Plan

Imported 2026-12-29 from [#14949](https://github.com/moq-dev/moq/issues/14949) (superseding [#14641](https://github.com/moq-dev/moq/issues/14641) and retired `quest/0.23.x/klaw-0-8.md`).

Decided 2026-12-29 (triage, `/quest-import` of [#14949](https://github.com/moq-dev/moq/issues/14949)): ✅ plan `quest/0.23.x/klaw-0-9.md` (`[L]`, atomic workspace pin replacing unstarted `quest/0.23.x/klaw-0-8.md` via `quest rm` and closing `#14641` and `#14949`) and parallel `quest/0.23.x/rattle-cases-klaw-0-9.md` (`[S]`) in `0.23.x`: `klaw 0.9.0` supersedes unstarted `0.8.0`, staying behind `0.23`'s `cutover-rs.md` avoids rewriting 19 legacy `rs/moq-net/src/{model,lite}` model files about to be deleted (including 3 of 4 reduced-graph sites in retired `klaw-0-8.md`), and splitting the independent `rattle/*_cases` Cargo workspaces keeps the `[L]` root workspace PR focused (rejected: keeping `klaw-0-8.md` then upgrading `0.8 -> 0.9`; promoting `klaw 0.9.0` before `cutover-rs.md`; bundling `rattle/*_cases` into the root workspace quest; closing as unneeded churn).

Prior maintainer decision (2026-12-27, [#14569](https://github.com/moq-dev/moq/pull/14569)): keep 128-bit `.fingerprint()` on `rs/kixel-net/src/route/tests/multicast_search.rs:585` and `rs/moq-tokio/src/connection/handover.rs:577` to preserve `klaw 0.6` memory bounds (exact matching took `multicast_search` from 123 MB to 502 MB and `handover` from 132 MB to 1.1 GB). Under `0.9.0`'s compile-time audit gate on `.fingerprint()`/`.quotient()`, test `.audit_limit(n)` first and fall back to `.assume_sound()` with an explicit comment citing `#14569` only if `.audit_limit(n)` costs too much runtime; also evaluate `.audit_merges()` on `rs/kuic/src/connection/streams/lease/model.rs:797`.

Upstream references: [klaw v0.9.0 migration guide](https://github.com/kixel-ai/klaw/blob/v0.9.0/CHANGELOG.md#migrating-from-080) (and [0.7 -> 0.8 changes](https://github.com/kixel-ai/klaw/blob/v0.9.0/CHANGELOG.md#migrating-from-070)), plus `https://klaw.kixel.me/llms.txt` and `https://klaw.kixel.me/SKILL.md`.

### Verified surviving root workspace inventory (`Cargo.toml:118`, `klaw = "0.7.0"` -> `"0.9.0"`)

`Cargo.toml:118` pins `klaw = "0.7.0"` (with `[profile.dev.package.klaw]` at `Cargo.toml:350`), shared by 14 workspace crates (13 via `[dev-dependencies]` and `publish = false` `rs/test-env/Cargo.toml:15` via `[dependencies]`). Excluding the 19 legacy `rs/moq-net/src/{model,lite}` files deleted by `0.23`'s `cutover-rs.md`, the surviving surface is:

- `rs/kixel-net` (5 files, 5 `Machine`):
  - `src/route/node/outbox/tests/model.rs` (`Machine`, `.properties(&[Property::leads_to_within(...)])` at `:352`)
  - `src/route/node/tests/turnover.rs` (`Machine`)
  - `src/route/relay/tests/copies.rs` (`Machine`, `.threads(NonZeroUsize::new(4)...)` at `:348`)
  - `src/route/relay/tests/limits.rs` (`Machine`)
  - `src/route/tests/multicast_search.rs` (`Machine` + `Fair`, `verify` helper taking `Checker<'a, World<'a>>` -> `Report<'a, World<'a>>` at `:580`, `.fingerprint()` at `:585`, `.live(&[...])` at `:586-589`, called with `.cover(...)` at `:653`)
- `rs/kuic` (8 files, 8 `Machine`):
  - `src/cid_queue/model.rs`
  - `src/connection/paths/model.rs`
  - `src/connection/send_buffer/model.rs`
  - `src/connection/streams/lease/model.rs` (`Machine` + `Fair`, `.live(&[...])` at `:644` and `:801`; `#[ignore]` `three` uses `.quotient(Credit::without_spent_credit).audit_limit(20_000)` at `:797-799`)
  - `src/connection/streams/model.rs`
  - `src/connection/streams/recv/model.rs`
  - `src/connection/streams/slots.rs`
  - `src/tests/recovery_model.rs` (`Machine`, `.properties(&[Property::recoverable_within(...)])` at `:75`)
- `rs/moq-archive` (3 files, 3 `Machine`):
  - `src/consumer/index/model.rs` (`Machine` + `Fair`, `.live(&[...])` at `:267`)
  - `src/consumer/index/test.rs` (`Machine`)
  - `src/producer/model.rs` (`Machine` + `Fair`, `.live(&Archive::ENDS.map(...))` registering duplicate `"CommittedEndPreserved"` at `:227-233`, asserted at `:243`)
- `rs/moq-audio` (1 file, 1 `History`):
  - `src/decode/consumer/history.rs`
- `rs/moq-hls` (4 files, 5 `Machine`, 2 `History`, 1 `Tasks`):
  - `src/export/driver/model.rs` (`Machine`, `Tasks<'static>` + `driver: TaskId` at `:104,:187`, `.threads(NonZeroUsize::new(4)...)` at `:327`)
  - `src/export/grid/model.rs` (`Machine` + `History`)
  - `src/export/renditions/model.rs` (`Machine`)
  - `src/export/segments/model.rs` (2 `Machine` + 1 `History`, `.threads(NonZeroUsize::new(4)...)` at `:602-603`)
- `rs/moq-json` (2 files, 2 `Machine`):
  - `src/snapshot/rollover.rs` (`Machine`, `let mut checker = ...; for ... { checker = checker.cover(...); }` loop at `:190-201`)
  - `src/window/rollover.rs` (`Machine`)
- `rs/moq-mux` (1 file, 1 `History`):
  - `src/container/consumer/model.rs`
- `rs/moq-relay` (4 files, 4 `Machine`, 2 `klaw::walk`):
  - `src/auth/refresh/model.rs` (`Machine`, `.cover(...)` loop at `:215-235`, `.properties(&[Property::can_reach_within(...)])` at `:238-247`)
  - `src/cluster/model.rs` (`Machine`)
  - `src/cluster/model/handoff.rs` (`Machine`, `.properties(&[Property::leads_to_within(...)])` at `:160-174`, `klaw::walk` at `:183`)
  - `src/shutdown/model.rs` (`Machine` + `Fair`, `.live(&[Property::leads_to(...)])` at `:215`, `klaw::walk` at `:229`)
- `rs/moq-tokio` (3 files, 1 `Machine`, 2 `Tasks`):
  - `src/connection/handover.rs` (`Machine` + `Fair`, `searching()` returning `.fingerprint()` at `:576-577`, duplicate `"HandoverCompletes"` / `"RestartCompletes"` in `for id in 0..2` at `:581-598`, `direct()` at `:613`, `.threads(NonZeroUsize::new(4)...)` at `:652`)
  - `src/failover/tests/invariants.rs` (`Tasks` + `spawn`/`poll`/`cancel`/`is_ready` at `:24-79`)
  - `src/worker/group/invariants.rs` (`Tasks` + `spawn`/`poll`/`is_ready` at `:20-43`)
- `rs/moq-uring` (1 file, 1 `Machine`):
  - `src/park/invariants.rs` (`Machine` + `Fair`, `.cover(...)` loop at `:130-141`, `.live(&[Property::leads_to(...)])` at `:143`)
- `rs/moq-video` (2 files, 2 `History`):
  - `src/decode/backend/reorder/history.rs`
  - `src/decode/consumer/test/history.rs`
- `rs/moq-webrtc` (2 files, 2 `Machine`):
  - `src/ice/agent/model.rs` (`Machine` + `Fair`, `.live(&properties)` with `leads_to` at `:292-318`, including `stalled` negative control at `:318`)
  - `src/server/mux/model.rs` (`Machine`, `.threads(NonZeroUsize::new(4)...)` at `:744`)
- `rs/test-env` (2 files, 1 `History`):
  - `src/schedule.rs:18,75,91` (`klaw::history::Report<E>` -> `klaw::Report<Vec<E>>`; `Schedule<E>` `History` wrapper over `Scenario::replay`)
  - `src/schedule/test.rs:55-58` (`Violation::rule` `Cow<'static, str>` tuple comparison)
- `rs/moq-net` surviving post-cutover subset (verify exact surviving files after `cutover-rs.md`):
  - `src/reconnect/model/tests.rs` (`Machine`)
  - `tests/integration/publisher_accounting.rs` (`History` at `:1478`, `.threads(NonZeroUsize::new(4)...)` at `:1515-1516`, kept green by `cutover-rs.md`)
  - plus whatever remains of `src/session/tests/idle_model.rs` (`History`, `broken.rule` tuple comparison at `:546-549`), `src/session/tests/lifecycle_model.rs` (`Machine`), and `src/transport/open/model.rs` (`Machine`, `search`/`check` helpers at `:413-458` accepting both `NoGoals` and `WithGoals` checkers)

### Implementation steps

1. **Bump workspace pin and refresh lockfile**:
   - Update `Cargo.toml:118` from `klaw = "0.7.0"` to `klaw = "0.9.0"`, refresh `Cargo.lock` (and `rs/workspace-hack/Cargo.toml` if hakari flags changes), and verify the exact surviving `rs/moq-net` file list after `cutover-rs.md`.
2. **Fix duplicate property names (panics in `0.9.0`)**:
   - `rs/moq-tokio/src/connection/handover.rs:581-598`: rename `"HandoverCompletes"` and `"RestartCompletes"` inside `for id in 0..2` to `format!("HandoverCompletes({id})")` and `format!("RestartCompletes({id})")`.
   - `rs/moq-archive/src/producer/model.rs:227-243`: rename `"CommittedEndPreserved"` across `Archive::ENDS` (`[0, 4, 5]`) to `format!("CommittedEndPreserved({end})")` and update the `Assumption::Overwrite` assertion at `:243` to match the formatted name (e.g., `v.rule.starts_with("CommittedEndPreserved")` or the exact expected end).
3. **Satisfy compile-time audit gates on `.fingerprint()` and `.quotient()`**:
   - On `rs/kixel-net/src/route/tests/multicast_search.rs:585` and `rs/moq-tokio/src/connection/handover.rs:577`: keep `.fingerprint()` per `#14569`. Test `.audit_limit(n)` first; fall back to `.assume_sound()` with an explicit comment citing `#14569` only if `.audit_limit(n)` costs too much runtime in normal nextest runs. Measure and record timing, peak memory (noting `0.9.0`'s sharded full-fingerprint tables), and exact state counts against pre-upgrade baselines.
   - On `rs/kuic/src/connection/streams/lease/model.rs:797-799` (`#[ignore]` `three`, `.quotient(Credit::without_spent_credit).audit_limit(20_000)`): also evaluate `.audit_merges()` in a release run, keeping whichever of `.audit_limit(20_000)` or `.audit_merges()` passes cleanly and earns its wall-clock cost, and record the timing and keep/drop rationale in PR `## Validation`.
4. **Diagnose `Error::Vacuous` on conditional properties**:
   - Check every `leads_to`, `leads_to_within`, `can_reach_within`, and `recoverable_within` site (`handover.rs` including `direct()` at `:613` where `id = 1` may be unreachable, `moq-webrtc/src/ice/agent/model.rs:292-318` including the `stalled` negative control with `freeze_clock: true`, `moq-archive/src/producer/model.rs:227-243`, `moq-relay/src/{auth/refresh,cluster/model/handoff,shutdown}/model.rs`, `moq-uring/src/park/invariants.rs:143`, `kixel-net/src/route/node/outbox/tests/model.rs:352`, and `kuic/src/tests/recovery_model.rs:75`).
   - Fix any real model gap surfaced by `Error::Vacuous`; use `Property::allow_vacuous()` (or register only the applicable properties for a subset mode) ONLY where trigger unreachability is intentional (such as negative-control mutants or single-session `direct()`), documenting why inline.
5. **Migrate `Machine`, `History`, `Tasks`, properties, `Report`, and typed checker builders**:
   - **Consuming `Machine::step`**: migrate all surviving `Machine` impls to `fn step(&self, event: &Self::Event, cx: klaw::Step<'_, Self>) -> klaw::Transition` (`cx.refuse()`, `cx.update`/`cx.try_update`/`cx.replace`/`cx.stay`, `cx.mutate`/`cx.try_mutate` + `commit.done()`), ensuring `Machine: Clone + Eq + Hash + Debug` and `Event: Clone + Eq + Debug`.
   - **Incremental `History::init` / `History::step`**: migrate all surviving `History` impls (`moq-audio`, `moq-hls`, `moq-mux`, `moq-video`, `test-env`, and surviving `moq-net`) from `History::replay` + `ReplayCx` to `History::init(&self, &mut Rules) -> State` and `History::step(&self, state: State, event: &Event, cx: HistoryStep<'_, State>) -> Transition` (`rs/test-env/src/schedule.rs`'s `Schedule<E>` can wrap `Scenario::replay` via `State = (Vec<E>, Observed<E>)` so `Scenario` callers stay unchanged).
   - **Heterogeneous `Tasks<'a>`**: update `rs/moq-hls/src/export/driver/model.rs:104,187`, `rs/moq-tokio/src/failover/tests/invariants.rs:24-79`, and `rs/moq-tokio/src/worker/group/invariants.rs:20-43` for `spawn(...) -> TaskHandle<T>` (using `poll_handle` / `output` / `.id()` for `poll`, `cancel`, and `is_ready`).
   - **Unified `klaw::Report<P>` & `Violation::rule` `Cow<'static, str>`**: replace `klaw::history::Report<E>` with `klaw::Report<Vec<E>>` in `rs/test-env/src/schedule.rs:18,75`; replace `klaw::Report<'a, World<'a>>` with `klaw::Report<klaw::Trace<World<'a>>>` in `rs/kixel-net/src/route/tests/multicast_search.rs:580`; match `violation.rule.as_ref()` / `broken.rule.as_ref()` in `rs/test-env/src/schedule/test.rs:55-58` (and surviving `rs/moq-net/src/session/tests/idle_model.rs:546-549` if kept post-cutover).
   - **Builder type-states (`A`, `G`, `P`) & property registration**:
     - Replace `.live(&[...])` and `.properties(&[...])` slice arguments with `.property(...)` / `.with_properties(first, rest)` followed by `.live()` / `.properties()` (ensuring property predicates are `Send + Sync` and `.cover*()` goals are `Sync`).
     - Update `let mut checker = klaw::checker(...); for ... { checker = checker.cover(...); }` loops (`rs/moq-json/src/snapshot/rollover.rs:190-201`, `rs/moq-relay/src/auth/refresh/model.rs:215-235`, `rs/moq-uring/src/park/invariants.rs:130-141`) where `.cover()` transitions `G` from `NoGoals` to `WithGoals` (e.g., seed the first goal before the loop).
     - Update helper signatures accepting/returning `klaw::Checker` (`rs/kixel-net/src/route/tests/multicast_search.rs:580`, `rs/moq-tokio/src/connection/handover.rs:576`, and surviving `rs/moq-net/src/transport/open/model.rs:413,419`) for `0.9.0`'s audit and goal type parameters.
6. **Update `.threads(usize)` and audit parallel tie-breaking**:
   - Replace `NonZeroUsize::new(4).unwrap()` with `4` and remove unused `std::num::NonZeroUsize` imports across all 6 surviving sites (`rs/kixel-net/src/route/relay/tests/copies.rs:348`, `rs/moq-hls/src/export/driver/model.rs:327`, `rs/moq-hls/src/export/segments/model.rs:602-603`, `rs/moq-net/tests/integration/publisher_accounting.rs:1515-1516`, `rs/moq-tokio/src/connection/handover.rs:652`, `rs/moq-webrtc/src/server/mux/model.rs:744`).
   - Check every `.threads(...)` / `.parallel()` test for assertions on a specific tie-broken shortest witness trace; switch to serial if offer order matters.
7. **Validation**:
   - Run all model tests across every surviving workspace crate that depends on `klaw` (plus ignored release sweeps of `rs/kuic` `lease::model::three` and `rs/kixel-net` `multicast_search`), verifying distinct state counts match pre-upgrade baselines and recording any timing/memory deltas and audit choices in PR `## Validation`.
   - Run `just check` and `just ci`.

Public API: none (`klaw` is a dev-dependency, and `rs/test-env` is `publish = false`). Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - deletes the 19 legacy `rs/moq-net/src/{model,lite}` model files so only the surviving workspace surface migrates to `klaw 0.9.0`

## Closes

- [#14641](https://github.com/moq-dev/moq/issues/14641)
- [#14949](https://github.com/moq-dev/moq/issues/14949)

## Related

- [Upgrade standalone rattle/*_cases harnesses to klaw 0.9.0](/quest/0.23.x/rattle-cases-klaw-0-9.md) - parallel klaw 0.9.0 migration for the standalone `rattle/*_cases` Cargo workspaces
