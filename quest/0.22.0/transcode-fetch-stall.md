# [M] moq-transcode releases a stalled fetch once no reader holds its group

## Goal

A by-key historical fetch whose source group stalls mid-group releases its
decoder, encoder and session permit, and clears the rendition's encoding
activity, once no reader holds its output group, so another request can take
the session. A fetch whose output group still has a reader keeps transcoding
however slowly the source delivers. A group that completes still finishes
whole, and a fetch released early ends its output group as retryably
cancelled, never finished as if whole.

## Plan

Imported 2026-12-17 from [#12168](https://github.com/moq-dev/moq/issues/12168).
On `main`, `fetch` in `rs/moq-transcode/src/rung.rs` races only
`fill.unwanted(sequence)` until `fill.accept`. After acceptance
`transcode_group` waits on the next source frame with no way out while the
source stays open mid-group. That holds the pipeline, the
`MAX_CONCURRENT_FETCHES` permit, the encoder session from
`sessions.serve()`, and the `active` guard that reports encoding.
[#12145](https://github.com/moq-dev/moq/pull/12145) added stall release only
to the live loop (`GROUP_STALL`, `Phase::expired`). The audio rung's by-key
fetch (`M::fetch` in `rs/moq-transcode/src/audio/codec.rs`) has the same
unbounded `source.read_frame()` loop under the same permit, so the rule below
covers both codecs, ideally in code they share.

- **Hand demand over at acceptance**: once readers take the accepted group,
  the fill's pending demand (`fill.is_wanted`/`fill.unwanted`) reads false
  even while they still read it, so it cannot gate release. From
  `fill.accept` on, watch the output group's own demand
  (`group::Producer::demand()`, which `Phase::expired` already waits on).
- **Stall rule**: reuse the live path's `GROUP_STALL`. Release once the
  output group has had no reader and the source has delivered no frame for
  that long. A frame or a reader restarts the window, and while a reader
  holds the group the fetch never releases.
- **Release**: abort the output group (`Cancel`, which a later reader retries
  rather than reading a partial group as whole), then drop the pipeline, the
  session and the permit so `active` clears. Errors before acceptance keep
  their current `refuse` handling.
- **Tests** on a manual clock (`#[kio::test]` or `kio::clock::Manual`, per
  `rs/AGENTS.md`), with one fetch permit and one encoder session so reuse is
  observable. Request an uncached group by key and read its first encoded
  frame. Then drop the reader, leaving the source group open with the
  catalog connected, and advance past `GROUP_STALL`. Activity must clear and
  a second by-key request must get the session. Also: a reader that stays
  keeps receiving frames through a stall longer than `GROUP_STALL`, and a
  group whose source completes still finishes. See each check fail on a
  broken variant: one that never hands over to group demand releases a group
  still being read, and one without the stall rule never releases.

Decided 2026-12-17 (afk, /quest-afk): release on the live path's
`GROUP_STALL` without a reader, rather than the instant the last reader
leaves, so a reader that briefly drops and asks for the same group again
reuses the encode in progress (rejected: release immediately on losing the
last reader).

Open PR [#11257](https://github.com/moq-dev/moq/pull/11257) (opt-in decoder
pool and warm encoders) also changes session handling in `rung.rs`, so
whichever lands second merges the other.

Public API: none. Wire: none.

## Closes

- [#12168](https://github.com/moq-dev/moq/issues/12168)
