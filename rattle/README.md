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
| `parity` | Nothing: it runs the others through scripts, for the tests [below](#tests) |

A `kixel_*` crate never depends on a `moq_*` one, and `moq_coding` knows no wire version and nothing of
`moq-transport`.

No Rust or JS uses them yet: the hand-written Rust is what ships, and Rattle proves only the port. A crate's `ported.txt`
pins the Git hash of each file it ports. When one of those changes, `just rattle` fails until you carry the change into
the crate and update the hash. `moq_coding` leaves out the decode errors for auth tokens and the encoder into a borrowed
or fixed slice, though their files are pinned.

`just rattle` checks them all: those hashes, that `https://mir.moq.dev` has the MIR each commits the hash of, and, on
x86-64 and ARM64 Linux, that they prove. `just check` runs it when this folder, a ported file, `snek.toml`, or the
flake's `rattle2` input changes. No login is needed. The first proof downloads about 450 MB.

After an edit, `snek prove CRATE` proves a crate. One that Rust, C, or JS is made of, by an `[rs]`, `[c]`, or `[js]` in
its `snek.toml`, also commits hashes in its `mir/`: `snek prove --write` updates those, and `snek upload` publishes the
MIR, which takes the store's `SNEK_R2_*` credentials. Only `parity` has one. The rest are libraries that it uses,
so an edit to one of them takes a `snek prove --write parity` and a `snek upload parity` too.

## What is proven

Rattle proves the 64-bit MIR that its compiler makes of these crates and of the parts of `core` and `alloc` they use: that
it has no undefined behavior, that it never panics or always returns where a crate says `#![never_panics]` or
`#![total]`, and what the crate's `specs/` state. It proves nothing about the Rust that ships, a 32-bit target, or what
turns MIR into a program. The rest is only tested:

| Not proven | Tested by |
| --- | --- |
| `mir2rs`, which makes Rust of the MIR, and `rustc` after it | `rattle/parity/tests`, in debug, in release, under AddressSanitizer, and (some cases) under Miri |
| That a port does what the Rust it ports does | `route/node/parity.rs` in `rs/kixel-net` and `coding/parity.rs` in `rs/moq-net` |
| That `rangemap` does what crates.io's does | `rattle/parity/tests/ranges.rs` |

## Tests

Each script in `parity/src` reads a case's bytes as a list of steps, takes them, and writes down all it can see. Rattle's
interpreter ran every case, and `parity/mir/cases.txt` has a hash of each answer. `just rattle-rust` checks that the
translated Rust answers the same, and so does the Rust that ships, which the scripts also compile against: `api.rt` and
`codec.rt` name what they call, and the `api.rs` and `codec.rs` of the Rust tests give the same names to the Rust. So a
script uses only what is both Rattle and Rust.

`just check` runs `just rattle-rust` beside `just rattle`. The weekly tests run `just rattle-rust asan` and
`just rattle-rust miri`, which need a nightly Rust with `miri` and `rust-src`.

To add a case, add a line with the function and the input in hex to `cases.txt`, and `snek prove --write parity` adds
the answer. A `miri` at the end of the line runs it under Miri too, so keep that to short ones.
