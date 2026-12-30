# [S] Rename Cluster::tunnels() to Cluster::kixel() and expose cohesive relay Kixel embedder API

## Goal

Before [retire-private-cross-crate-features](/quest/0.23/retire-private-cross-crate-features.md) graduates `_kixel` into `moq-relay`'s public semver API, replace `Cluster::tunnels()` with a properly named `Cluster::kixel()` handle exposing stream tunnels (`.tunnels()`), in-process datagram flow `accept`/`dial` (`.flows()`, backed by `kixel_net::datagram::Switch`, closing `#14639`), and pushed-track `listen`/`publish` (`.push()`), with by-value/async ergonomics (no cloning `Offer` on every poll), strict auth/prefix isolation, and explicit `Option<Metadata>` override semantics (`None` = relay default, `Some(empty)` = explicit anonymous).

Non-goals: adding `moq auth serve` push/listen CLI flags (`#14435`, which is strictly additive and split into [auth-serve-push-listen](/quest/0.23.x/auth-serve-push-listen.md)).

## Plan

Decided 2026-12-27 (`#14439`, `#14639`) and split 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ rename `Cluster::tunnels()` -> `Cluster::kixel()` and design the cohesive stream/datagram/push embedder handle here in `0.23.0` **before** `_kixel` graduates in [retire-private-cross-crate-features](/quest/0.23/retire-private-cross-crate-features.md) so `moq-relay` never promotes `Cluster::tunnels()` into public semver only to break it later, while moving the strictly additive `moq auth serve` push/listen flags (`#14435`) to [auth-serve-push-listen](/quest/0.23.x/auth-serve-push-listen.md).

Steps:

- **Cohesive `Cluster::kixel()` handle (`rs/moq-relay/src/kixel.rs`, `rs/moq-relay/src/cluster.rs`, `rs/moq-relay/src/auth/metadata.rs`)**:
  - Replace `Cluster::tunnels()` with `Cluster::kixel()` exposing `.tunnels()`, `.flows()`, and `.push()` (or cohesive methods on one Kixel embedder handle, never stuffing datagrams and pushed tracks onto a struct named `Tunnels`).
  - Align `dial`/`publish` ownership so `poll_publish` does not clone `Offer` on every poll.
  - Distinguish `Option<Metadata>` (`None` = relay default from `[kixel] metadata`, `Some(empty)` = explicit anonymous) symmetrically across stream tunnels, datagram flows, and pushed tracks, and align `dialed`/`pushed` visibility in `rs/moq-relay/src/auth/metadata.rs`.
  - Expose in-process datagram flow `accept`/`dial` backed by `flows: kixel_net::datagram::Switch` (`rs/moq-relay/src/kixel.rs:319-327,355`, delegating to `kixel_net::datagram::Switch::accept` / `dial`), reusing `datagram::Switch` lifecycle, claim-prefix/auth scoping, duplicate-claim refusal, peer-loss teardown, cancellation, backpressure, and per-peer/aggregate datagram limits.
- **Verification**:
  - Add in-process `moq-relay` tests covering stream, datagram (`accept`/`dial`), and push symmetry, `Option<Metadata>` override semantics, tenant/prefix isolation (claimed flow cannot reach an unclaimed prefix or another tenant's scope), duplicate-claim refusal, link teardown, and bounded resource use.
  - Run `just rs fast moq-relay`, `bun run --cwd doc check`, and `quest gate just ci`.

Public API: `moq-relay` `Cluster::kixel()` embedder API (stream tunnels, datagram flows, pushed tracks; supersedes `_kixel`-gated `Cluster::tunnels()` ahead of graduation). Wire: none.

## Closes

- [#14639](https://github.com/moq-dev/moq/issues/14639)

## Related

- [Enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - flips `[kixel]` default on in `moq-relay` (independent: `Cluster::tunnels()`, `datagram::Switch`, and `push::Switch` already live behind `_kixel` on `main`)
- [Retire private features that cross crate boundaries](/quest/0.23/retire-private-cross-crate-features.md) - graduates `_kixel` after `Cluster::kixel()` replaces `Cluster::tunnels()`
- [Add moq auth serve push/listen flags and --mtls-link guard](/quest/0.23.x/auth-serve-push-listen.md) - additive CLI auth flags split to `0.23.x`
