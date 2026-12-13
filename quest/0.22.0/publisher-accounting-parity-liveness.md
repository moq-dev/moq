# [S] Assert independent reader timeouts and liveness in publisher_accounting parity models

## Goal

`rs/moq-net/tests/integration/publisher_accounting.rs` tracks `ordered` and `arrival` reader timeouts independently and asserts liveness whenever a history's obligations have settled (while keeping legitimately open tracks pending), so equivalent hangs across direct and relayed readers cannot pass parity silently.

Non-goals: resolving `SUBSCRIBE_START` for drop-only open tracks in lite/IETF publishers (split out of [moq-dev/moq#11455](https://github.com/moq-dev/moq/pull/11455)) or migrating the model to `klaw::History` (`/quest/0.22.x/net-klaw-history-models.md`).

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan`): ✅ decouple `ordered_task` and `arrival_task` timeouts, forbid `"hang"` on histories whose track has finished without a blocking `Refuse`/`Ignore` handler, and check settled-obligation progress on open histories (rejected: checking finished-track liveness only).

Why equivalent hangs currently pass:
- `read()` (`rs/moq-net/tests/integration/publisher_accounting.rs`) awaits `ordered_task` then `arrival_task` sequentially under one `TIMEOUT` and pushes `"hang"` onto *both* vectors on timeout, so one hanging reader masks whether the other finished.
- `parity::History::differing()` compares `relayed != direct` without checking liveness, so when both direct and relayed hang identically (as `[Read, DropGroups(1, 2), Drop]` did before [moq-dev/moq#11455](https://github.com/moq-dev/moq/pull/11455)), parity succeeds.

Implementation guidance:
- Run `ordered_task` and `arrival_task` under independent timeouts (`tokio::join!` with per-task `kio::clock::timeout(TIMEOUT, ...)`), pushing `"hang"` only to the specific reader that timed out.
- Add a liveness check inside `parity::History::differing()` (checked on both `direct` and each `relayed` observation, before or alongside parity):
  - Whenever the history finishes the track (`Step::Finish`) with no blocking unresolved handler (`Step::Refuse` or `Step::Ignore`) and no unreleased `Requests` handle keeping keys owed, neither `ordered` nor `arrived` may contain `"hang"` (leaving the exact terminal item, `"end"` or `"error ..."`, to the parity comparison).
  - For open histories (no `Step::Finish`) that still legitimately remain pending at the end, check settled-prefix progress rather than requiring every produced group unconditionally:
    - `ordered` must cover every key in the contiguous settled prefix from key 0 up to the first genuinely owed/unsettled key (for example keys still owed by an unreleased `Requests` handle, as in `out_of_order_creates_stay_owed_until_the_handle_drops`), allowing each settled key to be covered by either its `group k` or its expected gap (such as `not found` when expired or dropped, as in `expired_groups_read_as_the_source`).
    - `arrived` must observe every produced group that has not expired before the read, regardless of owed keys below it.
    - Respect any explicitly documented known-divergence exemptions (such as the narrow open drop-only exemption tracked under [moq-dev/moq#10214](https://github.com/moq-dev/moq/issues/10214) / [moq-dev/moq#11455](https://github.com/moq-dev/moq/pull/11455)).
- Verify the new liveness assertions fail on a broken mutant (e.g. simulating an equivalent hang on both direct and relayed, or hanging only `arrival_task`) and pass on current `main` (respecting any active narrow exemption from PR #11455 if landed).

Public API: none. Wire: none.

## Related

- [A finished archive replay settles when its newest group was dropped](/quest/0.22.0/archive-finish-pruned-newest.md) - PR #11455 exposed this parity blind spot
- [Fetch dropped runs above the newest received group on unbounded sparse tracks](/quest/0.22.0/dropped-run-above-newest-fetch.md) - tracks `#10214`
- [Check moq-net bounded histories once per candidate with klaw::History](/quest/0.22.x/net-klaw-history-models.md) - later `klaw::History` migration touching `publisher_accounting.rs`
