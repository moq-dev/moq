# Rattle crates

Crates written in [Rattle](https://github.com/anthropics/rattle), whose proofs `snek` checks. Each is a folder here with
its own `snek.toml`; the root [`snek.toml`](../snek.toml) pins what they share.

| Crate | Ports |
| --- | --- |
| `kio` | `rs/kio`'s instants, deadlines, and wall-clock times |
| `paths` | How `rs/kixel-net` splits a path into segments, and how `rs/moq-auth` strips a prefix from one |
| `kixel_net` | `rs/kixel-net`'s paths, prefixes, grants, identities, node IDs, and rates |
| `kixel_route` | The claims and prefixes of `rs/kixel-net/src/route`, and its Agda route algebra (`verify/route-algebra`) |
| `kixel_relay` | `rs/kixel-net/src/route/relay.rs`, one broadcast's or prefix's route state |
| `kixel_node` | `rs/kixel-net/src/route/node.rs`, its outbox, and `goaway.rs` |
| `moq_coding` | `rs/moq-net`'s variable-length integers, bounded reader and writer, timestamps, and error codes |
| `slab_store` | The slabs that `rs/moq-net` keeps frame payloads in (`src/model/frame/segment.rs`) |
| `rangemap` | crates.io's `rangemap` 1.10, with a `before_mut` it lacks |
| `waiters` | Nothing: readers that wait for one owner's changes, and the duty to wake them |
| `live_track` | Nothing yet: the newest groups of a track, for one writer and many readers, and a ring of only their times |
| `live_datagrams` | Nothing yet: the newest datagrams of a track, for one writer and many readers |
| `group_cache` | Nothing yet: the past groups of many tracks, within a budget of bytes that can change |
| `fetch_coalesce` | Nothing yet: who waits for which fetch of a track, so that viewers share them |
| `parity` | Nothing: it runs the ports through scripts, for the tests [below](#tests) |
| `live_cases` | Nothing: it runs the live rings through scripts, and gives safe Rust calls to them |
| `cache_cases` | Nothing: it runs the cache and the coalescer through scripts, and gives safe Rust calls to them |

A `kixel_*` crate never depends on a `moq_*` one, and `moq_coding` knows no wire version and nothing of
`moq-transport`.

No Rust or JS uses them yet: the hand-written Rust is what ships, and Rattle proves only the port. A crate's `ported.txt`
pins the Git hash of each file it ports. When one of those changes, `just rattle` fails until you carry the change into
the crate and update the hash. `moq_coding` leaves out the decode errors for auth tokens, the encoder into a borrowed or
fixed slice, and the `Error` and `TimestampError` enums with the `Timestamp::tick` and
`Usable` that only they use, though their files are pinned.

`just rattle` checks them all: those hashes, that `https://mir.moq.dev` has the MIR each commits the hash of, and, on
x86-64 and ARM64 Linux, that they prove. `just check` runs it when this folder, a ported file, `snek.toml`, or the
flake's `rattle2` input changes. No login is needed. The first proof downloads about 450 MB.

After an edit, `snek prove CRATE` proves a crate. One that Rust, C, or JS is made of, by an `[rs]`, `[c]`, or `[js]` in
its `snek.toml`, also commits hashes in its `mir/`: `snek prove --write` updates those, and `snek upload` publishes the
MIR, which takes the store's `SNEK_R2_*` credentials. Only `parity`, `live_cases`, and `cache_cases` have one. The rest are
libraries that they use, so an edit to one of them takes a `snek prove --write` and a `snek upload` of each that `just rattle`
names too.

## What is proven

Rattle proves the 64-bit MIR that its compiler makes of these crates and of the parts of `core` and `alloc` they use: that
it has no undefined behavior, that it never panics or always returns where a crate says `#![never_panics]` or
`#![total]`, and what the crate's `specs/` state. It proves nothing about the Rust that ships, a 32-bit target, or what
turns MIR into a program. The rest is only tested.

Of the group cache it proves this, for any calls in any order:

- **Bytes:** what a shard holds weighs exactly what it counts, and never more than its capacity, right after a `resize`
  too. The capacities of the shards add up to no more than the cache's, and each gets at least half of an equal part. With
  none, nothing is ever held.
- **Answers:** for any track that agrees with all that was put in, a look-up by key, by time, or for the oldest group gives
  what the track would, or misses. It says that there is no group only if there is none. A group that isn't complete never
  proves where the next one starts, and a truncated one is only ever a fallback.
- **Wakes:** a `Ticket` can't be dropped, so a path that forgets a waiter for `poll_charged` doesn't compile. `close` gives
  back all of them.

And of the coalescer:

- **Fetches:** a track has at most 16 at once, and the spans that they claim never overlap.
- **Clipping:** a piece of a span is left out only if the cache holds it or nothing is there, for any track that agrees with
  the cache.
- **Priority:** once there is nothing more to send, upstream knows the highest priority of those who wait for each fetch.
- **Viewers:** whoever waits does so for a fetch that is still open, and gets an `Owed` that can't be dropped when it ends,
  fails, or the track closes.

An owner can still ignore whom `due`, `settled` or `close` tells it to wake, and a track that breaks its own word gets
whatever answer it led to. The coalescer keeps a few words for each request, and doesn't limit how many there are: each comes
on a stream that its peer had credit for.

Of the live rings it proves this, for any calls in any order:

- **Groups:** a key is taken once, late or not, for as long as the track lives, and none has a previous group whose key
  isn't lower. No reader gets a group twice. One that its publisher takes back counts as a new arrival, so whoever had it
  hears of that too.
- **Windows:** a group's frames weigh no more than its window, or are just one, which weighs at most 128 bytes and 64 KiB
  above 33 MiB. Its first frame's number goes up by one for each that goes, and a frame has at most 32 MiB.
- **Bytes:** each call gives back to `slab_store` exactly the slices that it let go of, and `close` all of them.
- **Readers:** none changes the track, and one that has a `max_delay` never drops the newest group for it. A group that its
  publisher took back is never the newest, and doesn't push that one out. A reader of datagrams is told exactly how many
  it missed.
- **Wakes:** each change gives an `Owed` for each reader that waits. That type can't be dropped, so a path that forgets one
  doesn't compile.

An owner can still lose a whole ring without `close`, which leaks its slices, and can ignore what `settle` tells it to wake.

| Not proven | Tested by |
| --- | --- |
| `mir2rs`, which makes Rust of the MIR, and `rustc` after it | `rattle/parity/tests`, `rattle/live_cases/tests`, and `rattle/cache_cases/tests`, in debug, in release, under AddressSanitizer, and (some cases) under Miri |
| That a port does what the Rust it ports does | `route/node/parity.rs` in `rs/kixel-net` and `coding/parity.rs` in `rs/moq-net` |
| That `rangemap` does what crates.io's does | `rattle/parity/tests/ranges.rs` |
| That the specs of the live rings say what we want of them | `model.rs` and `feed.rs` in `rattle/live_cases/tests`, against naive copies, and `tail.rs` there |
| That a reader that looks, lets others run, and then waits always wakes | `rattle/live_cases/tests/wakes.rs`, in every order of 2 readers and up to 3 writes, of which the last ends the ring, by [klaw](https://github.com/kixel-ai/klaw) |
| That the cache hits when it could, evicts what was used longest ago, ages groups, and answers `LiveBack` | `rattle/cache_cases/tests/cache.rs` |
| What the coalescer asks of upstream, step by step | `rattle/cache_cases/tests/fetch.rs` |
| That each viewer gets all that it asked for, and upstream sends no group twice while viewers share it | `rattle/cache_cases/tests/model.rs`, in every order of a few events, by [klaw](https://github.com/kixel-ai/klaw) |

## Tests

Each script in `parity/src` reads a case's bytes as a list of steps, takes them, and writes down all it can see. Rattle's
interpreter ran every case, and `parity/mir/cases.txt` has a hash of each answer. `just rattle-rust` checks that the
translated Rust answers the same, and so does the Rust that ships, which the scripts also compile against: `api.rt` and
`codec.rt` name what they call, and the `api.rs` and `codec.rs` of the Rust tests give the same names to the Rust. So a
script uses only what is both Rattle and Rust. `live_cases` and `cache_cases` work the same way, but nothing ships that they
could compare with.

`just check` runs `just rattle-rust` beside `just rattle`. The weekly tests run `just rattle-rust asan` and
`just rattle-rust miri`, which need a nightly Rust with `miri` and `rust-src`.

To add a case, add a line with the function and the input in hex to `cases.txt`, and `snek prove --write CRATE` adds
the answer. A `miri` at the end of the line runs it under Miri too, so keep that to short ones.

`live_cases/benches/fanout.rs` counts what a message costs each reader, on one worker and on several:

```bash
nix run .#swole -- sim -- --manifest-path "$PWD/rattle/live_cases/Cargo.toml"
```

`just rattle-rust` runs each of its benchmarks once. No CI job compares the counts until the rings ship in `rs/moq-net`.
