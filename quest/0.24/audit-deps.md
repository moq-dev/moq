# [M] Audit dependencies

## Goal

Direct dependencies across all ecosystems (manifests, flake inputs, toolchains, CI actions, container images, vendored code, forks, pins) are current, healthy, and worth their weight. Look for new releases since the last baseline (major/minor at or above 1.0, minor/patch below; skip commit-hash pins like nixpkgs) and read their notes for useful features, used deprecations, and removable workarounds; archived or unmaintained upstreams (research alternatives only for those); fork and vendored drift both ways (port worthwhile fixes, drop landed patches, replace forks with no local patches, link upstream issues for the rest); held-back majors and what blocks them; and unused or replaceable dependencies. Non-trivial upgrades, adoptions, workaround removals, fork ports, and replacements are follow-ups. Record the cutoff date as the next run's baseline. Run per [Recurring audits](/quest/README.md).

## Plan

Baseline: 2026-12-14 at [77e9ecf3c7](https://github.com/moq-dev/moq/commit/77e9ecf3c751427e197cec389f135aac7aee2b59), before the [audit fixes](https://github.com/moq-dev/moq/pull/11817). After those fixes, cargo-deny passed on the workspace and advisory checks passed on five standalone Cargo locks. All eight Bun projects and the Python lock passed. The 12 RustSec entries for `quinn-proto` and one for `quinn-udp` match Quinn's 13 published GHSAs, newest 2026-09-30.

### Check first

- Research each candidate's maintenance, performance, and API fit before a swap. Manual bumps respect Dependabot's one-day cooldown. Security fixes bypass it.
- Run `cargo deny check` at the root and `cargo deny --manifest-path <dir>/Cargo.toml --locked check advisories` for every other tracked `Cargo.lock`. Run `cargo upgrade --dry-run --incompatible allow --pinned allow --ignore-rust-version` in each workspace. The standalone locks are in `bench/cc-sim`, `bench/fanout/session`, `demo/carla/bridge`, `rs/kio/verify` and `rs/moq-net/verify-verus`. Keep cc-sim's historical comparison stacks pinned and move both `vstd` pins with `nix/verus.nix`.
- Run `bash sh/js/audit.sh`, then `bun outdated -r` at every tracked `bun.lock`. Check `0.0.x` ranges and `npm:` aliases separately. Fix a transitive Bun advisory with a targeted `bun update <pkg> --lockfile-only --ignore-scripts`. Check each override against its consumer before removing it. The root still overrides `minimatch`, `postcss-selector-parser@6`, `undici@7`, `vite@5` and `ws@8`.
- Check `sh/go/modzip` (`go list -m -u all` and `govulncheck ./...`) and the [Go toolchain audit](https://github.com/moq-dev/moq/issues/12063).
- Run `just sdk py-audit` and check Dependabot for versions hidden by Python environment markers. Both Python SDKs [require 3.11 or newer](https://github.com/moq-dev/moq/pull/11817#issuecomment-7714900395), which lets the audit tool use a patched `filelock`. Check the demo manifests and `test/quic-interop/requirements.txt` separately. CARLA's Python wheel must match its simulator and Unreal bridge. The voice demo's Pipecat pin carries MoQ binding and media timeline changes.
- The QUIC fork has no advisory feed. List `quinn-proto` and `quinn-udp` advisories on RustSec and GHSA, port any fix, and note it in `rs/kuic/README.md` (decided 2026-10-28). Only a [vendor sync](/quest/0.22.x/vendor-sync/README.md) advances the recorded upstream commit. [Kodecs](https://github.com/moq-dev/kodecs/blob/main/quest/m2/upstream-sync.md) now owns V4L2, NVIDIA, VA-API and libopus sync.

### Held versions

- Check consumers before treating duplicate Cargo versions as removable. Hakari generates `workspace-hack` from their requirements. The old `syn` and `winnow` rows there are transitive.
- Recheck [jemalloc 0.8](https://github.com/moq-dev/moq/issues/12067), [quick_cache 0.8](https://github.com/moq-dev/moq/issues/12066), [mdns-sd 0.23](https://github.com/moq-dev/moq/issues/12068), [wgpu 31](/quest/0.23/wgpu-31.md) and its `windows` 0.62 types. UniFFI 0.33 needs matching generators. `boytacean` 0.16.1 still pins `idna_adapter ~1.1`. `ashpd` 0.14 still brings zbus 6, whose 6.6.0 handshake is pipelined and fails with Ubuntu 24.04's Flatpak proxy. `json-patch` 6 changes RFC 6902 operations, while moq-json uses its RFC 7396 merge only in tests and benches.
- Recheck `deny.toml` unmaintained ignores for `paste` via jemalloc, `ttf-parser` via winit, `basic-toml` via [Askama](/quest/parked/askama-maintained.md), `zvariant*` and `zbus_names` via ashpd, and `chrono` and `humantime` via object_store and other consumers.
- Solid 2 needs stable `vite-plugin-solid` 3. Move Playwright with Chromium, `@libav.js/types` with the Nix runtime and both Fallow packages together. TypeScript 7 uses its bundled DOM library. Even though it declares `WebTransportConnectionStats`, 7.1.1-rc still lacks `estimatedSendRate`, `bytesSent` and `bytesLost` from `js/net/src/connection/stats.ts`.
- Kept on purpose: `tracing-android`, `humantime-serde`, `hex`, `send_wrapper`, `byteorder`, `assert_matches`, `cpu-time`, `stats_alloc`, the QUIC/UDP, UniFFI and LibAV forks, and JS's Zod, pako and UUIDv7. pako stays over fflate (measured 2026-12-06 at fflate 0.8.4, the first release with a correct sync flush): fflate saved 8.3 KB gzipped but encoded small frames and inflated large ones 2.5-3.8x slower, and its streaming inflate can neither stop mid-push nor report a final block, which the decoder's bomb guard and Rust parity need. `moq-gst` keeps its Rust 1.92 floor for GStreamer.

## Role

- advice

## Scheduled

- 2026-12-21 - one week after the 2026-12-14 dependency audit

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run once the next additive cycle opens
