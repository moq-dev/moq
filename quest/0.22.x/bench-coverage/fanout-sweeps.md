# [M] Sweep fan-out benchmarks over publishers and viewers and add HLS fan-out

## Goal

Sweep independent publisher/track and viewer axes in `moq-net` fan-out benchmarks (`session_delivery_paced`, `session_delivery_scale`, `track_fanout_group`, `track_fanout_frame`) and add concurrent request fan-out sweeps in `moq-hls` (`rs/moq-hls/benches/hls_export.rs`), reporting cost per delivered frame or response so super-linear scaling stands out.

Non-goals: WebRTC WHIP/WHEP fan-out benchmarks (already landed in [moq-dev/moq#12772](https://github.com/moq-dev/moq/pull/12772) at `rs/moq-webrtc/benches/webrtc_gateway.rs`), runtime optimizations, or protocol/public API changes.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12753](https://github.com/moq-dev/moq/issues/12753)):

- ✅ Plan remaining fan-out bench sweeps: add independent publisher×viewer sweeps in `moq-net` and concurrent request fan-out in `moq-hls`, leaving WebRTC to [moq-dev/moq#12772](https://github.com/moq-dev/moq/pull/12772) (now merged on `main`) (rejected: keeping existing single-axis/diagonal benches plus #12772 alone).

Follows [Non-browser benchmark coverage](/quest/0.22.x/bench-coverage/README.md) conventions: sweep both independent axes on every fan-out bench, verify complete payloads/responses before timing, keep setup and teardown outside timed calls, and keep every Nightly leg under its 1-hour paired budget.

- **`moq-net` session fan-out (`rs/moq-net/benches/session/mod.rs`, shared by `moq-net` `session` and `moq-relay` `session`)**:
  - `delivery_paced` (`session/mod.rs:1641`): currently varies `viewers ∈ [1, 16, 256]` with `publishers = 1`. Widen to an independent `publishers × viewers` grid (sized so `rust-session` and `rust-relay` remain comfortably under their 1-hour Nightly paired caps) and report cost per delivered frame (`items = frames` via `Case::frames`).
  - `delivery_scale` (`session/mod.rs:1649`): currently steps diagonally `publishers = viewers = n` for `n ∈ [16, 64, 256]`. Replace with an independent `publishers × viewers` rectangular grid (covering asymmetric high-publisher and high-viewer cells without blowing up `rust-session`/`rust-relay` runtime) reporting `items = frames`.
- **`moq-net` track fan-out (`rs/moq-net/benches/track.rs`)**:
  - `track_fanout_group` (`track.rs:718`) and `track_fanout_frame` (`track.rs:888`): currently use one track and sweep `FANOUT = [1, 8, 64, 512]` subscribers only (`track_fanout_frame` also lacks `items`). Widen both fixtures (`Fanout` / `FanoutFrame`) to sweep independent `tracks × subscribers` (e.g., `tracks ∈ [1, 8, 64]` × `subscribers ∈ [1, 8, 64, 512]`, sized for `rust-track`), setting `items = tracks * subscribers` so cost per delivered group/frame is reported across both axes.
- **`moq-hls` concurrent request fan-out (`rs/moq-hls/benches/hls_export.rs`)**:
  - Existing `segment_coalesce` (`hls_export.rs:276`) sweeps `groups × waiters` on a single rendition without reporting `items`, while `playlist` (`hls_export.rs:307`) and `segment_transmux` (`hls_export.rs:292`) exercise a single viewer only.
  - Add independent `renditions × waiters` (or `broadcasts × waiters`) concurrent request fan-out benchmarks covering concurrent segment requests (including coalescing across active renditions) and concurrent playlist requests (`master_playlist` / `media_playlist`), verifying every response matches the reference output and setting `items` to delivered frames/responses. Keep cases in `hls_export`, which `sh/gh/nightly.sh` already runs in `rust-gateways`.
- **Single-axis paths explicitly accounted for**:
  - `rs/moq-net/benches/memory.rs`: 1:1 in-memory transport zero-copy check (`memory::pair`) whose two axes are `streams × frame size` (multi-viewer fan-out lives in `session.rs`); document in the file and PR why a viewer axis does not apply rather than duplicating `session.rs`.
  - `bench/workloads/{fanout,fanout-heavy,audio-fanout}.toml`: `moq-bench --fanout` fixes one publisher by design (`rs/moq-bench/src/config.rs:380`), while multi-publisher × multi-viewer load is parameterized by `churn.toml` (`publishers` + `connections`) and `video*.toml` (`broadcasts` + `subscribe`); either add a local multi-publisher fan-out workload or record the existing workload split in `bench/README.md` and the PR body.
- **Verification**:
  - Run `--list` and `--test` across `moq-net` (`--bench session`, `--bench track`), `moq-relay` (`--bench session`), and `moq-hls` (`--bench hls_export`), verify per-item throughput output with `swole`, and check that `rust-session`, `rust-track`, `rust-relay`, and `rust-gateways` stay well within the 1-hour Nightly paired budget.
  - Update `bench/README.md` for any new benchmark cases or local workload files.

Public API: none. Wire: none.

## Closes

- [#12753](https://github.com/moq-dev/moq/issues/12753)

## Related

- [Performance audit](/quest/0.22.x/audit-perf.md) - originated the single-axis fan-out benchmark follow-ups
- PR [moq-dev/moq#12772](https://github.com/moq-dev/moq/pull/12772) landed WebRTC WHIP/WHEP fan-out benchmarks (`rs/moq-webrtc/benches/webrtc_gateway.rs`).
