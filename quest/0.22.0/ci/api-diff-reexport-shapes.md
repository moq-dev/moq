# [M] Compare the shapes of Rust items moved to another crate in api-diff

## Goal

`just api-diff rust` holds an item a published crate moved to another workspace crate and re-exports at its old path to the same semver rules as an item that stayed. A changed field, method, variant, generic, or trait impl on the moved item reads as a break, not `re-exported`.

## Plan

`cargo-semver-checks` reads one crate's rustdoc JSON, and `pub use other::Item` points at an item it cannot see. `sh/api-diff/reexports.py` (added by [moq-dev/moq#11488](https://github.com/moq-dev/moq/pull/11488)) now only proves each item reported missing is re-exported at its old path, so a moved item's shape goes unchecked. Before that PR, moq-net's kixel-net-only shim had the same gap.

- In `rust()` (`sh/api-diff/run.sh`), when a crate's current rustdoc JSON re-exports items from another workspace crate, also document that crate's current rustdoc JSON. Then graft each re-exported item's subtree into the re-exporting crate's JSON in place of its `use` item: the item, its fields, variants, and impls, with ids remapped past the host's and external crate ids remapped by name. Run `cargo-semver-checks` on the grafted JSON, so member-level lints fire on moved items as they do on local ones. Re-exports of crates outside the workspace keep today's path check.
- Test with fixtures that a field removed from a moved struct breaks and an unchanged one passes, and run it against moq-tokio's `moq_crypto::tls` re-exports and moq-net's `kixel_net` ones.

Evidence the gap is real but currently clean: renaming current `moq_crypto`'s rustdoc root to `moq_tokio` and diffing it against moq-tokio `0.22.2` fires no member-level lint on any moved `tls::*` item or `cli::Deprecated`. That trick only works where the module paths coincide, so it can't be the general mechanism.

Public API: none. Wire: none.
