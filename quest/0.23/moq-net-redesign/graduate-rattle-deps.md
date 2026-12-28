# [M] Graduate reusable Rattle data-plane and routing crates into moq

## Goal

Graduate the proven, reusable, version-agnostic Rattle crates from `kixel-ai/rattle2` into `moq-dev/moq`'s `rattle/` directory (**`rattle/slab_store`**, **`rattle/rangemap`**, **`rattle/kixel_route`**, **`rattle/kixel_relay`**, and **`rattle/kixel_node`**) plus a minimal clean **`rattle/moq_coding`** (leading-ones varint, bounded encode/decode helpers, `Timestamp`, and error codes, stripped of `0.22` `ietf::Version` / legacy model clutter), all passing `snek prove --check` on Linux (`x86_64` and `aarch64`) with content-addressed MIR objects uploaded to `https://mir.moq.dev`.

Non-goals:
- Graduating `0.22`'s superseded `moq_track`, `moq_session`, `moq_front`, `track_resume`, `moq_origin`, `moq_ietf_session`, or `slab`'s `0.22` `Cache` wrapper from `rattle2` (those belong to `0.22`'s broken model and are replaced by Wave 2–3 crates).
- Cutting `rs/kixel-net` or `rs/moq-net` over to generated Rattle code yet (stays in [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)).
- Changing any public Rust/JS/FFI API or wire format (`Public API: none. Wire: none.`).

## Plan

This quest absorbs the deleted `quest/0.24/rattle-kixel-push/graduate-kixel-route.md` and `quest/0.24/rattle-sansio-sessions/graduate-base-cores.md` into `0.23`, graduating ONLY the clean reusable foundations that both `moq-net-redesign` (`0.23`) and `rattle-kixel-push` (`0.24`) build on.

- **Exact crate closure (verified against `kixel-ai/rattle2` `snek.toml` files):**
  - `rattle/slab_store` (`deps = []`): zero-unsafe append-only `StreamSlab` + `SliceRef` with proven reader refcounts, slice bounds, and zero leaks.
  - `rattle/rangemap` (`deps = []`): proven range-map primitive (`before_mut`, range lookup/split/merge) reusable by `group_cache`, `fetch_coalesce`, and compat adapters.
  - `rattle/kixel_route` (`deps = ["kixel_net"]`): Agda-equivalent route algebra (`Claim`, `Route`, `Prefix`, `Order`, `MAX_HOPS = 32`).
  - `rattle/kixel_relay` (`deps = ["kio", "kixel_net", "kixel_route"]`): proven relay route selection and warm/drain tie-breaking.
  - `rattle/kixel_node` (`deps = ["kio", "kixel_net", "kixel_route", "kixel_relay"]`): proven route-table node + `outbox` + `goaway` liveness propagation.
  - `rattle/moq_coding` (`deps = ["kio", "kixel_net"]`): start from `rattle2`'s proven leading-ones varint, bounded slice reader/writer, `Timestamp`, and stream/session error codes, stripping `0.22`-only `ietf::Version` and legacy `ledger`/`object` types so Wave 2–3 core crates stay 100% IETF-free.
  - Preserve strict acyclic layering: `rattle/kixel_{route,relay,node}` MUST have zero dependency on `rattle/moq_*`.
- **Reconcile upstream drift against `moq` `main` before graduating:**
  - Compare `rattle2`'s `[oracle.files."moq.net"]` pins (`rs/kixel-net/src/route/{mod.rs,prefix.rs,reader.rs,relay.rs,node.rs,node/outbox.rs}`, `rs/kixel-net/src/goaway.rs`, and `rs/kixel-net/verify/route-algebra/*.agda`) against `moq` `main` via `git log`, and update `.rt` sources and proofs for any intervening commits (such as `route::Node` / `Attr` updates).
  - Replace `rattle2`-only `[oracle]` / `parity/` external-checkout pins with in-tree `sh/dispatch.sh` `rattle` scope triggers for `rs/kixel-net/src/route/**`, `rs/kixel-net/src/goaway.rs`, and `rs/kixel-net/verify/route-algebra/**`.
  - Keep committed `mir/` metadata text-only (`program.sha256`, `interface.txt`, `sources.sha256`); never commit `.mir.zst` blobs.
- **Permanent parity tests, trust boundary, and MIR upload:**
  - Migrate unique regression vectors from `rattle2` (`slab_store`, `rangemap`, `kixel_route`, `kixel_relay`, `kixel_node` cases and Agda vector checks) into permanent Rust parity tests under `moq` (comparing `rattle/kixel_{route,relay,node}` against `rs/kixel-net/src/route/*` and `rs/kixel-net/src/goaway.rs`, and testing `slab_store` under debug, release, ASan, and Miri).
  - Document the explicit trust boundary (Rattle proves 64-bit MIR `core`/`alloc` only; `mir2rs`, `rustc`, ASan/Miri, and Rust parity tests remain tested only).
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek upload --check`, clean-cache `snek fetch`, and `just ci` pass.

Public API: none. Wire: none.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Move kio, paths, and kixel_net Rattle foundation crates into moq](/quest/0.23/moq-auth-rattle/foundation-crates.md) - provides `snek.toml` and `rattle/{kio,paths,kixel_net}` that `kixel_{route,relay,node}` and `moq_coding` depend on

## Related

- [Implement sans-IO kixel-00-wip link control driver in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) - `0.24` consumer of graduated `rattle/kixel_node`
- [Implement lock-free SPMC LiveTrack, LiveDatagrams, and Timing track in Rattle](/quest/0.23/moq-net-redesign/live-track.md) - Wave 2 consumer of `rattle/slab_store`
- [Implement sharded GroupCache and FetchCoalescer with 1x backbone deduplication in Rattle](/quest/0.23/moq-net-redesign/group-cache.md) - Wave 2 consumer of `rattle/slab_store` and `rattle/rangemap`
- [Implement unified interned RouteNode, ScopeView, and HealthMonitor sidecar in Rattle](/quest/0.23/moq-net-redesign/route-node.md) - Wave 2 consumer of `rattle/kixel_{route,relay,node}`

## Hosts

- linux - proving graduated Rattle crates and uploading MIR with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
