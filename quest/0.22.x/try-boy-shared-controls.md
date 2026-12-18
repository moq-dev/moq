# [XS] Try and share MoQ Boy's shared controls

## Goal

Once moq.dev's MoQ Boy runs the shared-control holders from
[#12125](https://github.com/moq-dev/moq/pull/12125), the maintainer tries
[MoQ Boy](https://moq.dev/boy) from two devices, confirms a hold released on
one stays visible on the other while the other still holds, shares a short
clip of that moment to promote the demo, and removes this quest.

Non-goals: demo changes unless the trial finds a bug. File an issue for any
bug found.

## Plan

Imported 2026-12-17 from [#12128](https://github.com/moq-dev/moq/issues/12128).
Hold the same button on both devices, then release it on one. The remaining
hold must stay visible.

Decided 2026-12-17 (afk, /quest-afk): keep this as its own quest rather than
folding it into [moq.dev's hosted demos run the cut](/quest/0.22.0/release/demos-deploy.md).
That quest deploys whatever a cut publishes, while this one needs
[moq-dev/moq.dev#368](https://github.com/moq-dev/moq.dev/issues/368)'s
submodule bump and page copy, and a maintainer trial with a clip (rejected:
adding the trial to the deploy quest's `## Waiting`).

Public API: none. Wire: none.

## Waiting

- moq-dev/moq.dev: [moq-dev/moq.dev#368](https://github.com/moq-dev/moq.dev/issues/368) ships, bumping the site's `moq` submodule past #12125. Check that the issue is closed and that [moq.dev/boy](https://moq.dev/boy) shows who holds each control.
- Maintainer (action): open MoQ Boy on two devices, hold the same button on both, release it on one, confirm the remaining hold stays visible, record a short clip for promotion, then delete this quest.

## Closes

- [#12128](https://github.com/moq-dev/moq/issues/12128)

## Related

- [moq.dev's hosted demos run the cut](/quest/0.22.0/release/demos-deploy.md) - deploys the hosted demos the trial runs on
