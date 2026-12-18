# [S] Hang health reports the transport's sent bitrate and its sampling span

## Goal

A publisher's transport assessment (`hang::health::Connection` in Rust,
`Connection` in `@moq/hang`) also reports the bitrate the connection sent and
the age-adjusted span that bitrate was measured over, the same span headroom
uses, identically in both libraries. A diagnostic UI can then show the
measured rate beside the verdict without repeating the delta, reset and
sample-age logic.

Both values are absent wherever headroom lacks its inputs: no previous
sample, a stale one, a counter reset, a missing `sent_bytes`, or an empty
span. The connection's rate stays separate from each rendition's payload
`bitrate`.

## Plan

Imported 2026-12-17 from [#12176](https://github.com/moq-dev/moq/issues/12176).
`connection()` in `rs/hang/src/health.rs` already computes `sent` (the
`sent_bytes` delta) and `span`, the report interval widened by the previous
transport sample's age and narrowed by the current one's. It derives
`media = bitrate(sent, span)` for headroom and then drops all three.
`js/hang/src/health.ts`'s grader mirrors it.

- Add `bitrate: Option<u64>` and `span: Option<Duration>` to `Connection`,
  skipped when absent. `bitrate` is bits per second sent over the span,
  `None` past `u64` as `Rendition::bitrate` is. `span` serializes in
  milliseconds like `Health::interval`. Mirror both as optional `bitrate` and
  `span` in JS, with `span` a `Duration` serialized through `toJSON` like
  `interval`.
- Report them for the publisher role only, whose `sent_bytes` headroom
  divides by. A viewer's transport omits both.
- Record them in the shared `rs/hang/fixtures/health.json` cases that both
  libraries grade (`shared_fixtures_grade_as_recorded`, `health.test.ts`).
  Add cases for unequal sample ages, a counter reset, and a missing previous
  or transport sample.

Decided 2026-12-17 (afk, /quest-afk): name them `bitrate` and `span` on the
connection, report them for publishers only, and keep headroom's computation
the single source (rejected: `sentBitrate`/`interval` names; also reporting a
viewer's uplink rate).

Public API: two additive optional fields on the `#[non_exhaustive]` Rust
`Connection` and on the JS `Connection`. Wire: none. The serialized `Health`
JSON gains two optional fields.

## Closes

- [#12176](https://github.com/moq-dev/moq/issues/12176)
