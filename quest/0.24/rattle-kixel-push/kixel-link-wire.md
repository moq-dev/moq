# [M] Implement kixel-00-wip link control and Metadata codecs in Rattle

## Goal

Implement modular `#![never_panics]`, `#![total]`, memory-bounded Rattle wire codecs (`<= ~1,000` LOC per crate, e.g. `rattle/kixel_link_wire`, split into focused helper crates such as `rattle/kixel_metadata` or `rattle/kixel_route_wire` as needed) directly in `moq-dev/moq` for `kixel-00-wip` link control messages (`SETUP`, `AUTH`, `AUTH_OK`, `AUTH_ERROR`, `ROUTE` stream header and messages, and `GOAWAY`, excluding `PROBE` `0x4`) and relay-verified `Metadata`, proven in 64-bit Rattle MIR with bidirectional Rust parity tests against `rs/kixel-net/src/wire/*`, `rs/kixel-net/src/stream/metadata.rs`, and `drafts/draft-lcurley-kixel.md`.

Non-goals:
- Implementing `PROBE` (`0x4`) message codecs or probe state machines (`PROBE` is explicitly excluded from the initial link control scope; `SETUP` still decodes/skips parameter `0x7` per wire rules without implementing `0x4` streams).
- Implementing `Service::Stream` (`DIAL`/`ACCEPT`/`REFUSE`) or `Service::Datagram` (`DIAL_DATAGRAM`) codecs, or the stateful link driver (handled by [kixel-link-driver.md](/quest/0.24/rattle-kixel-push/kixel-link-driver.md)).
- Cutting `rs/kixel-net` over to the generated Rattle codec or changing the wire format (`Public API: none. Wire: none.`).

## Plan

Runs in parallel with [graduate-kixel-route.md](/quest/0.24/rattle-kixel-push/graduate-kixel-route.md), depending only on the foundation crates (`rattle/{kio,paths,kixel_net}`) established by [moq-auth-rattle](/quest/0.24/moq-auth-rattle/README.md).

- **Modular codec crate layout (`<= ~1,000` LOC each):**
  - Build `rattle/kixel_link_wire` (splitting `rattle/kixel_metadata` and/or `rattle/kixel_route_wire` if a single crate approaches ~1,000 LOC) on top of `rattle/{kio,paths,kixel_net}`, keeping zero dependency on `rattle/moq_*` crates.
  - **Framing and primitives (`rs/kixel-net/src/wire/mod.rs`):** leading-ones varint (`MAX_VARINT = 9`), `MAX_MESSAGE = 65_535`, stream-type constants (`SETUP = 0x1`, `AUTH = 0x2`, `ROUTE = 0x3`, `GOAWAY = 0x5`, recognizing `0x4` as excluded `PROBE` so the driver can refuse it with `NOT_SUPPORTED`), typed vs untyped message framing (`Message::TYPED`), bounded `count(min)` checks (never allocating more than the message holds), and exact-length trailing-byte rejection (`finish()`).
  - **`SETUP` (`rs/kixel-net/src/wire/setup.rs`, `drafts/draft-lcurley-kixel.md` `#setup`):** parameter table (`NODE = 0x1` non-zero `NodeId`, `PATH = 0x2` RFC 3986 `path-abempty` + optional `?query` `valid_target` check, `COST = 0x3` non-zero clamped to `route::MAX_COST = (1 << 62) - 1`, `PRIORITY = 0x4` wire byte `priority ^ 0x80` with `128` neutral, `CREDENTIAL = 0x5` non-empty bytes, `SERVICES = 0x6` service IDs ignoring unknown IDs, `PROBE = 0x7` parsed/defaulted without enabling `0x4` streams, `IMPLEMENTATION = 0x8` `1..=1024` UTF-8 bytes), rejecting duplicate parameter IDs (known or unknown) and ignoring unknown parameter IDs per `#growth`.
  - **`AUTH` (`rs/kixel-net/src/wire/auth.rs`, `drafts/draft-lcurley-kixel.md` `#auth-message`):** untyped `Auth` (empty body = connection credential) and typed `AuthReply` (`OK = 0x0` with all six `Prefixes` sets: `publish`, `subscribe`, `dial`, `accept`, `push`, `listen`, plus `expires` where `0` = none and `1..=(2^53 - 1)` ms; `ERROR = 0x1` with 32-bit `code` and `reason` up to `MAX_REASON = 8192` bytes).
  - **`ROUTE` stream (`rs/kixel-net/src/wire/route.rs`, `drafts/draft-lcurley-kixel.md` `#route-messages`):** `Header { service, routing }` (returning `None` for unknown service IDs), `CLAIM_START` (`0x0`), `CLAIM_END` (`0x1`), `CLAIM_UPDATE` (`0x2`), `CLAIM_FLOOR` (`0x3`), `SYNCED` (`0x4`), `CLAIM_REQUEST` (`0x5`, enforcing `MAX_PREFIXES = 1024`, `MAX_PREFIX_BYTES = 32_768`, and `prefix_size`), `CLAIM_OK` (`0x6`), `ROUTE` (`0x7`, `1..=MAX_HOPS` = `32`, `marked` allowed only on hop 0, flags `ROUTE_MARKED = 0x1` | `DRAINING = 0x2`), `ROUTE_END` (`0x8`), `DEAD` (`0x9`, unmarked session nodes), `Claim` flags (`UNAVAILABLE = 0x1`, `DRAINING = 0x2`, `CLAIM_MARKED = 0x4`, `above <= path.parts().count()`, `chain.len() < MAX_HOPS`), and shared target-node encoding (`encode_target`/`decode_target`, `0` = any).
  - **`GOAWAY` (`rs/kixel-net/src/wire/control.rs`, `rs/kixel-net/src/goaway.rs`):** `uri` (`<= MAX_URI = 8192` UTF-8 bytes) and `timeout` (`0` = none, else `ms + 1` saturating at `u64::MAX`).
  - **`Metadata` (`rs/kixel-net/src/stream/metadata.rs`, `drafts/draft-lcurley-kixel.md` `#metadata`):** trailing `Metadata Count` (`0` = absent `None`, `entries + 1` = present `Some(Metadata)`, distinguishing absent from empty), `MAX_ENTRIES = 64`, `MAX_BYTES = 4096` combined UTF-8 key+value bytes, non-empty distinct keys, no control characters, returning a distinct `InvalidMetadata` error so malformed metadata refuses only its `PUBLISH` without terminating the link.
  - Re-verify all wire files in `rs/kixel-net/src/wire/*`, `rs/kixel-net/src/stream/metadata.rs`, and `drafts/draft-lcurley-kixel.md` on `main` when starting this quest so any `0.23` `kixel-00-wip` refinements are matched exactly.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across every codec and validator function.
  - Prove strict input/allocation bounds (`<= MAX_MESSAGE`, `<= MAX_ENTRIES`, `<= MAX_BYTES`, `<= MAX_PREFIXES`, `<= MAX_PREFIX_BYTES`, `<= MAX_HOPS`, `<= MAX_URI`, `<= MAX_REASON`) and encode-decode round-trip / canonical-length invariants for every valid control message and `Metadata` value.
- **Parity tests, docs, and MIR upload:**
  - Add permanent bidirectional Rust parity tests against `rs/kixel-net/src/wire/*` and `rs/kixel-net/src/stream/metadata.rs` (encode in Rattle -> decode in `rs/kixel-net`, encode in `rs/kixel-net` -> decode in Rattle, plus malformed/boundary rejection parity for duplicate `SETUP` params, unknown params/services, invalid flags, `above > parts`, `NodeId(0)`, `Expires >= 2^53`, trailing bytes, and `Metadata` limits/control chars).
  - Document the explicit trust boundary (Rattle proves 64-bit MIR only; `mir2rs`, ASan/Miri, and `rs/kixel-net` parity tests remain tested only).
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none. Wire: none.

## Related

- [Port kixel-00-wip link control and Service::MoqPush (PUBLISH) to native Rattle](https://github.com/moq-dev/moq/issues/14679) - parent tracking issue (closed by this epic's `README.md`)
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - prerequisite providing `rattle/{kio,paths,kixel_net}` (inherited from this epic's `README.md`)
- [Implement sans-IO kixel-00-wip link control driver in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) - builds the link driver on top of these codecs
- [Implement Service::MoqPush wire codecs and bounded Counted group accounting in Rattle](/quest/0.24/rattle-kixel-push/moq-push-wire.md) - reuses `Metadata` and varint/target helpers from this quest

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
