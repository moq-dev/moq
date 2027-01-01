# [M] Replace str0m with kodecs-webrtc and shared RTP NACK ring in moq-webrtc

## Goal

Eliminate `str0m` and `rind-str0m` from `rs/moq-webrtc` (retiring the five post-0.26 `str0m` workarounds in [#13701](https://github.com/moq-dev/moq/issues/13701) and superseding the retired `parked/webrtc-kodecs-shared-rtp-nack.md` `str0m` wait) by adopting `moq-dev/kodecs`'s clean-room native-Rattle `kodecs-webrtc` crate once published on crates.io, hoisting RTP packetization and the 3,000-packet video NACK payload history into `kodecs-webrtc`'s shared immutable per-rendition history (cutting *N* x 3,000-packet video payload duplication down to 1 x shared history + lightweight per-viewer SSRC/sequence/SRTP state).

Non-goals: graduating `kixel-ai/snek`'s `moq_webrtc`/`webrtc_*` crates (split into parallel unblocked [webrtc-graduate-rattle.md](/quest/0.24/rattle-gateways/webrtc-graduate-rattle.md)); replacing `axum`/`reqwest` WHIP/WHEP HTTP or Tokio UDP sockets here (handled in [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md)); breaking `rs/moq-webrtc` public APIs or WHIP/WHEP HTTP/SDP wire contracts.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap, split into two `[M]` quests in review): ✅ overturn the 2026-12-26 wait on Rust `algesten/str0m` (`parked/webrtc-kodecs-shared-rtp-nack.md`, retired; the earlier `moq-dev/kodecs#555` proposal was a `str0m` fork closed `NOT_PLANNED`, whereas `moq-dev/kodecs` now implements clean-room native-Rattle `kodecs-webrtc` in-tree with shared immutable RTP payload history, awaiting crates.io publication via `kodecs/quest/m1/kodecs-webrtc-trusted-publisher.md`) (rejected: waiting indefinitely on `algesten/str0m`; maintaining a `str0m` fork).

### Steps

1. **Swap `str0m` + `rind-str0m` onto published `kodecs-webrtc`:**
   - Replace `str0m` and `rind-str0m` in root `Cargo.toml` and `rs/moq-webrtc/Cargo.toml` with published `kodecs-webrtc` (or `[external]` Rattle dependency once exposed by `moq-dev/kodecs`).
   - Delete the five post-0.26 `str0m` workarounds tracked in [#13701](https://github.com/moq-dev/moq/issues/13701) while keeping paused-clock DTLS-after-ICE and WHIP/WHEP interop tests passing.
2. **Hoist shared RTP packetization and NACK history into the WHEP hub:**
   - Wire `kodecs-webrtc`'s shared immutable RTP payload history into `rs/moq-webrtc/src/egress.rs` (building on [webrtc-shared-framing-hub.md](/quest/0.24/webrtc-shared-framing-hub.md)) so each rendition packetizes RTP once and viewers share the NACK ring with lightweight per-viewer SSRC/sequence/SRTP sealing and zero per-viewer `payload.to_vec()`.
   - Prune any overlap between `rattle/webrtc_ice`/`webrtc_sdp` (if [webrtc-graduate-rattle.md](/quest/0.24/rattle-gateways/webrtc-graduate-rattle.md) landed first) and `kodecs-webrtc` so nothing is duplicated.
3. **Measure & verify:**
   - Measure before/after WHEP fanout CPU and retained RAM at 1, 16, 128, and 1,000 viewers on `rs/moq-webrtc/benches/webrtc_gateway.rs` (clean + bufferbloated), and run `just rs fast moq-webrtc`, `just test interop --all`, and `just ci`.

Public API: none (`str0m` types are already internal to `rs/moq-webrtc`). Wire: none.

## Role

- advice - `kodecs-webrtc` integration and shared WHEP RTP/NACK fanout verification

## Waiting

- moq-dev/kodecs: publish `kodecs-webrtc` to crates.io (tracked in `moq-dev/kodecs` `quest/m1/kodecs-webrtc-trusted-publisher.md`). Check `cargo info kodecs-webrtc` or crates.io before starting.

## Required

- [Share MoQ subscription and codec framing across WHEP viewers in moq-webrtc](/quest/0.24/webrtc-shared-framing-hub.md) - establishes the shared per-rendition WHEP hub that this quest hoists RTP packetization and the shared NACK payload ring into

## Related

- [Graduate rattle/moq_webrtc (mux, ice, rate, sdp) from kixel-ai/snek](/quest/0.24/rattle-gateways/webrtc-graduate-rattle.md) - parallel unblocked graduation of `snek`'s `moq_webrtc` crates
- [Shard moq-webrtc UDP demux with ufrag-routed workers and batched I/O](/quest/0.24/webrtc-sharded-udp.md) - parallel `server/mux.rs` UDP demux sharding quest
- [#13701](https://github.com/moq-dev/moq/issues/13701) - post-0.26 `str0m` workarounds retired here
- [#12753](https://github.com/moq-dev/moq/issues/12753) - WebRTC fan-out benchmark coverage

## Hosts

- linux - WHEP fanout benchmarks and interop suites run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
