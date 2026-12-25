# [S] Askama uses a maintained TOML parser

## Goal

A stable Askama release replaces basic-toml, and the generator-only UniFFI
fork can use it without losing its custom template syntax. Upgrade the
generator dependency and remove RUSTSEC-2026-0374 from `deny.toml`;
`just rs audit` passes without that exception.

## Plan

Check the upstream [TOML dependency](https://github.com/askama-rs/askama/blob/main/askama_derive/Cargo.toml)
and crates.io releases. Main already uses toml, but 0.16.1 still uses
basic-toml. Keep Askama's `config` feature: UniFFI needs `askama.toml` for
its template syntax. Verify binding generation after the upgrade. `askama`
remains in the lockfile through `uniffi_bindgen` while UniFFI stays supported
(until `kixel-ai/rattle2` `snek ffi` v2 replaces it).

## Related

- [Dependency audit](/quest/0.24/audit-deps.md) - recheck the rest of the dependency graph
- [Migrate moq-ffi off UniFFI to rattle2 snek ffi v2](/quest/parked/snek-ffi-v2.md) - deletes `uniffi_bindgen`, which pulls `askama` into the lockfile
