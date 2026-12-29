# [S] Upgrade standalone rattle/*_cases harnesses to klaw 0.9.0

## Goal

Upgrade the five active standalone `rattle/*_cases` Cargo workspaces (`rattle/bridge_cases`, `rattle/cache_cases`, `rattle/lite08_cases`, `rattle/live_cases`, and `rattle/route_cases`) from `klaw 0.7`/`0.8` to `0.9.0`, adopting incremental `History::init`/`step` across all five harnesses and heterogeneous `Tasks<'a>` (`TaskHandle`, `offer_cancels_into`) in `rattle/live_cases`, and remove the unused `klaw` dev-dependency and `[profile.dev.package.klaw]` from `rattle/ietf_cases/Cargo.toml`.

Non-goals: upgrading the root workspace `Cargo.toml` pin (handled in parallel by [Upgrade workspace to klaw 0.9.0 and adopt new 0.9 APIs](/quest/0.23.x/klaw-0-9.md)), changing any Rattle `.rt` sources or proofs, or making any public API or wire changes (every `rattle/*_cases` crate is a `publish = false` test workspace and `klaw` is dev-only).

## Plan

Decided 2026-12-29 (triage, `/quest-import` of [#14949](https://github.com/moq-dev/moq/issues/14949)): ✅ split the five active standalone `rattle/*_cases` workspaces (plus removing unused `klaw` from `rattle/ietf_cases/Cargo.toml`) into this parallel `[S]` quest in `0.23.x` so the `[L]` root workspace upgrade in [klaw-0-9.md](/quest/0.23.x/klaw-0-9.md) stays focused on the 14 shared-lockfile workspace crates, keeping `#14949` and `#14641` owned solely in `## Closes` of `klaw-0-9.md` (rejected: bundling all six standalone `rattle/*_cases` Cargo workspaces into the `[L]` root workspace PR).

Upstream references: [klaw v0.9.0 migration guide](https://github.com/kixel-ai/klaw/blob/v0.9.0/CHANGELOG.md#migrating-from-080) and `https://klaw.kixel.me/llms.txt`.

### Verified standalone `rattle/*_cases` inventory

Each `rattle/*_cases` directory is its own Cargo workspace with its own `Cargo.lock` run with `--locked` by `sh/rattle-rust.sh:27` (`just rattle-rust`):

1. **`rattle/live_cases`** (`Cargo.toml:16`, `klaw = "0.7.0"` -> `"0.9.0"`; `tests/wakes.rs`, `#![cfg(not(miri))]`):
   - Migrate `Turns<S>` (`tests/wakes.rs:294`) from `History::replay` + `ReplayCx` (`:14,:314`) to incremental `History::init(&self, &mut Rules) -> State` and `History::step(&self, state: State, event: &Event, cx: HistoryStep<'_, State>) -> Transition`, holding `tasks: Tasks<'static>`, `worker: Rc<RefCell<Worker<S>>>`, and `written: usize` directly in `State` so each step advances without replaying from step `0`.
   - Adopt `0.9.0` `Tasks<'a>` helpers: use `state.tasks.offer_cancels_into(...)` in `events()` (`:298-311`) to replace manual `taken: Vec<TaskStep>` collection + `offer_with_cancels`, handle `Tasks::spawn` returning `TaskHandle<()>` (`:334`), and refuse disabled `TaskStep`s via `cx.refuse()`.
   - Keep `.audit()` (`:395`), the `report.stats.refused == 0` assertion (`:398`), the two `.find(...)` reachability checks (`:401-411`), and the careless-reader negative control (`error.rule() == Some("Stranded")`, `:413-414`) intact.
2. **`rattle/bridge_cases`** (`Cargo.toml:16`, `klaw = "0.8"` -> `"0.9.0"`; `tests/model.rs`, `#![cfg(not(miri))]`):
   - Migrate `Model` (`tests/model.rs:82`) from `History::replay` + `ReplayCx` (`:12,:114`) to `History::init` / `History::step`. Note that `replay` drains and closes `Net` (wrapping non-`Clone` generated Rattle `World` state) to check `net.is_whole(...)` on every prefix; preserve that post-drain check cleanly (e.g., store `(Vec<Event>, Seen)` in `State` and report failures via `Rules::require` / `HistoryCommit::require`) without mutating live state needed by child steps.
   - Update `check()` (`:195-204`) for `0.9.0`'s `WithGoals` type-state on `Histories::cover` (seed the first goal before looping over remaining goals instead of `let mut search = klaw::history(model)...; for ... { search = search.cover(...); }`).
3. **`rattle/cache_cases`** (`Cargo.toml:16`, `klaw = "0.8"` -> `"0.9.0"`; `tests/model.rs`, `#![cfg(not(miri))]`):
   - Migrate `Model` (`tests/model.rs:54`) from `History::replay` + `ReplayCx` (`:11,:79`) to `History::init` / `History::step`, preserving `Event::Send`'s no-op refusal (`cx.refuse()` when `net.sent.len() == sent` on the newly applied step) and post-drain `net.close()` rule reporting via `Rules::require` / `HistoryCommit::require`.
   - Fix the `WithGoals` `.cover(...)` loop in `check()` (`:124-132`).
4. **`rattle/lite08_cases`** (`Cargo.toml:16`, `klaw = "0.8"` -> `"0.9.0"`; `tests/model.rs`, `#![cfg(not(miri))]`):
   - Migrate `Model` (`tests/model.rs:78`) from `History::replay` + `ReplayCx` (`:11,:102`) to `History::init` / `History::step`, preserving the post-finish/drain `is_whole` and `is_over` assertions via `Rules::require` / `HistoryCommit::require`.
   - Fix the `WithGoals` `.cover(...)` loop in `check()` (`:192-201`).
5. **`rattle/route_cases`** (`Cargo.toml:16`, `klaw = "0.8"` -> `"0.9.0"`; `tests/model.rs`, `#![cfg(not(miri))]`):
   - Migrate `Model` (`tests/model.rs:22`) from `History::replay` + `ReplayCx` (`:9,:30`) to incremental `History::init` / `History::step` with `State` holding the accumulated `script: Vec<u8>` (initialized from `self.setup.concat()` in `init`, extended by `step.1` in `step`) and `faults: u64` checked by `invariant`, keeping `check()` (`:44-58`) working with `klaw::Report<Vec<Step>>`.
6. **`rattle/ietf_cases`** (`Cargo.toml:15-20`):
   - Verify zero Rust files under `rattle/ietf_cases/` reference `klaw`, delete the unused `[dev-dependencies]` (`klaw = "0.8"` at `:16`) and `[profile.dev.package.klaw]` (`:18-20`), and refresh `rattle/ietf_cases/Cargo.lock`.

### Validation

- Refresh all six standalone lockfiles (`rattle/{bridge,cache,ietf,lite08,live,route}_cases/Cargo.lock`).
- Run `just rattle-rust` (`sh/rattle-rust.sh`: `snek fetch`, debug and release `cargo nextest run --locked` across all `rattle/*_cases` crates, `live_cases` bench, and parity tests), verifying explored history counts match pre-upgrade baselines across all five active `klaw` harnesses and noting any timing changes in PR `## Validation`.
- Run `just check` and `just ci`.

Public API: none (`rattle/*_cases` are `publish = false` test workspaces). Wire: none.

## Related

- [Upgrade workspace to klaw 0.9.0 and adopt new 0.9 APIs](/quest/0.23.x/klaw-0-9.md) - root workspace klaw 0.9.0 migration (sole `## Closes` owner for `#14949` and `#14641`)
- [#14949](https://github.com/moq-dev/moq/issues/14949) - upstream klaw 0.9.0 upgrade issue (closed by `klaw-0-9.md`)
