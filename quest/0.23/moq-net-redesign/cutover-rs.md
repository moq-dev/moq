# [L] Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine

## Goal

Cut `rs/moq-net` over to the proven native Rattle engine (`rattle/{slab_store,rangemap,kixel_route,kixel_relay,kixel_node,moq_coding,live_track,live_datagrams,group_cache,fetch_coalesce,route_node,health_monitor,track_bridge,track_reader,moq_lite08*,kixel_moq,moq_wire_lite{,06,07},moq_wire_ietf*}`) via std-only zero-`build-dep` `build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package` for self-contained `crates.io` tarballs), split standalone wire crates (`rs/moq-wire-lite`, `rs/moq-wire-ietf`, and facade `rs/moq-wire`, absorbing deleted `moq-wire-crate.md`), preserve the public relative/absolute timestamp APIs with single-range `Subscription`, per-track `Compression::Deflate`, public `FetchHandler`, and the shipped `Service::MoqPush` (`rs/moq-net/src/link/push/*`), migrate all Rust workspace callers and active bindings, and **delete legacy pull `rs/moq-net/src/{model,lite,ietf}` (~200k+ non-test LOC)**.

Non-goals: cutting `@moq/net` (`js/net`) over (handled next in [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)), flipping `moq-relay`'s `[kixel]` default on (stays in [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md)), or migrating `moq-relay` auth onto `origin::Scope` (stays in [origin-scope/session.md](/quest/0.23/origin-scope/session.md)).

## Plan

This is the atomic Rust cutover in Wave 4. It requires the Wave 0 crate-graph cleanup `qmux-decouple-from-moq-net` so the new `rs/moq-net` and `rs/moq-wire*` crates land clean without `qmux` reverse edges.

- **Build integration & self-contained `crates.io` packaging (mirroring `moq-auth-rattle/rs-cutover.md`):**
  - Use std-only zero-`build-dep` `build.rs` invoking `snek rs emit` in Git checkouts (switching to `src/generated/` when `rattle_packaged` is set in published `.crate` tarballs or `docs.rs`, with `.gitignore` on `src/generated/`).
  - Split standalone published wire crates: `rs/moq-wire-lite` (`moq-lite-01..08` + `kixel-00` MoQ codecs), `rs/moq-wire-ietf` (`moq-transport` codecs), and `rs/moq-wire` facade (preserving `moq_net::version` without exposing `kixel-00-wip` in `moq_net::Version`, absorbing deleted `quest/0.23/moq-wire-crate.md`).
  - `rattle/lite07_cases/src/world.rt` shows what `moq_wire_lite06` and `moq_wire_lite07` need of their host: `moq_wire_lite06`'s `Hello` in front where the transport names no version, a bridge of its own for frame sizes alone (`Meta = 1`), and `flate2` for `Out::Inflate`. Call `resume` again by `deadline`, for the last groups of an older peer may be late, and mark `Closes` for local groups that end without a span. Act on what `Event::Ready` declares (the path with its token, role, and cost) and on the address of `Event::Goaway`. Port `rattle/lite07_cases/tests` along, and keep a test build of the last `0.22` `moq-net` as their other end once the in-tree one runs on Rattle.
  - **Required** before the legacy engine goes, as `moq_wire_lite06` and `moq_wire_lite07` don't have them: the Tracks Stream (`0x8`) of `moq-lite-07`, which `broadcast.tracks()` and `rs/moq-archive` use and which the adapter refuses with `NOT_SUPPORTED`, on the listing of `moq_lite08`; and the groups that `moq-lite-05` and `-06` send as datagrams (`rs/moq-net/src/lite/datagram.rs`).
  - Wire `snek rs materialize` into `rs/manual.just` / `.github/workflows/release-rs.yml` and verify every published crate passes `snek rs verify-package` (offline `cargo check` and `cargo test` with `snek` removed from `PATH` and an empty cache, well below `crates.io`'s 10 MiB limit).
  - Ensure Nix sandbox builds (`rs/Cargo.nix`, `nix/`) build cleanly offline, and update `sh/dispatch.sh` + `quest.toml` inputs so edits under `rattle/**` trigger `rs` tests and checks.
- **Public `rs/moq-net` API surface (`0.23` `phase = "breaking"`):**
  - Keep ergonomic async Rust wrappers (`Origin`, `Broadcast`, `Track`, `Group`, `Frame`, `Datagram`, `Timing`, `Client`, `Server`, `Session`, `FetchHandler`) thin over the `mir2rs`-generated Rattle core (no protocol logic duplicated in Rust!).
  - **Single-range `Subscription`:** Collapse `ranges: Vec<Range>` to a single range (`start`, `end`, `priority`, `order`, `max_delay`), keeping `Start::{Latest, Live { max_delay }, Time(u64), Oldest}` and `End::{None, Latest, BeforeLatest, Key(u64), BeforeKey(u64), Time(u64)}`.
  - **Group keys & `Prev`:** Expose `key: u64` (`start_ts`) and `prev: Prev::{First, Group(u64), Unknown}` (defaulting to automatic `First` / `Group(last_key)` on sequential `Track::Producer` writes, and explicit override `Prev::Unknown` for stateless on-demand encoders/transcribers).
  - **Group termination, unbounded group lifetime, and cache governor:** Enforce single-frame ceiling `32 MiB` with configurable per-group live sliding window (default `32 MiB`, `first_frame` front drop so long-running `moq_json::stream` single-group logs, Group `0` catalogs, and `0.22` `> 32 MiB` groups stay working for active live readers, while late joiners to a front-shed group observe `StreamError::Evicted` per `rs/moq-json/src/stream/mod.rs:24-25` rather than trying to inflate past a discarded DEFLATE prefix), support `Complete` (implicit snapshot end or explicit `end_ts`), non-evicting `Drop` (`bare FIN` `Incomplete` retained in `GroupCache` under normal budget/`max_age`, aligning with [group-finish-end.md](/quest/0.23/group-finish-end.md)), and `skip()`. Wire `rs/moq-relay/src/cache.rs`'s default memory `governor()` onto `GroupCache::{resize, used, charged, poll_charged}` and `moq_relay_cache_*` gauges.
  - **Public `FetchHandler` & deleting `_archive` hooks:** Expose `FetchHandler` pull cursor publicly and migrate `rs/moq-archive` and `rs/moq-transcode` onto it, deleting `moq-net/_archive` (`expire_at`, `store_group`, `store_through`, `FillGroups::frame_end`, `accept_bounded`).
  - **Preserve per-track `Compression::Deflate`:** Keep `Compression::None | Compression::Deflate` on `track::Info` and `moq-lite-08` (2026-12-28 maintainer decision) so `catalog.json`, `moq-json`, and `moq-stats` retain wire compression across `0.22` and `0.23` without changing JSON payloads (relays pass compressed group slices verbatim between compressed hops; host `flate2` inflates/deflates at API and compressed<->uncompressed bridge boundaries).
  - **Keep core IETF-free:** Never expose `ietf::Version` or IETF-only public API (`AGENTS.md`); keep `ext` internal/adapter-scoped unless an explicit proxy need exists.
  - **Host duties of `moq_wire_ietf`:** Call `Pull::give_up` for what `Pull::waiting` still names after a few seconds, since a `moq-transport` peer may end a subscription without saying how many streams it had. Serve track discovery with `Pull::list` and `Engine::{listed, unlisted, list_failed}`. Decide whether to carry `NEW_GROUP_REQUEST` and `DYNAMIC_GROUPS`, which the shipped relay forwards and the adapter neither advertises nor accepts, because the core has no way to ask a publisher for a group.
- **Preserve shipped `Service::MoqPush` (`rs/moq-net/src/link/push/*`) in `0.23`:**
  - Keep `rs/moq-net/src/link/push/{mod,driver,egress,ingress,handoff,streams,switch,account}.rs` working in `0.23` (ahead of `0.24`'s [rattle-kixel-push](/quest/0.24/rattle-kixel-push/README.md) Rattle port, unblocking `0.23`'s [moq-publish.md](/quest/0.23/moq-publish.md) and [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md)): preserve/move the `lite::push` wire codec (`0x30`/`0x32` `PUBLISH`, `Answer`, `Tune`, `Report`) into `rs/moq-wire-lite` and adapt `link/push`'s `GroupWriter`/`FrameIngest` calls onto `moq-wire-lite` and the new `LiveTrack` / `Group` handles before deleting legacy `rs/moq-net/src/lite/`.
  - Keep `rs/moq-net/tests/integration/push` green throughout the cutover.
- **Migrate workspace callers & delete legacy pull `rs/moq-net`:**
  - Update workspace crates (`rs/moq-relay`, `rs/moq-tokio`, `rs/moq-uring`, `rs/moq-mux`, `rs/moq-archive`, `rs/moq-hls`, `rs/moq-transcode`, `rs/moq-json`, `rs/hang`, `rs/moq-cli`, `rs/moq-ffi` + active `py/`, `cpp/`, `c/` wrappers, `rs/libmoq`, `rs/moq-bench`, `rs/moq-net-tests`, `rs/moq-interop`).
  - Delete legacy pull `rs/moq-net/src/{model,lite,ietf}` (including `model/front.rs`, whose refusals wait per track and never reach the router, so report each `UNROUTABLE` answer to `RouteNode::refused`, which tells other relays that this one has no way; `model/resume/`, `model/track/miss.rs`, `model/track/flight.rs`, `model/pace.rs`, `lite/ietf.rs`, `OriginState::RouteTable`, `OwnClaims`, and pre-`0.22.4` `Stall` / `Dominators` / relative-Unix-path shims) and obsolete `rs/moq-net/verify/*.tla` models.
  - **Folded legacy-engine issues closed at cutover (decided 2026-12-28, maintainer, `/quest-import`):**
    - ✅ `#14710` (`capacity = 0` warm-relay `SUBSCRIBE_DROP(0..1)` -> late `Insert(0)` -> `Fetch 0` hang): closed when legacy `rs/moq-net/src/model/track/miss.rs` is deleted; `a_late_group_is_fetched_without_a_cache` in [`rattle/bridge_cases`](/rattle/README.md) covers this scenario (rejected: patching legacy `0.22` `model/track/miss.rs` specifically for `#14710`).
    - ✅ `#14711` (`moq-lite-06` relay copy fed only past the track's end `700..=700` never asks for lower groups `175..176`): closed when legacy `rs/moq-net/src/model/track/miss.rs` is deleted (with legacy `js/net/src/track.ts` deleted next in [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)); pin `#14711`'s `a_copy_fed_only_past_the_end_still_asks_for_what_is_below` integration test in `rs/moq-net/tests/integration/finished_copy_history.rs` across `moq-lite-05`+ and `moq-transport` (rejected: patching legacy `0.22` `model/track/miss.rs` + `js/net/src/track.ts`).
    - ✅ `#14738` (relayed finished-track read with persistent retryable `Internal` refusal ending as gap after >=1 delivered group vs aborting after 0 groups): closed when legacy `rs/moq-net/src/model/front.rs` and `rs/moq-net/src/model/resume/` are deleted; require a direct + relayed finished-track persistent retryable `Internal` refusal regression test proving the reader fails consistently regardless of whether any group was already delivered, honoring `#13487` (`Fill::refuse_groups`, `rs/moq-net/src/model/track/fill.rs:1659-1667`), while damaged archive objects stay final `MalformedTrack` gaps per `#14734` (rejected: reversing `#13487` to skip as a gap in both cases; patching legacy `0.22` `model/front.rs` + `model/resume/reader.rs` + `js/net`).
  - Keep `rs/moq-net/tests/integration/` (including `push`, `startup_rtts.rs`, `fault_schedules`, failover, auth, `moq-archive` replay, `moq-json` streaming logs including `Start::Position(G, k)` failover continuing cleanly on a front-shed compressed group when `k >= first_frame` and returning `Evicted` when `k < first_frame` or for a late joiner missing frames `0..first_frame`, and wire-compat tests) green on the new engine, migrating unique regression coverage from `vectors/cache-oracle/` into the slim oracle where applicable and retiring `0.22`-only `Hole::Old` / `capacity=0` paradox vectors.
- **Verification & performance check:**
  - Mark PR title `!` and document every breaking API change and migration step in PR `## Impact` (for `MIGRATE.md` at release cut).
  - Document the proven-vs-tested trust boundary in `rs/moq-net/README.md`, `rs/moq-wire/README.md`, and `doc/lib/rs/moq-net.md`.
  - Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just ci`, `just test interop --all`, `just test wire-compat`, `rs/moq-net/tests/integration/push`, a before/after **single-reader front** benchmark against the pre-redesign engine (preventing `#13050`-style 1-reader regressions before deleting legacy code), and multi-worker relay benchmarks (`just bench-relay` / `just bench-profile instructions`) verifying lower instructions/frame and elimination of track-lock contention.
  - Move `rattle/live_cases/benches/fanout.rs` into `rs/moq-net`'s benchmarks, which Nightly times, and drop its entry in `sh/gh/test-inventory.allow`.

Public API: breaking across `rs/moq-net`, new `rs/moq-wire-{lite,ietf}` / `rs/moq-wire`, `rs/moq-ffi` + active bindings (`py/`, `cpp/`, `c/`), and workspace crates (single-range `Subscription`, `Prev`, `FetchHandler` replacing `_archive`, preserving per-track `Compression::Deflate` and `link::push`). Wire: activates redesigned `moq-lite-08-wip` and `kixel-00-wip` (`0x20..0x2F`) in Rust while preserving `moq-lite-01..07`, `Service::MoqPush`, and `moq-transport`.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Closes

- [#14710](https://github.com/moq-dev/moq/issues/14710)
- [#14711](https://github.com/moq-dev/moq/issues/14711)
- [#14738](https://github.com/moq-dev/moq/issues/14738)

## Related

- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - JS counterpart following this Rust cutover
- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - flips `[kixel]` default on and deletes `#13406` `KNOWN` after cutover
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - explicit curated crate root exports
- [Retire private features that cross crate boundaries](/quest/0.23/retire-private-cross-crate-features.md) - `_archive` already eliminated here by public `FetchHandler`

## Hosts

- linux - `snek prove --check`, `snek rs verify-package`, `just ci`, and relay benchmarks run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
