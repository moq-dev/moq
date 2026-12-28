# [L] Move wire protocols and sessions out of moq-net into moq-wire

## Goal

With `rs/kixel-net` already owning the media-agnostic primitives (`Path`, `Identity`, `Prefixes`, `transport` traits, `auth`, `goaway`, `probe`) and the `route/` router below `moq-net`, keep `moq-net` as the transport-agnostic pub/sub data model (`origin`, `broadcast`, `track`, `group`, `frame`, `announce`, `cache`, `time`, `bandwidth`, `stats`, plus re-exports of `kixel-net`'s core types) and move the MoQ wire/session engines (`lite/`, `ietf/`, wire routing adapters, `Client`, `Server`, `Driver`, `Session`) up into a new `moq-wire` crate depended on by `moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, and `libmoq`. Judge the split by a measured before/after comparison of selected tests, actual rebuilt libraries, and warm incremental CPU and wall time for equivalent Lite and IETF edits. Media/mux/gateway crates keep their `moq-net` model imports and `moq-tokio`/`moq-uring` re-export session types so application callers need not add `moq-wire` directly.

Non-goals: forcing application users of `moq-tokio` to import a third crate; duplicating `kixel-net`'s `route/` or `goaway` types back into `moq-wire`; changing wire behavior or runtime semantics; delaying the `0.22.0` cut (this quest requires the `0.22.0` release cut, so it runs after `0.22.0`).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- `moq-net` split: ✅ keep `moq-net` as the data model and move wire/session (`lite/`, `ietf/`, wire routing adapters, `Client`, `Server`, `Driver`, `Session`) up into `moq-wire` behind `moq-tokio` and `moq-uring` (rejected: extracting `moq-api` below `moq-net` with re-exports; 5-crate split `model`/`lite`/`ietf`/`route`/`moq-net`; keeping `moq-net` as one crate).

Decided 2026-12-06 (maintainer, `/quest-plan` on [kixel-net](/quest/0.23/kixel-net/README.md)): ✅ supersedes the `route::Node`, `transport`, `auth`, and `goaway` placement above. `rs/kixel-net` owns `Path`, `Identity`, `Prefixes`, `transport`, `auth`, `goaway`, `probe`, and `route/` below `moq-net` (with re-exports in `moq-net`). This quest moves only the MoQ wire/session engines (`lite/`, `ietf/`, `Client`, `Server`, `Driver`, `Session`, `discovery.rs`, and wire `coding/`) up out of `moq-net`.

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU): ✅ split the wire engines into separate **`rs/moq-wire-lite`** and **`rs/moq-wire-ietf`** crates beneath `rs/moq-wire` (session/negotiation facade), with shared wire codecs (`coding/`) and shared relay/property validation (`fits`, cross-protocol object checks) placed in a shared layer below both engines (`moq-net` or a tiny `moq-wire-common` crate) so neither engine depends on the other or on the facade (zero dependency cycle), and routine `moq-lite` edits never recompile or retest the low-priority IETF compatibility layer (rejected: keeping `lite/` and `ietf/` in one `moq-wire` crate). Use fresh crate names (`moq-wire-lite` / `moq-wire-ietf`, or verify crates.io version headroom if reusing `moq-lite`, since pre-rename `moq-net` previously published under `moq-lite`). This yields a clean acyclic stack (`kixel-net` -> `moq-net` [-> `moq-wire-common`] -> `moq-wire-lite` / `moq-wire-ietf` -> `moq-wire`).

Decided 2026-12-25 (maintainer, [retire private cross-crate features](/quest/0.23/retire-private-cross-crate-features.md)): ✅ no published crate relies on another's `_` feature, so the wire-metadata hook is documented public API (rejected: the `#[doc(hidden)]` `_wire` feature this quest first planned).

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ keep all published wire versions intact (never break or drop published `moq-lite` or `moq-transport` versions, codified in `AGENTS.md`; deleted `quest/0.23/js-drop-legacy-lite.md`), keep `origin::RouteTable` / `lite06_churn` for legacy hop-chain peers, AND spike purging IETF-specific types and helpers (`crate::ietf::Version`, `TrackProperties`, `object::Fields`, `timestamp_object_id`) out of `moq-net::model` behind an opaque wire-metadata slot / adapter hook so `moq-wire-ietf` is a pure edge adapter, evaluating after implementation (rebuilt crates, complexity, and allocation/CPU impact) whether the purge is a clear net improvement before keeping it (rejected: dropping legacy wire versions; committing without post-implementation evaluation).

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ sequence `moq-wire-crate` cleanly AFTER `drop-no-async-feature`, `drop-unsafe-feature`, `delete-post-022-rolling-shims`, `origin-scope/session`, and `qmux-decouple-from-moq-net` so the wire extraction moves clean post-cleanup code once, and keep the split minimal (2–3 crates: avoid needless crate proliferation and ensure `moq-net` exposes **zero** IETF-only public API types or methods per `AGENTS.md`).

Baseline (2026-12-19, `origin/main` `6b7e4e562d`, measured on `azure-arm`):

- Reproduce the selector baseline from the repository root with
  `nix develop --command python - <<'PY'` and the following body. It imports
  `SelectTest` from `sh/rs/select.test.py`, calls
  `SelectTest().selected(path, action="test")`, and takes the union of
  `tested(call)` over `test_calls(calls)`:

  ```python
  import importlib.util
  from pathlib import Path
  spec = importlib.util.spec_from_file_location("select", Path("sh/rs/select.test.py"))
  select = importlib.util.module_from_spec(spec)
  spec.loader.exec_module(select)
  def selected(path):
      calls = select.SelectTest().selected(path, action="test")
      packages = set()
      for call in select.test_calls(calls):
          packages |= select.tested(call)
      print(path, sorted(packages))

  selected("rs/moq-net/src/lite/publisher.rs")
  selected("rs/moq-net/src/ietf/publisher.rs")
  for crate in ("moq-tokio", "moq-uring", "moq-relay", "moq-cli", "moq-ffi", "libmoq"):
      selected(f"rs/{crate}/src/lib.rs")
  ```

- The Lite publisher edit selects 29 test packages, namely `hang`, `libmoq`,
  `moq-android-test`, `moq-archive`, `moq-audio`, `moq-auth`, `moq-bench`,
  `moq-boy`, `moq-cli`, `moq-e2ee`, `moq-ffi`, `moq-gst`, `moq-hls`,
  `moq-interop`, `moq-json`, `moq-mux`, `moq-net`, `moq-net-tests`,
  `moq-relay`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-stats`, `moq-tokio`,
  `moq-transcode`, `moq-uring`, `moq-video`, `moq-webrtc`, and `qmux`.
  Each of the six library seeds is printed separately by the reproduction
  script, and their union matches the Lite set. An IETF publisher edit
  (`rs/moq-net/src/ietf/publisher.rs`) also selects the same 29 packages, so
  neither engine is isolated in the current crate.

- `nix develop --command cargo metadata --locked --format-version 1` followed
  by a graph walk over `resolve.nodes` reaches 30 workspace libraries through
  normal and build dependencies and 33 when dev dependencies are included.
  The six seeds are `moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`,
  `moq-ffi`, and `libmoq`. This is the cargo reachability cross-check for the
  selector result, not a replacement for selected tests.

- Warm incremental `cargo check --workspace --lib -q` after touching each
  publisher was measured through the same `mbx`-backed harness used for the
  post-split comparison, with `resource.getrusage(RUSAGE_CHILDREN)` around the
  child command so compiler subprocesses are included. Lite was 1.053 s wall and
  1.502 s CPU. IETF was 1.052 s wall and 1.514 s CPU. The
  verbose Lite run rebuilt these workspace libraries: `moq-net`, `moq-json`,
  `qmux`, `moq-uring`, `moq-auth`, `moq-archive`, `moq-e2ee`, `hang`,
  `moq-stats`, `moq-tokio`, `moq-mux`, `moq-relay`, `moq-audio`, `moq-video`,
  `moq-rtsp`, `moq-srt`, `moq-gst`, `moq-hls`, `moq-webrtc`, `moq-rtmp`,
  `libmoq`, `moq-transcode`, and `moq-ffi` (23 libraries). The post-split
  comparison must report this same list shape as actual rebuilt libraries,
  plus warm CPU and wall time, for equivalent Lite and IETF publisher-file
  touches.

- Audit of every wire-engine reference under `rs/moq-net/src/model/` and `rs/moq-net/src/lite/` found the
  shared references that must be decoupled without introducing a cycle or coupling between wire engines:
  - In `model/`: `object.rs:54` stores `crate::ietf::Version`; `track.rs:452`
    returns it; `group.rs` calls `crate::ietf::object::timestamp_object_id` at
    lines 1287, 1313, 2218, and 5365, stores `Option<crate::ietf::Version>` at
    5151, returns it at 5999, and has the explanatory `ietf::publisher` comment at
    3704.
  - In `lite/` (the `lite-07` `ietf` relay pass-through extension): `lite/track.rs:136`
    uses `Option<crate::ietf::Version>`, `lite/ietf.rs:23,135,142,192` uses
    `ietf::object::{MAX_BLOCK, check}` and `ietf::properties::MAX_FORWARDED_BYTES`,
    and `lite/publisher.rs:2378,3522` calls `ietf::flate::{egress, egress_object}`.
  - Tests additionally reference Lite in `model/track/test/fills.rs`
    (`SubscribeResponse`, `Version`) and `model/track/demand/tests/fold_model.rs:65`
    (`scheduled`), and IETF in `model/track/test/{writes,live_joins}.rs`,
    `model/resume/test.rs:7532`, and `model/group/test.rs:336`.
  Replace the IETF-typed slots in `model/object.rs`, `model/track.rs`, and `model/group.rs`
  with an opaque, version-agnostic wire-metadata slot exposed across crates as
  documented public API so `moq-net::model` carries zero IETF types.
  Place the shared cross-protocol relay helpers (`ietf` draft version tag,
  `timestamp_object_id`, `object::{MAX_BLOCK, check}`, `properties::MAX_FORWARDED_BYTES`,
  and `flate::{egress, egress_object}`) strictly in `rs/moq-wire-common` below BOTH
  `moq-wire-lite` and `moq-wire-ietf` (never in `moq-wire-ietf`, so `moq-wire-lite`
  never depends on `moq-wire-ietf` and IETF edits never rebuild or retest Lite).
  Move engine-specific tests into their engine crates. Evaluate after implementation
  whether the opaque slot simplifies `moq-net::model` without measurable allocation or
  CPU overhead before keeping it.

- ~25 workspace crates (`hang`, `moq-mux`, `moq-video`, `moq-audio`, `moq-transcode`, `moq-hls`, `moq-archive`, `moq-json`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-webrtc`, `moq-gst`, `moq-bench`, `moq-boy`, `qmux`, etc.) depend on `moq-net` in production code for the data model (`origin`, `broadcast`, `track`, `group`, `frame`, `announce`, `time`, `bandwidth`, `Error`, `varint`).
- `route::Node`, `transport`, `auth`, and `goaway` now live in `kixel-net` below `moq-net` (per the 2026-12-06 decision above), while `moq-net` keeps the MoQ data model and any routing interface and `moq-wire` takes the MoQ wire-protocol engines (`lite/`, `ietf/`) and session drivers (no reverse dependency).
- Only ~6 crates (`moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, `libmoq`) drive wire sessions (`Client`, `Server`, `Driver`, `Session`) in production.
- [moq-dev/moq#10872](https://github.com/moq-dev/moq/pull/10872) moved `moq-net`'s inline tests into their own files beside their modules, so the move carries each module's test files with it. The white-box suites (such as `ietf/publisher/serve_tests.rs` and `lite/subscriber/tests.rs`) stay in-crate and move with the wire code.

Approach:

1. Put shared wire `coding/` and cross-protocol property/object validation (`fits`, etc.) below both protocol engines (in `moq-net` or a shared `rs/moq-wire-common` crate) so there is zero cycle between the lite and IETF engines; create `rs/moq-wire-lite` (`lite/` engine and its white-box tests), `rs/moq-wire-ietf` (`ietf/` compat engine and its white-box tests), and `rs/moq-wire` (`Client`, `Server`, `Session`, `Driver`, `discovery.rs`, and version negotiation over both engines), all published on crates.io in lockstep with `moq-net` via `release-plz` (confirming no crates.io version collision on any crate name). Leave `route/`, `transport`, `auth`, and `goaway` in `kixel-net` (re-exported by `moq-net`).
2. Keep `moq-net` as the data-model and routing-interface crate (keeping async model wrappers unconditional once [Make async unconditional](/quest/0.23/drop-no-async-feature.md) lands, or behind `moq-net/async` if this split lands first). Preserve `moq-tokio`'s existing root `Client` and `Server` wrapper exports (`pub use client::Client` and `pub use server::{Listener, Server}` in `rs/moq-tokio/src/lib.rs`) so calls like `server_config.init()?` (yielding `moq_tokio::Server`) and its `.listen().await` (yielding `moq_tokio::Listener`) do not collide or break: re-export non-colliding wire types (`Session`, `Driver`, `Version`, `Versions`, `reconnect::Restart`) from `moq-tokio`/`moq-uring`, and direct wire `Client`/`Server` builder callers to `moq_wire` or a distinct submodule (such as `moq_tokio::wire`).
3. Grep and update every `moq_net::{Client, Server, Session, Driver, Version, Versions, ALPNS, reconnect}` user across `rs/`, `bench/`, `test/`, and `doc/` (including intra-doc links in `moq-video`/`moq-audio`, test helpers in `moq-gst`/`moq-mux`/`moq-hls`/`moq-stats`, `bench/fanout/session`, `test/interop/clients/rust/`, and `doc/bin/relay/`).
4. Update `rs/Cargo.nix`, `rs/workspace-hack`, `doc/lib/rs/`, `sh/rs/select.sh` (`send-depth`, `net-fuzz`, and `no-async` if still present before `drop-no-async-feature` lands, targeting `moq-wire` as appropriate), and write the breaking migration note in the PR's Impact section covering every moved type (`moq_net::{Session, Driver, Version, Versions, reconnect}` -> `moq_tokio::*` or `moq_wire::*`, and `moq_net::{Client, Server, ALPNS}` -> `moq_wire::*` or `moq_tokio::wire::*`).
5. Measure before and after warm incremental build CPU and wall time (through `mbx`) for equivalent publisher-file touches in the Lite and IETF publishers. Report selected tests and actual rebuilt libraries for both sides. The after checks must prove a Lite touch does not select or rebuild IETF tests/libraries, and an IETF touch does not select or rebuild Lite tests/libraries. Do not retain a fixed six-package target: compare the measured before and after sets directly.

Public API: breaking move of `Client`, `Server`, `Session`, `Driver`, `ALPNS`, `Version`, `Versions`, and wire setup/reconnect types from `moq-net` to `moq-wire`, plus a minimal version-agnostic public wire-metadata hook on `moq-net` with zero IETF-only public API (`goaway`, `auth`, `transport`, and `route/` stay in `kixel-net` with `moq-net` re-exports; `moq-tokio` keeps its existing root `Client`/`Server` wrappers, re-exports non-colliding session types, and directs wire-builder callers to `moq_wire` or a distinct submodule); downstream crates naming moved `moq_net::*` types migrate accordingly. Wire: none.

## Required

- [Make async unconditional and drop the no-async feature matrix](/quest/0.23/drop-no-async-feature.md) - drops `async` cfg branching before splitting `moq-net`
- [Make unsafe unconditional in kio, kixel-net, and moq-net](/quest/0.23/drop-unsafe-feature.md) - drops `unsafe` cfg branching before splitting `moq-net`
- [Delete post-022 rolling-upgrade shims across kuic, moq-auth, moq-net, and @moq/net](/quest/0.23/delete-post-022-rolling-shims.md) - deletes temporary rolling shims before moving `lite/` and `ietf/`
- [Unify Session and moq-relay live auth onto dynamic origin::Scope](/quest/0.23/origin-scope/session.md) - settles `Session` and `origin` auth boundary before extracting `moq-wire`
- [Decouple qmux from moq-net via kixel-net::bandwidth and remove kuic cfg(any()) hack](/quest/0.23/qmux-decouple-from-moq-net.md) - removes `qmux`'s dependency on `moq-net` ahead of the crate split

## Related

- [Retire private features that cross crate boundaries](/quest/0.23/retire-private-cross-crate-features.md) - why the wire-metadata hook is public
