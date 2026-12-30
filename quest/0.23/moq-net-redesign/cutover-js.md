# [L] Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror

## Goal

Eliminate the hand-maintained 90k-LOC (`~203k` total LOC, `210 KB` Brotli) TypeScript mirror in `js/net` (`@moq/net`) by cutting `@moq/net` over to the redesigned Rattle crates compiled via `snek js` (`mir2wasmgc` WasmGC backend, ESM top-level `await load()` + `"workerd"` static-module export, mirroring [moq-auth-rattle/js-cutover.md](/quest/0.24/moq-auth-rattle/js-cutover.md)), or, only if `snek js` lags `0.23.0`, shipping a thin edge-only TypeScript client sharing the exact same single-range `Subscription`, `Prev`, `Mode::Timing`, `Compression::Deflate`, and `Origin` public TypeScript API (speaking unified zero-HoLB `moq-lite-08-wip` `SUBSCRIBE` with wire-internal `Mode::Info`, uni `GROUP` streams, and `SUBSCRIBE_DROP` reason, zero `0x3 FETCH`). Both paths MUST unconditionally preserve published `moq-lite-01..07`, `moq-lite-08-wip`, and `moq-transport` interoperability (`AGENTS.md`: never drop published wire versions) and pass full Rust <-> JS interop (`just test interop --all`).

Non-goals: keeping the legacy 90k-LOC `moq-lite-07` relay/cache/resume TypeScript engine alive, adding browser relay-mesh routing to `@moq/net` (browser `kixel-00` link lives in `@kixel/net` per [js-kixel-net.md](/quest/0.23/kixel-net/js-kixel-net.md)), or breaking `@moq/net`'s DOM-free/WebWorker/Bun/Node/`workerd` portability.

## Plan

Runs in Wave 4 after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) so Rust `moq-lite-08-wip`, `moq-lite-07`, and `moq-transport` endpoints are live for immediate bidirectional interop testing.

- **Backend selection (settled 2026-12-28 maintainer decision; primary: `snek js` WasmGC + ESM top-level `await`):**
  - **Primary path (`snek js` WasmGC):** Target `snek js` (`mir2wasmgc`) with ESM top-level `await load()` + `"workerd"` static `WebAssembly.Module` export (Chrome 119+, Firefox 120+, Safari 18.2+, Node 22+, Bun, `workerd`, matching [moq-auth-rattle/js-cutover.md](/quest/0.24/moq-auth-rattle/js-cutover.md)). Compile the full redesigned Rattle core + wire adapters (`live_track`, `live_datagrams`, `group_cache`, `fetch_coalesce`, `route_node`, `track_bridge`, `track_reader`, `moq_lite08`, **`moq_wire_lite07` + `moq_wire_lite06`** for published `moq-lite-01..07`, and `moq_wire_ietf`) into `.gitignore`d `js/net/src/generated/`, wrap with thin WebTransport / `@moq/web-transport` / `@moq/qmux` async IO and an explicit `Z_SYNC_FLUSH`-capable DEFLATE codec (such as Rattle `rattle/flate` compiled into WasmGC or the retained JS sync-flush DEFLATE codec; do NOT use Web `CompressionStream`, which lacks per-frame `Z_SYNC_FLUSH` and finalizes on close), and bundle artifacts in `dist/` so published `@moq/net` npm tarballs need zero `snek`/Rattle tooling.
  - **Contingency path (thin edge-only TS client):** Only if `snek js` hits a verified blocker on `0.23.0`'s timeline (record the concrete blocker and file a follow-up issue to swap internals to `snek js` once cleared), implement a thin edge-only TypeScript client supporting **`moq-lite-08-wip`**, **published `moq-lite-01..07`** (so `0.22` relays with `AUTH`, identities, and hidden-path discovery stay 100% reachable), and **`moq-transport`** (Draft-18/20/22/23) with no relay `RouteTable`, no `resume::Reader`, no `Misses`, and no `Hole::Old`, keeping the exact same `@moq/net` public API.
- **Public `@moq/net` API alignment (mirroring `cutover-rs.md` per `AGENTS.md` Cross-Package Sync):**
  - Single-range `Subscription` (`start`, `end`, `priority`, `order`, `maxDelay`), preserving relative/absolute timestamp `Start` (`Latest`, `Live { maxDelay }`, `Time`, `Oldest`), bounded `End`, and zero-HoLB uni-stream-per-group streaming on `moq-lite-08-wip` (keeping `Mode::Info` wire-internal).
  - Group `key` + `prev` (`First | Group(key) | Unknown`), single-frame ceiling `32 MiB` + live sliding window (keeping `js/json` `Stream` working past 32 MiB), `Complete` / `abort()` (`bare FIN` retained in `GroupCache` as `Incomplete`) / `skip()`, and `FetchHandler`.
  - Preserve per-track `Compression::Deflate` in `@moq/net` (do NOT compress `catalog.json` payloads in `js/json` / `js/hang`).
  - Expose the clean Kixel `Service::Moq` (`0x20..0x2F`) attachment seam so [js-moq-over-kixel.md](/quest/0.23/kixel-net/js-moq-over-kixel.md) plugs `@moq/net` onto `@kixel/net` ([js-kixel-net.md](/quest/0.23/kixel-net/js-kixel-net.md)) without re-touching deleted legacy files.
  - Preserve the DOM-free `.d.ts` that `js/common/smoke.ts` checks, multi-runtime compatibility (browsers, Node, Bun, Cloudflare Workers/`workerd`), [#14930](https://github.com/moq-dev/moq/pull/14930)'s fail-closed discriminated-union `Connection.ConnectProps` / `Connection.Props` validation, and [#14819](https://github.com/moq-dev/moq/pull/14819)'s reconnect mode API.
- **Update JS workspace consumers & delete legacy `js/net`:**
  - Update `js/hang`, `js/json`, `js/watch`, `js/publish`, `js/room`, `js/stats`, `js/msf`, `js/net/api/index.api.md`, and `sh/dispatch.d/js.sh` / `quest.toml` (`rattle/**` inputs if using `snek js`).
  - Delete legacy hand-ported `js/net/src/{resume,cache,misses,...}.ts` (~90k non-test LOC + ~113k legacy TS test LOC, including pre-`0.22.4` `Stall` and relative-Unix-path shims) and update `sh/size/bundles.ts` baselines (targeting a steep reduction from 210 KB Brotli).
- **Verification:**
  - Mark PR title `!` and document breaking `@moq/net` changes in PR `## Impact` (for `js/net/MIGRATE.md` at release cut).
  - Document the runtime requirements (WasmGC minimum versions + ESM top-level await) and proven-vs-tested trust boundary in `js/net/README.md` and `doc/lib/js/net.md`.
  - Run `just js check`, `just js test`, `just test interop --all` PLUS explicit pinned `--versions` interop passes covering EVERY promised wire version individually (**`moq-lite-08-wip`**, **`moq-lite-07`**, **`moq-lite-01..06`**, and **`moq-transport` Draft-18, Draft-20, Draft-22, and Draft-23**, extending the interop harness for `moq-lite-08-wip` and Draft-23 instead of relying on `VERSIONS=auto`), `just js release` dry-run tarball smoke test (Node, Bun, esbuild bundle, Chromium, `workerd` check), and `just ci`.

Public API: breaking in `@moq/net` (`js/net` API aligned with `cutover-rs.md`, plus WasmGC + ESM top-level await runtime floor when compiled via `snek js`). Wire: activates redesigned `moq-lite-08-wip` in `@moq/net` while unconditionally preserving published `moq-lite-01..07` and `moq-transport` Rust <-> JS interop.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - establishes the redesigned Rust wire endpoints and final `0.23` public API shape

## Related

- [Graduate @moq/auth (js/auth) authorization core to WasmGC via snek js](/quest/0.24/moq-auth-rattle/js-cutover.md) - shares the `snek js` WasmGC top-level `await load()` and `workerd` packaging pattern
- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - flips `[kixel]` default on once Rust and JS cutovers pass interop

## Hosts

- linux - `snek js` / `snek prove --check`, `just test interop --all`, and `just ci` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
