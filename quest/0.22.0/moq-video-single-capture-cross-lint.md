# [S] Lint moq-video single-capture features across macOS, Windows, and iOS

## Goal

Make `moq-video` pass `clippy -- -D warnings` on Linux, macOS, Windows, and iOS
under `--no-default-features --features capture-camera` and
`--no-default-features --features capture-screen` independently (with no
`#[allow(dead_code)]` / `#[expect(dead_code)]` workarounds and with Windows
`Win32_*` Cargo features split cleanly by source family), and enforce all four
targets in `sh/rs/media-features.sh` via `sh/rs/cross-lint.sh`.

Non-goals: changing the public `capture` API or wire formats, altering
`capture`'s umbrella feature semantics, or adding new capture backends.

## Plan

Imported 2027-01-01 from
[moq-dev/moq#15140](https://github.com/moq-dev/moq/issues/15140), continuing
the Linux single-capture fix from
[moq-dev/moq#15141](https://github.com/moq-dev/moq/pull/15141) (`b99afccf28`,
which closed `#15138` and left the Linux-only guard in
`sh/rs/media-features.sh:64-70`).

Decided 2027-01-01 (orchestrator, `/quest-import` of `#15140`): ✅ plan `[S]` in
`0.22.0` to gate the remaining macOS/Windows single-capture dead code, audit and
split Windows `Win32_*` features in `rs/moq-video/Cargo.toml`, and enforce
single-feature `clippy -- -D warnings` across Linux, macOS, Windows, and iOS in
`sh/rs/media-features.sh` via `sh/rs/cross-lint.sh` (rejected: direct `XS` fix
given the 1,762-line `win32.rs` and unconditional `windows` feature audit;
suppressing warnings with `#[allow(dead_code)]` / `#[expect(dead_code)]`).

### Verified locations on `origin/main`

- `rs/moq-video/build.rs:3-19`: cfg aliases (`apple_camera`, `linux_camera`,
  `windows_camera`, `macos_screen`, `ios_screen`, `linux_screen`,
  `windows_screen`, etc.).
- `rs/moq-video/src/capture/watch.rs`:
  - `PACE` (`:43`), `Pace` (`:214-249`), and `Recheck` (`:253-294`) are unused
    under macOS `capture-camera` (on macOS, only `appkit.rs`, gated on
    `macos_screen`, uses them; `Recheck` is currently gated on
    `any(test, target_os = "macos")`).
  - `Watch::started` (`:103`) is unused under macOS `capture-screen`
    (`appkit.rs` uses `Watch::new` directly; on macOS, only `avfoundation.rs`
    calls `.started()`).
- `rs/moq-video/src/capture/list.rs:172-246`: `Bounds`, `Screen`, `place`,
  `pixels`, and `apps` still use `target_os = "windows"` instead of
  `windows_screen`.
- `rs/moq-video/src/capture/win32.rs` (1,762 lines, included under
  `#[cfg(any(windows_camera, windows_screen))]` in `capture/mod.rs:76-77`):
  - Under Windows `capture-camera`, the desktop/icon/window-watch stack
    (`desktop`, `list`, `monitors`, `window`, `icon`, `rgba`, `watch_desktop`,
    `follow_desktop`, `LISTED`, `EVENTS`, `Hooks`, `window_event`, `Com`,
    `DpiContext`, `take`, and desktop-only imports at `:17-86`, `:89-714`,
    `:807-842`, `:849`, `:1043-1180`) is ungated.
  - Under Windows `capture-screen`, `Devices::Properties` imports,
    `WM_DEVICECHANGE` / `DBT_*` / `RegisterDeviceNotificationW` imports, and
    `Notification` (`:17-86`, `:998-1041`) are ungated even though only
    `camera_kind` and `follow_cameras` (`windows_camera`) use them.
  - `#[cfg(test)] mod tests` (`:1195-1762`) leaves desktop/window/icon test
    helpers and tests (`:1205-1741`) ungated (and
    `windows_pictures_a_window_restored_from_minimized_and_a_camera` at `:1662`
    uses both desktop and cameras), which must also lint clean under `--tests`
    for each single capture feature.
- `rs/moq-video/Cargo.toml:32-79`, `:475-499`, and `:529,545-547`:
  - `capture-camera` (`:32-50`) enables desktop-only `windows/Win32_*` features
    (`Win32_Devices_Display`, `Win32_Graphics_Dwm`, `Win32_Graphics_Gdi`,
    `Win32_Storage_Packaging_Appx`, `Win32_UI_Accessibility`,
    `Win32_UI_HiDpi`), while `capture-screen` (`:52-79`) currently omits
    `Win32_UI_Accessibility` even though `win32.rs:58` imports `SetWinEventHook`.
  - `[target.'cfg(target_os="windows")'.dependencies]` (`:475-499`)
    unconditionally enables several `Win32_*` features even under
    `--no-default-features` (including `Win32_Devices_DeviceAndDriverInstallation`,
    `Win32_Devices_Display`, `Win32_Devices_Properties`,
    `Win32_Storage_EnhancedStorage`, `Win32_Storage_FileSystem`,
    `Win32_System_Com_StructuredStorage`, `Win32_Media_KernelStreaming`,
    `Win32_UI_Accessibility`, `Win32_UI_Shell`,
    `Win32_UI_Shell_PropertiesSystem`). Audit what non-capture Windows modules
    (`mf.rs`, `frame.rs`, `render/export/dx12.rs`,
    `decode/backend/mediafoundation.rs`, `encode/backend/mediafoundation.rs`)
    actually require before moving capture-only features out of the
    unconditional table into `capture-camera` or `capture-screen`.
  - `[dev-dependencies]` (`:529`) pulls in `workspace-hack` and
    `[target.'cfg(windows)'.dev-dependencies]` (`:545-547`) enables
    `windows/Win32_UI_Accessibility`, so any build that includes `--examples`
    or `--tests` activates those `Win32_*` features and masks missing features
    in `[features]` / `[dependencies]`.
- `sh/rs/media-features.sh:64-70`: currently runs single-feature `cargo clippy`
  only when `$(uname -s) == Linux`.
- `sh/rs/cross-lint.sh:98-140`: `run_ios` (`:98-115`) hardcodes
  `--features capture` and triggers when `--package` is absent or an arg matches
  `*/rs/moq-video#*`; the main invocation (`:137`) unconditionally passes
  `--bins --examples`, which unifies `[dev-dependencies]` (including
  `workspace-hack` and `Win32_UI_Accessibility`) into the feature graph.

### Implementation steps

1. **Gate macOS and Windows single-capture code cleanly (no `dead_code` allowances)**:
   - `rs/moq-video/src/capture/watch.rs`: gate `Recheck` on
     `any(test, macos_screen)`, `PACE` and `Pace` on
     `any(test, macos_screen, linux_camera, linux_screen, windows_camera, windows_screen)`,
     and `Watch::started` on
     `any(test, apple_camera, linux_camera, linux_screen, windows_camera, windows_screen)`.
   - `rs/moq-video/src/capture/list.rs:172-246`: replace `target_os = "windows"`
     with `windows_screen` on `Bounds`, `Screen`, `place`, `pixels`, and `apps`.
   - `rs/moq-video/src/capture/win32.rs`: gate desktop/icon/window-watch code
     and imports on `windows_screen`, camera-only device-property and
     `Notification` code and imports on `windows_camera` (including the
     `WM_DISPLAYCHANGE` vs `WM_DEVICECHANGE` branches in `hidden_proc`), and
     gate `#[cfg(test)]` helpers/tests so `--lib --tests` compiles and lints
     cleanly under `capture-camera` alone, `capture-screen` alone, and
     `capture`.
2. **Audit and split Windows `Win32_*` features in `rs/moq-video/Cargo.toml`**:
   - Audit every `windows::Win32::*` import across non-capture Windows modules
     (`src/mf.rs`, `src/frame.rs`, `src/render/export/dx12.rs`,
     `src/decode/backend/mediafoundation.rs`,
     `src/encode/backend/mediafoundation.rs`) and keep only genuinely
     unconditional features in `[target.'cfg(target_os="windows")'.dependencies]`.
   - Remove desktop-only `Win32_*` features from `capture-camera`, add any
     missing screen-only features (such as `Win32_UI_Accessibility`) to
     `capture-screen`, and move capture-only features from the unconditional
     table into `capture-camera`, `capture-screen`, or both as actually used.
   - Verify the split with a library-only (`--lib`, without `--bins --examples`)
     Windows cross-lint for `--no-default-features`,
     `--no-default-features --features capture-camera`,
     `--no-default-features --features capture-screen`, and
     `--features capture`, so `[dev-dependencies]` (`workspace-hack` and
     `Win32_UI_Accessibility`) cannot mask missing normal-dependency features.
3. **Enforce single-feature cross-target clippy in `sh/rs/media-features.sh` and `sh/rs/cross-lint.sh`**:
   - Update `sh/rs/cross-lint.sh` so callers (like `sh/rs/media-features.sh`)
     can lint `moq-video` library-only (`--lib`, omitting `--bins --examples`
     so `[dev-dependencies]` stay excluded) with explicit feature flags across
     `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`, and `aarch64-apple-ios`
     cleanly without double-running `run_ios` with hardcoded
     `--features capture`.
   - Update `sh/rs/media-features.sh:64-70` to remove the Linux-only workaround
     comment, keep host `--lib --tests` clippy for each single feature on Linux
     (and native macOS/Windows hosts where applicable), and run library-only
     `sh/rs/cross-lint.sh` for `--no-default-features`,
     `--no-default-features --features capture-camera`,
     `--no-default-features --features capture-screen`, and
     `--no-default-features --features capture`.
4. **Verify**:
   - Run `just rs media-features` (exercising Linux `--lib --tests` clippy and
     library-only cross-lint for macOS, Windows, and iOS under
     `--no-default-features`, `capture-camera`, `capture-screen`, and `capture`,
     plus `cargo tree` dependency checks).
   - Run `just check` and verify `git diff` adds no `#[allow(dead_code)]` or
     `#[expect(dead_code)]`.

Public API: none. Wire: none.

## Closes

- [#15140](https://github.com/moq-dev/moq/issues/15140)

## Related

- [moq-dev/moq#15141](https://github.com/moq-dev/moq/pull/15141) - prior Linux single-capture dead-code fix (`b99afccf28`)
