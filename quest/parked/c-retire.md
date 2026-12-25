# [S] Retire the hand-written libmoq crate

## Goal

The hand-written C crate, `libmoq`, is gone: its source, workflows, and docs
that only served it are deleted once the generated `moq-c` publishes. The
generated `moq-c` package's `MIGRATE.md` tells C users how to move, and the
last `libmoq` on crates.io and the last `libmoq-v*` release say `moq-c`
replaces them.

## Plan

- Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit): the
  hand-written API ships at the cut as `libmoq` 0.22, its final line, and
  `moq-c` names only the generated package
  (`c/moq`). This replaces the
  2026-10-25 decision that it ships as `moq-c`, and with it the code-free
  `rs/libmoq` stub and its two quests: there is no stub at this cut.
- Decided 2026-12-21 (maintainer, repository audit): ✅ `libmoq` gets bug fixes
  only until then, with no new functions, enum values, or struct fields
  (rejected: mirroring binding features into it until `moq-c` ships). Its
  internals still follow renames elsewhere so it keeps building. The next
  breaking cut lists it under `exemptions` in `version.json` so it stays 0.22.
- So the crate this deletes is `rs/libmoq`. Before its source goes, publish
  the pointer: a final `libmoq` patch whose README and description name
  `moq-c`, as [retired names](/quest/0.22.0/release/retired-names.md) does for
  the other renames, since the hand-written crate is a published package
  when the generated one replaces it. Its `MIGRATE.md` history carries into
  the generated package.
- The crate's `native-libs/` serves the generated package too, and
  `cpp/moq/cmake/moq-ffi.cmake` serves both C++ and C. Move them to a neutral
  home shared by both packages before deleting the crate, update every
  reader of either path (`rg 'native-libs|moq-ffi\.cmake'`), and check
  that the installed C and C++ CMake configs still link the native libraries.
- Deleting the crate removes its four per-target archives from the
  Nightly size report, which `sh/size/report.py` refuses as missing. Add a way
  to retire one artifact's series without dropping the rest of the history
  (decided 2026-10-28, from [moq-dev/moq#7132](https://github.com/moq-dev/moq/pull/7132)),
  rather than deleting every `nightly-size-history` artifact.

## Required

- [Generated C publication](/quest/parked/c-publish.md) - the replacement is available and verified, and the smoke client checks it
- [C consumers](/quest/parked/c/consumers.md) - the interop client and `doc/lib/c` samples no longer call the hand-written ABI
- [Cycle cut](/quest/0.24/cycle-cut.md) - stays held behind the cut that publishes `moq-c` until rollover leaves it in the next breaking milestone
