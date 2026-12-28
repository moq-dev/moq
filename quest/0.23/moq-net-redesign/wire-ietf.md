# [M] Implement isolated moq-transport adapter with opaque ext property proxying

## Goal

Implement a strictly isolated **`moq-transport` (IETF)** wire adapter (~4–5k LOC total, modular `#![never_panics]` `#![total]` sans-IO Rattle crates under `rattle/moq_wire_ietf*`) supporting **both clients and relay edges** (Draft-22 and Draft-23 primary, plus basic Draft-18 and Draft-20 compatibility), translating MOQT namespaces, `SUBSCRIBE`, `FETCH`, `TRACK_STATUS`, `PUBLISH`, dense subgroups, and datagrams onto the redesigned core AND packing/unpacking MOQT Track and Object Properties (such as LOC) into core's optional opaque `ext` field so `kixel-00` relays proxy them end-to-end with **zero IETF types leaking into core `moq-net`**.

Non-goals: adding any public Rust/JS/FFI API for IETF-only features (`AGENTS.md`), implementing IETF wire `Flate` compression in core, re-adding `moq-cluster`, or exposing sparse object IDs / `ietf::Version` / `group::state::Relay` inside core crates.

## Plan

Runs in Wave 3 in parallel with [wire-lite08.md](/quest/0.23/moq-net-redesign/wire-lite08.md) and [wire-lite07-compat.md](/quest/0.23/moq-net-redesign/wire-lite07-compat.md).

- **Draft coverage & modularity (`<= ~1,000–1,200` LOC per crate):**
  - Split cleanly into focused crates (e.g., `rattle/moq_ietf_wire` codecs, `rattle/moq_ietf_namespaces` namespace/auth-token mapping, `rattle/moq_ietf_session` client + relay edge driver).
  - **Primary:** MOQT Draft-22 and Draft-23 (current interop targets).
  - **Basic compat:** MOQT Draft-18 and Draft-20 (control stream + subgroup/fetch/datagram compat without bloating core).
  - Keep `moq-transport` support working symmetrically for BOTH our clients (connecting to third-party IETF relays) AND our relay edges (accepting third-party IETF publishers and subscribers).
- **Opaque `ext` property proxying with adapter-level draft tag (replaces 448 LOC of `lite/ietf.rs` and 12-field `group::state::Relay`/`Wire`):**
  - **Track Properties -> `TrackInfo.ext` (starts with `source_draft` varint inside `moq_wire_ietf`'s envelope):** Core `moq-net` still treats `TrackInfo.ext` (`<= 4 KiB`) as opaque bytes and knows zero MOQT draft IDs. Inside `moq_wire_ietf`, `TrackInfo.ext` ALWAYS begins with a varint identifying the source MOQT draft that serialized those Track Properties and every `Frame.ext` on that track (matching `rs/moq-net/src/model/object.rs:49-54` and `TRACK_PROPERTIES.Version`), followed by the bounded Track Properties bytes. On egress to a MOQT subscriber, `moq_wire_ietf` reads `source_draft`: when `source_draft == egress_draft`, it forwards Track and Object Properties verbatim; when bridging across different MOQT drafts (for example Draft-18 publisher -> `kixel-00` relay -> Draft-23 subscriber), it explicitly translates known portable properties or drops untranslatable draft-specific properties rather than emitting mismatched wire bytes!
  - **Object Properties -> `Frame.ext` / datagram `ext`:** Pack MOQT Object Properties (e.g., LOC capture timestamp / video frame marking / audio level) into `Frame.ext = Some(slice_ref)` on group ingress (billed to the group's byte budget in `StreamSlab`) and into `live_datagrams`' optional opaque `ext: Option<SliceRef>` on datagram ingress; unpack them onto outbound MOQT subgroup/fetch/datagram objects on egress according to `TrackInfo.ext`'s `source_draft`.
  - Because `moq-lite-08` and `kixel-00` carry `ext` behind a 1-bit `has_ext` flag on both `GROUP` headers and datagram frames (`type 0x0 = plain, 0x1 = has_ext`), an IETF publisher -> `kixel-00` relay mesh -> IETF subscriber proxies Track and Object Properties end-to-end (for both groups and datagrams) safely across matching and mismatched drafts while native MoQ tracks pay 0 bytes and core crates never parse a single MOQT property ID!
- **Mapping MOQT onto redesigned core:**
  - **Group keys & `Prev`:** Map dense MOQT `Group ID` (or `ID_TIMESCALE` timestamp when present) -> `key: u64`; set `Prev::Group(id - 1)` / `Prev::First` when dense sequential IDs are active and `Prev::Unknown` when sparse/timestamp-based or unproven.
  - **Sparse object-ID gaps:** Handle sparse MOQT object-ID gaps / `EndOfGroup` / `ObjectDoesNotExist` strictly inside the `moq_wire_ietf` edge adapter (never adding sparse frame indices or `group::state::Wire` into `LiveTrack` or `GroupCache`).
  - **Namespaces & auth tokens:** Map `PUBLISH_NAMESPACE` / `SUBSCRIBE_NAMESPACE` into `rattle/route_node` (respecting `ScopeView` permits) and keep MOQT per-request `AUTHORIZATION TOKEN` handling strictly inside the IETF adapter.
  - **`SUBSCRIBE` / `FETCH` / `TRACK_STATUS`:** Map MOQT `SUBSCRIBE` -> `TrackReader` / `TrackBridge`, MOQT `FETCH` -> `GroupCache` + `FetchCoalescer`, `TRACK_STATUS` -> `FETCH(max_groups = 0)` (`TrackInfo` + `largest`).
- **MIR proofs & interop tests:**
  - Prove `#![never_panics]`, `#![total]`, bounded control/subgroup/property buffers (`TrackInfo.ext <= 4 KiB`, `Frame.ext` within group budget), linear stream lifecycles, and active `ScopeView` permit checks in 64-bit Rattle MIR.
  - Verify against existing `rs/moq-net` IETF test vectors and third-party interop fixtures: Draft-18/20/22/23 client <-> server, IETF publisher -> `kixel-00` relay -> IETF subscriber end-to-end Track/Object Property proxying via `ext` for both groups and datagrams (both same-draft verbatim and cross-draft Draft-18 -> Draft-23 translate/drop safety), IETF <-> `moq-lite-08` cross-protocol pub/sub, and bounded malformed-input rejection.
  - Document the proven-vs-tested trust boundary, run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR to `https://mir.moq.dev` via `snek upload`, and pass `snek upload --check` and `just ci`.

Public API: none. Wire: preserves `moq-transport` Draft-18/20/22/23 client and relay edge interoperability with end-to-end property proxying via opaque `ext`.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Implement single-writer TrackBridge failover, TrackReader composer, and slim oracle in Rattle](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md) - provides the redesigned core engine with optional opaque `ext`

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - wires `moq_wire_ietf` into `rs/moq-net` / `rs/moq-wire-ietf`

## Hosts

- linux - proving `rattle/moq_wire_ietf*` crates with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
