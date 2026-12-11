# [S] Fix moq-cli tests that crash or time out under the kio lock-order checker

## Goal

`moq-cli`'s `announced::tests::fails_when_the_session_ends`, `announced::tests::json_lines_parse` (both SIGSEGV), and `report::a_late_sink_reads_the_final_report` (FAIL after 14-21 s) pass in the full `just check` test run on macOS, not only when run alone.

## Plan

Found while running `just check` for [moq-dev/moq#11352](https://github.com/moq-dev/moq/pull/11352) on a macOS host: in the full run two of the three fail every time (a different pair of the three each run), and each passes when run alone through `just rs test -p moq-cli -E 'test(...)'`. The PR only touches a `#[cfg(test)]` function in `moq-audio`, so it cannot cause them. Reproduce first, find the root cause (the SIGSEGV points at the process, not the test logic), and fix it without retries or looser assertions.

The SIGSEGVs come from the lock-order checker added in [moq-dev/moq#10993](https://github.com/moq-dev/moq/pull/10993) (`rs/kio/src/order.rs`), which `KIO_LOCK_ORDER=1` turns on in `just ci`. macOS crash reports (`~/Library/Logs/DiagnosticReports/moq-*.ips`, from 2026-12-11 across several checkouts) show `moq` processes faulting at address 0 in `libunwind::CFI_Parser::parseFDEInstructions`. The call comes from `Backtrace::force_capture()` in `checked::record`, which captures a backtrace for every lock-order edge the first time it is seen. Fix that first: find whether concurrent unwinding or one frame's FDE crashes it. If capturing at every new edge can't be made safe, capture only when a cycle is reported.

The same checker also explains the timeouts. On 2026-12-11, during [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666), `-p moq-cli --profile ci` alone, with `KIO_LOCK_ORDER=1`, took 152 s and failed `import::a_short_import_drains_its_media_to_a_waiting_subscriber`, `report::a_late_sink_reads_the_final_report`, `rtsp::every_rtsp_session_is_a_fresh_broadcast`, and `report::export_health_grades_each_report_against_the_last` on their timeouts. Without `KIO_LOCK_ORDER=1`, all 307 tests passed in 10 s. Two of those tests also failed on `main` at [98e45ee17a](https://github.com/moq-dev/moq/commit/98e45ee17a). Measure the checker's cost per new edge and keep it off the hot path, so the suite runs about as fast with the checker as without it.
