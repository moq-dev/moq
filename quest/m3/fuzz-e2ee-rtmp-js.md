# [M] Fuzz moq-e2ee, moq-rtmp, moq-mux exporters, js/hang parsers, and model-check kodecs-srt

## Goal

Close the remaining untrusted-input parser, crypto, and protocol gaps not covered by [fuzz-gateway-parsers](/quest/m3/fuzz-gateway-parsers.md), [fuzz-binary-parsers](/quest/m3/fuzz-binary-parsers.md), or [ts-verify/fuzz](/quest/m3/ts-verify/fuzz.md): fuzz and prove `moq-e2ee` / `js/e2ee` crypto framing and epoch rollovers, fuzz `moq-rtmp` and `moq-mux` exporters, fuzz `js/hang` binary media parsers, and verify `kodecs-srt`'s handshake/ARQ state machine once [srt-fork](/quest/m3/srt-fork.md) lands.

Non-goals: duplicating the crates already listed in [fuzz-gateway-parsers](/quest/m3/fuzz-gateway-parsers.md) (`moq-webrtc`, `moq-rtsp`, `moq-srt`, `moq-hls`, `moq-json`, `moq-loc`, `moq-msf`, `hang` catalog) or [fuzz-binary-parsers](/quest/m3/fuzz-binary-parsers.md) (`mp4::repair`, `moq-archive::layout`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works):

- ✅ Add a dedicated `m3` quest covering the unplanned untrusted-input and crypto gaps (`moq-e2ee` / `js/e2ee`, `moq-rtmp`, `moq-mux` exporters, `js/hang` binary parsers, and `kodecs-srt` handshake/ARQ verification) rather than overloading existing fuzz quests (rejected: dropping these fuzzers; waiting indefinitely for `srt-fork` before starting the Rust/JS fuzzers).

Implementation steps:

- **`rs/moq-e2ee` and `js/e2ee` crypto verification and fuzzing (`moq-e2ee-01`)**:
  - Add `cargo-fuzz` targets for `moq-e2ee` group-frame and datagram encryption/decryption: use ciphertext payload caps (`MAX_GROUPED_PAYLOAD` and `MAX_DATAGRAM_PAYLOAD`, which include the 16-byte `TAG_LEN` auth tag) for decryption fuzz inputs and plaintext caps (`MAX_GROUPED_PLAINTEXT` and `MAX_DATAGRAM_PLAINTEXT`) for encryption fuzz inputs, verifying that malformed ciphertext, corrupted AES-128-GCM auth tags, truncated/oversize payloads, mismatched physical track names or publisher generations, and arbitrary peer bytes never panic or leak plaintext.
  - Add Kani or `proptest` proofs for `moq-e2ee-01`'s real key and nonce boundaries: per-group key derivation and frame nonce uniqueness, publisher generation changes (`generation::Producer`/`Consumer` bound to route instance) and derived physical track names, the `2^16` datagram timestamp run-key boundary (`DATAGRAM_KEY_SHIFT = 16`, where every run of `2^16` datagram timestamps shares one key) and `2^53 - 1` (`MAX_U53`) identity limit, `Claim` strictly-rising timestamp enforcement, and `DatagramWindow` (`DATAGRAM_WINDOW = 1024`) duplicate suppression proving forged datagrams never mark or burn real timestamps.
  - Add Rust-vs-JS differential property tests (`moq-e2ee` vs `js/e2ee`) covering encrypt/decrypt round-trips across group keys, `2^16` datagram timestamp boundaries, publisher generation changes, and malformed ciphertext/tag rejection. Note: check [e2ee-format](/quest/m3/e2ee-format.md) if the profile changes before starting so tests target the current format.
- **`rs/moq-rtmp` glue and `rs/moq-mux` exporter fuzzing**:
  - Add `cargo-fuzz` targets for `rs/moq-rtmp`'s own glue (`flv.rs`, `metadata.rs`, `receive.rs`, omitted from `fuzz-gateway-parsers.md`), and file a companion issue/quest in `moq-dev/kodecs` for `kodecs-rtmp`'s handshake, chunk codec, and AMF0/AMF3 parser fuzz targets (per `no-cargo-patch.md`, upstream codec targets live in `moq-dev/kodecs`).
  - Add `cargo-fuzz` round-trip / malformed-input targets for `moq-mux` exporters (fMP4, MKV, FLV, and CMAF header/chunk writers fed adversarial tracks, timestamps, and codec configs) so malformed publisher tracks never panic a relay or gateway exporter.
  - Wire every new `cargo-fuzz` target into Nightly's fuzz matrix and commit seed/regression corpora replayed deterministically in `just check`.
- **`js/hang` binary parser fuzzing**:
  - Add `fast-check` / property-based fuzz suites in `js/hang` (and `js/e2ee`) for binary CMAF/fMP4 box parsing, `ESDS` / H.264 / H.265 / AV1 / Opus descriptor parsing, and varint/frame framing, asserting structured error returns (never uncaught `RangeError` or infinite loops) on arbitrary `Uint8Array` inputs. Run a fast deterministic seed count in `just ci` and a wider run in Nightly alongside [fuzz-corpus-js](/quest/m3/fuzz-corpus-js.md).
- **`kodecs-srt` handshake/ARQ state-machine verification**:
  - Once [srt-fork](/quest/m3/srt-fork.md) lands, add `kla` (or `proptest` state-machine) checks covering SRT handshake state transitions, NAK/retransmit window bounds, TLPKTDROP eviction, and wraparound sequence numbers (in `moq-dev/kodecs` with an integration check in `rs/moq-srt`). If this quest executes before `srt-fork` lands, ship the `moq-e2ee`, `moq-rtmp`, `moq-mux`, and `js/hang` fuzzers here and split the `kodecs-srt` model check into a small follow-up requiring `srt-fork` so the fuzzers do not stall.

Public API: none. Wire: none.

## Related

- [Fuzz gateway parsers](/quest/m3/fuzz-gateway-parsers.md) - covers `moq-webrtc`, `moq-rtsp`, `moq-srt`, `moq-hls`, `moq-json`, `moq-loc`, `moq-msf`, and `hang` catalog
- [Fuzz binary parsers](/quest/m3/fuzz-binary-parsers.md) - covers `mp4::repair`, `moq-archive::layout`, and `moq-loc`
- [MPEG-TS fuzzer](/quest/m3/ts-verify/fuzz.md) - covers MPEG-TS demuxer/muxer fuzzing
- [JS fuzz corpus](/quest/m3/fuzz-corpus-js.md) - shared JS fuzz corpus infrastructure
- [SRT fork](/quest/m3/srt-fork.md) - prerequisite for the `kodecs-srt` handshake/ARQ state-machine check
- [E2EE format](/quest/m3/e2ee-format.md) - tracks E2EE framing changes
