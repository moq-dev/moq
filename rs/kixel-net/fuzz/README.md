# Fuzzing kixel-net

Coverage-guided fuzzing of the `kixel-00-wip` link: what an end parses from any peer, whether
two ends agree, and whether tunnels across relays go where they should.

```bash
cargo install --locked cargo-fuzz
just rs fuzz kixel_link
```

The targets are `kixel_wire`, `kixel_link`, `kixel_claims`, and `kixel_tunnels`. Extra arguments pass through
to libFuzzer, so `just rs fuzz kixel_link -- -max_total_time=300` bounds a run. The Weekly
workflow runs the codec for five minutes and the links for fifteen, resumes from the previous
run's minimized corpus, and uploads failure inputs as workflow artifacts.

The bodies are in `kixel-net`'s `fuzz` module (`src/fuzz.rs`), because the codec is private and
so that `just check` replays the seeds, random inputs, and past failures on stable. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling `cargo fuzz`
directly.

## What the targets assert

- `kixel_wire`: whatever decodes encodes, and decodes back the same. The first byte picks the
  message.
- `kixel_link`: a link, as either end, against a peer that sends valid messages in any order,
  bytes that are none, and resets, tunnels among them. It comes to rest after each, or closes,
  and never panics.
- `kixel_claims`: two real ends that never forward, through any claims, grants, and watches,
  polled in any order. Neither breaks the protocol, and at rest each serves exactly what the
  other claims within what it watches and both grants cover.
- `kixel_tunnels`: three clients and the two relays between them dial, claim, and talk while
  grants change and links close. Each dial reaches the longest prefix with what its relay says
  of it, bytes arrive in order or the tunnel ends, one no grant covers is cut, and none is
  left once both ends let go.

Drivers are polled only once woken or due, so a lost wakeup fails too.

## When something fails

Fix the bug, then commit the input under `regressions/<target>/`, which the crate's own tests
replay.
