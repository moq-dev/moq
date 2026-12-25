# [M] Split rs/moq-net/src/lite/{publisher,subscriber}.rs into domain submodules

## Goal

Decompose `rs/moq-net/src/lite/publisher.rs` (8,609 lines) and `rs/moq-net/src/lite/subscriber.rs` (8,987 lines) into cohesive private submodules under `rs/moq-net/src/lite/publisher/` and `rs/moq-net/src/lite/subscriber/`, keeping every `moq-lite` wire behavior, accounting invariant, and public API identical.

Non-goals: changing `moq-lite` wire framing, session accounting, or `accounting_model.rs`; moving `lite/` out of `moq-net` (owned by [moq-wire-crate](/quest/0.23/moq-wire-crate.md)).

## Plan

Child of [Split moq-net's largest production monoliths](/quest/0.22.0/split-moq-net/README.md).

Verified layout on `origin/main`:

- **`rs/moq-net/src/lite/publisher.rs`** (8,609 lines; existing submodules `routed.rs`, `accounting_model.rs`, `announce_test.rs`, `serve_group_test.rs`, `test.rs`, `tests.rs`):
  - Shared publisher state, config, and control loop (~L44-L822): `PublisherConfig`, `Shared`, `PeerTargets`, `Publisher`, `Control`/`ControlState`, `AuthServe`, `Enforce`.
  - Probe and announce serving (~L823-L1623): `ProbeServe`, `AnnounceServe`, `AnnounceRun`, `Advertised`, `AnnouncePhase`.
  - Generic request / update dispatch and legacy compatibility (~L1624-L3325): `Request`, `Resolve`, `RequestServe`, `TrackInfoServe`, `TracksServe`, `Legacy`.
  - Subscribe, steer, placement, track serving, ranking, and group serving (~L3326-L8609): `SubscribeServe`, `Steer`, `Single`, `Placer`, `TrackRun`, `CoverageBench`, `Rank`, `GroupServe`.
- **`rs/moq-net/src/lite/subscriber.rs`** (8,987 lines; existing submodules `fills.rs`, `fit.rs`, `linked.rs`, `route_stream.rs`, `routed.rs`, `served.rs`, `tests.rs`):
  - Shared subscriber state, config, track/datagram registry, and cleanup (~L39-L1748): `SubscriberConfig`, `Subscriber`, `LegacyTarget`, `Shared`, `Minted`, `TrackEntry`, `DatagramEntry`, `SubscriptionCleanup`.
  - Unidirectional stream and frame/datagram ingest (~L1749-L4084): `UniServe`, `FrameIngest`, `DatagramRecv`, `MintedSource`, `DatagramState`, `DatagramServe`.
  - Subscription initiation, track serving loop, and fill execution (~L4085-L8987): `Kind`, `Begin`, `SharedDatagrams`, `TrackServeRun`, `ServeLoop`, `FillServeRun`, `SubFillRun`.

Steps:

1. Extract private submodules under `rs/moq-net/src/lite/publisher/` (for example `control.rs`, `announce.rs`, `request.rs`, `subscribe.rs`, `group.rs`) and `rs/moq-net/src/lite/subscriber/` (for example `state.rs`, `ingest.rs`, `datagram.rs`, `serve.rs`, `sub_fill.rs`), keeping `publisher.rs` and `subscriber.rs` as thin roots preserving all existing `pub(super)`/`pub(crate)` exports and `#[cfg(test)]` module attachments.
2. Preserve all existing `#[cfg(feature = "async")]` / `#[cfg(feature = "unsafe")]` gates and `klaw` `accounting_model` hooks verbatim.
3. Verify with `just ci`, `just api-diff --deny`, and `just test interop` (confirming zero behavioral drift across all `moq-lite` versions).

Public API: none. Wire: none.
