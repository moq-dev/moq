# [S] Rename the shared MP4 error and import regular MP4 from the bindings

## Goal

The error and the import that
[moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598) adds take their
intended names, and binding users import a regular MP4 as Rust and CLI users
do:

- `moq_mux::Error::Cmaf` is `Error::Isobmff`, displayed with an `isobmff:`
  prefix, since regular MP4 files report it too.
- `container::fmp4::{Error, Result}` no longer re-export
  `container::isobmff::{Error, Result}`, so callers name `isobmff`.
- libmoq's `MOQ_CONTAINER_FORMAT_MP4` (4, appended to `moq_container_format`),
  moq-ffi's `MoqContainerFormat::mp4`, and the Go wrapper's
  `media.Mp4ContainerFormat()` select `import::ContainerFormat::Mp4`, and the
  Python, Swift, Kotlin, Dart, C, and C++ docs say so.

Non-goals: changing what the MP4 import publishes or refuses.

## Plan

Decided 2026-12-07 (maintainer, takeover of
[moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598#issuecomment-7499661889)):
✅ land the MP4 import additively while `main` is in `phase = "additive"`, and
move the variant rename, the re-export's removal, and the libmoq, moq-ffi, and
Go additions here (rejected: park the whole PR until `phase = "api"`).
`just api-diff` counts a line added inside an existing C enum or UniFFI object
as a break, which is why the binding additions wait too.

- Rename the variant in `rs/moq-mux/src/error.rs` and delete the `pub use` in
  `rs/moq-mux/src/container/fmp4/mod.rs`. Update what names either: the fMP4
  tests, `catalog/msf/consumer.rs`, `rs/libmoq/src/publish.rs`, and the tests
  in `rs/moq-ffi/src/error.rs` and `rs/moq-hls/src/export/rendition.rs`.
- Keep moq-ffi's and libmoq's error mappings as they are (moq-ffi returns
  `Codec` from a container's `write`, `Protocol` when the error carries a
  peer's code, and `Mux` otherwise), so only the message prefix changes for
  their callers; their CHANGELOGs say so.
- moq-mux's CHANGELOG marks the rename breaking, naming `fmp4::Error`,
  `fmp4::Result`, and `Error::Cmaf`, and the PR's Impact section gives the
  before and after, which the breaking cut copies into `MIGRATE.md`.
- Bindings: map the new C constant in `container_format_from_u32`, add a
  libmoq test publishing `rs/moq-mux/src/container/mp4/test_data/faststart.mp4`
  through it, add the moq-ffi constructor to its format list test, and list
  MP4 among the formats each binding's `cut` doc says ignore it. Each
  `doc/lib/*/index.md` gives the 64 MiB bound on media before a trailing
  `moov` and the `ffmpeg -movflags +faststart` remux. The PR's head before the
  takeover carried a version of all of it, reachable after
  `git fetch origin pull/9598/head`:
  `git diff e7bb456626 9403b71a4a -- rs/libmoq rs/moq-ffi rs/moq-hls go py swift doc/lib`.
- Run `just test interop --all` for the moq-ffi change.

Public API: breaking in moq-mux (`Error::Cmaf`, `fmp4::{Error, Result}`);
additive in libmoq, moq-ffi, and the Go wrapper, though `just api-diff`
reports the C and UniFFI additions as breaks. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598) lands `container::isobmff` and `mp4::Import`; check with `gh pr view 9598 --repo moq-dev/moq --json state`
