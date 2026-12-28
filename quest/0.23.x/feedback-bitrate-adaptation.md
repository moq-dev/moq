# [M] Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback

## Goal

Re-introduce sole-viewer publisher encoder bitrate adaptation on top of `LISTEN(prefix)` + `PUBLISH` (`"feedback.json"`) in Rust (`moq-net`, `moq-tokio`, `moq-mux`, `moq-cli`) and JS (`@moq/net`, `@moq/publish`, `@moq/room`), capping a publisher's encoder bandwidth to a sole reporting viewer's receive rate and releasing the cap when a second viewer reports, the estimate goes stale, or the viewer leaves. Because `LISTEN`/`PUBLISH` delivers pushed feedback tracks directly to listeners without gossiping `ANNOUNCE` routes into a shared `Origin`, `moq --connect ... --listen ... import --feedback-path ... capture` natively avoids the `0.22` feedback-origin loop ([#13113](https://github.com/moq-dev/moq/issues/13113)) where listener feedback leaked onto the `--connect` uplink or to other viewers.

Non-goals: multi-viewer ABR or minimum-across-N-viewers adaptation (remains sole-viewer only, leaving multi-viewer fan-out to simulcast), wire protocol changes beyond [moq-publish.md](/quest/0.23/moq-publish.md) and [feedback-publish.md](/quest/0.23/feedback-publish.md), or `moq-ffi` bindings.

## Plan

Decided 2026-12-22 (maintainer, `/quest-plan`): ✅ re-introduce sole-viewer publisher bitrate adaptation in `0.23.0` as a separate follow-up quest requiring [feedback-publish.md](/quest/0.23/feedback-publish.md) so `LISTEN`/`PUBLISH` feedback transport and APIs land cleanly first without coupling encoder adaptation (rejected: bundling bitrate adaptation into the same `0.23.0` feedback quest; dropping sole-viewer bitrate adaptation entirely).

Updated 2026-12-25 (maintainer, `/quest-plan` for [moq-publish.md](/quest/0.23/moq-publish.md)): align with N:1 anycast `LISTEN`/`PUBLISH`. Because each viewer's `PUBLISH` routes to one winning `LISTEN` claim, an adapting publisher calling `LISTEN(<prefix>)` owns that feedback prefix exclusively; running `moq export feedback` or another collector on the same `<prefix>` would compete for and split viewer reports (starving adaptation or falsely seeing one of several viewers as sole viewer). When another consumer also needs viewer metrics alongside an adapting publisher, it reads the publisher's aggregated `stats.json` (or the adapting publisher re-publishes / uses a distinct prefix).

### 1. Passive cap composition and demand-gated receive estimates (`rs/moq-net`, `rs/moq-tokio`, `js/net`)

- Re-introduce `Allocator::capped(&self, cap: &Self) -> Self` in `rs/moq-net/src/model/bandwidth.rs` (composing cleanly with static `Allocator::lowest`) and `Bandwidth.Allocator.capped(uplink, cap)` in `js/net/src/bandwidth.ts`: a passive cap limits grants without counting as an extra network reader or suppressing uplink probing, and releasing an absent cap restores the reservation ceiling even when the uplink has no estimate.
- Re-introduce `Connecting::recv_bandwidth_weak` and `Connection::recv_bandwidth_weak` in `rs/moq-tokio/src/connection.rs` plus `moq_mux::report::Writer::{wanted, demand}` in `rs/moq-mux/src/report.rs` so `moq play --feedback` holds a receive-bandwidth `PROBE` consumer only while a downstream listener wants its pushed `feedback.json` track. Container `export --feedback` continues to omit `recv_bandwidth` so an application-limited export cannot hold an encoder down.

### 2. Sole-viewer feedback bandwidth policy (`rs/moq-mux`, `js/publish`)

- Add `moq_mux::feedback::FeedbackBandwidth` (in `rs/moq-mux/src/feedback.rs`) and `@moq/publish` `FeedbackBandwidth` (in `js/publish/src/feedback-bandwidth.ts`), consuming pushed `feedback.json` tracks delivered via `LISTEN(prefix)` (accepting `"feedback.json"` and refusing other tracks) instead of watching `ANNOUNCE` for `.echo` broadcasts.
- Keep the sole-viewer grading policy:
  - Track active pushed viewer tracks under the resolved feedback prefix; apply a cap only while exactly one reporting viewer is active (a second active reporter immediately releases the cap so multi-viewer streams stay uncapped for simulcast).
  - Grade only receive-path metrics from `hang::feedback::Snapshot` / `Hang.Feedback.Snapshot` against `hang::health::Thresholds` (RTT, stall ratio, late-frame ratio; ignore reverse-direction viewer uplink loss), keeping raw reported `transport.rate` separate so repeated penalties never compound.
  - Expire stale estimates using `transport.age` and `Thresholds::stale`, releasing the cap on staleness, track end, or viewer departure.

### 3. Publisher wiring (`rs/moq-cli`, `js/publish`, `js/room`)

- **`rs/moq-cli`**: in `import --feedback-path <path> capture`, attach `FeedbackBandwidth` via `LISTEN(<prefix>)` (accepting `"feedback.json"`) on both dialed (`--connect`) and listened (`--listen`) sessions without inserting pushed viewer feedback into the shared publish `Origin`, so listener feedback never leaks onto the `--connect` uplink or to other viewers even under a publish-only uplink grant. Document that the adapting publisher owns `<prefix>` exclusively under N:1 anycast (do not attach a second `moq export feedback` listener on the same prefix). Non-capture imports continue to solicit feedback without adapting (leaving `<prefix>` open for an external `moq export feedback` collector).
- **`@moq/publish` and `@moq/room`**: wire `BroadcastInput.bandwidth` / `BroadcastOutput.bandwidth` on `Broadcast` (`js/publish/src/broadcast.ts`), composing the uplink allocator with `FeedbackBandwidth` when `feedbackPath` is set; have `Video.Encoder` and `Audio.Encoder` fall back to `broadcast.out.bandwidth` when no encoder-level override is passed; pass `bandwidth` onto `Broadcast` in `<moq-publish>` (`js/publish/src/element.ts`) and `@moq/room` `Local` (`js/room/src/local.ts`).

### 4. Verification, CI, and docs

- Add unit tests for `Allocator::capped` / `Bandwidth.Allocator.capped`, `FeedbackBandwidth` (sole viewer, second viewer release, staleness expiry, receive-only grading, demand-gated `recv_bandwidth` in `moq play --feedback`), and `@moq/publish` / `@moq/room` encoder adaptation.
- Add integration tests in `rs/moq-cli/src/integration/adapt.rs`:
  - `--connect` + `--listen` + `import --feedback-path ... capture` with a publish-only uplink grant proves a listening viewer's pushed feedback adapts the publisher without closing the uplink or leaking to other viewers (regression coverage for the `#13113` topology).
  - Capped simulcast sheds the upper rung while preserving live uplink probing.
- Add shaped-network acceptance test `rs/moq-cli/src/integration/feedback_shaped.rs` (`just rs feedback-shaped`, wired into `rs/manual.just` and `.github/workflows/suite-tests.yml`) proving a `capture --feedback-path` publisher adapts bitrate down and back up through a real relay under receiver-leg bufferbloat over `LISTEN`/`PUBLISH` (reusing `moq_watch::Player::test` behind `_test`).
- Update `doc/bin/cli/reports.md`, `doc/lib/js/publish.md`, `doc/lib/js/room.md`, and `js/publish/README.md` to document sole-viewer adaptation under `--feedback-path` / `feedback-path` / `feedbackPath`, the publisher's `listen` grant requirement, and exclusive ownership of `<prefix>` while adaptation is enabled under N:1 anycast.
- Run `just check`, `just rs feedback-shaped`, and JS tests for `@moq/net`, `@moq/publish`, and `@moq/room`.

Public API: additive `Allocator::capped`, `Bandwidth.Allocator.capped`, `Connecting::recv_bandwidth_weak`, `Connection::recv_bandwidth_weak`, `moq_mux::report::Writer::{wanted, demand}`, `moq_mux::feedback::FeedbackBandwidth`, and `@moq/publish` `FeedbackBandwidth` plus `BroadcastInput`/`BroadcastOutput.bandwidth`. Wire: none.

## Required

- [Replace .echo broadcasts with feedback over LISTEN/PUBLISH](/quest/0.23/feedback-publish.md) - provides `hang::feedback`, `Hang.Feedback`, and `LISTEN`/`PUBLISH` feedback plumbing

## Related

- [Event-driven listener rate adaptation without bandwidth::Lowest](/quest/0.23/dynamic-allocator-lowest.md) - complementary listener-side event-driven rate adaptation in `moq-cli`
