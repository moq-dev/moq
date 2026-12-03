# [S] Keep relay-only IETF controls out of the Rust API diff

## Goal

The 0.22 Rust API diff excludes the relay-only IETF negotiation controls.
The relay still builds with those controls enabled for its own links.

## Plan

[Maintainer decision](https://github.com/moq-dev/moq/pull/10381#issuecomment-7366278171):
✅ rename `relay` to `_relay` in moq-net and moq-tokio so the API diff uses
its existing private-feature handling (rejected: keeping `relay` public).

- Update moq-tokio's forwarding to moq-net and all enablement sites in
  moq-relay, moq-net-tests, and moq-net's self dev-dependency. Update the
  Verus cfg allowlist, source cfg attributes and comments, and any feature
  lists in docs.rs, justfiles, and CI. Regenerate the Nix Cargo plan.
- Run `just api-diff rust`. Check the isolated rustdoc output for each crate
  with its public features. It should exclude moq-net's `with_ietf` methods
  and moq-tokio's `connect::Config::ietf` and `listen::Config::ietf` fields.
  Check the released feature lists for migration impact.
- Build `moq-relay` on its own with its release features to verify that the
  private feature still reaches both crates without test feature unification.

## Related

- [Cargo feature review](/quest/m3/release/feature-flags.md) - re-checks the shipped feature sets after m2
