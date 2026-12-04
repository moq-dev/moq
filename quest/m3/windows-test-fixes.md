# [S] moq-mux and moq-cli tests pass on Windows

## Goal

`cargo nextest run -p moq-mux` and `cargo nextest run -p moq-cli --features play` pass on a
native Windows host, each failing test fixed or gated to where it can run.

## Plan

- `container::ts::recovery_test::hevc_keeps_radl_after_a_hole` panics `group 6 has leading
  pictures` (`rs/moq-mux/src/container/ts/recovery_test.rs:1728`), its fixture precondition,
  not an export assertion. The clip comes from the `ffmpeg` on PATH with libx265 `radl=2`, so
  the Windows encoder likely lays out leading pictures differently. Check whether it fails on
  Linux too, then make the fixture deterministic (or assert the layout it needs up front with
  a clear message) rather than loosening the export assertion.
- `play::media::tests::a_wide_delay_observes_the_whole_tune_in_burst`
  (`rs/moq-cli/src/play/media.rs`) builds a `Backend::Software` encoder without the
  `openh264` feature: gate it.
- Re-run `import::a_short_import_drains_its_media_to_a_waiting_subscriber`,
  `import::import_delivers_the_catalog_finish_at_eof`, and
  `archive::tests::each_broadcast_records_under_its_own_key_prefix`, which
  [moq-dev/moq#10563](https://github.com/moq-dev/moq/pull/10563) should have fixed (stack
  size and `/` key separators). Fix whatever still fails.

Public API: none. Wire: none.

## Hosts

- windows - the failures only show on native Windows

## Closes

- [#10584](https://github.com/moq-dev/moq/issues/10584)
- [#10618](https://github.com/moq-dev/moq/issues/10618)
