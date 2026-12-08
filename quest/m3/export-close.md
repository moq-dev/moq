# [S] Align container export close semantics with moq-net and drop error matching

## Goal

Container exports (FLV, MKV, TS, fMP4, and MP4) align with `moq-net`'s broadcast lifecycle model (`rs/moq-net/src/model/broadcast.rs`): orderly end means the publisher finishes its tracks (`track.finish()` -> `Ok(None)`), while closing a broadcast with unfinished tracks fails the export rather than relying on `moq_net::Error` variant matching. Delete the `AGENTS.md`-violating `moq_net::Error` variant match in `ExportSource::poll_track` (`rs/moq-mux/src/container/source.rs`) and update exporter docs so the contract is explicit and consistent across own-broadcast tracks, sibling renditions, and the catalog track.

Non-goals: masking unfinished tracks dropped before `finish()` as clean EOF (publishers that leave cleanly finish their tracks first; see [moq-dev/studio#386](https://github.com/moq-dev/studio/issues/386)).

## Plan

Decided 2026-11-06 (maintainer, on `moq-dev/studio`'s `/quest-plan`): `m3`, since the studio is a named consumer that is not urgent.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ Contract A: align container exports with `moq-net`'s broadcast lifecycle model (orderly leave = publisher finishes its tracks; delete the `moq_net::Error` variant match in `rs/moq-mux/src/container/source.rs:806-812`; fix `moq-dev/studio` to finish guest tracks on orderly leave in [moq-dev/studio#386](https://github.com/moq-dev/studio/issues/386)) (rejected: Contract B treating any `consumer.lost()` on a closed broadcast as `None`, which collapses dropped tracks into clean EOF and still faces QUIC stream ordering races unless catalog signals `FINISH`; Drop).

Why Contract A:
- `rs/moq-net/src/model/broadcast.rs:6-7, 267-269` defines the protocol rule: a broadcast has no finished state; a publisher ends content cleanly by finishing its tracks before closing, so subscribers draining behind still read to clean EOF.
- Post-[moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616), `ExportSource::poll_track` (`rs/moq-mux/src/container/source.rs:806-812`) violates `AGENTS.md` ("Never match on errors") by matching `Cancel | Closed | GoingAway | ...`, omits `StreamError::Unroutable`, and cannot distinguish drop order (`drop(track); drop(broadcast)` -> `Dropped` vs `drop(broadcast); drop(track)` -> `Unroutable`) or overcome independent QUIC stream ordering between `ANNOUNCE_ENDED` and track resets.

Steps:
- Remove the `moq_net::Error` variant match in `ExportSource::poll_track` (`rs/moq-mux/src/container/source.rs:806-820`) and stop turning a pending active track read into clean EOF when `identity.poll_closed` resolves (`broadcast::Consumer::poll_closed` fires on both explicit close and producer drop, which can discard buffered final media or hide a track reset). Wait for every active track's own terminal result (`Ok(None)` on finish, or `Err` on reset/drop).
- Update exporter docstrings (FLV, MKV, TS, fMP4, MP4) to state clearly that `None` is returned once the broadcast's tracks finish, while unfinished tracks closed abruptly fail the export.
- Update `rs/moq-mux/src/container/source.rs` tests (`a_sibling_rendition_starts_late_and_ends_with_its_identity`, `a_sibling_failure_outlives_its_identity`, `a_remote_sibling_ends_with_its_identity`) and whole-export tests so finished tracks drain buffered media and return `Ok(None)`, while dropped/unfinished tracks and malformed media fail cleanly without error-variant matching.
- Downstream consumer follow-up: [moq-dev/studio#386](https://github.com/moq-dev/studio/issues/386) finishes guest tracks on leave and removes the `is_closed` workaround in `rs/moq-studio/src/record.rs` once `studio` bumps `moq`.

Public API: none (doc clarification and internal error-matching removal). Wire: none.
