# [S] Fix moq-cli tests that crash only in the full macOS check run

## Goal

`moq-cli`'s `announced::tests::fails_when_the_session_ends`, `announced::tests::json_lines_parse` (both SIGSEGV), `report::a_late_sink_reads_the_final_report` (FAIL after 14-28 s), and `integration::import::a_short_import_drains_its_media_to_a_waiting_subscriber` (`subscribe to the video: Stream(Unroutable)` after 11 s) pass in the full `just check` test run on macOS, not only when run alone.

## Plan

Found while running `just check` for [moq-dev/moq#11352](https://github.com/moq-dev/moq/pull/11352) on a macOS host: in the full run two of the three fail every time (a different pair of the three each run), and each passes when run alone through `just rs test -p moq-cli -E 'test(...)'`. The PR only touches a `#[cfg(test)]` function in `moq-audio`, so it cannot cause them. Reproduce first, find the root cause (the SIGSEGV points at the process, not the test logic), and fix it without retries or looser assertions.

[moq-dev/moq#11347](https://github.com/moq-dev/moq/pull/11347), which changes no Rust, hit the import test in both of its full macOS runs (with the report test in one); the whole `moq-cli` package passed alone (253/253).
