# [M] Graduate rattle/moq_webrtc (mux, ice, rate, sdp) from kixel-ai/snek

## Goal

Graduate `kixel-ai/snek`'s proven `#![never_panics]` `#![total]` `rattle/{moq_webrtc,webrtc_mux,webrtc_ice,webrtc_rate,webrtc_sdp}` crates (UDP demux/address-claim authorization, ICE check/confirm driver, credit-metered egress/ingress rate limiting, SDP section rewrite bounds, and keyframe parameter-set prefix extraction) into `moq-dev/moq/rattle/`, reconcile post-`b4a2b70402` drift (including [webrtc-sharded-udp.md](/quest/0.24/webrtc-sharded-udp.md) ufrag-routed worker demux if already landed), cut `rs/moq-webrtc` over via `snek`/`mir2rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), and delete the superseded hand-written Rust mux/rate/SDP/keyframe-prefix modules.

Non-goals: replacing `str0m` / `rind-str0m` with `kodecs-webrtc` (split into independently landable [webrtc-adopt-kodecs.md](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md)); replacing `axum`/`reqwest` WHIP/WHEP HTTP or Tokio UDP sockets here (handled in [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md)); breaking `rs/moq-webrtc` public APIs or WHIP/WHEP wire contracts.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap, split into two `[M]` quests in review): ✅ graduate `kixel-ai/snek`'s five proven `moq_webrtc` / `webrtc_*` crates immediately in `0.24` without waiting on `kodecs-webrtc`'s crates.io release (rejected: bundling `str0m` replacement and 5-crate Rattle graduation into one oversized PR).

### Steps

1. **Import and reconcile `rattle/{moq_webrtc,webrtc_mux,webrtc_ice,webrtc_rate,webrtc_sdp}`:**
   - Copy all five crates from `kixel-ai/snek/rattle/` into `moq-dev/moq/rattle/`, dropping `snek`-only `[oracle]`/`parity` harnesses and migrating unique regression vectors from `parity/webrtc` into permanent `rs/moq-webrtc` tests.
   - Reconcile post-`b4a2b70402` drift in `rs/moq-webrtc` (including ufrag-routed worker demux if [webrtc-sharded-udp.md](/quest/0.24/webrtc-sharded-udp.md) landed first).
2. **Cut `rs/moq-webrtc` over and delete hand-written Rust logic:**
   - Add std-only zero-`build-dep` `rs/moq-webrtc/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route `rs/moq-webrtc` mux/ICE-driver/rate/SDP/keyframe-prefix logic through `rattle/moq_webrtc`, and delete the superseded Rust modules.
   - Document proven-vs-tested trust boundaries in `rs/moq-webrtc/README.md`.
3. **Verify & retire `snek` shadow ports:**
   - Run `snek prove --check`, `snek upload`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-webrtc`, `just api-diff --deny`, and `just ci`, and notify `kixel-ai/snek` to retire its frozen `moq_webrtc` / `webrtc_*` shadow ports.

Public API: none. Wire: none.

## Role

- advice - native Rattle graduation, 64-bit MIR proofs, and `mir2rs` cutover

## Related

- [Replace str0m with kodecs-webrtc and shared RTP NACK ring in moq-webrtc](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md) - sibling quest replacing `str0m` with published `kodecs-webrtc`
- [Shard moq-webrtc UDP demux with ufrag-routed workers and batched I/O](/quest/0.24/webrtc-sharded-udp.md) - ufrag-routed UDP demux reconciled with `rattle/webrtc_mux`

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
