# [M] Allowlist checked-in bindgen bindings in moq-vaapi

## Goal

Shrink the checked-in bindgen bindings in `rs/moq-vaapi/src/bindings/libva.rs` (22.4k lines, only 24.4% of 1,556 pub items used) by regenerating it with explicit `bindgen` `--allowlist-*` filters covering only the symbols `moq-vaapi` uses and its 12 explicit `pub use bindings::{...}` re-exports in `rs/moq-vaapi/src/lib.rs`, keeping runtime `dlopen`, requiring no libva SDK headers at build time, and preserving `moq-vaapi`'s public API unchanged.

Non-goals: moving any crate between repositories ([kaapi](/quest/m2/kodecs/kaapi.md) moves moq-vaapi to moq-dev/kodecs and carries this quest with it, if it is still open); adding build-time C header or GPU driver dependencies; trimming `kodecs_nvenc::sys` (moq-dev/kodecs, formerly `moq-nvenc`) or `rs/moq-v4l::sys` (both crates publicly re-export `pub mod sys`, so allowlisting their raw bindings is a breaking public API change and would need a separate breaking quest if ever pursued).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Superseded 2026-11-29 (maintainer, /quest-plan): moq-vaapi, moq-nvenc, kopus, and moq-v4l move to moq-dev/kodecs ([kodecs](/quest/m2/kodecs/README.md)); the binding-trimming scope below is unchanged. The earlier placement decision, kept for history:
- Native media crates and vendored forks: ✅ keep all 7 crates (`moq-video`, `moq-audio`, `moq-transcode`, `moq-vaapi`, `moq-nvenc`, `kopus`, `moq-v4l`) in-tree and only shrink checked-in bindgen files where practical (rejected: extracting the 4 vendored forks out of `moq`; extracting all 7 native media crates; dropping native capture/codecs/render in favor of FFmpeg/GStreamer).

Implementation guidance:

- **`rs/moq-vaapi`**: `mod bindings` is private in `rs/moq-vaapi/src/lib.rs` with only 12 explicit `pub use bindings::{...}` items, so allowlisting `libva.rs` is non-breaking. Add explicit `--allowlist-function`, `--allowlist-type`, and `--allowlist-var` flags in `rs/moq-vaapi/bindgen.sh` matching every symbol used by `moq-vaapi` and those 12 public re-exports, regenerate `rs/moq-vaapi/src/bindings/libva.rs`, and preserve the existing 32/64-bit VPP struct layout handling and `dlopen` `Va` struct.
- Update [audit-code](/quest/m3/audit-code.md)'s 2026-11-11 vendored-surface baseline note to reflect that `moq-vaapi`'s generated `libva.rs` bindings are allowlisted to used symbols rather than full upstream headers (leaving `moq-nvenc::sys` and `moq-v4l::sys` intact).
- Validate on Linux (and cross-check where applicable) with `just check`, `just rs api-diff` (confirming zero public API changes in `moq-vaapi`), and `moq-vaapi` / `moq-video` tests, and report before/after line counts in `## Validation`.

Public API: none. Wire: none.
