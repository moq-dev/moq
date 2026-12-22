//! Spike: runs `moq-net`'s `ring.rs` itself under `loom`, which tries every interleaving and
//! every reordering its atomics allow. `run.sh` also runs each seeded mutant, which must fail.
#![allow(dead_code, unused_imports)]

mod ring_sync;
#[path = "../../../rs/moq-net/src/model/track/ring.rs"]
mod ring;

#[cfg(test)]
mod test;
