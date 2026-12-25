# [S] Expose FillGroups max delay for on-demand fill handlers

## Goal

`track::FillGroups::max_delay(&self) -> Option<Duration>` in Rust (`moq-net`) and `Track.FillGroups.maxDelay: Duration | null` in JS (`@moq/net`) let a `track::Requests` fill handler read the widest live max delay across the subscriptions waiting on the fill (or `None` / `null` when any waiting subscription includes a history or unlimited live range), so expensive on-demand handlers (such as transcribers or transcoders) can refuse stale groups nobody will read.

Boundaries and non-goals:

- Keep public API additions strictly additive under `version.json` `phase = "additive"` (`just api-diff --deny` passes).
- Make no wire format changes.
- Do not filter stale groups automatically inside `moq-net` (cannot prove a missing group's end timestamp without inventing a gap, violating `AGENTS.md`).
- Keep the existing per-subscription widest-range aggregation (`cursor.rs:160` `subscription.widest()`, `js/net/src/track.ts:7175` `this.#window.budget().widest()`) rather than adding per-fill-span range budget tracking: a multi-range subscription carrying a history range elsewhere conservatively reports `None` / `null`.
- Defer native binding (`MoqFill`) support to [ffi-fill-refuse](/quest/0.24/ffi-fill-refuse.md), since `MoqFill` cannot refuse groups yet.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13738](https://github.com/moq-dev/moq/issues/13738)):

- ✅ Expose `FillGroups::max_delay(&self) -> Option<Duration>` in Rust (renaming `pub(crate) fn max_age()` and removing `#[cfg(feature = "async")]`) and `FillGroups.maxDelay: Duration | null` in JS (replacing `@internal get maxAge()`; uses `Duration | null` rather than `Duration | undefined` to match `Info.maxAge` and `Live.max`, where `undefined` means `0` / latest-only rather than unlimited), named `max_delay` per the `0.23` convention to avoid confusion with publisher `Info.max_age`, and fold native `MoqFill` support into [ffi-fill-refuse](/quest/0.24/ffi-fill-refuse.md) (rejected: automatic stale-group filtering inside `moq-net`, which cannot prove a missing group's end timestamp without inventing a gap; closing as unneeded).

### 1. Rust (`rs/moq-net/`)

- **`rs/moq-net/src/model/track/fill.rs`**:
  - Remove `#[cfg(feature = "async")]` from `Asks::max_age` (`fill.rs:219-224`) and `FillGroups::max_age` (`fill.rs:1571-1574`). `subscription::max_of` (`rs/moq-net/src/model/subscription.rs:82-84`) is already unconditional, so `FillGroups::max_delay` builds without the `async` feature as well.
  - Rename `pub(crate) fn max_age(&self) -> Option<Duration>` to `pub fn max_delay(&self) -> Option<Duration>`, naming it `max_delay` per the `0.23` convention so it is not confused with publisher `Info.max_age`.
  - Document three key invariants on `FillGroups::max_delay`:
    1. `None` means a waiting subscription includes a history or unlimited live range (including a multi-range subscription with a history range elsewhere, since the value is aggregated per subscription via `cursor.rs:160` `subscription.widest()`), or no reader remains.
    2. The value can widen while the fill is open as new readers join or update their ranges, so handlers should re-read it while serving groups.
    3. Handlers rejecting stale groups must use `FillGroups::refuse_groups`, never `FillGroups::drop_groups` (which marks the groups lost on the track and would hide them from later history readers).
- **`rs/moq-net/src/lite/subscriber/fills.rs:471`**:
  - Update the internal caller from `fill.max_age()` to `fill.max_delay()`.

### 2. JS (`js/net/`)

- **`js/net/src/fill.ts`**:
  - Import `Duration` from `@moq/clock`.
  - Replace `@internal get maxAge(): number | undefined` (`js/net/src/fill.ts:978-987`) with public `get maxDelay(): Duration | null`, returning `null` when any waiting subscription has `maxAge?.() === undefined` (history or unlimited live range, or no reader remains), and `Duration.millis(widest)` otherwise. Using `null` (not `undefined`) matches `Info.maxAge: Duration | null` and `Live.max?: Duration | null` (`js/net/src/track.ts:488-503`), so forwarding `max: fill.maxDelay` into a `Live` subscription keeps unlimited as `null` instead of silently turning `undefined` into `0` (latest-only).
  - Document the same three invariants on `FillGroups.maxDelay`: `null` means a waiting subscription includes a history or unlimited live range (aggregated per subscription via `js/net/src/track.ts:7175` `this.#window.budget().widest()`) or no reader remains; the value can widen while the fill is open so handlers should re-read it; handlers rejecting stale groups must call `refuseGroups`, never `dropGroups`.
- **`js/net/src/lite/fills.ts:540`**:
  - Update the internal caller from `fill.maxAge` to `fill.maxDelay?.asMillis()`.
- **`js/net/api/index.api.md:821-837`**:
  - Add `get maxDelay(): Duration | null;` to `Track.FillGroups`.

### 3. Tests and verification

- **Rust (`rs/moq-net/src/model/track/test.rs`)**:
  - Sparse-track 1 s -> 41 s scenario: track holds a group ending at 1 s, a live reader joins with `Start::Live { max: Some(Duration::from_secs(3)), .. }` (placed at 1 s), and the producer appends a live group at 41 s so a fill for 1 s..41 s is queued. Verify `fill.max_delay()` returns `Some(Duration::from_secs(3))`, refusing stale groups with `refuse_groups` stops the live reader from waiting without losing them, and a later history reader still receives a fresh fill for those groups.
  - History reader joining midway: while the live fill is open with `Some(3 s)`, a history reader joins covering the fill; verify `fill.max_delay()` widens to `None` on re-read (and also check an unlimited live reader widening it to `None`).
  - Mixed-range subscription: a single subscription carrying both a bounded history range and a finite live range conservatively reports `fill.max_delay() == None` on a fill requested by its live range.
- **JS (`js/net/src/fill.test.ts`)**:
  - Mirror all three tests: the sparse-track 1 s -> 41 s scenario checking `fill.maxDelay` equals `Duration.seconds(3)` and refusing stale groups with `refuseGroups` so a later history reader can still fill them, a history reader joining midway widening `fill.maxDelay` to `null`, and a mixed-range subscription conservatively reporting `fill.maxDelay === null`.
- Run `just api-diff --deny` and `just ci` (including the `no-async` check for `rs/moq-net`).

Public API: additive `FillGroups::max_delay(&self) -> Option<Duration>` in `moq-net` and mirrored `Track.FillGroups.maxDelay: Duration | null` in `@moq/net`. Wire: none.

## Closes

- [#13738](https://github.com/moq-dev/moq/issues/13738)

## Related

- [Let native SDK history handlers report temporary group read refusals](/quest/0.24/ffi-fill-refuse.md) - folds `MoqFill::max_delay` into the 0.24 FFI fill update once `MoqFill` can refuse groups
- [Remove Min Age from moq-lite-08-wip and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - establishes the `max_delay` naming convention for subscriber staleness bounds
