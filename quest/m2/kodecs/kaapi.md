# [XS] moq-vaapi points at kodecs-vaapi

## Goal

`moq-vaapi`'s final pointer release (`0.2.2`) is on crates.io, naming
`kodecs-vaapi` as its replacement, and the old moq-dev/vaapi repository is
archived with a README pointing at kodecs-vaapi.

## Plan

kodecs-vaapi moved to moq-dev/kodecs with its history in
[moq-dev/kodecs#79](https://github.com/moq-dev/kodecs/pull/79), and moq-video
depends on it by version since [moq-dev/moq#10406](https://github.com/moq-dev/moq/pull/10406).
The follow-ups that moved with it live in kodecs's quest tree:
`quest/m2/shrink-bindgen.md`, `quest/m1/vendor-sync-vaapi.md`, and
`quest/m2/vaapi-render-node-tests.md` (the early-returning hardware tests).
What remains:

- [moq-dev/vaapi#26](https://github.com/moq-dev/vaapi/pull/26) prepares the
  pointer patch in moq-dev/vaapi, where `moq-vaapi` 0.2.1 was published: it
  keeps 0.2.1's code and API, since Cargo picks it for every released
  `moq-video`, and changes only its README and description. Check: `cargo info
  moq-vaapi` shows `0.2.2` and names kodecs-vaapi.
- moq-dev/vaapi still receives automated quest bumps; archiving it after the
  publish stops them. Check: `gh repo view moq-dev/vaapi --json isArchived`.

Public API: `moq-vaapi` is replaced by `kodecs-vaapi`. Its API matches this
repository's last in-tree moq-vaapi with the positional encoder
`Config::new(...)` replaced by a struct literal; against the published
moq-vaapi 0.2.1 it also carries moq-dev/moq#8235's, #8921's, and #9367's
breaks, which `migrate-0.22/media-apps.md` lists for the 0.22 release notes.
Wire: none.

## Waiting

- Maintainer (action): land [moq-dev/vaapi#26](https://github.com/moq-dev/vaapi/pull/26), publish `moq-vaapi` 0.2.2 from it, then archive moq-dev/vaapi. An agent has no crates.io publish rights or archive permission. Done when `cargo info moq-vaapi` shows `0.2.2` naming kodecs-vaapi and `gh repo view moq-dev/vaapi --json isArchived` is `true`.
