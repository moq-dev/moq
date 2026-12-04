# [M] Align session stats and media report APIs across Rust and JS

## Goal

Session stats, viewer transport reports, and the media report writer have one shape and one meaning across Rust and JS before 0.22 ships them: a sample carries a plain timestamp, a report's `rate` means the same thing whichever language wrote it, and the report writer exports mirror JS with no MPEG-TS coupling.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decisions 4, 5, 10, 11), each the review's recommendation:

- ✅ **4.** Rust [`session::Stats.age: Option<Duration>`](/rs/moq-net/src/session.rs) becomes a non-optional `at: Instant` sample stamp, mirroring JS `Connection.Sample.at` (`js/net/src/connection/stats.ts`); the stamp is on the runtime clock that drives the session, so a caller computes age against that clock (the CLI against its runtime's, `hang` health from the stamps it is given) and omits age when that clock is unavailable. Decide how `Stats`' `Default` and the internal snapshot (`rs/moq-net/src/session.rs` near its `Stats` construction) obtain a stamp. Update `hang` health (`rs/hang/src/health.rs`), the CLI report (`rs/moq-cli/src/report.rs`), and `rs/moq-net/tests/integration/idle_session.rs`. Rejected: non-optional `age` on both sides; moving JS `at` onto `Stats`.
- ✅ **5.** JS `Report.transport` (`js/hang/src/report.ts`) takes a direction mirroring the Rust CLI's `Direction`, so a viewer report writes the receive side, and the Rust echo (`rs/moq-cli/src/report.rs` `Echo::write`) adds `uptime`, so `Health.withUptime` diffs Rust viewer reports too. Rejected: `Report.publisher`/`Report.viewer`; renaming the wire field `sendRate`.
- ✅ **10.** In `moq_mux::report` (`rs/moq-mux/src/report.rs`): rename `Track` to `report::Writer` (mirroring JS `Report.Writer`); make `write` and `abort` private; move `STATS_TRACK` to `hang::stats::TRACK` and add the matching JS `Stats.TRACK` export to `@moq/hang` (beside `hang::echo::TRACK` / `Echo.TRACK`), switching `js/publish/src/broadcast.ts`'s private `STATS_TRACK` to it; make `Stats` generic (`Stats<X = ()>`, like `hang::stats::Snapshot<E>`) so non-TS callers stop passing `Default::default()` MPEG-TS sections. Rejected: rename and hide only.
- ✅ **11.** `moq-audio` drops the shared `Arc<Received>` from `playback::Input.report` and `decode::Options.report`: `Consumer::stats()` / `Sink::stats()` return counters the CLI merges, as it does for video. Rejected: a `stats` handle on the `Sink` constructor.

Split into two PRs (4+5, 10+11) if one runs long; both touch `rs/moq-cli/src/report.rs`.

Public API: breaking for `moq-net` (`Stats.age`), `moq-mux` (`report`), `moq-audio` (`report` fields), `hang` (new `stats::TRACK`), and `@moq/hang` (`Report.transport` signature, `Stats.TRACK`); each Impact line names the migration. Sync: Rust and JS in the same PR (`moq-net`/`js/net`, `hang`/`js/hang`). FFI: `moq-ffi` and `libmoq` copy `Stats` field by field without `age`, so no binding changes.
