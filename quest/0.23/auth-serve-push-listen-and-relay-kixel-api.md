# [S] Design moq auth serve push/listen flags and relay Kixel embedder API in 0.23

## Goal

In `0.23` (when `kixel-00-wip` promotes from opt-in `_kixel` to first-class support), ship cohesive `moq auth serve` push/listen authorization flags and a clean `moq-relay` Kixel embedder API (replacing reverted `#14431`, `#14439`, and folded `quest/0.22.x/auth-serve-mtls-link-push-guard.md`):

1. **`moq auth serve` push/listen grants & `--mtls-link` guard**: bind `--public-push`, `--public-listen`, `--mtls-push`, and `--mtls-listen` (and `[public]`/`[mtls]` `push`/`listen` TOML settings), decide cleanly whether push/listen-only grants satisfy `--mtls-link` (building on the fail-closed `revoked = true` rule added in `/quest/0/revert-auth-serve-push-and-add-fail-closed-revocation.md` so adding new server-wide roles never resurrects revoked certs), and document the `Role::Mesh` trust boundary clearly.
2. **Embedded `moq-relay` Kixel API**: expose stream tunnels, datagram flows, and pushed-track `listen`/`publish` on a properly named Kixel embedder handle (not stuffed onto a struct named `Tunnels`), with consistent by-value/async ergonomics (no cloning `Offer` on every poll) and explicit metadata override semantics (allowing empty/anonymous metadata even when `[kixel] metadata` is configured).

Non-goals: shipping unpublished `kixel-00-wip` CLI/TOML flags or `_kixel` `Tunnels` push methods in `0.22`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14431` and `#14439` in `0/` (`/quest/0/revert-auth-serve-push-and-add-fail-closed-revocation.md`, `/quest/0/revert-gateways-cli-and-relay-push.md`), fold `quest/0.22.x/auth-serve-mtls-link-push-guard.md` (`#14435`) here, and ship both cleanly alongside `0.23` Kixel promotion.

Design constraints learned from `#14431`, `#14435`, and `#14439`:

- **Auth (`moq-auth` / `moq-cli`)**: preserve fail-closed `revoked = true` precedence over all server-wide `[mtls]` roles; ensure any `--mtls-link` guard relaxation for push/listen-only links is explicitly scoped and tested end-to-end (rejecting bare `--mtls-link`, admitting Kixel links only on relays with Kixel enabled, refusing ordinary MoQ sessions, and revoking via `revoked = true` or leaf rule).
- **Relay embedder (`moq-relay`)**: replace `Cluster::tunnels()` with a clear Kixel handle (e.g. `Cluster::kixel()` with `.tunnels()`, `.push()`, `.flows()` or cohesive methods), align `dial`/`publish` ownership so `poll_publish` does not clone `Offer` on every poll, distinguish `Option<Metadata>` (`None` = relay default, `Some(empty)` = explicit anonymous), and align `dialed`/`pushed` visibility in `rs/moq-relay/src/auth/metadata.rs`.

Validation:

- Run `just rs fast moq-auth`, `just rs fast moq-cli`, `just rs fast moq-relay`, `bun run --cwd doc check`, and `quest gate just ci`.

Public API: `0.23` `moq auth serve` CLI/TOML flags and `moq-relay` Kixel embedder API. Wire: none.

## Waiting

- Maintainer: when promoting `kixel-00-wip` in `0.23`, should server-wide `--mtls-push`/`--mtls-listen` satisfy `--mtls-link` (making every verified cert a `Role::Mesh` peer link), or require per-certificate rules for push/listen-only links?
  - Require per-certificate rules for push/listen-only `--mtls-link` (Recommended) - avoids turning every verified cert into a trusted `Role::Mesh` peer able to assert publisher `Metadata`
  - Allow server-wide `--mtls-push`/`--mtls-listen` to satisfy `--mtls-link` - simpler CLI for dedicated mesh CAs, wider blast radius if the CA also signs non-relay leaves

## Closes

- [#14435](https://github.com/moq-dev/moq/issues/14435)

## Related

- [Revert #14431 and add fail-closed cert revocation](/quest/0/revert-auth-serve-push-and-add-fail-closed-revocation.md) - prerequisite fail-closed revocation
- [Revert #14478, #14384, #14382, and #14439](/quest/0/revert-gateways-cli-and-relay-push.md) - reverts `#14439` before `0.22` release
- [kixel-net 0.23 epic](/quest/0.23/kixel-net/README.md) - `0.23` Kixel promotion
