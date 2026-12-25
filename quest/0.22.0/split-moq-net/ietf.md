# [M] Split rs/moq-net/src/ietf/{publisher,subscriber}.rs into domain submodules

## Goal

Decompose `rs/moq-net/src/ietf/publisher.rs` (10,065 lines) and `rs/moq-net/src/ietf/subscriber.rs` (9,441 lines) into cohesive private submodules under `rs/moq-net/src/ietf/publisher/` and `rs/moq-net/src/ietf/subscriber/`, keeping every IETF `moq-transport` draft behavior and public API identical.

Non-goals: altering IETF draft compatibility, pruning IETF tests (owned by test-consolidation), or moving `ietf/` out of `moq-net` (owned by [moq-wire-crate](/quest/0.23/moq-wire-crate.md)).

## Plan

Child of [Split moq-net's largest production monoliths](/quest/0.22.0/split-moq-net/README.md).

Verified layout on `origin/main`:

- **`rs/moq-net/src/ietf/publisher.rs`** (10,065 lines):
  - Fetch preparation, range resolution, and last-group lookup (~L159-L1080): `FillStep`, `FetchPrior`, `FetchRange`, `PreparedFetch`, `FindLast`.
  - Subscription joining, request application, and terminal handling (~L1081-L5166): `Watched`, `Join`, `Serving`, `SubscribeRequest`, `Applied`, `Terminal`.
  - Fetch response and payload writing (~L5167-L6425, ~L8468-L9347): `FetchEnd`, `FetchRespond`, `FetchPayloadWrite`.
  - Namespace advertising, datagram forwarding, and group ranking (~L6426-L8467): `Advertise`, `NamespaceLoop`, `DatagramForward`, `Ranking`.
  - Live joining and test wiring (~L9348-L10065): `LiveJoin` and existing `#[cfg(test)]` modules.
- **`rs/moq-net/src/ietf/subscriber.rs`** (9,441 lines; existing submodules `namespaces.rs`, `datagrams.rs`, `tracks.rs`, plus test files):
  - Setup/alias table, shared subscriber state, and fill/range fetch machinery (~L46-L820): `SetupResponse`, `Alias`, `AliasTable`, `Retired`, `State`, `Fill`, `FillRequest`, `Filling`, `GroupFetch`, `RangeFetch`, `RangeWriter`, `GroupFetchEntry`.
  - Track/broadcast admission, namespace requests, and live announce state (~L852-L3012): `Answer`, `Target`, `Idle`, `TrackState`, `BroadcastState`, `IncomingNamespace`, `Admission`, `Withdraw`, `Advertised`, `JoiningTask`, `NamespaceRequest`, `NamespaceSubscription`, `LiveAnnounce`.
  - Broadcast runner, subscription planning, established tracking, and track status (~L3013-L6428): `Subscriber`, `RunBroadcast`, `Plan`, `Established`, `TrackStatus`.
  - Stream opening, group ingest, and fetch payload reception (~L6429-L9441): `Opened`, `GroupIngest`, `Received`, `FetchPayload`.

Steps:

1. Extract private submodules under `rs/moq-net/src/ietf/publisher/` (for example `fetch.rs`, `subscribe.rs`, `advertise.rs`, `datagram.rs`, `ranking.rs`) and `rs/moq-net/src/ietf/subscriber/` (extending existing `namespaces.rs`/`datagrams.rs`/`tracks.rs` with e.g. `alias.rs`, `fetch.rs`, `announce.rs`, `plan.rs`, `ingest.rs`), keeping `publisher.rs` and `subscriber.rs` as thin roots preserving all existing module exports and `#[cfg(test)]` attachments.
2. Preserve all draft-version switches and `#[cfg(feature = "async")]` gates verbatim without changing wire behavior.
3. Verify with `just ci`, `just api-diff --deny`, and `just test interop` (Rust IETF drafts).

Public API: none. Wire: none.
