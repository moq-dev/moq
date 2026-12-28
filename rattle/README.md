# Rattle crates

Crates written in [Rattle](https://github.com/anthropics/rattle), whose proofs `snek` checks. Each is a folder here with
its own `snek.toml`; the root [`snek.toml`](../snek.toml) pins what they share.

| Crate | Ports |
| --- | --- |
| `kio` | `rs/kio`'s instants, deadlines, and wall-clock times |
| `paths` | How `rs/kixel-net` splits a path into segments, and how `rs/moq-auth` strips a prefix from one |
| `kixel_net` | `rs/kixel-net`'s paths, prefixes, grants, identities, node IDs, and rates |

No Rust or JS uses them yet: the hand-written Rust is what ships, and Rattle proves only the port. A crate's `ported.txt`
pins the Git hash of each file it ports. When one of those changes, `just rattle` fails until you carry the change into
the crate and update the hash.

`just rattle` checks them all: those hashes, that `https://mir.moq.dev` has the MIR each commits the hash of, and, on
x86-64 and ARM64 Linux, that they prove. `just check` runs it when this folder, a ported file, `snek.toml`, or the
flake's `rattle2` input changes. No login is needed. The first proof downloads about 450 MB.

After an edit, `snek prove CRATE` proves a crate. One that Rust, C, or JS is made of, by an `[rs]`, `[c]`, or `[js]` in
its `snek.toml`, also commits hashes in its `mir/`: `snek prove --write` updates those, and `snek upload` publishes the
MIR, which takes the store's `SNEK_R2_*` credentials. The crates here are libraries, which have none.
