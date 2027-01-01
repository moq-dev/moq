# [S] Fix moq_wire_lite open-group refusal on finite-range subscriptions

## Goal

Fix `rattle/moq_wire_lite::serve::Part` so a finite-range subscription delivers open intact groups below the live edge without emitting `SUBSCRIBE_DROP` or rereading/duplicating them across `Part::join`, proven with the `crossing.rs` multi-version (`5`/`6`/`7`) regression test and refreshed MIR.

Non-goals: changing `moq-lite-05..07` wire framing, altering `moq_lite08::Serve` semantics, or patching legacy `rs/moq-net`.

## Plan

Settled triage decision (2026-12-31, `/quest-import` [#15118](https://github.com/moq-dev/moq/issues/15118)): ✅ fix this verified `rattle/moq_wire_lite` open-group refusal bug in its own `[S]` quest after [moq-host-features.md](/quest/0.23/moq-net-redesign/moq-host-features.md) gating [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (rejected: churning non-draft PR `#15091`; folding into parallel quests; deferring to `0.23.x`).

### Root cause

Surfaced in `#15091`: when group `0` is still open while group `1` is latest, a bounded `[0, 1)` subscription gets `past::Step::Refused` for group `0`:

1. `Part::step_past` (`rattle/moq_wire_lite/src/serve.rt:630-674`) launches `follow` with `Start::Latest` (`rattle/moq_wire_lite/src/serve.rt:435-445`), which joins at `1`.
2. `Part::join` (`rattle/moq_wire_lite/src/serve.rt:532-558`) re-spawns `Past` for `[0, 1)`.
3. The second refusal arrives with `has_joined == true` and emits `Got::Dropped` (`SUBSCRIBE_DROP`).

### Approach

Pick the cleanest minimal fix in `rattle/moq_wire_lite/src/serve.rt`:

- Either launch `follow` at `Start::Key(start)` AND clip/suppress `Part::join`'s `Past` over keys already owned by `live`/`given`,
- Or serve `line.open_intact` keys directly in `Part::step_past` (mirroring `TrackReader::poll_past` at `rattle/track_reader/src/reader.rt:372-395`) while recording them in `given` so neither `Past` nor `live` drops or duplicates them.

### Verification

- Add regression and negative-control tests across `moq-lite-05`/`06`/`07` covering:
  - Open group closure before vs. after handoff.
  - Permanent vs. temporary refusal handling.
  - End-boundary exclusion (e.g., `[0, 1)` never delivers group `1`).
  - Zero duplicate delivery across `Part::join`.
- Run:
  - `cargo nextest run --manifest-path rattle/moq_host/Cargo.toml --test crossing an_open_group_before_the_live_edge_goes_on`
  - `cargo nextest run --manifest-path rattle/lite07_cases/Cargo.toml`
  - `snek prove --write moq_host lite07_cases && snek upload --check`
  - `just rattle && just rattle-rust`

Public API: none. Wire: none.

## Role

- advice - Rattle protocol state machine in `moq-net-redesign`

## Required

- [Add datagrams, track lists, on-demand tracks, FetchHandler, deflate, and the cache governor to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-features.md) - introduces the `crossing.rs` multi-version test harness

## Closes

- [#15118](https://github.com/moq-dev/moq/issues/15118)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - gated on this fix

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
