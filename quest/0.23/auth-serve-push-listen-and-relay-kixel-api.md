# [S] Design moq auth serve push/listen flags and relay Kixel embedder API in 0.23

## Goal

In `0.23` (when `kixel-00-wip` promotes from opt-in `_kixel` to first-class support), ship cohesive `moq auth serve` push/listen authorization flags and a clean `moq-relay` Kixel embedder API (replacing reverted `#14431`, `#14439`, and folded `quest/0.22.x/auth-serve-mtls-link-push-guard.md`):

1. **`moq auth serve` push/listen grants & `--mtls-link` guard**: bind `--public-push`, `--public-listen`, `--mtls-push`, and `--mtls-listen` (and `[public]`/`[mtls]` `push`/`listen` TOML settings), require per-certificate rules for push/listen-only `--mtls-link` grants (building on the fail-closed `revoked = true` rule so adding new server-wide roles never resurrects revoked certs), and document the `Role::Mesh` trust boundary clearly.
2. **Embedded `moq-relay` Kixel API**: expose stream tunnels, in-process datagram flow `accept`/`dial` (backed by `kixel_net::datagram::Switch`, folding `#14639`), and pushed-track `listen`/`publish` on a properly named Kixel embedder handle (not stuffed onto a struct named `Tunnels`), with consistent by-value/async ergonomics (no cloning `Offer` on every poll), auth/prefix isolation, and explicit metadata override semantics (allowing empty/anonymous metadata even when `[kixel] metadata` is configured).

Non-goals: shipping unpublished `kixel-00-wip` CLI/TOML flags or `_kixel` `Tunnels` push methods in `0.22`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14431` and `#14439` in `0/`, fold `quest/0.22.x/auth-serve-mtls-link-push-guard.md` (`#14435`) here, and ship both cleanly alongside `0.23` Kixel promotion.

Decided 2026-12-27 (maintainer, `/quest-plan` audit of `Maintainer:` waits): ✅ require per-certificate rules for push/listen-only `--mtls-link` grants rather than letting server-wide `--mtls-push`/`--mtls-listen` satisfy `--mtls-link` (rejected: allowing server-wide `--mtls-push`/`--mtls-listen` to satisfy `--mtls-link`, which would turn every CA-verified cert into a trusted `Role::Mesh` peer able to assert publisher `Metadata`).

Decided 2026-12-27 (maintainer, `/quest-import` of [moq-dev/moq#14639](https://github.com/moq-dev/moq/issues/14639)): ✅ fold in-process datagram flow `accept`/`dial` exposure into this `0.23` quest, honoring `#14587` (`kixel-ai/kixel#1` uses loopback in `m1` or waits for `0.23`) (rejected: granting a `0.22.x` `_kixel`-gated exception on `Tunnels`; closing).

Design constraints learned from `#14431`, `#14435`, `#14439`, and `#14639`:

- **Auth (`moq-auth` / `moq-cli`)**: preserve fail-closed `revoked = true` precedence over all server-wide `[mtls]` roles; enforce the settled `--mtls-link` trust boundary at both config and authorization time so unrelated certificate rules can never bypass it:
  - In `moq-cli` (`rs/moq-cli/src/auth.rs`): reject `--mtls-link` whenever server-wide `--mtls-push`/`--mtls-listen` is configured while both `--mtls-publish` and `--mtls-subscribe` are empty (regardless of whether `mtls.certificates` contains rules such as a `revoked = true` entry), in addition to rejecting bare `--mtls-link`.
  - In `moq-auth` (`rs/moq-auth/src/serve.rs:440-452`): never inherit server-wide `self.mtls_link` onto a push/listen-only grant (a certificate whose resulting grant has empty `publish` and `subscribe` receives `link` only from its own per-certificate `rule.link`, never from `self.mtls_link`).
  - Test end-to-end: rejecting bare `--mtls-link`; rejecting `--mtls-link` with server-wide `--mtls-push`/`--mtls-listen` even when an unrelated certificate rule (such as `revoked = true`) is present; verifying another CA-verified certificate cannot inherit `Link::Peer` on a push/listen-only grant; admitting per-certificate push/listen-only Kixel links only on relays with Kixel enabled while refusing ordinary MoQ sessions; and revoking via `revoked = true` or leaf rule.
- **Relay embedder (`moq-relay`)**: replace `Cluster::tunnels()` with a clear Kixel handle (e.g. `Cluster::kixel()` with `.tunnels()`, `.push()`, `.flows()` or cohesive methods), align `dial`/`publish` ownership so `poll_publish` does not clone `Offer` on every poll, distinguish `Option<Metadata>` (`None` = relay default, `Some(empty)` = explicit anonymous) symmetrically across stream tunnels, datagram flows, and pushed tracks, and align `dialed`/`pushed` visibility in `rs/moq-relay/src/auth/metadata.rs`.
  - Expose in-process datagram flow `accept`/`dial` backed by `flows: kixel_net::datagram::Switch` (currently held internally at `rs/moq-relay/src/kixel.rs:319-327,355` alongside stream `accept`/`dial` at `rs/moq-relay/src/kixel.rs:377-391`, delegating to `kixel_net::datagram::Switch::accept` / `dial` at `rs/kixel-net/src/datagram/switch.rs:287,322`). Reuse the existing `datagram::Switch` lifecycle, claim-prefix/auth scoping, duplicate-claim refusal, peer-loss teardown, cancellation, backpressure, and per-peer/aggregate datagram limits rather than bypassing relay policy.
  - Add in-process `moq-relay` tests covering datagram `accept`/`dial` symmetry and metadata override semantics, proving a claimed flow cannot reach an unclaimed prefix or another tenant's scope, and verifying duplicate-claim refusal, link teardown, and bounded resource use.

Validation:

- Run `just rs fast moq-auth`, `just rs fast moq-cli`, `just rs fast moq-relay`, `bun run --cwd doc check`, and `quest gate just ci`.

Public API: `0.23` `moq auth serve` CLI/TOML flags and `moq-relay` Kixel embedder API. Wire: none.

## Closes

- [#14435](https://github.com/moq-dev/moq/issues/14435)
- [#14639](https://github.com/moq-dev/moq/issues/14639)

## Related

- [kixel-net 0.23 epic](/quest/0.23/kixel-net/README.md) - `0.23` Kixel promotion
