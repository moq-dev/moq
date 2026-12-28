# [S] moq.dev's hosted demos run the cut

## Goal

moq.dev's hosted MoQ Boy and CARLA demos work with the versions the cut
publishes. Neither uses socket endpoints: viewers and drivers publish their
input as broadcasts under the anonymous viewer prefix, so the auth server
and the tokens keep the grants that format needs, and the site builds
`<moq-boy>` and `<moq-carla>` from its [`moq-dev/demos`](https://github.com/moq-dev/demos)
submodule (`boy/web` and `carla/web`).

## Plan

Decided 2026-11-06 (maintainer, follow-up planning in `/quest-complete`): the
hosted demos ship from `release`, so they switch when the cut lands. Not
chosen: an m2 cut gate; deploying now in m0.

Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit): ✅ the
demos go back to their format before sockets, since
[socket endpoints leave moq](https://github.com/moq-dev/moq/pull/9029) (rejected: the
2026-11-06 plan, which deployed socket grants and lite-07 on every hop for
them). This quest was "moq.dev's hosted demos run on sockets" until then.

What that changes here: MoQ Boy on `release` already speaks the restored
format, which `main` restored in
[moq-dev/moq#8936](https://github.com/moq-dev/moq/pull/8936), so the hosted relays need no
new version for it and the auth server keeps `demo/viewer/**`. CARLA was
added on `main` after `release` branched; its restored format
([moq-dev/moq#8937](https://github.com/moq-dev/moq/pull/8937)) uses the same
grant. Read both quests' merged PRs for the grants they settled before
deploying, since each re-decides its grant rather than restoring it blindly.

The cut publishes no MoQ Boy package
([moq-dev/moq#8446](https://github.com/moq-dev/moq/pull/8446), 2026-11-10):
`moq-boy`, `@moq/demo-boy`, and CARLA now live in
[`moq-dev/demos`](https://github.com/moq-dev/demos) against published `moq`
crates and npm packages, and [moq-dev/moq.dev#425](https://github.com/moq-dev/moq.dev/pull/425)
switched `moq.dev` to mount them from its `demos` submodule (with `nixos`'s
CARLA services running from `moq-dev/demos`).

## Waiting

- Maintainer (action): after the cut publishes, verify the hosted demos from
  [`moq-dev/demos`](https://github.com/moq-dev/demos) and `moq.dev`:
  - The auth server's anonymous rules match `demo/relay/prod.toml` as the two
    demo quests leave it: publish under the viewer prefix (`demo/viewer/**`
    unless a demo quest narrowed it), and no `.client/*` or `.server/**`
    socket grant.
  - The emulator's token publishes its game under `demo/boy/` and subscribes
    the viewer prefix; the CARLA worker's token publishes `carla/**` and
    subscribes `viewer/carla/**`, each under the relay's `demo` root.
  - Deploy `moq.dev` (`release` branch, already mounting `@moq/demo-boy` and
    `@moq/demo-carla` from its `demos` submodule per
    [moq-dev/moq.dev#425](https://github.com/moq-dev/moq.dev/pull/425)) and run
    `moq-boy` / CARLA from `moq-dev/demos`.

  Then open both demos in a browser and drive a truck and a game; an agent can
  drive Chrome for that check.

Public API: none. Wire: none.
