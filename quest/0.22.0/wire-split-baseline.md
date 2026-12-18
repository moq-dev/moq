# [S] Correct the rebuild target in the moq-wire split plan

## Goal

Give the [0.23 wire split](/quest/0.23/moq-wire-crate.md) a reproducible
build and test baseline before moving crates. Update the plan only, keeping
the separate Lite and IETF engines and the session facade.

## Plan

[The audit](https://github.com/moq-dev/moq/pull/11879) measured what
`sh/rs/select.sh` selects on the
[audited tree](https://github.com/moq-dev/moq/commit/535ea8baac85b973bc856d4cad6cb34e1302f325).
A Lite publisher edit selects 28 of 41 packages. Seeding just the six
planned session users already selects 16 existing packages. Cargo metadata
shows 12 reached through normal or build edges and four more via dev edges
(`hang`, `moq-hls`, `moq-rtmp`, `moq-transcode`). Even `moq-rtsp` depends on
`moq-tokio` for `RedactedUrl`. Six direct users cannot predict the gate cost.

Reproduce with `SelectTest.selected(..., action="test")` in
`sh/rs/select.test.py`, taking the union of `tested` over `test_calls`.
Compare `rs/moq-net/src/lite/publisher.rs` with one combined set of
`rs/<crate>/src/lib.rs` paths for `moq-tokio`, `moq-uring`, `moq-relay`,
`moq-cli`, `moq-ffi` and `libmoq`. These are synthetic selector inputs.
Recompute after the [binary utility split](/quest/0.23/moq-tokio-bin-split.md)
if it lands first.

Replace the fixed package target with a before/after comparison of selected
tests, actual rebuilt libraries and warm CPU and wall time for equivalent
Lite and IETF edits. Check that neither engine edit selects the other's
own tests. Check every reference to either wire engine under
`rs/moq-net/src/model/` for cycles. These include the timestamp object ID
helper in `group.rs` and `ietf::Version` in `group.rs`, `object.rs` and
`track.rs`. Keep the shared pieces internal to the lower layer.

Decided 2026-12-18 (maintainer, `/quest-run`): ✅ judge the 0.23 wire split by
measuring the dependency graph and build cost against the real baseline
(rejected: keeping the six-package target and requiring further dependency cuts).

## Role

- advice
