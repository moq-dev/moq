# Breaking API Audit (`release` -> `0.22.0`)

Internal audit and justification of every breaking change between `origin/release` (`b163cab90b`, merge base `d0b086e71b`) and `main` (`3be969a376`: 4,833 commits, 594 `!` commits), plus the six open pre-0.22 API audit PRs (`#9919`, `#9920`, `#9922`, `#9923`, `#9924`, `#9930`), the `m2` audit work (`#9969`, `binding-zero-timeouts.md`), the follow-up relitigation quest (`frame-writes.md`, now `#9967`), and `#9956`.

Generated from a live `just api-diff` across all 72 tracked surfaces (31 Rust crates, 39 JS entrypoints, `moq.h`, `moq-ffi` UniFFI), manual inspection of non-diffed surfaces (CLI flags, NixOS options, GStreamer properties, hand-written wrappers, wire/catalog/archive formats), and a source audit of downstream consumers (`moq.pro`, `hang.live`, `kixel.ai`, `studio`, `moq.dev`).

> Per `RELEASE.md` and `sh/migrate.sh`, per-package `MIGRATE.md` transition sections are written in the release-cut PR once all `m2` PRs settle; `sh/migrate.sh` blocks `MIGRATE.md` edits outside the cut. This document records the settled decisions and drives that generation pass.

---

## 1. Settled Relitigation Decisions (2026-11-29)

Every contested pre-`0.22.0` API audit item was relitigated with the maintainer on 2026-11-29:

| PR / Quest | Change | Decision | Follow-up / Owner |
| --- | --- | --- | --- |
| `#9848` (merged) | `append_group(ts, data)` vs `append_group(frame)` in Rust | **Revise -> take `Frame`/`Datagram` across writes and rename `Frame::arrived()` + `group::Consumer::arrived()` to `created()`** | [moq-dev/moq#9967](https://github.com/moq-dev/moq/pull/9967) (datagram writes in [moq-dev/moq#9965](https://github.com/moq-dev/moq/pull/9965)) |
| `#9931` (merged) | `websocket::Options::socket` (was `socket_stats`), `qmux::unix` (was `uds`), `tcp::Listener` private | **Keep** | Already landed; zero downstream callers hit. |
| `#9931` (merged) | `kio`: `UncountedProducer` / `UncountedConsumer` (was `ProducerWeak` / `ConsumerWeak`) | **Revise -> `ProducerPassive` / `ConsumerPassive`** (`passive()`, `consume_passive()`) | Landed in `#9964`. |
| `#9921` (merged) | `@moq/obs`: `bitrateBps` replacing `bitrate` | **Revise -> `bitrate` (in bps, >= 10,000 bps video / >= 6,000 bps audio floors)** | [moq-dev/moq#9956](https://github.com/moq-dev/moq/pull/9956) |
| `#9921` / `#8446` (merged) | `@moq/signals/dom` and `@moq/signals/solid` removed | **Keep removed + also remove `@moq/signals/react`** (framework-free `@moq/signals`; apps inline small glue) | [moq-dev/moq#9956](https://github.com/moq-dev/moq/pull/9956) |
| `#9921` (merged) | `@moq/watch`: `*Output` read-only `Getter`s, `Stats.{frames,bytes}`, `<moq-watch>.catalog` getter | **Keep** | Already landed; only mechanical rename downstream (`kixel.ai` `frameCount`). |
| `#9919` (open) | `moq-auth`: `Client::attach(conn, Token)`, `Request::auth` moved into `Event`, `moq-stats` cleanup | **Keep** | [quest/m2/api-audit/auth-and-stats.md](/quest/m2/api-audit/auth-and-stats.md) |
| `#9920` (open) | `MoqClient::connect` sync and `MoqMediaCatalogConsumer::subscribe` sync | **Revise -> keep both `async`; catalog `subscribe` resolves track info after starting the consumer** | [moq-dev/moq#9920](https://github.com/moq-dev/moq/pull/9920) |
| `#9924` (open) | `hang::Catalog::subscribe` sync | **Revise -> keep `async` and resolve track info after starting the consumer** | [moq-dev/moq#9924](https://github.com/moq-dev/moq/pull/9924) |
| `#9922` (merged) | `libmoq` callback arg swap and `moq_session_request_reject` break | **Drop ABI breaks; keep all 5 additive/bugfix items** (callback swap reinstated by [moq-dev/moq#10688](https://github.com/moq-dev/moq/pull/10688), §1.6) | [moq-dev/moq#9922](https://github.com/moq-dev/moq/pull/9922) |
| `#9923` (open) | Media crates (`Demuxer`, `Wire`, `Duration`, `NonZeroU32`, `Frame::new` order, `Backend`, transcode config) | **Keep** | [quest/m2/api-audit/media-and-mux.md](/quest/m2/api-audit/media-and-mux.md) |
| `#9930` (open) | `moq-relay`: `internal` -> `ops`; `moq-cli`: `--<proto>-*` gateway flags and `--max-delay` -> `--delay` | **Revise -> keep `moq-relay::internal`, keep `--max-delay` separate from `--delay`, and keep bare `--listen`/`--connect` on gateways** | [moq-dev/moq#9930](https://github.com/moq-dev/moq/pull/9930) |
| `#9969` | `@moq/clock`: remove or reshape `until()` / `Unsettled` | **Revise -> keep `until()` in `@moq/clock`, rejecting with `Unsettled` or returning a discriminated result** | [#9969](https://github.com/moq-dev/moq/pull/9969) |
| `binding-zero-timeouts.md` ([moq-dev/moq#9970](https://github.com/moq-dev/moq/pull/9970)) | Remove zero timeout sentinels in `moq-ffi`, `libmoq`, `moq-gst` | **Revise -> take `moq-ffi` (+ delete dead `MoqError::Reject`) and `moq-gst` in `m2`; skip `libmoq`** | [moq-dev/moq#9970](https://github.com/moq-dev/moq/pull/9970) |

### Detailed Rationale for Settled Revisions

#### 1.1 `moq-net` `Frame`/`Datagram` writes and `created()`

- `moq_net::frame::Frame` (`rs/moq-net/src/model/frame.rs:48`) holds `pub timestamp: Timestamp`, `pub payload: Bytes`, and a private timestamp field previously named `arrived: Instant`.
- Taking `Frame` on `track::Producer::{append_group, create_group, claim_group, write_frame}`, `track::Finished::create_group`, and `group::Producer::write_frame`, and `datagram::Producer::write(Datagram)`, gives a consistent single-argument write API across Rust, JS, and FFI.
- Renaming both `Frame::arrived()` and `group::Consumer::arrived()` (plus their private `arrived` fields) to `created()` keeps `frame` and `group` consistent and preserves intra-doc links and `moq-mux` call sites. `@moq/net` renames `Group.Frame.arrived`, `Frame.Consumer.arrived`, and `Group.Consumer.arrived` to `created` to match.

#### 1.2 `kio` `ProducerPassive` / `ConsumerPassive`

- `kio::Weak<T>` (`producer.downgrade()`) holds `std::sync::Weak<Channel<T>>` so cycle-breaking back-links (like `cache::Track -> TrackState`) allow deallocation.
- The uncounted handles hold a strong `Arc<Channel<T>>` while skipping the `producers`/`consumers` refcounts, so `Demand`, `Requests`, and `peek` never keep a channel open or count as demand yet can still read the final closed state/error after all active handles drop.
- Naming them `ProducerPassive` / `ConsumerPassive` (`passive()`, `consume_passive()`) keeps a clean suffix pattern and contrasts clearly with `kio::Weak`.

#### 1.3 `@moq/obs` `bitrate` and framework-free `@moq/signals`

- Every other Rust and JS API in the repo (including `Obs.Stats.bitrate`) names bits-per-second fields `bitrate`. `@moq/obs` is unpublished and no `moq.pro` caller passes `video.bitrate`/`audio.bitrate`, so reverting `bitrateBps` to `bitrate` (in bps) removes the unit suffix cleanly.
- Enforcing `video.bitrate >= 10_000` bps and `audio.bitrate >= 6_000` bps rejects common unpublished pre-`#9921` kbps values like `6000` (video) or `128` (audio); very high kbps values (e.g. `12000` for 12 Mbps video) cannot be distinguished from low bps, so any pre-`#9921` `main` caller must migrate to bits per second.
- Removing `@moq/signals/react` alongside the already-removed `@moq/signals/dom` and `@moq/signals/solid` leaves `@moq/signals` completely framework-free with zero React peer/dev dependencies. Each app keeps its own ~20-50 line adapter (`hang.live` copies `createAccessor` and DOM helpers locally).
- `@moq/watch`'s `#9921` cleanups stay: `*Output` types expose read-only `Getter<T>` instead of writable `Signal<T>`, `Stats` renames `frameCount`/`bytesReceived` to `frames`/`bytes` (adding `Audio.Stats.frames`), and `<moq-watch>.catalog` now round-trips the assigned manual catalog while `el.broadcast.out.catalog` exposes the played catalog.

#### 1.4 `moq-auth` `Client::attach(conn, Token)`

- Attaching an in-band `AUTH` token to an existing `moq-lite-07` session previously took a whole `Request` and silently refused it if any connection field differed from the original request. Taking `(&connection, token: Token)` derives the request directly from `connection`, and moving `Request::auth` into `Event::{Attach, Revalidate, End}` makes invalid combinations unrepresentable while keeping the JSON wire shape unchanged.

#### 1.5 Async `connect` and `Catalog::subscribe` resolving track info

- `moq_mux::catalog::Subscribing` (`rs/moq-mux/src/catalog/consumer.rs:64-98`) starts the hang `Consumer::new(track.clone(), ...)` first so its subscription runs immediately, and then resolves `track.info().await?` (`TRACK_INFO` riding on that subscription) without paying an extra round trip, so a refused or missing catalog fails at subscribe time.
- `hang::Catalog::subscribe` and `MoqMediaCatalogConsumer::subscribe` previously omitted that info resolution. Keeping both `async` and mirroring `moq_mux::catalog::Subscribing` brings catalog subscribe into parity with `moq_net::track::Consumer::subscribe().await` and every other `moq-ffi` `subscribe*` method.
- `MoqClient::connect` also stays `async` in `#9920`, and [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979) makes it, and Rust `Client::connect`, resolve only once the first session is established: a failed first connect or a refused credential becomes `connect()`'s error instead of `closed()`'s, with the same FFI signature, in every binding. Callers that accepted a server's request in the same task after awaiting connect must accept first, since connect now waits for that accept. Rust's `Client::connect` returns a `Connecting` (`IntoFuture<Output = Result<Connection>>`), replacing `Connection::established()`, and `Dials` no longer retries a first connect in Rust or JS.

#### 1.6 `libmoq` final 0.22 ABI fixes before `moq-c` replacement

- `libmoq` 0.22 is the last release of the hand-written C API before `rust2-ffi`'s generated `moq-c` replaces it (`quest/m3/ffi-exporter.md`).
- Decided 2026-12-04 (maintainer, reversing this section's earlier additive-only rule): the final 0.22 line fixes four ABI bugs, breaking callers built against `libmoq-v0.6.28` ([moq-dev/moq#10688](https://github.com/moq-dev/moq/pull/10688)): `moq_bandwidth_consumer_changed(consumer, on_status, user_data)` argument order, an untimed NULL/zeroed `moq_track_info` (`timescale_present` removed), one `moq_encode_audio` / `moq_encode_video` shape, and a single `MOQ_ERROR_NOT_FOUND` for the nine handle-specific codes.
- `#9922`'s `moq_session_request_reject` ABI break stays dropped, and `binding-zero-timeouts.md` still skips `libmoq`.
- Exception (maintainer, 2026-12-01): [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) drops `moq_publish_group_abort`'s `error_code` argument to mirror the error-less group abort everywhere; a stale caller fails to compile rather than misbehaving (§3.9).
- Exception (maintainer, 2026-12-04): [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) removes `moq_publish_track_abort` and `moq_publish_datagrams_abort` with the track abort everywhere; free the producer instead (`moq_publish_track_free`, `moq_publish_datagrams_free`), or refuse a request before accepting it with `moq_track_request_abort`.
- `#9922` keeps all five additive/bugfix improvements: scale-less tracks (now the zeroed `moq_track_info` default), protocol kinds 29-32, `moq_retry` / `moq_error_retry()`, audio/video error unwrapping, and dropping `State::lock()` before opening the audio encoder.

#### 1.7 `moq-relay::internal` and `moq-cli` flags

- `moq-relay::internal` is the unauthenticated trusted-plane HTTP ops listener (`--internal-listen` / `[internal]`) serving `/metrics`, `/health`, `/nodes`, `/sessions`, and `/sessions/revalidate`. Keeping the Rust module named `internal` keeps it aligned with its config/CLI spelling and `moq.pro`'s embedder.
- Keeping `--max-delay` for instant/variable-latency exports (`fmp4`, `mp4`, `h264`, `h265`) separate from `--delay` for fixed-delay paced exports (`ts`, `flv`, `mkv`, `rtmp`) and `--latency` for `srt` preserves an important protocol-level signal.
- Keeping bare `--listen` / `--connect` on `rtmp`, `srt`, `webrtc`, and `rtsp` subcommands avoids repetitive `--rtmp-listen` / `--srt-connect` flag stutter.

---

## 2. Downstream Consumer Audit

Checked all five active first-party consumer repositories (`moq.pro`, `hang.live`, `kixel.ai`, `studio`, `moq.dev`) against `main`, the six open audit PRs, and `#9969`.

### Non-Rename Impacts to Track When Bumping Submodules

1. **`moq.pro` -> `moq-pattern` and `@moq/pattern` removed (`#9800`):**
   - `moq.pro` Rust (`rs/common/src/{config,agent}.rs` using `moq_pattern::{Pattern, Specificity}`) and TypeScript (`api/`, `app/` using `@moq/pattern`) rely on wildcard matching and specificity to evaluate stored rule selectors. Switching those selectors to `Prefix` would change which rules apply.
   - Required migration: move both wildcard matchers into `moq.pro` before bumping the `moq` submodule past `#9800`.
2. **`moq.pro` -> `@moq/clock` `until()` / `Unsettled` (`#9969`):**
   - Both `moq.pro` `cdn/relay/soak.ts` (lines 93, 536, 559) and `dev/smoke.ts` (lines 100, 2390-2393) call `until()` and expect a resolved `Unsettled` value on timeout (to run publisher cleanup and emit watchdog diagnostics with the last observed value).
   - Keeping `until()` exported from `@moq/clock` avoids deleting the helper, but changing timeout from resolving `Unsettled` to rejecting or returning a discriminated result still breaks both callers.
   - Required migration: update both `cdn/relay/soak.ts` and `dev/smoke.ts` when bumping the `moq` pin (catch `Unsettled` on rejection or unwrap the discriminated result) so last observed values, publisher cleanup, and watchdog diagnostics are preserved.
3. **`hang.live` -> `@moq/signals/dom` (`#9921`) and `@moq/signals/solid` (`#8446`):**
   - `@moq/signals/dom` is imported in 4 files (`app/src/room/{locator,name,debug,chat}.ts`).
   - `@moq/signals/solid` (`createAccessor`) is imported in 10+ files (`app/src/{index,home,about,account,sup,settings,preview,controls}.tsx`, `app/src/components/{profile,meme-selector}.tsx`).
   - Required migration: copy the small helpers locally into `hang.live` when bumping its `moq` pin (now that `@moq/signals` is framework-free).
4. **`moq.dev` -> `@moq/boy` moved to `demo/boy` (`#8446`):**
   - `moq.dev` `package.json` points at workspace path `moq/js/moq-boy` -> update path to `moq/demo/boy`.
5. **`kixel.ai` -> `moq-pattern` deleted (`#9800`):**
   - `kixel.ai` `rs/kixel/Cargo.toml` pins an older submodule referencing `moq/rs/moq-pattern`; replace with `moq_net::{Prefix, Prefixes}` (already used in `kixel-trust`).

### Verified Safe / Mechanical Renames Only

- **`moq.pro`**:
  - `moq-rtmp`: `rs/edge/src/rtmp/mod.rs` owns its own TLS-sniffing TCP listener and calls `moq_rtmp::{Stream, configure_socket, accept_stream}`. Verified on `#9930`'s branch that `Stream`, `configure_socket`, and generic `Request::handshake(stream, peer)` remain public (rename only).
  - `moq-relay`: `rs/edge/src/main.rs` calls `relay.addr()` (-> `relay.quic_addr()`); `relay.internal()` / `.with_internal()` stay unchanged; `moq_relay::auth::Token` -> `Granted`.
  - `moq-auth`: `rs/edge/src/auth/mod.rs` updates `request.auth` -> `request.event.auth()` and `Event::{Attach, Revalidate, End}`.
  - `moq-srt` / `moq-stats` / `moq-mux` / `moq-video` / `moq-transcode`: mechanical renames (`Server::bind(bind, Config { latency, .. })`, `totals_track() -> &'static str`, `hang::Container` -> `Wire`, `Kind` -> `Backend`, `Frame::new(ts, surface)`, `settings.decoder.*`/`encoder.*`).
  - `@moq/obs`: `try/page/main.ts` and `app/src/lib/ObsConnect.svelte` only pass `{ destination }` and already check `stats?.bitrate === undefined`.
  - `moq-cli` snippets: `app/src/lib/streamCli.ts` updates `--max-age` to `--max-delay` / `--delay`.
- **`hang.live`**: `@moq/room` `consume`/`Preview`/`User` -> `Metadata.*`, `broadcast.net` -> `broadcast.out.active`.
- **`studio`**: `moq_video::capture::portal` is already Linux+PipeWire gated; all other hits are mechanical renames (`hang::Container` -> `Wire`, `Kind` -> `Backend`, `Frame::new(ts, ...)`, `append_group(Frame::new(...))`).
- **`kixel.ai`**: `rs/kixel/src/mavlink/` keeps `Catalog::subscribe(&broadcast).await?` (now resolving track info), updates `clock.wall` -> `clock.wall()`, `qmux::Error::ConnectionClosed` -> `ApplicationClosed`, `append_group(Frame::new(...))`, and `js/teleop/test/sitl/page.ts` `stats?.frameCount` -> `stats?.frames`.

---

## 3. Complete `origin/release` -> `main` (`0.22.0`) API Audit & Justification

Based on `just api-diff` (against crates.io releases, `origin/release` JS API reports, `libmoq` `0.6.27`, and `moq-ffi` `0.4.28`) plus manual review of non-diffed surfaces.

### 3.1 Package Lifecycle & Versioning

- **Shared minor `0.22.0`** (`RELEASE.md`): Every eligible published Rust, JS, Python, Kotlin, Swift, Go, C, C++, and OBS package aligns on `0.22.0`. Exempt / separate version lines: `kio` and `kio-macros` (the `kio` group, sharing a minor: `0.7`), `qmux` (`0.8.0` or next minor above `0.7.0`), `kuic`, `kuic-sock`, and `kongest` (the `kuic` group, sharing a minor; first publish at `0.1.0`), `@moq/qmux` (`0.4.0` above `web-transport`'s `0.3.5`), `dart/moq` (experimental), `kodecs-opus` (published from moq-dev/kodecs), and `moq-archive` (stays on its `0.0.x` experimental line per `RELEASE.md`).
- **Retired / removed packages** (justified: folded into core or moved out of scope):
  - `moq-pattern` / `@moq/pattern` (`#9800`): Wildcards never crossed the wire; grants use `Prefix`/`Prefixes` directly inside `moq-net` and `@moq/net/prefix`.
  - `moq-flate` / `@moq/flate` (`#7046`): Compression moved onto `track::Info::compression` so every track (including JSON) shares one implementation.
  - `moq-binary` / `@moq/binary`: Opaque byte streams are ordinary raw tracks with optional compression.
  - `moq-native`: Renamed to `moq-tokio` before this window; removed from workspace.
  - `moq-room` (Rust), `moq-wasm` / `@moq/wasm`: Unmaintained / replaced by native SDKs and pure-JS `@moq/net`.
  - `moq-loc` / `@moq/loc`: Folded into `moq_mux::container::loc` (`Frame`, now `#[non_exhaustive]` with `Frame::new`, `encode`, `decode`, `Error`) and `@moq/hang/container`'s `Loc` (`Frame`, `encode`, `decode` beside `Format`); `moq-loc` gets a crates.io pointer release and `@moq/loc` an npm deprecation (`quest/m3/release/retired-names.md`).
  - `@moq/hang/util`: Cut. `Aac`, `Opus`, and `Hex` (`toBytes`/`fromBytes`) move to `@moq/hang/catalog`; `Assets`, `Gesture`, `Hacks`, and `Libav` move to a private package bundled into `@moq/watch` and `@moq/publish`. `@moq/hang` drops its LGPL `@moq/libav` dependency and every browser global read at import.
  - `@moq/video`, `@moq/stats`: Never published at `0.22.0`; private workspace packages, with the renderer bundled into `@moq/watch` and `@moq/publish` (which keep re-exporting its `Backend` and `Canvas` types).
  - `@moq/boy` (`#8446`): Moved to `demo/boy` (application demo, not a library).
  - `moq-sock`: Renamed in place to `kuic-sock`; `0.2.x` gets a final pointer release (`quest/m3/release/retired-names.md`).
  - `moq-e2ee`: Unpublished until the finished `moq-e2ee-01` format (`#10184`) lands, then publishes again on its own experimental `0.0.x` line; its `MIGRATE.md` already covers moving from crates.io's `0.0.26`.
- **Newly published packages** (free shape until `0.22.0` ships):
  - Rust: `kongest`, `moq-crypto`, `kuic`, `kuic-sock`, `kodecs-opus` (from moq-dev/kodecs), `moq-rtsp`, `moq-webrtc`.
  - JS: `@moq/clock`, `@moq/libav`, `@moq/obs`, `@moq/qmux`, `@moq/hang/cmaf`, `@moq/net/prefix`.

### 3.2 Wire Protocol, Catalog (`hang-04`), Stats & Archive Formats

| Surface | Breaking Change | Internal Justification |
| --- | --- | --- |
| `moq-lite-07` | Groups addressed by frame-0 timestamp (`#8908`, `#9848`); unsigned frame deltas; `GROUP_END` carries last frame's exclusive end; `FETCH` removed in favor of bounded `SUBSCRIBE` (`#9686`, `#9687`); `SUBSCRIBE_DROP` carries no error code and is scoped to its subscription, beside a permanent `SUBSCRIBE_SKIP` and a budget-scoped `SUBSCRIBE_OLD` naming its `Max Age` ([moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138)); per-range `Priority` and `Group Order` (`#9719`); `RESET_STREAM_AT` required (`#9565`); `NOT_SUPPORTED` (`0x30`) error (`#9848`); `Instance` renamed `Identity` (256 B cap, `#9720`); cache-aware multicast routes without warm routes (`#8840`, `#8987`, `#9231`); datagram tracks as their own track kind (`#7752`, plus timestamp-keyed datagrams without a sequence, `#9965`); metadata-only subscribe mode (`#9758`). | `lite-07` was unpublished before 0.22; finalizing a single timestamp-addressed, timer-free, cache-sound wire model eliminates sequence-space translation bugs, relay cache divergence, and `FETCH`/`SUBSCRIBE` duplication. Backwards-compatible `lite-01..06` remain supported for rolling upgrades. |
| `moq-transport` (IETF) | `origin/release` offered drafts `14` through `22`; `main` removes drafts **`14`, `15`, `16`, `17`, `19`, and `21`**, offering drafts **`18`, `20`, and `22` by default** (with **`23` opt-in**). Operators with peers pinned to drafts `14`-`17`, `19`, or `21` must upgrade those peers to a draft both sides offer (`18`, `20`, or `22`) before upgrading relays. | Trims unmaintained intermediate IETF drafts while keeping the widely interoperable even drafts (`18`, `20`, `22`) plus opt-in `23`. |
| `moq-lite-05/06` | A copy keys each group by its wire sequence and drops frame and datagram timestamps (`#9954`): a track received over them arrives untimed (`timescale: None`), timed ones included, and its groups age by arrival; a scale-less track goes out stamped 0. Keyed requests go upstream by sequence like any other copy. Containers that read the transport timestamp (hang `raw`, `cts`) need moq-lite-07 end to end. `FETCH` is refused with `NOT_SUPPORTED` and never sent (`lite06-refuse-anchors`): a copy asks a missed whole group with a `SUBSCRIBE` of its own, which a previous-release relay answers only from its cache, and gets part of a group only from the live feed; a released `moq fetch`, ffi `fetch_group`, or released relay's fill sending `FETCH` to a current endpoint fails. | Restores wire Group IDs, which `#9848`'s re-keying replaced with wall-clock keys, and stops trusting legacy timestamps that may be send times; moq-lite-07 carries media time. |
| `hang-04` catalog | `sync` section holds `clock` and `join.interval` (`#8977`); `identity` removed from catalog (`#9807`, lives on wire route); video `warmup` removed (`#8960`); `mpegts` passthrough section added (`#8951`); catalog updates stamped with effective timestamp (`#8907`, `#9281`); strict JSON parsing (reject duplicate keys / unknown future versions). | One timeline and identity model across MoQ, Hang, HLS, and archives; eliminates duplicate route identity and unmaintained browser warmup heuristics. |
| `moq-archive` | Recording format v2 replaces v1 (`#8932`, incompatible with v1 and intermediate main v2-v4); `Info` non-exhaustive with `Option<Timescale>` (`#9924`). | Single self-describing segment format without dead datagram mode; v1 readers stay on release builds for old archives. |
| `moq-stats` | Stats buckets published as per-root tracks with typed `Epoch` (`#7769`, `#9384`); `routes_refused` migrating to `routes.refused` (`#9969`). | Stops per-bucket stats from churning cluster-wide announces and removes wall-clock group seed hacks. |

### 3.3 Core Networking & Runtime (`moq-net`, `@moq/net`, `kio`, `qmux`, `kuic`, `moq-tokio`, `moq-uring`, `kuic-sock`, `@moq/clock`)

- **`moq-net` (`0.3.24` -> `0.22.0`, 29 semver-checks lints)**:
  - *Poll-first `async` opt-in (`#7607`)*: `async` feature is off by default; core model exposes `poll_*` + explicit-time `origin::Driver` / `Driver`. **Justification**: enables deterministic simulation (`kio::sim`), `io_uring`, and zero-overhead non-Tokio embedding.
  - *Groups keyed by frame 0 (`#9848` + `#9967` + `#9965`)*: `append_group(Frame)`, `create_group(Frame)`, `claim_group(Frame)`, `Finished::create_group(Frame)`, `write_frame(Frame)`, `datagram::Producer::write(Datagram)`, `Frame::created` / `group::Consumer::created()`; `append_frame`/`create_frame` for streaming; `drop_groups` public; no empty groups. **Justification**: guarantees every group has a real timestamp anchor and gives full Rust/JS/FFI symmetry.
  - *Append-only `track::Producer` (`#9961`)*: `create_group`, `create_frame`, `claim_group` and out-of-order `skip_groups`/`drop_groups` move to `track::Requests`; the producer keeps `append_*`, `write_frame`, `skip_to(end)` and `finish`, gains `drop_to(end, err)`, and `Finished::create_group` is gone. `start_at` is crate-internal: a publisher drops what it no longer has below its first group with `drop_to`, and a store replaying history holds a `Requests` handle, which keeps keys owed. An append or `skip_to` no longer replaces a drop below it with a skip. Keys below a created group stay owed while a `Requests` handle lives and are skipped once the last one drops. **Justification**: a reader can tell an owed gap from a skipped one only if the producer that may still fill it is the one holding the handle, so every hop answers the same (moq-net-publisher-accounting, finished in [moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307)).
  - *Permanent skip and retryable abort ([moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112))*: `group::Producer::abort()` and `frame::Producer::abort()` take no error and give the copy up for now, as dropping it does (readers that took it end with `Cancel`; the track records nothing, so a reader still owed it asks `Requests` again); `group::Producer::skip()` declares a group never produced; `group::Finished::abort` and `track::Producer::{skip_to, drop_to}` are gone; `Requests::drop_groups(range)` takes no error. Migrate `drop_to(end, err)` to `requests.drop_groups(0..end)`, `skip_to(end)` to `requests.skip_groups(start..end)` or the next append, and `group.abort(err)` to `group.abort()`. **Justification**: a track stores no arbitrary per-group error history, so a reset that one hop or subscription saw never poisons the cache or blocks failover.
  - *A publisher's drop and end never cross ([moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446))*: `Requests::drop_groups(range)` returns `Result<()>`, failing with `Closed` and recording nothing when a declared end lies at or below a group it names; `finish_at` fails with `ProtocolViolation` at or below a group `drop_groups` gave up, while `finish` ends past the highest group `drop_groups` gave up above the newest one, skipping the keys between them that were never produced (wrote 0 to 5, dropped 8 and 9: `finish` ends at 10, with 6 and 7 skipped). js/net mirrors it (`dropGroups` and `finishAt` throw; `finish` ends past the drop). A received copy still forgets a wire `SUBSCRIBE_DROP`/`SUBSCRIBE_OLD` at or past its `SUBSCRIBE_END`. Migrate by handling `drop_groups`' result (`?`). **Justification**: a drop past the end otherwise read as a gap at the publisher and first relay but not past `SUBSCRIBE_END`, so what a reader saw depended on hop count; refusing it locally keeps every hop in agreement without failing a shared session.
  - *Subscriptions, ranges, delay, ordering (`#7597`, `#9130`, `#9196`, `#9529`, `#9719`)*: `Delay { min, max }`, per-range `Priority` and `Order` (default flipped to newest-first in `#9529`), `Ordered::next_group` yields groups and explicit gaps (`#9847`), `BroadcastConsumer::meta()`. **Justification**: unifies live, DVR, ABR, and HLS reads behind one subscription model without timers.
  - *Announcements & routing (`#7678`, `#7476`, `#9053`, `#9151`, `#9386`, `#9720`)*: `announce::Event::{Present, Absent}` (no `Start`/`Update`/`End`/`Restart`/`Takeover`), `origin.follow()` returns `Following`, `Route` handle owns publish/claim lifecycle, `Identity` replaces `Instance`, `origin::Config` owns forwarding, `Path` / `Prefix` / `Prefixes` live in `moq-net`. **Justification**: eliminates racy announce-driven reconnects and unifies static + dynamic publishing.
  - *Errors & cleanup (`#8931`, `#8955`, `#9029`, `#9362`)*: Socket endpoints moved to `kixel.ai`; unused exports pruned; returned event/item types `#[non_exhaustive]`; errors self-classify (`retry()`, `is_auth()`, `protocol()`). **Justification**: shrinks frozen public API and stops callers from matching on error variants.
  - *API audit (`#9969`)*: `Error::{Cancel, NotFound, Unauthorized, Old, Evicted}` folded into `Error::Stream` (`Lagged` stays local), `Grant::expires` -> `Option<Wall>`, `moq_net::time` -> `moq_net::clock`, `Versions::all()` -> `default()`, `MAX_PARTS` enforcement, `Admission` moved out to `kuic-sock` (re-exported by `moq-tokio`), `Session::closed()` / `close()` report a clean close as `Error::Session(SessionError::Cancel)` (tracks and auth handles still read `Error::Stream(StreamError::Cancel)`). **Justification**: resolves the last Rust/JS inversions before freeze.
- **`@moq/net` (`0.4.8` -> `0.22.0`)**:
  - Mirrors `moq-net` across all of the above: `appendGroup(frame)` / `createGroup(frame)`, `dropGroups`, ranges + `Delay`, `Announce` `Present`/`Absent`, `Identity`, `Prefix`/`Prefixes` (`@moq/net/prefix`), awaitable requests (`#8953`), `bigint` group IDs (`#7681`), time types moved to `@moq/clock`, unused internals pruned (`#8929`).
  - From `#9961`: `TrackProducer` is append-only (`appendGroup`, `appendFrame`, `writeFrame`, `skipTo`, `dropTo`, `finish`); `createGroup`, `createFrame`, `skipGroups` and `dropGroups` move to `track.requests()`. An append or `skipTo` no longer replaces a drop below it with a skip.
  - From [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112): `GroupProducer.abort()` / `FrameProducer.abort()` take no error, `GroupProducer.skip()` is added, `TrackProducer.skipTo` / `dropTo` are gone, and `requests.dropGroups(start, end)` takes no error, mirroring `moq-net`. A subscription-scoped `SUBSCRIBE_DROP` ends a live copy with `StreamCode.Cancel`.
  - *API audit (`#9969`)*: 0-based `SessionCode.app`/`StreamCode.app`, rename root `Error` namespace so it stops shadowing global `Error`, `Duration | null` timeouts, hide `@internal` exports, an unscaled `Time.Timestamp` mirrors Rust's `Timestamp::unscaled(key)`: its `value` is the group key, there is no separate `key` field, and a key past `Number.MAX_SAFE_INTEGER` throws `RangeError`.
- **`@moq/clock` (new)**:
  - Keep `until()` exported, fixing timeout handling to reject with `Unsettled` or return a discriminated result (`#9969`).
- **`kio` (`0.6.4` -> `0.7.0`, exempt; `release` published 0.7.0 with its `0.6 -> 0.7` `MIGRATE.md` section on 2026-11-30)**:
  - Moved back into `rs/kio` (`#9770`), opt-in `async` feature (`#7506`), `same_channel` -> `is_clone`, `Producer::close() -> Result<(), Closed>`, `ProducerWeak`/`ConsumerWeak` -> `ProducerPassive`/`ConsumerPassive` (`passive()`, `consume_passive()`, `#9931` + `#9964`).
- **`qmux` (`0.7.0` -> `0.8.0`, exempt) & `@moq/qmux` (`0.4.0`, exempt)**:
  - Caller-spawned session driver (`#7494`), credit leasing & flow control (`#7624`), `uds` -> `unix`, `tls::Server` ALPN builders, `Error::ConnectionClosed` -> `ApplicationClosed`, `handshake_timeout: Some(ZERO)` refused (`#9931`). **Justification**: aligns transport error vocabulary with `kuic` and eliminates hidden spawned tasks.
- **`moq-tokio` (`0.19.38` -> `0.22.0`) & `moq-uring` (`0.0.26` -> `0.22.0`) & `moq-sock` `0.2.0` -> `kuic-sock` `0.1.0` (exempt)**:
  - Switched cryptography from `aws-lc-rs` to pure-Rust `rind` (`#7873`, `#8432`); dropped `iroh` (`#7345`); always compiles network stack + `qlog` (`#8852`, `#8853`); added default features `env-filter`, `watch`, `toml` for FFI size trimming (`#9900`); timeouts become `Option<cli::Bound>` refusing `0s` (`#9931`); `Request::reject` sync (`#9931`); `qmux` leaks hidden (`websocket::SocketStats`, `tcp::Listener` private); `kuic-sock` ICMP error queue removed (`#8957`). **Justification**: smaller native SDKs, pure-Rust TLS, explicit `none` vs zero timeouts, zero transport leaks.
  - `moq-sock` is renamed in place to `kuic-sock` (`kuic_sock`), kuic's socket layer, sharing the `kuic` group's minor; every `moq-tokio` and `moq-uring` item that names one of its types now names `kuic_sock`: `moq_tokio::bind`, `server::{Admission, Admitted}`, and `quic::demux::{Counters, Discard, Pin, Transmit}` (re-exports), `server::Config::admission`, `websocket::Options::new`, `tcp::TlsAcceptor::accept`, `worker::Workers::{from_group, sockets}`, `worker::Group::sockets`, `moq_uring::quic::endpoint::Config::admission`, `moq_uring::udp::Bound::Member` and its `From<kuic_sock::shard::Socket>`, `moq_relay::shutdown::Observer::admission`, and, under moq-tokio's `test-support` feature, `quic::driver::endpoint::AsyncUdpSocket::{poll_recv, try_send}` (`kuic_sock::udp::{RecvMeta, Transmit}`). `just api-diff` looks up baselines by crate name, so the cut compares `kuic-sock` against `moq-sock` `0.2.0` by hand. **Justification**: groups the crate with `kuic` and never publishes a `moq-sock` `0.22.0`; `moq-sock` gets a pointer release instead.

### 3.4 Auth & Stats (`moq-auth`, `@moq/auth`, `moq-stats`)

- **`moq-auth` (`0.2.4` -> `0.22.0`) & `@moq/auth` (`0.2.3` -> `0.22.0`)**:
  - Pure-Rust `rind` signing/verification (`#7570`); mesh enrollment moved to `kixel.ai` (`#8756`); grants use `Prefixes` (`#9251`), unknown grant fields refused (`#8933`), typed `jti` (`#9001`), sub-second revalidate cadence refused (`#9354`).
  - From `#9919`: `Client::attach(&conn, Token)`, `Request::auth` moved into `Event` variants, `with_secret` returns `Result` (refuses empty secret), `Key::to_base64` / `KeySet::to_json`, `RsaAdditionalPrime` removed, `moq auth verify` prints JSON, JS `Key.generate` leaves `kid` unset, `ClaimsInput` optional `root`, JS CLI writes base64url keys only. **Justification**: fixes real foot-guns (empty secret, silent attach failure, invalid event/auth combos, Rust/JS CLI divergence).
- **`moq-stats` (`0.2.26` -> `0.22.0`)**:
  - Typed `Epoch` (`#7769`), per-root publication (`#9384`), fallible constructors (`#9874`); from `#9919`: `Config::prefix` is `moq_net::Prefix` (no panic on `*`), empty `consume::Config` dropped, `totals_track() -> &'static str`. **Justification**: eliminates panics.
  - From `#9961`: `Error::ZeroInterval` becomes `Error::ShortInterval`, refusing any publish interval under 1 ms (relay `stats.interval` likewise). Presence and prefix tracks keep their plain names, keyed by wall-clock milliseconds, and drop the keys below each hold's first group. **Justification**: group keys are wall-clock milliseconds, so a shorter interval could reuse a key.

### 3.5 Formats & Containers (`hang`, `@moq/hang`, `moq-msf`, `@moq/msf`, `moq-json`, `@moq/json`, `moq-mux`, `moq-archive`)

- **`hang` (`0.21.25` -> `0.22.0`) & `@moq/hang` (`0.5.4` -> `0.22.0`)**:
  - `hang-04` catalog reshape (`sync`, no `identity`, no `warmup`, `mpegts`, timestamped updates), raw/CTS decoders (`#9553`), CMAF on-demand chunk (`@moq/hang/cmaf`), `Timeline` removed.
  - From `#9924` (revised): `Catalog::subscribe` stays `async` and resolves track info after starting the consumer (mirroring `moq_mux::catalog::Subscribing`); `clock.wall()`; `bitrate` `Option`/`undefined` past `u64` (removes `u64::MAX` sentinel); `CatalogExt`/`Extra` moved in from `moq-mux`; JS `Catalog.track(config, id)` order aligned with Rust; dead `TrackSchema`/internal schema helpers removed; report durations typed as `@moq/clock` `Duration`/`Wall`. **Justification**: eliminates sentinels, dead schemas, silent subscribe errors, and Rust/JS mismatches.
- **`moq-msf` (`0.5.2` -> `0.22.0`) & `@moq/msf` (`0.3.1` -> `0.22.0`)**:
  - Updated for draft changes (`#9553`, `enum_variant_added` / field cleanups).
- **`moq-json` (`0.5.22` -> `0.22.0`) & `@moq/json` (`0.4.3` -> `0.22.0`)**:
  - Writes take explicit broadcast-clock timestamp (`#8938`), compression moved to track (`#7046`), clean unwanted drop (`#9882`); from `#9924`: `checkpoint_records: Option<NonZeroUsize>` (no assert panic), JS removes internal `diff`/`merge`/`Diff`, adds `abort()`/`close()`/`schema`/`end`/`range` parity. **Justification**: removes panics and completes Rust/JS feature parity.
- **`moq-mux` (`0.10.25` -> `0.22.0`)**:
  - Single broadcast clock + `Timebase::shift` (`#7218`, `#9633`), `Playout` + `Delay` (`#7864`, `#8984`), `Timed` catalog consumer (`#9875`), `h264`/`h265` Annex B names (`#9129`), `Finished` handle (`#8946`), `seek` removed (`#9848`), TS passthrough + splice (`#8951`, `#9069`).
  - From `#9923`: `import::Container` -> `Demuxer`, `catalog::hang::Container` -> `Wire`, `codec::legacy` public (fixes unnameable `Error::Legacy`), `Gap::duration` and `reorder` take `std::time::Duration`. **Justification**: resolves 4-way `Container` name collision, unnameable error, and `Timestamp`-as-duration abuse.
- **`moq-archive` (`0.0.25`, stays on experimental `0.0.x` line)**:
  - Format v2 (`#8932`), `Info` `#[non_exhaustive]` with `Option<Timescale>`, `Error::Moq(moq_net::Error)` (`#9924`). **Justification**: preserves typed network errors and future-proofs `Info`.

### 3.6 Native Media & Transcode (`moq-audio`, `moq-video`, `moq-transcode`, `moq-gst`; `moq-nvenc` retired as `kodecs-nvenc`, `moq-v4l` retired as `kodecs-v4l`, `moq-vaapi` retired as `kodecs-vaapi`)

- **`moq-audio` (`0.1.24` -> `0.22.0`)**:
  - Shared capture (`#7706`), multi-mix bus (`#7726`), optional audio `Kind` + voice silence gating (`#9000`), `#[non_exhaustive]` `playback::Device` and `decode::Read` (`#9797`), compile-trim features dropped (`#8851`).
  - From `#9923`: `Layout::Discrete(NonZeroU32)` (no zero-channel panic/validate), `Frame::new(timestamp, data)`, `Gap::duration` as `Duration`.
- **`moq-video` (`0.1.24` -> `0.22.0`)**:
  - GPU `Surface` encode + `encode::Producer` following grant (`#8964`), typed device + cursor selection (`#8940`), MediaCodec flush/Android support (`#9908`), compile-trim features dropped (`#8851`).
  - From `#9923`: `Kind` -> `Backend` (resolves collision with `moq_audio::encode::Kind`), `Error::{Render, Codec}` hold `String` instead of `anyhow::Error`, `decode::Read` `#[non_exhaustive]` with `Duration` gap, `decode::Consumer` gains `max_delay` controls, `Frame::new(ts, surface)` & `Encoded::new(ts, payload, keyframe)`.
- **`moq-transcode` (`0.1.24` -> `0.22.0`)**:
  - Clockless source catalog mirroring (`#9714`); from `#9923`: `Config` nested under `decoder.*` / `encoder.*` / `resize`, `Error: Clone`, `active::Update: Clone + Debug + #[non_exhaustive]`, `ladder::Error` uses `Rate`.
- **`moq-nvenc` / `moq-v4l` / `moq-vaapi`**:
  - `moq-nvenc` left this repository as `kodecs-nvenc` (moq-dev/kodecs), which gets no 0.22 release; its breaks since 0.1.2 (`#9363`, `#8693`, `#8461`) go in the cut's top-level release notes (`migrate-0.22/media-apps.md`), since `kodecs-nvenc`'s `MIGRATE.md` covers `#9363` and `#8693` but not `#8461`, and the cut writes no `moq-nvenc` MIGRATE section.
  - `moq-v4l` is now `kodecs-v4l` from moq-dev/kodecs, which gets no 0.22 release.
  - `moq-vaapi` is now `kodecs-vaapi` from moq-dev/kodecs, which gets no 0.22 release; its breaks since 0.2.1 (`#8235`, `#8921`, `#9367`) go in the cut's top-level release notes (`migrate-0.22/media-apps.md`), since `kodecs-vaapi`'s `MIGRATE.md` covers only the rename and the encoder `Config` literal.
  - Soundness fixes (`#9363`, `#9366`, `#9367`) and API trimming (`#8921`: `moq-vaapi` exports only what `moq-video` uses, explaining its 1,538-line diff of removed raw bindgen items). **Justification**: eliminates UB and massive bindgen leakage.
- **`moq-gst` (`0.4.28` -> `0.22.0`)**:
  - `tls-disable-verify` becomes `connect-tls-insecure` ([#9360](https://github.com/moq-dev/moq/pull/9360)), and the `encoder` request pad property is removed. `quic-keep-alive` becomes `quic-ping-interval`. A value of `0` now derives the PING interval from the idle timeout. `api-diff` checks Rust symbols, so these GObject property changes require a separate migration note.
  - `quic-idle-timeout` becomes `connect-idle-timeout` and takes a nullable duration string. Replace `0` with `none` and append a unit to explicit millisecond values. Null keeps the transport defaults. [#10412](https://github.com/moq-dev/moq/pull/10412)

### 3.7 Browser Media & App Packages (`@moq/signals`, `@moq/publish`, `@moq/watch`, `@moq/room`, `@moq/obs`)

- **`@moq/signals` (`0.2.6` -> `0.22.0`)**:
  - Notifies on every change (`#8942`); `#9921`: `Getter.watch` required; framework-free package after removing `@moq/signals/solid` (`#8446`), `@moq/signals/dom` (`#9921`), and `@moq/signals/react` (`#9956`). **Justification**: trivial 20-50 line adapters belong in each app, leaving `@moq/signals` with zero framework peer dependencies.
- **`@moq/publish` (`0.5.6` -> `0.22.0`)**:
  - `announce="never"` removed, stats/feedback reporting (`#7222`), `#9921`: `Broadcast.net`/`join` -> `out.active`/`out.join`, `*Output` read-only `Getter`s, `readonly` knobs, `CatalogProducer.serve` and `Source.Device.capture` private, `OffscreenCanvas` support, `Preview.Transcode` hidden. **Justification**: aligns reactive `in`/`out`/knob contract with `@moq/watch`.
- **`@moq/watch` (`0.6.6` -> `0.22.0`)**:
  - Nested `Player` inputs (`video.*`, `audio.*`, `text.*`), independent `muted`/`volume`, viewer PROBE claims, disabled rendition deselection, CMAF lazy import, `#9921`: `*Output` read-only `Getter`s, `Audio.Emitter.source` -> `decoder`, `Stats.{frames,bytes}`, `<moq-watch>.catalog` getter symmetry, `Text` cue helpers private, `OffscreenCanvas` support.
- **`@moq/room` (`0.2.1` -> `0.22.0`)**:
  - `Room.remotes` `ReadonlyMap` (`#9365`); `#9921`: 21 low-level exports nested under `Metadata` and `Paths`, `TRACK.{chat,location}` removed (hang.live-specific), `Remote.{attach,detach,empty}` replaced by reactive `camera`/`screen` props, `Chat` `close`/`next`, `Member` props object, `Local` switches `boolean | Signal`.
- **`@moq/obs` (new)**:
  - `Obs.make` hidden, `Stats.bitrate` optional (`#9921`), `Config.{video,audio}.bitrate` in bps (`>= 10_000` bps video / `>= 6_000` bps audio floors, `#9956`).

### 3.8 Relay, Gateways & CLI (`moq-relay`, `moq-rtmp`, `moq-hls`, `moq-srt`, `moq-rtsp`, `moq-webrtc`, `moq-cli`, NixOS)

- **`moq-relay` (`0.17.18` -> `0.22.0`)**:
  - Built-in ACME removed (`#7803`), cluster polls its own work (`#7626`), bitrate enforcement (`#7535`), cluster peers drop `egress` (`#9387`), config names reconciled (`#8924`), NixOS `cluster.rootUrl` -> `cluster.connect` list (`#7343`, `#8924`), `cluster::Shared` private (`#9874`).
  - From `#9930` (revised): non-generic `Connection::new`, `Relay::addr` removed (use `quic_addr`), `auth::Token` -> `Granted`, `fetch_group` removed, `web::Builder` (eliminates `Arc::get_mut` panics), `handoff` supervisor moved to binary, `parse_and_merge` returns `Parsed` instead of `exit(0)`; `pub mod internal` stays `internal`.
- **Gateways (`moq-rtmp` `0.3.25`, `moq-hls` `0.5.25`, `moq-srt` `0.3.25`, `moq-rtsp` new, `moq-webrtc` new)**:
  - Unified session admission (`#8949`), upstream `str0m` (`#8963`), WebRTC binds UDP at startup (`#8935`), P2P/STUN removed (`#8771`).
  - From `#9930`: RTMP `with_tls(Tls)` + `Request::handshake` + error propagation from `Publish::accept`/`Play::accept`; HLS infallible `Server::new`/`Broadcaster::new` + typed `Path`; SRT `Config` struct + validated `resource`; RTSP `Client::new(url, Config)`; WebRTC `Error: Clone`. **Justification**: eliminates silent drops, panics, and third-party type leaks.
- **`moq-cli` (`0.14.x` -> `0.22.0`)**:
  - From `#9919`/`#9930` (revised): `moq auth verify` JSON output, `moq auth serve` `--limits-*` and `unix://` URLs; bare `--listen`/`--connect` kept on gateway subcommands; `--max-delay` (instant/variable-latency sinks) kept distinct from `--delay` (fixed-delay paced sinks).

### 3.9 Bindings (`moq-ffi` + Wrappers) & `libmoq`

- **`moq-ffi` (`0.4.28` -> `0.22.0`) & Python / Kotlin / Swift / Go / Dart / C++ / OBS**:
  - Exact `{value, scale}` timestamps (`#6946`), `Time` anchor (`#9190`), groups keyed by frame 0 (`#9848`), `Delay { min, max }` (`#7697`), datagram tracks (`#7847`), byte-stream simulcast ladders (`#7699`), extensible enums + selector objects (`#9359`), Android API 26 + MediaCodec + static `libc++` (`#9908`), Kotlin published to `maven.moq.dev` (`#9905`), stripped local symbols + TLS read-once + `Targets` `RUST_LOG` (`#9900`).
  - From `#9920` (revised): optional EOF returns on request handlers, `reject_unauthorized()` replacing `401/403` sentinel, `Dropped` + 4 protocol kinds + `Retry` everywhere, async video encode/producer with 1-in-flight `Busy` bound (removes `pollster::block_on` stalls), `MoqClient::connect` stays `async`, `MoqMediaCatalogConsumer::subscribe` stays `async` resolving track info after starting the consumer, default server session isolation (`Server.route()` removed), `audio`/`video` codec namespaces, Kotlin/Dart `Moq.close()` handle release, Go drops `ffi.*` leaks.
  - From `#9961`: `MoqTrackProducer.create_group` and `skip_groups` move to `MoqTrackRequests`, which also gains `drop_groups(start, end)`; the producer gains `skip_to(end)` and `drop_to(end)`, which drops as not found.
  - From [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112): `MoqTrackProducer.skip_to` / `drop_to` are gone again (use `MoqTrackRequests.skip_groups` / `drop_groups`), `MoqGroupProducer.abort()` takes no error code and gives the copy up for now (readers get a `Cancel` protocol error), and `MoqGroupProducer.skip()` is added; the Python, Go, Swift, Kotlin and Dart wrappers mirror it (`abort()` / `Abort()`, `skip()` / `Skip()`).
  - From `#9923`: `MoqVideoEncoderKind` -> `MoqVideoEncoderBackend`.
  - From `#9969`: a peer's stream `CANCELLED` is `MoqError::Protocol` (scope `Stream`, kind `Cancel`) rather than `Cancelled`, which now only means this side cancelled a handle; a clean session close stays `Closed`, so `is_shutdown` still holds for it.
  - From `binding-zero-timeouts.md`: remove zero timeout sentinels in `moq-ffi` + delete dead `MoqError::Reject`.
  - **Justification**: `0.22.0` is the last UniFFI minor before `rust2-ffi`; fixing semantic bugs (server cross-session leak, UI-thread blocking video encode, `401/403` sentinel, missing `Retry`, catalog subscribe error propagation) now ensures hand-written wrapper APIs stay stable across the exporter switch.
- **`libmoq` (`0.6.27` -> `0.22.0`, final hand-written release)**:
  - Already breaks `0.6.27` for core protocol/model changes (`moq_publish_track_group(track, payload, size, &ts)`, routes, datagrams, `moq_delay`, `moq_state_callback`, signed priorities, `moq_decode_*_read`).
  - From `#9961` (no released ABI break: both were added after `0.6.27`): `moq_publish_track_create_group` and `moq_publish_track_skip` become `moq_publish_requests_create_group` and `moq_publish_requests_skip` on a track request handler, and `moq_publish_track_skip_to(track, end)`, `moq_publish_track_drop_to(track, end)` and `moq_publish_requests_drop(dynamic, start, end)` are added.
  - From [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112): `moq_publish_track_skip_to` / `moq_publish_track_drop_to` are removed again (unreleased), `moq_publish_group_skip(group)` is added, and `moq_publish_group_abort(group)` drops its `error_code` argument, breaking `0.6.27`'s signature. This case overrides the additive-only policy below and §1.6 (maintainer decision, 2026-12-01, [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112)): a C caller fails to compile until it drops the argument, while a binary built against `0.6.27` still links and runs, its extra argument ignored. Migrate `moq_publish_group_abort(group, code)` to `moq_publish_group_abort(group)`.
  - From [moq-dev/moq#10688](https://github.com/moq-dev/moq/pull/10688) (§1.6): `moq_bandwidth_consumer_changed` takes `(consumer, on_status, user_data)`; a NULL or zeroed `moq_track_info` is untimed and `timescale_present` is gone; `moq_encode_audio` / `moq_encode_video` take `(broadcast, name, name_len, input, output, options)` with a new `moq_audio_encode_options`, `moq_audio_codec` enum, and `uint64_t` audio bitrate and frame duration; the nine `MOQ_ERROR_*_NOT_FOUND` codes collapse onto `MOQ_ERROR_NOT_FOUND`.
  - **Policy**: No further breaks until `moq-c` replaces it (`#9922`'s `reject` break stays dropped; `binding-zero-timeouts.md` skips `libmoq`).

### 3.10 Auto-Trait Regressions (`just api-diff`)

`cargo-semver-checks` reported these auto-trait losses between crates.io and `main` (tracked in [quest/m3/release/migrate-audit.md](/quest/m3/release/migrate-audit.md)):

- **`Send` lost**:
  - `kio::waiter::Hold` (`Send` + `Sync`): intentional (holds `!Send` thread-local waiter registration).
  - `moq-nvenc` (now `kodecs-nvenc`, no 0.22 release): `RegisteredResource`, `Buffer`, `Submission`, `Bitstream` (`#9363` CUDA context soundness fix; intentional).
  - `moq-vaapi` (now `kodecs-vaapi`, no 0.22 release): `_VAImage`, `_VAImageFormat` (a cargo-semver-checks false positive: `#8921` hid the underscore names behind aliases).
- **`Sync` lost**: `moq-relay`'s `Cache`, `cluster::Options`, and `auth::Lease`, documented, not restored (maintainer, 2026-12-01). The accidental losses verified 2026-11-30 (`moq-json` `window::{Group, Consumer, Decoder}` and `stream::{Consumer, Decoder}`, `moq-mux` `container::fmp4::Import`, `moq-hls` `Import`, `moq-video` `decode::Consumer`) were restored by [moq-dev/moq#10183](https://github.com/moq-dev/moq/pull/10183), which asserts each `Sync` at compile time.
- **`UnwindSafe` / `RefUnwindSafe` lost** (documented, not restored; maintainer, 2026-12-01): `moq-mux` exports and `container::fmp4::Import`, `moq-tokio::{Connection, mdns::Discovery}`, `moq-audio::{Sink, Status}`, `moq-relay::Auth`, `moq-transcode::{Transcoder, Config}`.

---

## 4. `MIGRATE.md` Cut Generation Checklist

The landed-so-far pass (2026-11-30) audited every break through `18ec1af051`, by then including `#9919`, `#9920`, `#9922`, `#9923`, `#9924`, `#9930`, `#9956`, `#9967`, and `#9970`, and wrote its corrections and missing notes per package in [`/migrate-0.22/`](/migrate-0.22/README.md), which resolves the drift listed below. The cut's delta pass starts there; see [the audit quest](/quest/m3/release/migrate-audit.md).

When `m2` finishes and `just version 0.22.0` runs on the cut PR, generate the `## <prev> -> <next>` section in each changed package's `MIGRATE.md` (58 files total), using each package's actual candidate version (`0.22` for shared-minor packages, no new section for `kio` unless it changed after its published 0.7.0, `0.8` for `qmux`, `0.4` for `@moq/qmux`, and the experimental version for `moq-archive` and `dart/moq`), from:

1. **This document + final `just api-diff`** after `#9919`, revised `#9920`, revised `#9922`, `#9923`, revised `#9924`, revised `#9930`, `#9969`, `binding-zero-timeouts.md`, `#9967`, and `#9956` settle.
2. **Known `MIGRATE.md` drift to clean up** (tracked in `quest/m3/release/migrate-audit.md` and `quest/m3/release/cut.md`):
   - Collapse overturned `## Unreleased` entries (`used` -> `wanted` in `rs/moq-json` and `js/net`; drop dead `moq_auth::mesh`/`moq_crypto::sign` in `rs/moq-auth`; drop `route_key`/`export_keying_material` in `rs/moq-net`; update `#5803` moq-transport timestamp check; drop rind 0.3 `UnsupportedCpu` entries across 7 crates).
   - Add unmarked breaks: `#9529` (default `recv_group`/`recvGroup` order flipped to newest-first), `#6522` (`moq-cli`/`moq-gst` renames), `#7343`/`#8924` (NixOS `cluster.rootUrl` -> `cluster.connect`), removed `moq-transport` drafts (`14`-`17`, `19`, `21`), `moq-gst` removed `encoder` pad property, `moq-relay` removed `moq_relay_stale_datagrams_total`, `moq-cli` `--connect-once` removal & `MOQ_LISTEN_TLS_*` -> `MOQ_HLS_TLS_*`, `moq-webrtc` title/dead `wire::Source`, `moq-archive` v2 format (`#8932`), `rs/libmoq` & `c/moq` stale `moq_origin_route_prefix` names.
   - Rewrite `rs/moq-net`'s unreleased "Frames carry their arrival time" entry: `Frame::arrived()` became the public field `Frame::created` (`#9967`, `#10034`), so a struct literal names `created` (`Instant::ZERO` until a group write stamps it); mention `group::Consumer::created()` and `@moq/net`'s `created`.
   - Document retired packages (`moq-flate`/`@moq/flate`, `moq-pattern`/`@moq/pattern`, `moq-binary`/`@moq/binary`); `moq-e2ee` carries its own guide (`#10184`).
   - Compile-check all code blocks in the cut's `MIGRATE.md` sections.
