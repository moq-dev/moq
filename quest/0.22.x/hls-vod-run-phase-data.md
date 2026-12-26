# [S] Fold moq-hls vod::Run and Follow coupled Option fields into typed phase state

## Goal

Eliminate the six `.expect(...)` unwraps and scattered phase-only `Option`/boolean fields on `moq-hls`'s private `vod::Run` (`rs/moq-hls/src/export/rendition/vod.rs`), and group `Follow`'s coupled per-group fields (`rs/moq-hls/src/export/rendition/follow.rs`) into cohesive structs so clearing or advancing a group cannot leave stale sibling fields behind.

Non-goals: any public API, playlist output, or wire change (`just api-diff --deny` passes); changing VOD grid placement, live discontinuity handling, or segment caching rules.

## Plan

1. **Carry post-open state inside `vod::Run` phases** (`rs/moq-hls/src/export/rendition/vod.rs:768-830,1098,1538-1970`):
   - Today `struct Run` holds 12 `Option`s and 3 booleans (`source`, `headers`, `live`, `edge`, `reader`, `anchored`, `replayed`, `resumed`, `last`, `passed`, `latest`, `unread`) beside `step: Step`, forcing six runtime `.expect(...)` invariants (`vod.rs:1098` `"the run opened its track"`, `1550` `"subscribed above"`, `1567`/`1674`/`1917` `"opened above"`, `1581` `"opened above"`, `1720` `"read above"`, `1867` `"reading"`).
   - Split `Run` into a pre-open setup phase (`Step::Track`, `Step::Live(moq_net::meta::Subscribing)`, `Step::Largest`) and an `Open` state struct that owns `source: Arc<GroupTrack>`, `headers: Option<index::Headers>`, `live: moq_net::meta::Ordered`, and an inner reading state (`Opening(index::Opening)` vs `Reading { reader: index::Reader, replayed: bool, step: ReadStep }`).
   - Fold `latest: Option<(index::Group, Timestamp, Reach)>` + `unread: bool` into `Option<Latest>` (`{ group, start, reach, unread }`), and pass `&Arc<GroupTrack>` directly into `Scan::place(...)` so `run.source.clone().expect("the run opened its track")` (`vod.rs:1098`) and the `reader`/`source`/`live` `.expect(...)` calls disappear statically.
2. **Bundle coupled per-group state in `Follow`** (`rs/moq-hls/src/export/rendition/follow.rs:20-70,114-165,309-356`):
   - Pair `last_group: Option<u64>` + `group_end: Option<u64>` (`follow.rs:53-54`) into `last: Option<LastGroup>` (`struct LastGroup { start: u64, end: Option<u64> }`, matching `vod::Last` at `vod.rs:760-764`) so `group_end` can never outlive `last_group` or forget to reset on a new group.
   - Pair `latest: Option<(index::Group, Timestamp, Reach)>`, `ending: Option<(index::Group, Timescale)>`, and `reading: bool` (`follow.rs:34-50`) into `latest: Option<Latest>` (`{ group, media, reach, ending: Option<Timescale>, reading: bool }`), collapsing the repeated 5-field manual resets in `Follow::first` (`follow.rs:114-120,145-151`) and reset paths (`follow.rs:309-315,334-355`) into single assignments.

Verify:

- All `moq-hls` VOD and live rendition tests (including discontinuity markers, metadata-indexed headers, recovery skips, and `GROUP_END` clipping) pass unchanged.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [Remove tokio::spawn from moq-hls server](/quest/0.23/hls-server-no-tokio-spawn.md) - orthogonal `0.23` `moq-hls` runtime work
- [Hold moq-mux Producer group state in one phase enum](/quest/0.22.x/mux-producer-phase-enum.md) - parallel `REVIEW.md -> State` phase-enum cleanup
