# [S] Delay kixel-net memory transport resets by Config::latency and tighten stream_credit test

## Goal

`kixel-net`'s memory transport delays reset delivery and reset stream-credit return by `Config::latency` like finishes (with updated docs), and `stream_credit::a_closing_stream_does_not_rank_a_waiting_group` asserts group 11 strictly precedes group 8 and fails on `Admit::Above` / `stuck()` priority mutations.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12329](https://github.com/moq-dev/moq/issues/12329) (found while fixing [moq-dev/moq#12307](https://github.com/moq-dev/moq/pull/12307)).

Today `SendStream::reset_at` (`rs/kixel-net/src/transport/memory.rs:731`) aborts the channel immediately and the reader releases stream credit on its next poll without `Config::latency`, unlike `finish` (`channel.finished = landing(self.latency)` at line 720). Because of that, `stream_credit::a_closing_stream_does_not_rank_a_waiting_group` cannot separate preemption from credit return: group 11 and group 8 land at the same sim instant, so mutating `Admit::Above` (`rs/moq-net/src/transport/open/cursor.rs`) or counting closing streams in `stuck()` (`rs/moq-net/src/lite/publisher.rs`) still passes.

Approach:
- Deliver `reset_at` on the same `Config::latency` timeline as data and finishes in `rs/kixel-net/src/transport/memory.rs`, returning uni-stream credit only after the delayed reset reaches the reader.
- Update module and field documentation in `rs/kixel-net/src/transport/memory.rs` to state that resets follow `Config::latency`.
- Tighten `stream_credit::a_closing_stream_does_not_rank_a_waiting_group` (`rs/moq-net/tests/integration/stream_credit.rs`) to assert group 11 arrives strictly before group 8, and verify by temporary mutation that disabling `Admit::Above` or counting closing streams in `stuck()` fails the test.

Public API: none. Wire: none.

## Closes

- [#12329](https://github.com/moq-dev/moq/issues/12329)
