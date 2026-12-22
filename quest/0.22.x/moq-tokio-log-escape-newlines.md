# [S] Escape newlines centrally in moq-tokio's logger

## Goal

No peer-supplied value (broadcast paths, track names, reason phrases) can inject newlines (`\n`/`\r`) to forge log lines in output from `moq-tokio`'s logger, whichever field carries it.

## Plan

Decided 2026-12-22 (afk, /quest-afk):
- ✅ Escape `\n` and `\r` centrally in `moq-tokio`'s log layer (`rs/moq-tokio/src/log.rs:70`) rather than only in `Path`'s formatter (`rs/moq-net/src/path.rs:25-37`), covering every peer-controlled field including broadcast paths, track names, and raw reason phrases (`rs/moq-net/src/ietf/subscriber.rs:1899`) while staying consistent with rejecting per-site escaping when [moq-dev/moq#12810](https://github.com/moq-dev/moq/issues/12810) was planned, at the trade-off that embedders installing their own tracing subscriber do not inherit the escape (rejected: escaping only in `Path` / `path::Rooted` formatter; closing as low severity).

Context: [moq-dev/moq#12897](https://github.com/moq-dev/moq/pull/12897) refuses control characters in broadcast paths at publish time while intentionally keeping wire decode permissive so one bad broadcast does not tear down the whole session. Peer-supplied strings still reach `tracing` macros before refusal or outside publish paths: for example `%path` and `reason = %msg.reason_phrase` in `rs/moq-net/src/ietf/subscriber.rs:1858,1865,1877,1887,1899,2537,2557,2888,2894,2912`, `route = %self.log_path(&path)` in `rs/moq-net/src/lite/subscriber.rs:987,1208` (via `path::Rooted` at `rs/moq-net/src/path.rs:25-37`), track names, and subscribe paths. Locked `tracing-subscriber` `0.3.24` (`Cargo.lock:9021-9022`) already escapes terminal control characters in `src/fmt/format/escape.rs`, but intentionally passes `\n` and `\r` through unescaped, allowing forged log lines on stderr.

Guidance:

1. **Escape `\n` and `\r` in `moq-tokio`'s `tracing_subscriber::fmt` layer (`rs/moq-tokio/src/log.rs:70`)**:
   - Wrap `tracing_subscriber::fmt::format::DefaultFields` in a small `FormatFields` implementation passed via `.fmt_fields(...)` on `tracing_subscriber::fmt::layer()`.
   - Route both `format_fields` and `add_fields` through a tiny `std::fmt::Write` adapter that replaces `\n` with `\\n` and `\r` with `\\r` while passing all other text through unchanged (so `tracing-subscriber`'s own `Escape` continues handling C0/C1/ANSI control codes and the event formatter's own trailing `\n` still terminates each record cleanly).
   - Because `tracing_subscriber::fmt` formats event messages, `%field` (`Display`), `?field` (`Debug`), and span fields through `FormatFields`, every peer-supplied value is covered centrally without per-call-site escaping.
   - Check the Android logcat branch (`#[cfg(target_os = "android")]` at `rs/moq-tokio/src/log.rs:61-67`): keep `tracing-android` lightweight and document whether logcat records are covered or left to logcat framing.
   - Document on `Log::init` (`rs/moq-tokio/src/log.rs:47-55`) that `moq-tokio` escapes `\n`/`\r` in formatted fields to prevent log-line forgery, and that embedders installing their own tracing subscriber do not inherit this escape.
2. **Verification (`rs/moq-tokio/src/log.rs`)**:
   - Extract the non-Android `fmt` layer setup into a small helper parameterized by `MakeWriter` so unit tests capture formatted output into an in-memory buffer without mutating the process-global subscriber.
   - Add unit tests proving that events and spans carrying `\n`, `\r`, `\r\n`, and ANSI escapes (e.g. `\x1b[31m`) via `%field` (`Display`) and formatted messages emit exactly one line per event with literal `\n`/`\r` escaped (and confirm the test fails with plain `DefaultFields`).
   - Run `just check`.

Public API: none (behavior change in `moq_tokio::Log::init` formatting). Wire: none.

## Closes

- [#13031](https://github.com/moq-dev/moq/issues/13031)
