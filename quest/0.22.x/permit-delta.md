# [L] A re-grant that moves the union costs only what moved

## Goal

When an `AUTH_OK` moves the union of the session's tokens' grants, or a grant change narrows a read, the session's cost grows with the members that moved and the claims whose visibility changed. It no longer grows with the size of the union or with every claim under a changed read. This holds in Rust (`moq-net`) and JS (`@moq/net`). In `rs/moq-net/benches/claims.rs`, `token_moving` and `narrow` grow at most with log n, as `token` and `grant` already do.

## Plan

Found by [moq-dev/moq#11575](https://github.com/moq-dev/moq/pull/11575). That PR bounded every `AUTH_OK` that leaves the union alone, and left a union-changing one linear by maintainer decision ([comment](https://github.com/moq-dev/moq/pull/11575#issuecomment-7674364235)). The peer cannot grow that union beyond our own tokens' grants, so this is cost, not amplification. At that PR's head, `token_moving` costs about 900 instructions per held token. That is the clone and merge walk of the materialized union. `narrow` costs about 46K instructions per claim per change, though the peer is sent nothing.

- The permit carries its changes:
  - When the union moves, `auth::tally` (Rust) and `auth_tally.ts` (JS) report the members that went and came. They already know when a prefix with nothing counted above it comes or goes.
  - The link applies those changes to the union it holds in place, and shares it rather than cloning it per consumer. `Prefixes` is a sorted `Vec`; give the union a structure with logarithmic insert and remove.
  - Each permit consumer reads the net changes since its epoch, folded to one went-or-came state per member, as `poll_permit` coalesces today. A consumer that slept through many `AUTH_OK`s, such as a publisher stalled on backpressure while the peer keeps re-granting, then reads at most the union's size, never a log of every move.
- Consumers apply the changes rather than diffing two sets with `auth::differing`:
  - the subscriber's `Routed::limit` and `reask`;
  - the publisher's `Answer::renarrow` and `reshow`;
  - the scope checks.
  - `route::Moved` already turns changed members into the claims they reach. Build it from the changes directly.
- A narrowed read keeps what it already told. When a grant change narrows a prefix's read, for example from `a` to `a/live`, `Answer::regranted` drops the read and mounts the narrower one, and that read's initial set re-tells every claim beneath it. Narrow the read in place, so only the claims outside the new read are touched. This may land as its own PR if the route node's read API needs to change first.
- Mirror the permit changes in JS (`auth_session.ts`, `lite/routed.ts`) in the same PR.
- Keep that PR's differential tests (`matches_rebuilt_union`, `a_limit_change_files_every_claim_as_a_full_refile_would`, and the publisher's `rederived` check) passing.
- Report `swole sim` before and after for `token_moving`, `narrow`, `revoke`, and the `claims` churn rows.

Public API: none (`Permit` is crate-private). Wire: none.

## Related

- [A regrant re-checks only the routes it can change](/quest/m4/regrant-route-recheck.md) - the lite-06 regrant path
