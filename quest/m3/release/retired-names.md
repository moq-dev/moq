# [S] Retired package names point at their replacements

## Goal

Every crate and npm package that stops publishing at this cut tells its
users where to go. A renamed one gets a final pointer release; a removed one
is deprecated on its registry with a message naming the replacement.

## Plan

Decided 2026-11-12 (maintainer, /quest-audit before the cut): ✅ pointer
stubs for renames, deprecation for removals (rejected: deprecation only;
doing nothing).

- Pointer stub: `moq-rtc` (renamed to `moq-webrtc` in
  [moq-dev/moq#8122](https://github.com/moq-dev/moq/pull/8122)).
- Pointer patches for `moq-vaapi`, `moq-nvenc`, and `moq-v4l`, which move to
  moq-dev/kodecs as `kodecs-vaapi`, `kodecs-nvenc`, and `kodecs-v4l` before the cut
  ([kodecs](https://github.com/moq-dev/moq/blob/326b407b560d8cbdfafae1b7416aadc0ddf24f41/quest/m2/kodecs/README.md)). Each move quest published its own,
  keeping the last working code so released `moq-video` versions still
  build; confirm all three are on crates.io here.
- Pointer patch for `moq-sock`, renamed in place to `kuic-sock` before the
  cut ([moq-dev/moq#10066](https://github.com/moq-dev/moq/pull/10066)): start from the latest published
  `moq-sock` tag (0.2.0), not the pre-rename checkout, and change only the
  patch version, README, and package description, so a fresh resolution for
  released `moq-tokio` still finds the API it calls.
- Not retired (decided 2026-11-16, maintainer, /quest-plan of the pre-cut
  audit, replacing the pointer this list planned for both):
  - `moq-e2ee` is a crate again and stays unpublished until
    [its finished format](/quest/m3/e2ee-format.md) publishes it, so it gets
    no pointer. crates.io keeps the full 0.0.25 (2026-11-11) as its newest
    until then; don't publish a stub over it.
  - `libmoq` is the name the hand-written C API ships under at 0.22, so it
    gets no pointer at this cut. Its pointer at `moq-c` comes when the generated package
    publishes ([c-retire](/quest/m3/release/c-retire.md)).
- Deprecate with a message: `moq-room` and `moq-native`
  ([moq-dev/moq#8450](https://github.com/moq-dev/moq/pull/8450)),
  `moq-binary`, and `moq-boy` with `@moq/boy`, which
  [moq-dev/moq#8446](https://github.com/moq-dev/moq/pull/8446) stopped
  publishing; that PR's "Release cut" step also removes their trusted
  publishers.
- Deprecate with a message (added 2026-12-01, maintainer, /quest-run after
  the cut readiness check compared `release` with `main`), each naming the
  replacement from `BREAKING.md`:
  - `moq-pattern` and `@moq/pattern`, deleted in
    [moq-dev/moq#9800](https://github.com/moq-dev/moq/pull/9800): use
    `moq_net::{Prefix, Prefixes}` and `@moq/net/prefix`.
  - `moq-flate` and `@moq/flate`, deleted in
    [moq-dev/moq#7046](https://github.com/moq-dev/moq/pull/7046):
    compression is `track::Info::compression` in `moq-net` and `@moq/net`.
  - `@moq/binary` (the npm half of `moq-binary` above): opaque byte streams
    are raw `@moq/net` tracks with optional compression.
- Deprecate with a message (added 2026-12-04, maintainer, `/quest-plan` of the
  final pre-`0.22.0` API cut, landed by [moq-dev/moq#10683](https://github.com/moq-dev/moq/pull/10683)):
  - `moq-loc` (crates.io pointer patch starting from the latest published tag
    verified at retirement time, `0.2.33` on `origin/release` -> `0.2.34`):
    folded into `moq-mux` (`moq_mux::container::loc`).
  - `@moq/loc` (npm deprecation, published at `0.2.4`): folded into `@moq/hang`
    (`@moq/hang/container`'s `Loc`).
  - `@moq/video` and `@moq/stats` (remove their unused `0.0.0` npm trusted
    publishers / deprecate placeholders if visible): marked private before
    `0.22.0`.
- First confirm the list against the registries: compare the crates and
  packages `release` publishes with what the cut's `main` publishes, and add
  any name this list misses.
- crates.io has no deprecation flag: a final patch release whose README and
  description name the replacement is the notice, and `cargo yank` is not
  used, since it breaks existing lockfile-free builds. Every such Rust patch
  (pointer or deprecation) starts from the crate's latest published tag and
  changes only the patch version, README, and package description, keeping
  its published API and features so released dependents still build. npm
  uses `npm deprecate`.

## Waiting

- Maintainer: publish the stubs and run the deprecations once the cut's packages are on their registries; an agent has no crates.io or npm publish rights. Done when `cargo info moq-rtc` and `npm view @moq/boy deprecated` (and likewise each name above) name the replacement.

## Required

- [Release cut](/quest/m3/release/cut.md) - the replacements are published before the old names point at them
