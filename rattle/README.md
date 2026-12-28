# Rattle crates

Crates written in [Rattle](https://github.com/anthropics/rattle), whose proofs `snek` checks. Each is a folder here with
its own `snek.toml`; the root [`snek.toml`](../snek.toml) pins what they share.

`just rattle` checks them all: that `https://mir.moq.dev` has the MIR each commits the hash of, and, on x86-64 and ARM64
Linux, that they prove. `just check` runs it when this folder, `snek.toml`, or the flake's `rattle2` input changes. No
login is needed. The first proof downloads about 450 MB.

After an edit, `snek prove --write` proves the crates and updates the hashes in their `mir/`. `snek upload` then publishes
the MIR, which takes the store's `SNEK_R2_*` credentials.
