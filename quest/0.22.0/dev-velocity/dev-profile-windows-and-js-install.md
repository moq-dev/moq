# [S] Optimize hot test deps, align moq-audio to windows 0.62, narrow js install key

## Goal

Hot non-generic codec/crypto/resize test dependencies compile optimized in
dev/test builds, `rs/moq-audio` aligns to `windows 0.62` so Windows builds and
`rs_cross` compile one copy of `windows`/`windows-core` instead of two, and
`sh/js/install.py` stops re-running `bun install` + `@moq/libav` postinstall on
unrelated `flake.nix`/`flake.lock`/`nix/overlay.nix` edits.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ align `rs/moq-audio`'s
internal Windows dependency down to `windows = "0.62"` to match `wgpu-hal` (both
30 and 31 per `/quest/0.23/wgpu-31.md`), `moq-video`, `moq-cli`, `cpal`, and
`sysinfo` until upstream `wgpu-hal` upgrades, removing all 7 duplicate
`windows* 0.101` crates from `Cargo.lock` and `workspace-hack` (rejected:
upgrading all crates / forking `wgpu` in `kodecs`; leaving `moq-audio` on
`0.101`).

Measured baselines:

- `oxideav_aac` tests alone took **6.78 s + 6.54 s = 13.32 s** at `opt-level = 0`
  in [run 51708048897](https://github.com/moq-dev/moq/actions/runs/51708048897);
  `rind`, `kodecs-h264`, `kodecs-h265`, `fast_image_resize`, and `yuv` also run
  unoptimized in dev/test builds (matching the optimization pattern already in
  `Cargo.toml:276-318` and `moq-dev/kodecs`'s root `Cargo.toml`).
- `rs/workspace-hack/Cargo.toml:346-352` compiles both `windows 0.62` and
  `windows 0.101`, plus `windows-core 0.62` and `0.101`, solely because
  `rs/moq-audio/Cargo.toml:179-180` depends on `0.101` while `moq-video`,
  `moq-cli`, `wgpu-hal`, `cpal`, `gpu-allocator`, and `sysinfo` use `0.62`.
- `sh/js/install.py:35-38` hashes the entirety of `flake.nix`, `flake.lock`, and
  `nix/overlay.nix` into `node_modules/.moq-install`, forcing `bun install` +
  `@moq/libav` postinstall whenever any Rust, Nix, `quest`, or `swole` flake
  input changes.

Implementation:

1. **Add `[profile.dev.package.*] opt-level = 3` (`Cargo.toml:276-318`)**:
   - Add `opt-level = 3` entries (with concise explanatory comments matching
     existing entries) for `oxideav-aac`, `oxideav-ac3`, `oxideav-core`, `rind`,
     `kodecs-h264`, `kodecs-h265`, `fast_image_resize`, `yuv`, `klaw` (for
     `liveness.rs`'s non-generic Tarjan/SCC search, matching `moq-dev/kodecs`),
     and `siphasher`.
   - Measure before/after test runtime on `moq-audio` (`oxideav_aac`),
     `moq-video` (`kodecs-h264`/resize), `kuic`/`moq-crypto` (`rind`), and
     `moq-relay`/`kixel-net` liveness models via `quest gate`.
2. **Align `rs/moq-audio` to `windows = "0.62"` (`rs/moq-audio/Cargo.toml:179-180`)**:
   - Change `windows` and `windows-core` in `rs/moq-audio/Cargo.toml` from
     `"0.101"` to `"0.62"` with a comment noting alignment with `wgpu-hal`/
     `moq-video`/`cpal` until `wgpu` upgrades.
   - Update any minor `0.101` -> `0.62` API diffs in
     `rs/moq-audio/src/capture/wasapi.rs` and
     `rs/moq-audio/src/mediafoundation.rs` (and `decode`/`encode` MF backends),
     then regenerate `Cargo.lock`, `cargo hakari generate`, and
     `just rs cargo-nix`, verifying all 7 `windows* 0.101` packages vanish from
     `Cargo.lock` and `rs/workspace-hack/Cargo.toml`.
   - Verify with `just rs cross-lint` (Windows target).
3. **Narrow `sh/js/install.py:35-38` fingerprint**:
   - Replace full-file hashing of `flake.nix`, `flake.lock`, and
     `nix/overlay.nix` with hashing `js/libav/**` (which includes
     `js/libav/package.nix`) plus the resolved store path / version of the
     Nix inputs that `@moq/libav`'s postinstall actually reads (check
     `js/libav/scripts/` / `js/libav/package.json` so no real input is dropped).
   - Update `sh/js/install.test.py` to prove an unrelated `flake.nix` /
     `flake.lock` edit keeps the install fingerprint unchanged while a
     `js/libav` or `bun`/`emscripten` input edit invalidates it.
4. **Verify**:
   - Run `just gh test` (including `sh/js/install.test.py`), `just rs cross`,
     and `just ci`.

Public API: none. Wire: none.

## Hosts

- nix - regenerates `rs/Cargo.nix` and runs Windows cross-lint via `.#rust-cross`

## Related

- [/quest/0.23/wgpu-31.md](/quest/0.23/wgpu-31.md) - `wgpu-hal 31` still links `windows 0.62`
- [kixel-ai/klaw#61](https://github.com/kixel-ai/klaw/issues/61) - de-genericizes `Wide` 128-bit visited tables so `[profile.dev.package.klaw]` also optimizes state matching
