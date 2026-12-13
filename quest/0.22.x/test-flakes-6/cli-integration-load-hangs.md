# [M] moq-cli: integration tests hang while the whole workspace runs

## Goal

`moq-cli`'s `integration::` tests pass inside a full workspace `just check`,
not only when `moq-cli` runs alone. Find and fix what stalls them under load,
and add a deterministic regression test that fails before the fix.

Keep their watchdogs; add no retries.

## Plan

Seen on macOS aarch64 in local workspace runs on the branch of the PR that
added this quest. Two `just check` runs failed 1 then 3 tests, and a
`--no-fail-fast` run of the same selection failed 10 of 14,442, each after
17 to 48 s:

- `identities::{a_player_follows_a_cold_claim_onto_its_jobs, a_player_reads_a_claims_jobs_under_their_own_identities, lite07, ietf22}`
  (`the catalog hung: Elapsed`, a `None` route event, and `ietf22` failing a
  request with `ProtocolViolation`)
- `rtsp::every_rtsp_session_is_a_fresh_broadcast`
- `listen::an_export_stage_ending_during_drain_waits_for_every_session`
- `import::{a_short_import_drains_its_media_to_a_waiting_subscriber, import_delivers_the_catalog_finish_at_eof}`
- `report::{export_health_grades_each_report_against_the_last, a_late_sink_reads_the_final_report, import_reports_count_what_each_rendition_wrote}`

`cargo nextest run -p moq-cli` passed all 257 in 8.7 s on the same tree, and
the identities tests alone take under 0.6 s. The branch's only runtime change
boxed `driver::Protocol::Ietf`, which cannot alter ordering.

Each test runs a real relay and sessions on the host clock, so first check
whether one shared budget (a watchdog, a handshake or idle timeout, or the
compiled `moq` binary's startup) expires under scheduler delay rather than a
lost wakeup. `ietf22`'s `ProtocolViolation` is the strongest lead: a timeout
should never surface as a protocol violation.

Public API: none. Wire: none.
