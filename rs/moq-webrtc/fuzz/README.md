# Fuzzing moq-webrtc

Coverage-guided fuzzing of what the WHIP/WHEP gateway reads from a peer before and after
it authenticates: the SDP offer body, every datagram to the shared media socket, and the
depacketized media a session hands the broadcast.

```bash
cargo install --locked cargo-fuzz
just rs fuzz sdp
```

The targets are `sdp`, `stun`, and `rtp`. Extra arguments pass through to libFuzzer, so
`just rs fuzz sdp -- -max_total_time=300` bounds a run. The Weekly workflow runs `sdp` and
`stun` for five minutes and `rtp` for fifteen, resumes from the previous run's minimized
corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target bodies are not in the shims in `fuzz/fuzz_targets/moq-webrtc/`; they are in
`moq-webrtc`'s `fuzz` module (`src/fuzz.rs`, and `src/server/mux/fuzz.rs` for the
socket's demux), so `just check` replays them on the pinned stable toolchain.
`moq_webrtc::fuzz::rtp` runs under `moq_mux::fuzz::run`, which bounds the heap an input
allocates; the shim and the crate's test binary both register moq-mux's counting allocator,
so `just check` enforces the bound on every seed and regression too. `just rs fuzz` regenerates `fuzz/seeds/<target>/` from
`moq_webrtc::fuzz::seeds()` before each run. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling
`cargo fuzz` directly.

str0m parses the SDP, STUN, RTP, and RTCP and fuzzes its own network input
(algesten/str0m `54bf16ee`), including its depacketizers and RTP receive path. `sdp` and
`stun` drive str0m's parsers through the gateway's entry points and assert what the gateway
adds. `rtp` starts after depacketization: it feeds the frames, sender reports, and gaps
str0m raises into the gateway's ingest, which is the code moq-webrtc owns there.

## What the targets assert

- `sdp`: a selector byte picks every line or one per kind, and whether the answer is
  capped, then the offer. An offer the gateway accepts gets an answer with one section of
  the same kind for each offered section (RFC 3264 section 6), and str0m reads the whole
  answer wherever it reads the whole offer. A rejected section echoes the offered protocol
  (RFC 8829 section 5.3.1), which str0m need not read.
- `stun`: steps of datagrams, signed or not, from sources sessions contend for, interleaved
  with sessions sending checks, connecting, and ending, and with time passing. A verified request
  was signed by the named session's peer, and one a live session's peer signed reaches it. An
  answer reaches only the session whose check it answers, until its peer signed one. A session
  holds only an address that nobody held when its peer signed a request from there, or one that
  answered its check with its peer's signature. No request costs a session an address that it
  proved, and only a newer session's proof, or one given after the last went stale, does. The
  registry's indexes agree after every step.
- `rtp`: steps of lines opening, depacketized frames, sender reports, and gaps, as str0m
  raises them on an ingest session, under a manual clock. Beyond "does not panic", the heap stays within
  `moq_mux::fuzz::run`'s bound.

The exact framing of each is documented on its body.

## Left out

DTLS (`dimpl`, inside str0m) is reached only by a session past ICE, so a target would run a
handshake per input; dimpl fuzzes its records and packets upstream.

## When something fails

Fix the bug, then commit the input under `regressions/<target>/`, which
`fuzz::tests::regressions` replays as part of the normal test suite. The WebRTC regression
files use whitespace-separated hexadecimal bytes in `.txt` files, so convert a raw
libFuzzer artifact before committing it. A finding in str0m's own parsing goes upstream as well.
