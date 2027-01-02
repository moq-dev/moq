# [M] Implement sans-IO Service::MoqPush publisher and listener state machines in Rattle

## Goal

Implement modular, single-owner (`&mut self` + events), `#![never_panics]`, `#![total]`, memory-bounded sans-IO `Service::MoqPush` publisher and listener state machines directly in `moq-dev/moq` (`<= ~1,000`-LOC crates such as `rattle/moq_push_egress`, `rattle/moq_push_ingress`, and `rattle/moq_push_session`, built on `rattle/kixel_link_driver`, `rattle/moq_push_wire`, `rattle/moq_push_account`, and `rattle/live_track`) covering `PUBLISH_OK` gating before groups, live `PUBLISH_UPDATE` `Tune` (`Subscriber Priority`, `Group Order`, `Max Delay`), per-link `Minted` identity scoping, relay-verified `Metadata` enforcement, clean track-end accounting, and bounded `Limits`, proven in 64-bit Rattle MIR with bidirectional `rs/moq-net` interop and `klaw` verification.

Non-goals:
- Cutting `rs/moq-net`, `js/net`, or native Rattle servers over via `mir2rs`, `snek js`, or native bindings (Scope #3 of [#14679](https://github.com/moq-dev/moq/issues/14679) is deferred to follow-up issues after `mir2llvm` wasm32 and measured perf/parity settle).
- Bridging pushed tracks into pull `Origin` / `ANNOUNCE` / `SUBSCRIBE` caches or combining duplicate `(broadcast, track)` streams (per [moq-publish.md](/quest/0.23/moq-publish.md) and `drafts/draft-lcurley-kixel.md`, push stays strictly isolated from pull).
- Implementing standalone `moq-lite-08-wip` edge `PUBLISH` or IETF `SUBSCRIBE_TRACKS(FORWARD = 1)` bridges here.
- Changing any public API or wire format (`Public API: none. Wire: none.`).

## Plan

Verify against `rs/moq-net/src/link/push/{mod.rs,driver.rs,egress.rs,ingress.rs,handoff.rs,streams.rs,switch.rs}`, `rs/kixel-net/src/stream/driver.rs` (`Role::{vouch, say}`), and `drafts/draft-lcurley-kixel.md` `#push` on `main` when starting this quest.

- **Modular sans-IO crate split (`<= ~1,000` LOC each):**
  - **Publisher / egress state machine (`rattle/moq_push_egress`, matching `egress.rs`):**
    - Verify the peer's `Listen` grant covers the path before opening `0x32` `PUBLISH` (refuse locally with `RefuseCode::UNROUTABLE` if uncovered), carry `Compression::Deflate` tracks via `PUBLISH` `Flags` (`0x2 = Deflate`) forwarding compressed slices and declared `Inflated Size` verbatim across transit relays with zero re-encoding (matching [push-track-deflate.md](/quest/0.23/kixel-net/push-track-deflate.md)), and enforce that `Role::Client` sends no `Metadata` (`Role::say` returns `None`).
    - Strictly wait for `PUBLISH_OK` before opening any `0x30` Publish Group stream so a `PUBLISH_REFUSE` costs zero group bytes.
    - Apply initial `PUBLISH_OK` and subsequent `PUBLISH_UPDATE` `Tune` (`Subscriber Priority`, `Group Order`, `Max Delay`) to group selection, ranking `(priority::group(tune.priority, publisher_priority), in_group(key, order))` so untrusted publishers cannot starve higher-priority listener tracks, and expiry (`min(Max Delay, Publisher Max Age)` resetting stale superseded groups with `OLD`).
    - Enforce `UNREPORTED = 1024` backpressure on queued `PUBLISH_DROP` reports (for groups reset without reliable-reset header coverage), send `PUBLISH_END(opened)` plus FIN once the track finishes and every in-flight group stream ends, and complete cleanly only on the peer's acknowledging FIN (treating a premature peer FIN before `PUBLISH_END` as a cut/reset).
  - **Listener / ingress state machine (`rattle/moq_push_ingress`, matching `ingress.rs`, `driver.rs`):**
    - Enforce unique active `Publish ID` per link (reusing an active `Publish ID` closes the link with `CloseCode::PROTOCOL_VIOLATION`), check peer `Push` grant (`RefuseCode::UNAUTHORIZED`), and cut active pushes with `StreamError::Unauthorized` when live grant narrowing removes coverage.
    - Enforce relay-verified `Metadata` via `Role::vouch`: `Role::Relay` refuses any client-supplied `Metadata` (even empty) with `RefuseCode::UNAUTHORIZED` and attaches auth-derived `Metadata`; `Role::Mesh` and `Role::Client` accept/forward `Metadata`; malformed `Metadata` refuses only that push with `RefuseCode::INVALID_METADATA` without closing the link.
    - Scope `Minted = 1` `Publisher Identity` values per ingress link using a host-injected secret random per-link salt (`Salt::scope` semantics in `rs/moq-net/src/link/push/driver.rs`, since `core`/`alloc` Rattle has no randomness of its own: stable for that link's salt, unpredictable and isolated across links, keeping `Minted = 1` and leaving non-minted identities unchanged).
    - Drive clean track-end accounting via proven `Counted` (`rattle/moq_push_account`): accept `0x30` Publish Group streams only for accepted `Publish ID`s (stopping unknown/unaccepted streams with `CANCELLED`), enforce `inflated <= 32 MiB` and `wire_len <= deflateBound(inflated)` before admitting compressed frames (resetting the `Publish Group` stream with `WRONG_SIZE` on inflated-length mismatch without closing the link), ingest `PUBLISH_DROP` and `PUBLISH_END(count)` + FIN (rejecting trailing bytes after `PUBLISH_END` or EOF without `PUBLISH_END` as `PROTOCOL_VIOLATION`), finish the track once `counted.total() >= count`, and emit FIN only once the listener holds the complete track.
  - **Session, switch routing, and bounded `Limits` (`rattle/moq_push_session`, matching `driver.rs`, `streams.rs`, `switch.rs`):**
    - Enforce `Limits::publishes` (default `1024` inbound and `1024` outbound; excess refused with `RefuseCode::NO_CAPACITY`), `Limits::groups` (default `1024` inbound and `1024` outbound; excess sheds lowest-ranked stream with `TOO_FAR_BEHIND`), `Limits::bytes` (default `64 MiB` latest-group edge budget), the switch's superseded-group cache pool (`Switch::CAPACITY = 64 MiB`, `cache::DEFAULT_EXPIRY = 30s`), the per-link frame pre-allocation budget (`frame::Budget::DEFAULT = 16 MiB` ahead of received bytes), and listener accept `BACKLOG = 1024` (refusing excess with `NO_CAPACITY`).
    - Route incoming and local `PUBLISH` offers N:1 anycast through `rattle/kixel_node` (`poll_route` longest prefix / shortest route pinning `(Listener Identity, Listener Node ID)` per hop, never forwarding back over the ingress link, and never forwarding another peer's push over a non-forwarding edge or `Role::Client` link), keeping duplicate `(broadcast, track)` pushes separate and isolated from pull `Origin` caches.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across every push state-machine crate.
  - Prove no `0x30` Publish Group stream is emitted before `PUBLISH_OK`, active `Publish ID` uniqueness and release on every termination path (refuse, cut, finish, close), `Role::Relay` `Metadata` anti-spoofing (no client-supplied `Metadata` ever admitted), `Limits::{publishes, groups, bytes}`, superseded-group pool capacity, frame pre-allocation budget, and `BACKLOG` bounds with lowest-rank shedding, `Counted` track-end completeness, and sans-IO `progress` contracts distinguishing idle, transport write backpressure, peer wait, and stream-capacity wait.
- **Cross-check, docs, and MIR upload:**
  - Verify with bounded Rattle interpreter cases, translated Rust tests (debug, release, ASan, Miri), multi-hop `klaw` schedules (refused push sends zero groups, live `Tune` retunes and priority preemption, `Limits::publishes` refusal and `Limits::groups` lowest-rank shedding, live `Push`/`Listen` grant narrowing mid-push, `PUBLISH_DROP` + `PUBLISH_END` reorderings, `Role::Relay` client metadata rejection, `Minted` identity link scoping, and listener failover), and bidirectional wire interop against `rs/moq-net/src/link/push/*` (both Rattle publisher -> Rust listener and Rust publisher -> Rattle listener, and through a Rust relay).
  - Document the explicit trust boundary (Rattle proves 64-bit MIR only; `mir2rs`, `klaw`, ASan/Miri, and `rs/moq-net` interop remain tested only).
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none. Wire: none.

## Required

- [Implement sans-IO kixel-00-wip link control driver in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) - provides the sans-IO `kixel-00-wip` link control driver, `Grant` updates, `kixel_node` routing plane, and `0x30..=0x3f` stream dispatch
- [Implement Service::MoqPush wire codecs and bounded Counted group accounting in Rattle](/quest/0.24/rattle-kixel-push/moq-push-wire.md) - provides `PUBLISH`/`Answer`/`Tune`/`Report`/`Group` codecs and proven `Counted` group accounting

## Related

- [Port kixel-00-wip link control and Service::MoqPush (PUBLISH) to native Rattle](https://github.com/moq-dev/moq/issues/14679) - parent tracking issue (closed by this epic's `README.md`)
- [Push and listen from browsers over kixel-00-wip](/quest/0.23/kixel-net/js-kixel-push.md) - JS `Service::MoqPush` counterpart for future Scope #3 `snek js` parity
- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and IETF moq-transport](/quest/0.23/moq-publish.md) - N:1 anycast push design decisions and pull/push isolation rules
- [Support per-track Compression::Deflate on Service::MoqPush](/quest/0.23/kixel-net/push-track-deflate.md) - `0.23` `Service::MoqPush` `Deflate` flag, bounds, and verbatim forwarding contract preserved here

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
