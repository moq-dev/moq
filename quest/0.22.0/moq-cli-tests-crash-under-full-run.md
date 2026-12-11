# [S] Fix moq-cli tests that crash only in the full macOS check run

## Goal

`moq-cli`'s `announced::tests::fails_when_the_session_ends`, `announced::tests::json_lines_parse` (both SIGSEGV), and `report::a_late_sink_reads_the_final_report` (FAIL after 14-21 s) pass in the full `just check` test run on macOS, not only when run alone.

## Plan

Found while running `just check` for [moq-dev/moq#11352](https://github.com/moq-dev/moq/pull/11352) on a macOS host: in the full run two of the three fail every time (a different pair of the three each run), and each passes when run alone through `just rs test -p moq-cli -E 'test(...)'`. The PR only touches a `#[cfg(test)]` function in `moq-audio`, so it cannot cause them. Reproduce first, find the root cause (the SIGSEGV points at the process, not the test logic), and fix it without retries or looser assertions.

More evidence from [moq-dev/moq#11318](https://github.com/moq-dev/moq/pull/11318) (also [moq-dev/moq#11365](https://github.com/moq-dev/moq/issues/11365)): `KIO_DENY_HOST_TIMERS=1 KIO_LOCK_ORDER=1 bash sh/rs/nextest.sh cargo nextest run --locked --tests -p moq-cli --test integration` failed `report::a_late_sink_reads_the_final_report` in 2 of 4 runs on `main` (`c45ee73a81`) on a loaded macOS host and passed 5 of 5 alone. It fails at `the final report` (`rs/moq-cli/tests/integration/report.rs`): the late sink logs `Error: unroutable` after `session error err=no error` before reading the import's final report, so also check whether the relay drops the import's broadcast when its publisher session closes before the sink subscribes. One loaded `just check` run also saw the `moq` child of `rtsp::every_rtsp_session_is_a_fresh_broadcast` exit with SIGSEGV (not reproduced in 20 later runs), likely the same crash.
