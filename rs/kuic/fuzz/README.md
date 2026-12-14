# Fuzzing kuic

Coverage-guided fuzzing of the QUIC state machine: the packet header and transport
parameter parsers, the frame decoder, stream bookkeeping, a connected client and
server driven by an arbitrary op sequence, an endpoint and its tokens taking raw
datagrams, and the QMux codecs and connection. These are the bytes and events a relay
takes from an untrusted peer.

```bash
cargo install --locked cargo-fuzz
just rs fuzz connection
```

The targets are `packet`, `params`, `streamid`, `streams`, `frame`, `connection`,
`endpoint`, and `mux_wire`.
Extra arguments pass through to libFuzzer, so `just rs fuzz connection -- -max_total_time=300`
bounds a run.

The Nightly workflow runs every target for five minutes, resumes from the previous run's
minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target bodies are not in the shims in `fuzz/fuzz_targets/kuic/`; they are in `kuic`'s `fuzz`
module (`src/fuzz.rs`), and the shims are one line each. Two reasons:

- The frame decoder and the stream state are private, so an outside crate cannot reach
  them.
- `just check` replays the same bodies on the pinned stable toolchain, so a crash found
  here becomes a regression test that CI runs without anyone installing cargo-fuzz.

`just rs fuzz` regenerates `seeds/` from `kuic::fuzz::seeds()` before each run, so
the corpus follows the code instead of rotting beside it. libFuzzer writes what it
discovers to `corpus/<target>/`, which is kept across runs and gitignored along with
`seeds/`. `just rs fuzz --minimize <target>` shrinks
the corpus once it has grown.

Every target is a binary of the one `fuzz/` package at the repository root, its own
workspace so nothing else compiles libFuzzer. Call `cargo fuzz` directly from the root
with `--fuzz-dir fuzz`, after `cp Cargo.lock fuzz/Cargo.lock` so the dependencies resolve
as the root workspace pins them, as `just rs fuzz` does.

## What the targets assert

`packet`, `params`, `streamid`, and `streams` are ported from upstream quinn. Beyond
"does not panic":

- A decoded packet header and its coalesced remainder account for every input byte.

- Transport parameters that decode re-encode to bytes that decode to the same values.

- A stream ID keeps the initiator, direction, and index it was built from.

- ACK ranges walk downward without overlapping, and `ACK_RECEIVE_TIMESTAMPS` timestamps
  name acknowledged packets in arrival order, newest first.

- `connection` handshakes a client and server, then applies opens, accepts,
  writes, finishes, resets (plain and at an offset), acknowledgment queries, stops, reads that hold or
  release credit, leases that wait for a unit, eviction ranks, runtime limit and window changes, datagrams, key updates, and time
  jumps, while dropping, duplicating, reordering, corrupting, and injecting datagrams.
  Every stream read is in order, never past what was written, byte-for-byte what was
  written, and finishes only at the length the writer finished at. Every datagram
  carries a sequence number and arrives intact, at most once. After every op, the
  credit each side's receive leases hold sums to what the connection counts as held,
  and every leased stream holding credit is ranked for eviction. The network drains at the
  end, so whatever is still in flight is checked too.

  An input starting with `kuic-extensions` also negotiates `ACK_FREQUENCY` and receive
  timestamps, may drop or reorder the handshake's first flight, and interleaves the
  ops above with send groups (open, close, reprioritize, join, grouped datagrams),
  leases that wait, set a window, or restore, send and receive rate limits, probe
  targets, quiesce and its abandonment, ECN codepoints on arriving datagrams, and client
  rebinding to a new port. Its corpus is kept apart so the committed regressions
  replay as before.

  An input starting with `kuic-paths` negotiates multipath at a path limit of three and
  interleaves the ops above with paths the client opens from addresses of its own,
  abandons by either end, RFC 10069 and path validation frames either end forges on any
  path ID (from the address the other knows the path by, or a fresh one), acknowledgement
  gaps a peer shapes, and a peer heard as not supporting `ACK_FREQUENCY`.

  An input starting with `kuic-hostile` reads a mode byte (a path limit of 2, 3, 4, or 6,
  connection IDs rotating on a lifetime, or honest) and may open the client's extra paths
  first. It then mixes every op above, each decoded from a byte or two and weighted toward
  the path lifecycle, with forged plain frames (ACK and PATH\_ACK with gaps and ECN counts,
  `ACK_FREQUENCY`, `IMMEDIATE_ACK`, connection ID frames, `HANDSHAKE_DONE`), ACK ranges
  piled up before a burst of client moves that each send the server one tiny packet while
  it sends between moves, and local closes. Its honest mode keeps to what correct peers and
  a lossy network do, with neither end timing out idle, and must end connected with every
  stream byte read, but on a stream the reader evicted.

  An input starting with `kuic-failover` reads a path limit of 2, 3, or 4 from a mode byte and
  keeps to honest ops: the plain ones a correct peer does, paths the client opens and abandons,
  `PATH_STATUS` changes from either end, and links that go down both ways and come back, with
  some path live at both ends on a link that is up throughout. Neither end times out idle, so
  data must fail over from every link left down: the run ends connected with every stream byte
  read, and neither end counts more RFC 10069 frames received than the other sent.

  After every op of every run, no timer is stuck in the past (firing what is due arms a
  later deadline), and each poll's transmit runs dry.

  Both sides run `fuzz::Plaintext`, crypto with no TLS and no packet protection, so a
  run skips the TLS handshake and a corrupted or injected packet decrypts and reaches
  the frame layer. Since such a packet can carry valid STREAM and DATAGRAM frames, the
  content checks skip the streams and datagrams it carried; the read order check and
  "does not panic" still cover them. `Plaintext` is only reachable through the `fuzz`
  feature, which the benches also enable, so it never ships in a normal build.

- `endpoint` hands a server endpoint a datagram from an unknown client, accepting the
  attempt it starts in the two phases a driver uses (a repeat Initial buffers until
  the accept finishes), or hands a dialing client a datagram from its server, or
  decodes an address validation or Retry token, raw or sealed under the harness's key
  so the payload parser is reached. A token that decodes re-encodes to its input. Both
  endpoints run on fixed keys, the client on zero-length connection IDs and the server
  on unauthenticated ones, so the seeds (a Retry, the Initial answering it, and the
  server's first flight) replay into the same paths: the client's connection, the
  token checks, and the stateless reset.

- `mux_wire` decodes a QMux transport parameter block, which re-encodes stably, or
  hands a fresh QMux connection a peer's records at any draft, decoding each frame and
  running the connection's writes, timers, stream reads, and datagram reads after each.

A parse that fails is not a finding, and neither is a connection the ops close.

## When something crashes

libFuzzer writes the input to `fuzz/artifacts/<target>/crash-<hash>` and prints the `cargo fuzz`
command to reproduce it. `cargo fuzz tmin` shrinks it. Fix the bug,
then commit the input:

```bash
cp fuzz/artifacts/connection/crash-<hash> rs/kuic/fuzz/regressions/connection/
```

`fuzz::tests::regressions` replays everything under `regressions/<target>/` as part of
the normal test suite, so the case stays covered. A crash whose fix belongs in its own
change lands first as an `#[ignore]`d test that replays it and names that change.
