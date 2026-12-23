# [S] Escape terminal control characters in moq-tokio log fields

## Goal

`moq_tokio::Log` escapes terminal control characters (including ESC, BEL, and C1 control bytes) in every formatted field and span field written to stderr, while keeping `tracing-subscriber`'s own ANSI colours and `OneLine` line-break escaping intact, so no peer-supplied value can send raw terminal control sequences to stderr.

Non-goals: Android logcat output (`tracing-android`), embedders' own tracing subscribers, or filing/waiting on an upstream `tracing-subscriber` fix.

## Plan

Imported 2026-12-22 from [#13192](https://github.com/moq-dev/moq/issues/13192).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13192](https://github.com/moq-dev/moq/issues/13192)): ✅ fix locally in `moq-tokio`'s field formatter now (wrapping each value in an escaping `Debug` and delegating to `DefaultVisitor`, delegating `record_error` unchanged to preserve our colours, keeping [#13190](https://github.com/moq-dev/moq/pull/13190)'s `OneLine`) so no peer value can send raw terminal control characters (ESC, BEL, C1) to stderr (rejected: upstream-only `tracing-subscriber` issue; closing [#13192](https://github.com/moq-dev/moq/issues/13192)).

Verified locations on `origin/main` (`792f1317d2`) and open prerequisite [#13190](https://github.com/moq-dev/moq/pull/13190):

- `rs/moq-tokio/src/log.rs`: `Log::init` (lines 58-74 on `origin/main`). [#13190](https://github.com/moq-dev/moq/pull/13190) adds `output<W>` (building the non-Android `fmt::layer().event_format(OneLine).with_writer(writer)`) and `OneLine` (escaping `\n` and `\r` across the formatted event while preserving `writer.has_ansi_escapes()`).
- `rs/moq-tokio/src/log/test.rs`: [#13190](https://github.com/moq-dev/moq/pull/13190) adds `subscribe(written, ansi)`, `subscribe_plain(written, ansi)`, `a_message_stays_on_one_line`, `a_field_stays_on_one_line`, `a_span_field_stays_on_one_line`, and `other_output_is_unchanged`.
- `Cargo.lock`: locked `tracing-subscriber` `0.3.24` escapes control characters only in event messages and `Error` values; `DefaultVisitor::record_debug` writes other fields (`%field`, `?field`, span fields) unescaped. `OneLine` sees the finished line after ANSI codes have been inserted, so it cannot distinguish a peer's ESC from the formatter's own colours.

Implementation steps:

1. **Add an escaping field formatter in `rs/moq-tokio/src/log.rs`**:
   - Implement a small `fmt::FormatFields` wrapper (used via `.fmt_fields(...)` on `output<W>`) whose `tracing::field::Visit` adapter wraps each non-error field value in an escaping `std::fmt::Debug` adapter and delegates to `tracing_subscriber::fmt::format::DefaultVisitor`.
   - Escape C0 control characters (including ESC `\x1b` and BEL `\x07`) and C1 control characters (`\u{0080}`..=`\u{009f}`), matching `tracing-subscriber`'s own control-character escaping without double-escaping printable text or breaking UTF-8. Keep `\n` and `\r` handling consistent with [#13190](https://github.com/moq-dev/moq/pull/13190)'s `OneLine` (leaving `OneLine` in place so line-break guarantees remain enforced across the entire event).
   - Delegate `record_error` unchanged to `DefaultVisitor` (which already escapes ESC, BEL, BS, FF, DEL and C1 in `Error` display/source chains and preserves ANSI styling around error fields) and preserve ANSI colour output for field names, punctuation, and levels when `ansi` is enabled. It passes other C0 characters such as SO (`\x0e`) through, so extend `OneLine` to escape every remaining C0 character except tab and ESC across the finished line: the formatter itself emits none of them.
   - Ensure both event fields (`format_fields`) and span fields (`format_fields` / `add_fields`) route through the escaping visitor.
   - Update the doc comment on `Log::init` to state that stderr output escapes terminal control characters as well as line breaks, while logcat and custom embedder subscribers do not inherit this escaping.
2. **Keep `other_output_is_unchanged` and ordinary formatting intact**:
   - Printable ASCII, non-ASCII UTF-8 (such as `demo/caf\u{e9}`), ANSI colours, and `Error` formatting must stay unchanged relative to plain `tracing-subscriber`.
3. **Wire `moq-gst` through `moq_tokio::Log`** (folded from `#13193` per 2026-12-22 audit): enable `moq-tokio`'s `env-filter` feature in `rs/moq-gst/Cargo.toml` (the workspace dependency disables default features) and switch `rs/moq-gst/src/lib.rs` `plugin_init` from its local `tracing_subscriber::fmt` init to `moq_tokio::Log::default().init()` so `moq-gst` inherits single-line and control-character escaping without rejecting span/field `RUST_LOG` directives (such as `moq_net[conn]=debug`). Verify a span/field filter works through `plugin_init`.

Verification:

- Extend `rs/moq-tokio/src/log/test.rs` with unit tests covering ESC (`\x1b[31m`), BEL (`\x07`), and C1 (`\u{0085}`, `\u{009b}31m`) in `%field` (`Display`), `?field` (`Debug`, both `str` and custom `Debug` / `format_args!`), and span fields (both creation and `span.record`), tested with `ansi = false` and `ansi = true`:
  - No peer-supplied raw ESC, BEL, or C1 byte reaches the output buffer.
  - An `Error` field and its source chain containing SO (`\x0e`) come out escaped.
  - Formatter ANSI colour sequences remain present when `ansi = true` and absent when `ansi = false`, and `Error` fields keep their styling.
- Confirm the new tests fail against plain `DefaultFields` before the fix.
- Run `just check` and `moq-tokio` unit tests.

Public API: none (behavior change in `moq_tokio::Log` stderr formatting). Wire: none.

## Closes

- [#13192](https://github.com/moq-dev/moq/issues/13192)
- [#13193](https://github.com/moq-dev/moq/issues/13193)
