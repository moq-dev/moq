# Fuzzing moq-net

Coverage-guided fuzzing of the wire codecs: the moq-lite and moq-transport control
messages, stream and datagram headers, group streams through the incremental ingest,
moq-transport request-stream framing, both varint codecs, and `Path`. These are the
bytes a relay parses from an untrusted peer, so they are the surface worth fuzzing.
Two more targets drive a whole session, one per protocol, as a relay runs it against a
peer that does anything.

```bash
cargo install --locked cargo-fuzz
just rs fuzz lite
```

The targets are `lite`, `announce`, `ietf`, `varint`, `path`, `ingest`, `request`,
`session_lite`, and `session_ietf`. Extra arguments pass through to libFuzzer, so
`just rs fuzz lite -- -max_total_time=300` bounds a run.

The `ietf` and `request` targets use selector byte 23 for draft-23. The `ingest`
and `varint` targets split that byte between the two protocols, so their
draft-23 selector is 47. Other selectors in those targets keep their original
draft mapping so saved inputs replay the same draft.

The Weekly workflow runs every codec target for five minutes and each session target for
fifteen, with a 10 second per-input timeout. Each resumes from the previous run's minimized
corpus and uploads failure inputs as workflow artifacts.

## Cross-language replay

Weekly replays each minimized `lite`, `ietf`, `varint`, `announce` and `path` corpus in Bun.
From the repository root, after `just js install frozen`, replay a directory locally with

```bash
just rs fuzz-corpus lite rs/moq-net/fuzz/corpus/lite
```

Each line is one observation. A wire record's hex starts **after** the selectors.
A null result means refusal. Otherwise compare the consumed prefix and canonical
encoding (null if unencodable). A JS number field can refuse an exact integer above
2^53 − 1. Bigint varints must agree through the full wire range. A projected encoding
removes fields the endpoint drops, including authorization tokens and relay properties.
Both codecs already discard draft-23 Error Details and subscription-only Track Status
fields. Session reports, FETCH object headers and inline Setup Options have decode-only
comparisons. Routing messages must be refused by JS. Private lite parameters and
relay TrackProperties, and IETF PublishOk, PublishSkipped and SubscribeTracks have
no standalone JS codec. An incomplete selector names no message.

Announcement records compare resolved events through the last valid endpoint message.
Path records compare UTF-8, both spellings, operations and the lite and namespace bytes.
The other moq-net targets exercise incremental ingest, request stream state, or full
sessions (`ingest`, `request`, `session_lite`, `session_ietf`), without a matching JS
single-input codec. Commit a disagreement in `../fixtures/fuzz.json` with its target, selector bytes
and the printed observation. Both languages replay those records. Complete messages
with a specific budget or version selection go in `../fixtures/lite.json`.

## How it fits together

The target bodies are not in the shims in `fuzz/fuzz_targets/moq-net/`; they are in `moq-net`'s `fuzz`
module (`src/fuzz.rs`), and the shims are one line each. Two reasons:

- `lite` and `ietf` are private modules, so an outside crate cannot reach a single
  decoder.
- `just check` replays the same bodies on the pinned stable toolchain, so a crash found
  here becomes a regression test that CI runs without anyone installing cargo-fuzz.

`just rs fuzz` regenerates `seeds/` from `moq_net::fuzz::seeds()` before each run, so
the corpus follows the dispatch instead of rotting beside it. libFuzzer writes what it
discovers to `corpus/<target>/`, which is kept across runs and gitignored along with
`seeds/`. `just rs fuzz --minimize <target>` shrinks
the corpus once it has grown.

Every target is a binary of the one `fuzz/` package at the repository root, its own
workspace so nothing else compiles libFuzzer. Call `cargo fuzz` directly from the root
with `--fuzz-dir fuzz`, after `cp Cargo.lock fuzz/Cargo.lock` so the dependencies resolve
as the root workspace pins them, as `just rs fuzz` does.

## What the targets assert

Beyond "does not panic":

- A short decode requires more outer input. A field running short inside a complete
  length-prefixed body is malformed and cannot ask for bytes from the next message.
- Whatever we encode, we decode back, consuming every byte. The peer's decoder is this
  same code, so emitting something we would reject is a bug on the wire.
- Encoding is stable: encode, decode, encode again yields identical bytes. Skipped
  where a parameter map reaches the wire, since those encoders walk a `HashMap` and its
  iteration order differs per identity (moq-lite SETUP).
- A lite-07 announce stream our decoder accepts, recompressed by our encoder, resolves
  to the same announcements.
- Every path decoded from the wire (a moq-lite path, an IETF namespace or Full Track
  Name) or resolved from an announce stream parses back to itself under the strict
  constructor, and so does each run of its leading segments.
- Setup Options a client accepts from its server, a server accepts from its client: only
  PATH and AUTHORITY are one-sided.
- `Path::relative` inverts `Path::resolve`, and never produces a reference that walks
  above the root.
- A group stream ingests to the same frames and the same ending whether it arrives whole,
  a byte at a time, or in chunks the input picks, and never stalls once complete while a
  reader takes each frame as it lands. Every frame matches its track's timeline, Object
  IDs only rise, and the frames hold no more bytes than the stream carried. On a clean
  end, where no block length is hidden, every byte is a frame, a header field, or a
  property block.
- A request-stream message is its type, its draft's length field (a varint in draft-23,
  two bytes in earlier drafts), and exactly that body. Any GOAWAY before it is skipped.
  The request and control stream readers agree on whether the body decodes and on the
  decoded message. The REQUEST\_UPDATE readers stop where the framing did.

The session targets (`src/fuzz/session.rs`) take a version byte, then a script of peer
actions: open or accept a stream, write raw bytes or a framed message, finish, reset, stop,
read, send a datagram, advance the clock, or close. A relay origin serves the peer beside a
bystander that publishes a group a second over one session and reads it back over another.
It all runs over the in-memory transport on the simulated clock with a fixed seed, so a
failing input replays the same simulated choices, though std hash order may still differ
between processes. Beyond "does not panic":

- The bystander reads every group it published, in order and byte for byte.
- Once the peer is gone and the clock runs past every timeout, the origin is back to what
  it held for the bystander alone: its pool charge, tasks, routes, announce cursors, and
  listeners. The peer's session task has finished, and the relay holds no handle to the
  peer's transport or any stream the peer opened.
- Unbounded work trips the per-input timeout. A script advances the clock at most ten
  minutes in all, since idle sessions still wake for their timers.

Their seeds are transcripts of a real client recorded against the same relay (announce and
serve a group, subscribe, fetch) at every version, so the fuzzer starts past SETUP. A five
minute run makes about 25,000 executions at 50 to 90 a second, and coverage still climbs at
the end: the next fifteen minutes add about 4% more edges.

`seeds/` also holds length prefixes at and one past each cap (a moq-lite message's size,
a moq-transport length, a frame, a property or extension block), so every rejection path
starts with an input beside it.

A refused decode is not a finding unless it asks for more bytes despite a complete
body. An encode failure is legitimate: a value can decode at a version that cannot
express it again.

## When something crashes

libFuzzer writes the input to `fuzz/artifacts/<target>/crash-<hash>` and prints the `cargo fuzz`
command to reproduce it. Fix the bug, then commit the input:

```bash
cp fuzz/artifacts/ingest/crash-<hash> rs/moq-net/fuzz/regressions/ingest/
```

`fuzz::tests::regressions` replays everything under `regressions/<target>/` as part of
the normal test suite, so the case stays covered. A crash on a single moq-lite message
becomes a case in `../fixtures/lite.json` instead, which `js/net` replays too.
