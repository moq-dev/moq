# [S] A path's silence is one enum in kuic's many-path route

## Goal

Whether a path still answers is one lifecycle enum on `ManyPath`, so the
first and second probe timeouts' verdicts cannot disagree with the state
they were taken from, as `AGENTS.md` asks of lifecycles. No behavior,
API, or wire change, and the many-path bench rows stay within their budgets.

## Plan

[Failover](https://github.com/moq-dev/moq/pull/11395) spread it across
`Path::pto_count`, `ManyPath::excused` (meaningful only while `pto_count` is
1, and never cleared), `ManyPath::unacked_since`, and `Path::probe_when_heard`.
Its round-2 review found one call-order bug that split allowed (the next
timer armed from the last episode's `excused`), and both rounds' reviewers
recommended this shape:

- Replace `unacked_since` and `excused` with
  `enum Answering { Live(Option<Instant>), Probing(Option<Instant>), Silent }`
  and drop `PathState::excused`. `pto_count` goes back to being RFC 9002's
  backoff counter only.
- `is_answering` moves to `Path<Many>`; `pto_time_and_space` reads
  `unacked_since()`, which is `None` while `Silent` and on the one-path route.
- `on_pto` loses its `count` argument and steps the enum; an ACK calls
  `on_path_up` only on leaving `Silent`; `replace_path` and
  `recount_unacked` reset or skip the inner time.

Verify: `just ci`, the `kuic-failover` fuzz regressions, and
`just bench-kuic count` for the negotiated rows.

## Related

- [Failover](https://github.com/moq-dev/moq/pull/11395)
