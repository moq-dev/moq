# [M] Support custom Hang, MSF, and stats catalog track names across Rust, JS, and CLI

## Goal

Add configurable Hang, optional MSF, and stats catalog track names to `moq_mux::catalog::Config`, `moq-watch`, `moq play` / `moq export` (`--catalog-track`), and `catalogTrack?: string` (plus `<moq-watch catalog-track>`) to `@moq/watch` `Broadcast`, `Archive`, `Player`, and element, so multiple independent cameras or microphones can publish separate Hang catalogs inside one shared broadcast without track-name collisions.

Non-goals: breaking `0.23.0` public APIs or defaults (`"catalog.json"`, `"catalog"`, and `hang::stats::TRACK` remain the defaults); adding custom catalog track naming to `@moq/publish` (`js/publish/src/broadcast.ts:188`, which stays a separate follow-up if browser multi-catalog publishing is needed); wiring `rs/moq-ffi` wrappers (`py/`, `cpp/`, `c/`) until requested; changing the Hang or MSF catalog JSON schemas or wire formats.

## Plan

Decided 2027-01-02 (afk, /quest-afk): add strictly additive `0.23.x` Rust, `@moq/watch`, and `moq-cli` APIs including configurable/shared `hang::stats::TRACK` handling (so two `catalog::Producer`s on one broadcast do not collide on stats track creation) plus `--catalog-track` on `moq play` and `moq export`, while deferring `moq-ffi` bindings until requested - unblocks single-broadcast multi-camera/mic apps cleanly without coupling unrelated binding churn (alternatives: include `moq-ffi` wrappers in the same quest, or close).

### Verified baseline on `main`

- `rs/moq-mux/src/catalog/producer.rs:943-974`: `catalog::Producer::new` hardcodes `hang::Catalog::DEFAULT_NAME` (`"catalog.json"`), unconditionally creates `moq_msf::DEFAULT_NAME` (`"catalog"`), and creates `hang::stats::TRACK` inside `report::Stats::create` whenever `config.report` is `Some(...)`, causing `hang::Error::Duplicate` if two `catalog::Producer`s share one `broadcast::Producer` or if the broadcast already uses `"catalog"`.
- `rs/moq-mux/src/catalog/format.rs:26-31`: maps `Format::Hang` / `Format::Msf` to fixed default track names.
- `js/watch/src/broadcast.ts:255,897-902,955`: `Broadcast` exposes `catalogFormat` and selects the track name from the format default with no `catalogTrack?: string` override.
- `js/watch/src/archive.ts:177-180`, `js/watch/src/player.ts:55-65`, and `js/watch/src/element.ts:311,393,447,609,990`: forward `catalogFormat` and `catalog` without `catalogTrack` / `catalog-track`.
- `rs/moq-cli/src/main.rs:858-902` and `rs/moq-cli/src/args.rs:391-406`: `moq play` and `moq export` have no `--catalog-track <name>` flag, and `args.rs:391-406` already refuses `--catalog-format` for report sinks and `moq export archive` because they read no catalog.

### Implementation steps

1. **Additive Rust `moq-mux` & `moq-watch` API:**
   - Extend `moq_mux::catalog::Config` with additive builders (keeping defaults unchanged: Hang `"catalog.json"`, MSF `Some("catalog")`, stats default `hang::stats::TRACK`):
     - Custom Hang catalog track name (e.g. `with_hang_track(impl Into<String>)`).
     - Configurable or disabled MSF track (e.g. `with_msf_track(Option<impl Into<String>>)` / `without_msf()`) so secondary catalogs or broadcasts using `"catalog"` for an app catalog never collide.
     - Configurable or shared stats track name (e.g. `with_stats_track(impl Into<String>)`, updating `catalog.stats` accordingly) so multiple `catalog::Producer`s with reporting enabled can coexist on one broadcast without failing `report::Stats::create` on `hang::stats::TRACK`.
   - Expose matching additive catalog-track configuration on `moq-watch` so Rust players can subscribe to a named Hang/MSF catalog track inside a shared broadcast.
2. **Additive `@moq/watch` API (`Broadcast`, `Archive`, `Player`, `<moq-watch>`):**
   - Add optional `catalogTrack?: string` (matching signal/prop style) to `Broadcast`, `Archive`, `Player`, and the `<moq-watch>` custom element (`catalog-track` attribute + `catalogTrack` property in `js/watch/src/element.ts`), propagating cleanly into `Broadcast`'s catalog subscription (`js/watch/src/broadcast.ts:897-955`).
   - Define and document explicit interactions for `catalogTrack`:
     - When `catalogFormat` is `undefined` (auto-detect) and `catalogTrack` is set: subscribe to `catalogTrack` and detect/parse the catalog format cleanly (inferring from track name or defaulting to Hang as documented, never silently ignoring `catalogTrack`).
     - When `catalogFormat === "manual"` and `catalogTrack` is set: fail loud or explicitly document precedence (prefer failing loud or ignoring only with documented clear semantics matching `catalogFormat: "manual"` + `catalog` signal; check existing `Broadcast` config validation conventions so invalid combinations are never silent surprises).
3. **CLI flags (`moq play` and `moq export`):**
   - Add `--catalog-track <name>` to `moq play` and `moq export` in `rs/moq-cli`, threading it through `moq-watch` / catalog consumers while preserving existing defaults.
   - Apply the same fail-closed validation refusals in `rs/moq-cli/src/args.rs:391-406` that `--catalog-format` already enforces: refuse `--catalog-track` on report sinks (`export.sink.report()`) and on `moq export archive` (which records every track without reading a catalog), with unit tests verifying each refusal.
4. **Verification:**
   - Add Rust (`rs/moq-mux`, `rs/moq-watch`) and JS (`js/watch`) round-trip tests publishing two independent Hang catalogs (e.g. `cam/front.hang.json` and `cam/rear.hang.json`, with MSF disabled or uniquely named and distinct stats tracks) on a single `Broadcast`, verifying both `Player`s / `<moq-watch>` / consumers subscribe and play concurrently with zero collision and zero cross-talk.
   - Add negative-control tests verifying duplicate track names still return `Duplicate`, verifying `moq export archive --catalog-track ...` and report sinks refuse `--catalog-track`, and verifying `catalogTrack` behavior with `catalogFormat: undefined` and `"manual"`.
   - Update `js/watch/api/index.api.md` and CLI/lib docs; run `just api-diff --deny --changed=origin/main`, `just rs fast moq-mux`, `just rs fast moq-watch`, `just rs fast moq-cli`, `just js fast watch`, and `just ci`.

Public API: additive (`moq_mux::catalog::Config` builders, `moq-watch` catalog track option, `@moq/watch` `catalogTrack` on `Broadcast`/`Archive`/`Player` and `<moq-watch catalog-track>`, `moq play`/`moq export --catalog-track`). Wire: none.

## Closes

- [#15259](https://github.com/moq-dev/moq/issues/15259)

## Related

- [Graduate Hang/MSF catalog and pacing core to native Rattle](/quest/0.24/rattle-mux/catalog-and-pacing-core.md) - related `0.24` Rattle mux graduation (will need to preserve shipped `0.23.x` catalog-track naming)
- [Graduate Hang catalog to native Rattle](/quest/0.24/rattle-hang-catalog.md) - related `0.24` Rattle Hang catalog graduation
