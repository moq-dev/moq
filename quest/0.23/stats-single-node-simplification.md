# [M] Simplify moq-net::stats, moq-stats, and @moq/stats to single node-wide views

## Goal

Simplify `rs/moq-net` stats/origin exclusions, `rs/moq-stats`, and `js/stats` (`@moq/stats`) in `0.23` (`phase = "breaking"`) around a single node-wide stats broadcast carrying `totals.json`, `<bucket>/bucket.<epoch>.json`, and on-demand `<path>/prefix.json`:

- Delete per-level `Level` refcounting, `exclude_nested`/`exclude_nested_exact`, `outcomes.json`, `presence.json`, and dead outcome/per-root `SessionInfo` fields (`Endpoint`, `SessionInfo::{endpoint, started, root}`).
- Keep `Registry` cardinality bounds (`max_entries_per_prefix`) with bounded per-bucket isolation and a global row cap, single-sourced on `Registry` so `moq-stats` and `Registry` never drift out of sync or regress counters.

Non-goals: changing `moq-relay` or `moq_stats::produce::Config::new(origin, registry)` (handled in [relay-drop-stats-publishing.md](/quest/0.23/relay-drop-stats-publishing.md)) or deleting `exclude_nested` from `rattle/` (handled in [rattle-drop-exclude-nested.md](/quest/0.23/rattle-drop-exclude-nested.md)).

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan`):

- ✅ Reduce `moq-stats` and `@moq/stats` to a single node-wide view (`totals.json`, `<bucket>/bucket.<epoch>.json`, on-demand `<path>/prefix.json`) and delete `Level`, `Session::level`, `exclude_nested`/`exclude_nested_exact`, `outcomes.json`, and `presence.json` across `moq-net`, `moq-stats`, and `@moq/stats`, keeping `max_entries_per_prefix` cardinality bounds (rejected: keeping `outcomes.json` and `presence.json`; keeping multi-view `Registry::level` for embedders).

Implementation:

1. **Simplify `rs/moq-net` (`src/stats.rs`, `src/stats/rows.rs`, `src/stats/outcomes.rs`, `src/model/origin/{producer,scope}.rs`, `src/{lite,ietf}/session.rs`):**
   - Delete `stats::Level`, `Registry::level`, `Registry::session_level`, `Session::level`, `SessionInner::_level`, `Report::levels`, and `stats::Config::exclude_nested` / `with_exclude_nested` (keeping top-level `stats::Config::exclude` / `with_exclude`).
   - Delete `stats::Outcome`, `stats::Outcomes`, `Registry::outcomes`, `Registry::emit`, `outcomes::Listeners`, `Endpoint`, `Refusal::{endpoint, with_endpoint}`, `SessionInfo::{endpoint, with_endpoint, started, root, with_root}`, `SessionEntry::root`, `rs/moq-relay/src/refusals.rs::endpoint`, and the `root` half of `SessionKey` (updating the two legacy `Session::transport()` debug log lines in `rs/moq-net/src/{lite,ietf}/session.rs` to drop `stats.transport()` or log without `Endpoint`, and preserving `RefusalKind`, `Refusals`, `Failure`, `Failures`, and the refusal/failure counters on `Presence` and `/metrics`).
   - Replace `Level`-based flooring in `rs/moq-net/src/stats/rows.rs` (`Rows::place`) with bounded, single-admitter bucket + global row limits on `stats::Config`:
     - `bucket_depth: usize` (default `0`, `with_bucket_depth`), `max_buckets: usize` (default `256` matching `max_entries_per_prefix`, `with_max_buckets` for fleets hosting more active buckets), and `max_rows: usize` (default `65_536`, grounded by the 32 MiB stats frame ceiling and per-row memory budget, `with_max_rows`), readable via `Registry::config()`, plus a monotonic overflow counter (on `Snapshot` / `Report` or `Registry`) and a warn-once log (matching `tier_limit_warned` in `rs/moq-net/src/stats.rs:1461`) so operators can alert on overflow.
     - Track active non-empty buckets in a dedicated `buckets: HashMap<Path, usize>` live-row refcount map keyed by `bucket_key(path, bucket_depth) = path.head(bucket_depth.min(path.parts().count()))`, separate from `prefixes` (so ancestor entries from `r1/a/x` never falsely make short path `r1` appear active). The root/overflow bucket `""` is built-in and does not consume a `max_buckets` slot.
     - **Outer bound (`0..bucket_depth`):** cap total active non-empty buckets globally at `max_buckets` (overflowing any new bucket key to `""`). Document explicitly that `bucket_depth` should be no deeper than the leading path segments fixed by auth (e.g. `1` for `<tenant>/...`, `2` for `cdn/<pid>/...`), so no tenant can mint arbitrary sibling buckets under an auth-fixed prefix.
     - **Inner & global bounds:** each admitted bucket gets its own `max_entries_per_prefix` direct-child limit and `max_entries_per_prefix * (Path::MAX_PARTS + 1 - bucket_depth)` per-bucket row limit (so flooding paths inside one bucket rolls up inside that bucket without spilling siblings), subject to the global `max_rows` ceiling across all entries (overflowing to the bucket or `""`).
     - **Single admitter for both traffic paths and session labels:** pass session label buckets through the same `Registry` bucket admission so `moq-stats` never invents buckets that `Rows` did not admit (preventing drift between `Registry` and `moq-stats`).
   - Delete `origin::Producer::exclude_nested`, `origin::Producer::exclude_nested_exact`, and `Withheld::{nested, nested_exact}` from `rs/moq-net/src/model/origin/{producer,scope}.rs` (keeping prefix-scoped `exclude_hidden`, which `grant.publish.exclude_hidden` still uses).
2. **Simplify `rs/moq-stats` (`src/lib.rs`, `src/produce.rs`, `src/consume.rs`, `src/aggregate.rs`, `outcomes.json`):**
   - Drop `produce::Config::depth` / `with_depth` and read `registry.config().bucket_depth` and `registry.config().max_buckets` directly from the shared `Registry` so bucket isolation and published bucket tracks share one source of truth.
   - Collapse `Drain` in `rs/moq-stats/src/produce.rs` from `top` + `views: HashMap<String, View>` down to one single node-wide broadcast at `<prefix>/node/<node>` (or `<prefix>/node` when `node` is unset), deleting the temporary `registry.level(Path::empty())` hold, `View`, `Serve`, `ancestors` view fanout, cross-root `dedup_by` (`produce.rs:1623-1630`), and per-level retirement logic while preserving bucket track linger and on-demand `<path>/prefix.json` creation/reclamation.
   - Keep `Registry` as the sole bucket admitter: `moq-stats` never re-homes a live row between `""` and a newly admitted bucket mid-epoch (preventing counter regressions); when a newly admitted bucket arrives while active + lingering bucket tracks are at `max_buckets`, evict the oldest *lingering empty* bucket track so rapid announce/withdraw churn cannot grow live + lingering tracks past `max_buckets`.
   - Delete `outcomes_track`, `Outcome`, `OutcomeConsumer`, `OutcomeTrack`, `rs/moq-stats/outcomes.json`, `presence_track`, `PresenceFrame`, `PresenceTrack`, `Consumer::{outcomes, presence}`, and `aggregate::Consumer::presence`.
3. **Sync `js/stats` (`@moq/stats`) per `AGENTS.md` Cross-Package Sync:**
   - Remove `outcomesTrack`, `OutcomeReader`, `Outcome`, `OutcomeSchema`, `presenceTrack`, `PresenceFrame`, `PresenceFrameSchema`, and `Consumer::{outcomes, presence}` from `js/stats/src/{index,consumer,track,frame}.ts`, `js/stats/src/stats.test.ts`, and `js/stats/api/index.api.md`.
   - Keep `Nodes`, `Consumer` (`totals`, `prefix`, `bucket`), `BucketReader`, `Reader`, `ContentSchema`, `HistogramSchema`, `totalsTrack`, `prefixTrack`, `bucketTrack`, `parseBucketTrack`, `parseNodePath`, and `PREFIX` intact.
4. **Docs and verification:**
   - Update `doc/concept/stats.md`, `rs/moq-stats/README.md`, and `js/stats/README.md` to reflect the single node-wide layout, shared `Registry`, bucket/row bounds, and remaining tracks (`totals.json`, `<bucket>/bucket.<epoch>.json`, `<path>/prefix.json`).
   - Update and add tests (including `rs/moq-stats/benches/producer_tick.rs` and `rs/moq-stats/tests/excluded_egress.rs`):
     - `rs/moq-net/src/stats/rows/test.rs`: unit + property tests with negative controls verifying (a) per-`bucket_depth` isolation (flooding paths inside bucket `cdn/a/**` rolls up inside `cdn/a` and never spills sibling `cdn/b/**` into `""`), (b) distinct-bucket cap over full-depth bucket names (`cdn/p1/x .. cdn/pN/x` at `bucket_depth = 2`) rolling overflow to `""`, (c) short-path isolation (`r1/a/x` active does not let `r1` bypass `max_buckets` at capacity), (d) short-name flood (`r1 .. rN` at `bucket_depth = 2`) and session-label bucket admission, and (e) global `max_rows` cap + overflow counter + warn-once, all keeping totals exact.
     - `rs/moq-stats`: tests confirming bucket tracks read `registry.config().bucket_depth`, active + lingering tracks stay bounded by `registry.config().max_buckets` under rapid announce/withdraw churn without re-homing live rows or regressing `""`, plus `totals.json`, `bucket.<epoch>.json` (linger/epoch rollover), on-demand `<path>/prefix.json`, and `aggregate::Consumer`.
     - `js/stats`: `bun test` and API surface check (`js/stats/api/index.api.md`).
   - Run `just check` and `quest gate just test`.
   - Mark the PR title with `!` and document all breaking API removals/changes in `## Impact`.

Public API: breaking in `moq-net`, `moq-stats`, and `@moq/stats` (`0.23`, `phase = "breaking"`): removes `stats::{Level, Outcome, Outcomes, Endpoint}`, `Registry::{level, outcomes}`, `Session::level`, `Report::levels`, `SessionInfo::{endpoint, with_endpoint, started, root, with_root}`, `SessionEntry::root`, `Refusal::{endpoint, with_endpoint}`, `stats::Config::exclude_nested`, `origin::Producer::{exclude_nested, exclude_nested_exact}`, `moq_stats::produce::Config::{depth, with_depth}`, and `moq-stats` / `@moq/stats` `outcomes` and `presence` APIs; adds `stats::Config::{bucket_depth, max_buckets, max_rows}` / setters and an overflow counter. Wire: removes per-level `<level>/.stats/...` broadcasts, `<label>/outcomes.json`, and `<label>/presence.json` tracks; keeps `<prefix>/node/<node>` with `totals.json`, `<bucket>/bucket.<epoch>.json`, and `<path>/prefix.json`.

## Required

- [Remove stats broadcast publishing from moq-relay and demo/web](/quest/0.23/relay-drop-stats-publishing.md) - removes `moq-relay`'s uses of `Session::level`, `exclude_nested`/`exclude_nested_exact`, `SessionInfo::root`, and `refusals::endpoint`

## Related

- [Remove exclude_nested and exclude_nested_exact from rattle/scope_view and route_node](/quest/0.23/rattle-drop-exclude-nested.md) - deletes the Rattle counterpart of `exclude_nested`/`exclude_nested_exact`
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - preserves `rs/moq-net/src/stats.rs` across cutover
