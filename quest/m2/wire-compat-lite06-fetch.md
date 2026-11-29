# [XS] wire-compat passes on main again for lite-05/06 FETCH

## Goal

`just test wire-compat` passes on `main`. Since
[Key groups by frame 0](https://github.com/moq-dev/moq/pull/9848), the
`fetch` and `js-publish` cells on `moq-lite-05` and `moq-lite-06` fail with
`group N of <track> not found`: a re-keyed lite-05/06 copy refuses by-key
history as Live Only by design, and the harness still expects that history.

## Plan

Found 2026-11-29 while validating [moq-dev/moq#9930](https://github.com/moq-dev/moq/pull/9930).
The failing set was the same on that PR's head and on `main` at `e1034116c9`:
14 cells, every relay and publisher pairing on lite-05/06, except
`relay=released publisher=current js-publish`, which passes.

- Recommended: limit `has_fetch` in `test/interop/compat.sh` to the versions
  that serve by-key history (lite-07 and moq-transport). The lite-05/06
  media cells keep covering live delivery. A planned break in
  `planned-breaks.json` doesn't fit, since the refusal is permanent, not a
  draft still changing.
- First confirm that the passing `relay=released publisher=current js-publish`
  cell isn't hiding a by-key path that should also refuse.
