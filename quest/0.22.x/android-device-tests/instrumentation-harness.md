# [M] Android instrumentation test harness

## Goal

Build a single Android instrumentation APK pair (host app APK + `androidTest` APK) that runs `rs/moq-video`'s device tests via an in-process JNI test library alongside `kt/moq` and `kt/moq-ffi` Android tests (`tls::init_android`, in-process loopback QUIC relay, and MediaCodec through FFI) as JUnit test cases, verified locally over `adb` and nightly in `.github/workflows/android.yml`'s x86_64 KVM emulator. Non-goals: removing `just rs android-test` (kept for quick Rust-only `adb` runs), hitting external relays over the network, or cloud device-farm uploads (owned by sibling quests).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan`):

- ✅ In-process JNI test library inside the instrumentation APK alongside Kotlin `androidTest` for `dev.moq`/`moq-ffi` (rejected: subprocess `ProcessBuilder` runner packing `cargo test --no-run` binaries into `jniLibs/<abi>/lib*.so`, because subprocesses lack `JavaVM`/`Context`, Android 9+ blocks Camera2 access from non-Activity PIDs, and strict OEM ROMs can reject `execve` from `nativeLibraryDir`).
- ✅ Keep `just rs android-test` intact for quick Rust-only `adb` iteration, and keep all network tests on an in-process loopback relay so QUIC never depends on external or farm UDP egress.

Implementation guidance:

- **Rust in-process test library:** add a small test-only Rust `cdylib` crate (not published) that runs `rs/moq-video`'s device test scenarios (MediaCodec H.264 encode/decode round-trip, `HardwareBuffer` read-back, flush/resume, QP ceiling, `FrameDrops::Never` refusal, and hardware-over-OpenH264 auto-selection) through a minimal JNI bridge (`listTests(): Array<String>` and `runTest(name: String): String?` returning `null` on pass or the panic/error message via `catch_unwind`). Share the test logic via helpers over `moq-video`'s existing public `Encoder`/`Decoder` APIs (no new public API on `moq-video`) so `just rs android-test` and the instrumentation harness stay aligned. Once [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) merges, Camera2 capture and MediaCodec surface-input tests plug directly into the same registry with `CAMERA` permission granted in-process.
- **Android instrumentation module:** add a test-only Android module under `kt/` (e.g., `kt/android-test`, included only when `-Pandroid.enabled=true` so default JVM `just kt check` stays SDK-free and fast) with a minimal foreground test `Activity`, `CAMERA` permission in its manifest (granted via `GrantPermissionRule` when camera tests run), a parameterized JUnit runner exposing each Rust test as its own JUnit test case, and Kotlin `androidTest` cases exercising `dev.moq` / `libmoq_ffi.so`: an in-process loopback relay publish/subscribe round-trip over localhost UDP, MediaCodec encode/decode through FFI, and asserting that `tls::init_android` actually initialized the platform TLS verifier (rather than silently falling back to bundled roots; see [moq-dev/moq#11987](https://github.com/moq-dev/moq/issues/11987)).
- **Build and run recipe:** add a script and `just` recipe (e.g., `sh/kt/android-test.sh` / `just kt android-test`) that cross-compiles both the test `cdylib` and `libmoq_ffi.so` with `cargo ndk --platform 26`, builds the host app APK and `androidTest` APK (`assembleDebug` + `assembleDebugAndroidTest`), and runs `connectedDebugAndroidTest` against the connected `adb` device or emulator. Support a `--no-run` / `--build-only` mode (with configurable `ANDROID_ABI`, defaulting to the connected device's ABI or `arm64-v8a` when building for farms) so CI and cloud device-farm workflows reuse the exact same APK build path.
- **CI breakage signal:** wire the APK build and `connectedDebugAndroidTest` run into `.github/workflows/android.yml`'s `emulator` job (`x86_64`, API 34 KVM AVD) so the harness has an automated nightly signal immediately. Verify locally or on the emulator that a deliberately broken Rust test and a deliberately broken Kotlin test each fail the JUnit run loudly.

Public API: none. Wire: none.

## Related

- [desktop USB Android test phone](https://github.com/kixel-ai/dotfiles/issues/1176) - local dedicated Android phone on `desktop` for interactive `just rs android-test` and `connectedDebugAndroidTest` runs
- [The dev shell builds Kotlin with Gradle 9](/quest/m4/kt-gradle-9.md) - brings Gradle 9 into `nix develop` for local Android APK builds
- [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) - Android Camera2 capture and MediaCodec surface input that will plug into the same in-process JNI registry
- [moq-dev/moq#11987](https://github.com/moq-dev/moq/issues/11987) - pre-existing bug where `JNI_OnLoad` never runs under JNA loading, leaving `tls::init_android` uninitialized
- [Firebase Test Lab nightly runs](/quest/0.22.x/android-device-tests/firebase-test-lab.md) - runs these APKs on physical devices
- [BrowserStack App Automate](/quest/0.22.x/android-device-tests/browserstack.md) - optional second farm running these same APKs
