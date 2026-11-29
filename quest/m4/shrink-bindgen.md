# [M] Allowlist checked-in bindgen bindings in moq-vaapi and moq-nvenc

## Goal

Shrink the ~44k lines of checked-in bindgen bindings in `rs/moq-vaapi/src/bindings/libva.rs` (22.4k lines, only 24.4% of 1,556 pub items used) and `rs/moq-nvenc/src/sys/linux_sys/` (21.9k lines across `nvEncodeAPI.rs`, `cuviddec.rs`, `nvcuvid.rs`, only 12.6% of 849 pub items used) by regenerating them with explicit `bindgen` `--allowlist-*` filters covering only the symbols `moq-vaapi` and `moq-nvenc` actually use, while keeping all 7 native media crates in-tree, keeping runtime `dlopen`, and requiring no libva or CUDA SDK headers at build time.

Non-goals: moving `moq-vaapi`, `moq-nvenc`, `moq-opus`, `moq-v4l`, `moq-video`, `moq-audio`, or `moq-transcode` out of this repository; adding build-time C header or GPU driver dependencies; breaking `moq-vaapi` or `moq-nvenc` public APIs (verify whether any `sys` / `bindings` items are publicly re-exported and preserve any intentionally public ones).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Native media crates and vendored forks: ✅ keep all 7 crates (`moq-video`, `moq-audio`, `moq-transcode`, `moq-vaapi`, `moq-nvenc`, `moq-opus`, `moq-v4l`) in-tree and only shrink checked-in bindgen files where practical (rejected: extracting the 4 vendored forks out of `moq`; extracting all 7 native media crates; dropping native capture/codecs/render in favor of FFmpeg/GStreamer).

Implementation guidance:

- **`rs/moq-vaapi`**: add explicit `--allowlist-function`, `--allowlist-type`, and `--allowlist-var` flags in `rs/moq-vaapi/bindgen.sh` matching every symbol used by `moq-vaapi` (and any public re-export), regenerate `rs/moq-vaapi/src/bindings/libva.rs`, and preserve the existing 32/64-bit VPP struct layout handling and `dlopen` `Va` struct.
- **`rs/moq-nvenc`**: add a reproducible bindgen allowlist script (or update the existing generation path) for `src/sys/linux_sys/{nvEncodeAPI,cuviddec,nvcuvid}.rs` keeping only the symbols used by `moq-nvenc`'s safe wrappers (and any public items), preserving `dlopen` loading. Check whether the raw `src/sys/headers/*.h` files (6.1k lines) are needed at build time or only during regeneration; if only for regeneration, keep them only if the generation script reads them directly.
- Also check `rs/moq-v4l` (7.2k lines) for any generated bindgen bloat worth trimming with the same allowlist approach.
- Update [audit-code](/quest/m3/audit-code.md)'s 2026-11-11 vendored-surface baseline note to reflect that `moq-vaapi` and `moq-nvenc` generated bindings are now allowlisted to used symbols rather than full upstream headers.
- Validate on Linux (and macOS/Windows cross-check where applicable) with `just check` and `moq-vaapi` / `moq-nvenc` / `moq-video` tests, and report before/after line counts in `## Validation`.

Public API: none (confirm with `just rs api-diff` that no public item in `moq-vaapi` or `moq-nvenc` is accidentally dropped). Wire: none.
