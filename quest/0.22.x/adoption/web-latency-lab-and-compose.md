# [M] Build browser Latency & Pull-on-Demand Lab, zero-Nix Docker Compose demo, and meet.html polish

## Goal

Ship zero-setup "5-second wow" demos inside `demo/web/` and `demo/compose.yml` that visually prove sub-second latency, per-viewer latency budgets, pull-on-demand bandwidth savings, and multi-party WebRTC-free rooms without requiring Nix or local compilation.

Non-goals: creating a new standalone Cargo+npm demo workspace (see [delete-demo-relay-free](/quest/0.22.x/delete-demo-relay-free.md)), adding `@moq/*` runtime deps to `doc/`, or deploying `moq.dev/lab` directly from this repo (tracked downstream in [moq-dev/moq.dev#384](https://github.com/moq-dev/moq.dev/issues/384)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ build `lab.html`, `minimal.html` (`esm.sh`), `demo/compose.yml`, and `meet.html` polish in `demo/web/`, and track public `/lab` hosting as a follow-up issue in `moq-dev/moq.dev` ([moq-dev/moq.dev#384](https://github.com/moq-dev/moq.dev/issues/384)) (rejected: local-only without `moq.dev` follow-up; embedding an `esm.sh` lab in `doc.moq.dev`; dropping the browser lab).

Steps:

1. **Interactive Latency & Pull-on-Demand Lab (`<moq-lab>` custom element + `demo/web/src/lab.html`)**:
   - Ship `<moq-lab>` as an importable custom element exported as `./lab` from `@moq/demo` (`demo/web/package.json`, following `demo/carla/web/package.json`'s `./element` export pattern and `demo/carla/web/src/element.ts`'s Shadow DOM and lifecycle pattern; if adding `sideEffects`, include `./src/highlight.ts` and `*.css` alongside `./src/lab.ts`, or omit `sideEffects`, so `vite build` does not tree-shake bare `import "./highlight"` in `index.ts`, `publish.ts`, and `stats.ts`), with `demo/web/src/lab.html` as a thin wrapper.
   - Accept separate publish URL, watch URL, and broadcast name (since publish and subscribe grants may be distinct), keeping all lab tracks (video and `@moq/json` metadata) inside that single broadcast.
   - Connect only when attached to the document and configured, and tear down connections and UI cleanly on removal (`disconnectedCallback` + cleanup).
   - Self-loopback publisher drawing a live millisecond wall clock + scrolling motion + bit-strip frame-ID bar (reusing the proven encoding/probing format from `bench/browser/page/media.ts`) into a `<moq-publish>` or `@moq/publish` pipeline over the configured publish URL (defaulting in `lab.html` to `https://cdn.moq.dev/anon` or the local relay URL).
   - Two side-by-side `<moq-watch>` viewers subscribed to the same broadcast over the configured watch URL: Viewer A (`delay="instant"` / `100ms`) vs Viewer B (interactive `delay` slider from `50ms` to `5s`), each showing a live bit-strip-measured glass-to-glass ms readout and skipped-group counter.
   - Optional side-by-side LL-HLS pane when given an `moq export hls --low-latency` URL of the same broadcast.
   - Pull-on-demand control: pausing/hiding viewers (`visible="never"`) shows publisher upload bitrate drop to 0 kbps live, then shows time-to-first-frame when resumed.
   - Live status strip showing active transport (`WebTransport QUIC` vs `QMux WebSocket`), negotiated wire version, and a `@moq/json` metadata track riding the same connection.
2. **Zero-build standalone HTML demo (`demo/web/public/minimal.html`)**:
   - Minimal self-contained HTML page importing `https://esm.sh/@moq/watch/element` (watching `bbb.hang` from `https://cdn.moq.dev/demo`) + `https://esm.sh/@moq/publish/element` (publishing to `https://cdn.moq.dev/anon`) so developers can `View Source` and run it directly with zero bundler.
3. **Polish `demo/web/src/meet.html` and `demo/web/README.md`**:
   - Add a 1-click **"Open 2nd Participant Tab"** button (pre-filled with the active room URL), live transport/RTT/simulcast rung badge, and cross-links to `meet.html` and `lab.html` in the `Other demos:` footers of `watch.html` and `publish.html`.
   - Replace the stale IETF-fork blurb and *"These are demos, duh"* prose in `demo/web/README.md`.
4. **Zero-Nix local full-stack demo (`demo/compose.yml`)**:
   - Add `demo/compose.yml` running `moqdev/moq-relay`, `moqdev/moq` (`import rtmp --listen 0.0.0.0:1935`), a pinned FFmpeg sidecar generating a live synthetic `testsrc2` + `sine` RTMP feed into `moq` (since `moqdev/moq` is a `scratch` image with no shell/FFmpeg and cannot depend on unreleased `import testsrc`), and a static `demo/web` server so non-Nix users run one `docker compose` command to get a live local stream with zero media downloads; document it in `doc/setup/index.md` and `doc/bin/demo.md`.
   - Verify with `just js check`, `just js test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [moq-dev/moq.dev#384](https://github.com/moq-dev/moq.dev/issues/384) - downstream issue to host `lab.html` publicly at `moq.dev/lab`
- [readme-first-screen](/quest/0.22.x/adoption/readme-first-screen.md) - links `demo/compose.yml` and the lab from `README.md`
- [delete-demo-relay-free](/quest/0.22.x/delete-demo-relay-free.md) - confirms new demos live in `demo/web/` rather than standalone workspaces

## Closes

- [#14113](https://github.com/moq-dev/moq/issues/14113)
