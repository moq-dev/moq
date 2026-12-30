# [M] Implement sans-IO kixel-00-wip link control driver in Rattle

## Goal

Implement a modular, single-owner (`&mut self` + events), `#![never_panics]`, `#![total]`, memory-bounded sans-IO `kixel-00-wip` link control driver directly in `moq-dev/moq` (`<= ~1,000`-LOC crates such as `rattle/kixel_link_auth`, `rattle/kixel_link_plane`, and `rattle/kixel_link_driver`, built on `rattle/kixel_node` and `rattle/kixel_link_wire`) covering the `SETUP` handshake and early-stream gating, bidirectional `AUTH` grants and live revocation/expiry, per-service `ROUTE` streams over `kixel_node`, `GOAWAY` draining and timeout, and service stream dispatch including `Service::MoqPush` (`0x30..=0x3f`) while explicitly excluding `PROBE` (`0x4`), proven in 64-bit Rattle MIR with bidirectional `rs/kixel-net` interop and `klaw` verification.

Non-goals:
- Implementing `PROBE` (`0x4`) bandwidth probing (incoming `0x4` streams are reset with `ResetCode::NOT_SUPPORTED`; `SETUP` announces `ProbeLevel::None`).
- Implementing `Service::Stream` (`0x10`), `Service::Datagram` (`0x11`), `Service::Moq` (`0x20..=0x2f`), or `Service::MoqPush` (`0x30..=0x3f`) internal service state machines here (the link driver owns control streams and dispatches service streams/grants/route planes; `Service::MoqPush` lives in [moq-push-session.md](/quest/0.24/rattle-kixel-push/moq-push-session.md)).
- Cutting `rs/kixel-net` over to the Rattle driver yet or changing any public API or wire format (`Public API: none. Wire: none.`).

## Plan

Verify against `rs/kixel-net/src/link/{mod.rs,driver.rs,service.rs,auth.rs,dispatch.rs,plane.rs,heard.rs,answer.rs,rooted.rs,error.rs}` and `drafts/draft-lcurley-kixel.md` on `main` when starting this quest. Note that `0.23`'s [attr-and-node-cleanup.md](/quest/0.23/kixel-net/attr-and-node-cleanup.md) settles whether `kixel_net::link` keeps one `route::Node` per service or consolidates into a service-keyed `Node`, and [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md) promotes `kixel-00-wip` to default; match whatever `rs/kixel-net` settled on `main`.

- **Modular sans-IO crate split (`<= ~1,000` LOC each):**
  - **`SETUP` handshake & early-stream gating (`dispatch.rs`, `driver.rs`):**
    - Open the local unidirectional `SETUP` (`0x1`) stream first (before any service stream) and accept client/server `SETUP` with deadline `Limits::patience` (default `10s`, closing with `CloseCode::CONTROL_MESSAGE_TIMEOUT = 0x11` on expiry).
    - Enforce `Gate::Setup` -> `Gate::Control` -> `Gate::Open`, holding at most `EARLY = 32` typed/untyped streams per direction until `Gate::Open` (leaving further streams to transport credit), rejecting a second `SETUP`, self-`NodeId`, server `SETUP` `Path`, or `Path` over a URI-bearing transport with `CloseCode::PROTOCOL_VIOLATION = 0x3`.
  - **`AUTH` streams, grant union, and revocation (`auth.rs`):**
    - Manage bidirectional `0x2` Auth Streams: automatic empty `AUTH` (`CONNECTION = 0`) for the connection credential plus additional presented credentials bounded by `Limits::credentials` (default `16`, total `limit + 1` including connection credential; excess closes with `CloseCode::TOO_MANY_REQUESTS = 0x7`).
    - Maintain the union of active `Grant`s (`publish`, `subscribe`, `dial`, `accept`, `push`, `listen`) for both `issued` (peer's rights) and `granted` (local rights), propagate live widening/narrowing, enforce expiry via `AUTH_ERROR(EXPIRED_CREDENTIAL = 0x18)`, handle opener withdrawal (connection credential retains its grant; additional credentials revoke on close/reset), reject a second `AUTH` on one stream (`PROTOCOL_VIOLATION`), and answer unencodable grants with `AUTH_ERROR(NOT_SUPPORTED = 0x30)`.
  - **`ROUTE` streams and per-service routing planes over `rattle/kixel_node` (`plane.rs`, `heard.rs`, `answer.rs`, `rooted.rs`):**
    - Run at most one unidirectional `0x3` Route Stream per direction per attached service (`Service::Stream = 0x10`, `Service::Datagram = 0x11`, `Service::Moq = 0x20..=0x2f`, `Service::MoqPush = 0x30..=0x3f`); reset unknown/unattached service headers with `ResetCode::NOT_SUPPORTED = 0x30`, and treat a duplicate Route Stream or unauthorized reset/stop as `PROTOCOL_VIOLATION`.
    - Negotiate `Routing = 1` iff both endpoints sent a `NodeId`, the attachment exchanges routes (`exchanges()`), and both `issued` and `granted` cover `""` for both of the service's rights (`claims` and `requests`). Closing any grant below `""` on a routing plane closes the link with `CloseCode::UNAUTHORIZED = 0x2`; `Routing = 1` from a peer without `NodeId`, or `ROUTE`/`ROUTE_END`/`DEAD`/`CLAIM_FLOOR` on a non-routing plane, is a `PROTOCOL_VIOLATION`.
    - In edge claim mode, enforce `CLAIM_REQUEST`/`CLAIM_OK`/`SYNCED` ordering, apply `root` prefix stripping/joining, `Above` presentation of broader claims, and live grant filtering (`CLAIM_END(Lost=1)` on narrowing, re-advertisement on widening, ignoring peer claims outside `issued` without closing).
    - In routing mode, batch `CLAIM_START`/`CLAIM_UPDATE`/`CLAIM_END` atomically until `CLAIM_FLOOR` (rejecting interleaved non-batch messages) and feed `kixel_node`.
    - Enforce link-wide peer claim accounting (`Usage`) across all services bounded by `Limits::claims` (default `100_000`) and `Limits::claim_bytes` (default `16 MiB` -> `TOO_MANY_REQUESTS`), plus Route Stream write-stall timeout (`Limits::patience` -> `CONTROL_MESSAGE_TIMEOUT`).
  - **`GOAWAY` draining and service dispatch (`driver.rs`, `service.rs`):**
    - Send at most one unidirectional `0x5` `GOAWAY` stream and accept at most one from the peer (client redirect URI, second `GOAWAY`, missing message, or trailing bytes -> `PROTOCOL_VIOLATION`); feed local `goaway`/`leave`, peer `GOAWAY`, and transport `Stale` liveness into `kixel_node` so routes rank last, and force-close with `CloseCode::GOAWAY_TIMEOUT = 0x10` when the local deadline expires.
    - Dispatch opened uni/bi streams in `0x30..=0x3f` (`Service::MoqPush`) and other configured service ranges (`0x10`, `0x11`, `0x20..=0x2f`) once `Gate::Open`; refuse unknown stream types, unattached services, and excluded `PROBE` (`0x4`) streams with `ResetCode::NOT_SUPPORTED = 0x30`; reject wrong-direction control streams (`0x1..=0x5`) with `PROTOCOL_VIOLATION`.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across every driver crate.
  - Prove peer memory bounds (`EARLY = 32` per direction, `Limits::credentials`, `Limits::claims`, `Limits::claim_bytes`, `MAX_PREFIXES = 1024`, `MAX_PREFIX_BYTES = 32_768`), single-`SETUP`/single-`GOAWAY` transitions, `Gate::Open` prerequisite (no service stream dispatched before `SETUP` and connection grant verdict), strict cross-service route-plane isolation, and sans-IO `progress` contracts distinguishing idle, transport write backpressure, peer wait, and timers.
- **Cross-check, docs, and MIR upload:**
  - Verify with bounded Rattle interpreter cases, translated Rust tests (debug, release, ASan, Miri), two-endpoint `klaw` schedules (early streams before `SETUP`/grant, live grant widening/narrowing/expiry/revocation, routing-vs-edge negotiation and `UNAUTHORIZED` narrowing, `CLAIM_FLOOR` batching, `GOAWAY` draining and timeout, `PROBE` `0x4` refusal with `NOT_SUPPORTED`, claim/credential cap enforcement), and bidirectional interop against `rs/kixel-net/src/link/*`.
  - Document the explicit trust boundary (Rattle proves 64-bit MIR only; `mir2rs`, `klaw`, ASan/Miri, and `rs/kixel-net` interop remain tested only).
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none. Wire: none.

## Required

- [Implement kixel-00-wip link control and Metadata codecs in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-wire.md) - provides `SETUP`, `AUTH`, `ROUTE`, and `GOAWAY` wire codecs

## Related

- [Port kixel-00-wip link control and Service::MoqPush (PUBLISH) to native Rattle](https://github.com/moq-dev/moq/issues/14679) - parent tracking issue (closed by this epic's `README.md`)
- [Mark kixel_net::route::node::Attr non_exhaustive and settle link route::Node layout](/quest/0.23/kixel-net/attr-and-node-cleanup.md) - `0.23` `route::Node` layout context to verify on `main`
- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - `0.23` `kixel-00-wip` default promotion context to verify on `main`
- [Implement sans-IO Service::MoqPush publisher and listener state machines in Rattle](/quest/0.24/rattle-kixel-push/moq-push-session.md) - attaches `Service::MoqPush` (`0x30..=0x3f`) onto this sans-IO link driver

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
