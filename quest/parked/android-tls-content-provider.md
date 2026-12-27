# [S] Auto-initialize Android platform TLS verifier via manifest ContentProvider in kt/moq-ffi

## Goal

`kt/moq-ffi` automatically initializes Android's platform TLS verifier (`moq_tokio::tls::init_android`) on app startup via a zero-dependency manifest `ContentProvider` that passes the Android `Context` directly to a JNI entry point (removing `ActivityThread.currentApplication()` reflection), and verifies on Android that the platform verifier initializes instead of silently falling back to bundled roots.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ moved to `parked/` alongside `ffi-surfaces-and-aec.md` while `kt/` is frozen to bug fixes and compile compatibility; bundled Mozilla roots remain an acceptable fallback for public relays until an active Android consumer requires user- or enterprise-installed CAs.

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11987](https://github.com/moq-dev/moq/issues/11987)):
- ✅ Zero-dep manifest `ContentProvider` in `kt/moq-ffi` passing `Context` directly to JNI and dropping `ActivityThread` reflection (rejected: calling `System.loadLibrary("moq_ffi")` while keeping `ActivityThread` reflection; documenting manual `System.loadLibrary`).

Verified state on `main`:
- `rs/moq-ffi/src/android.rs:17-53` currently relies on `JNI_OnLoad` + `ActivityThread.currentApplication()` reflection to call `moq_tokio::tls::init_android` (re-exported from `moq_crypto::tls::init_android` at `rs/moq-crypto/src/tls/mod.rs:1252`).
- Nothing under `kt/moq-ffi` calls `System.loadLibrary("moq_ffi")`; UniFFI's Kotlin bindings load `libmoq_ffi.so` via JNA (`dlopen`), bypassing `JNI_OnLoad` completely so Android consumers silently fall back to bundled Mozilla roots.
- `kt/moq-ffi/build.gradle.kts:118-144` configures the Android library target (`namespace = "dev.moq.ffi"`, `minSdk = 26`, `compileSdk = 35`). `kt/.gitignore` ignores only generated `jniLibs/`, `resources/`, and `uniffi/`.

Implementation guidance:
- **Android manifest, `ContentProvider`, and `rustls-platform-verifier` runtime (`kt/moq-ffi/src/androidMain/`, `kt/moq-ffi/build.gradle.kts`)**:
  - Add a minimal, zero-dependency `ContentProvider` (e.g., `dev.moq.ffi.MoqInitProvider`, without AndroidX Startup) registered in `kt/moq-ffi/src/androidMain/AndroidManifest.xml` (verify AGP merges it cleanly via `sourceSets.getByName("main").manifest.srcFile(...)` if needed) with `android:authorities="${applicationId}.moq-ffi-init"`, `android:exported="false"`, and a high `android:initOrder` (e.g., `100`) so it runs ahead of default-order (`0`) app providers. Secondary Android processes (`android:process`) are out of scope for this `[S]` quest.
  - In `onCreate()`, obtain `context?.applicationContext`, call `System.loadLibrary("moq_ffi")`, and invoke a private JNI `external fun initAndroidTls(context: Context)` (or equivalent companion method) passing the real Android `Context` directly. Keep `onCreate()` best-effort so non-standard or Robolectric test environments do not crash startup if the native library is absent, logging a warning on failure.
  - Include `rustls-platform-verifier`'s Android Kotlin/JVM runtime component matching pinned `rustls-platform-verifier 0.7.1` (`org.rustls.platformverifier.CertificateVerifier`, which `init_with_env` alone does not bundle because `init_with_env` only stores the `Context` and `ClassLoader` while the first TLS handshake loads `CertificateVerifier`) in `kt/moq-ffi`'s `androidMain` dependencies/AAR packaging, together with consumer ProGuard/R8 keep rules preserving both the `ContentProvider` and `org.rustls.platformverifier.*`.
  - Ensure `sh/kt/package.sh` and `kt/moq-ffi/build.gradle.kts` package the manifest, Kotlin provider class, consumer shrinker rules, and verifier runtime dependency into the published `dev.moq:moq-ffi` AAR.
- **Rust JNI entry point (`rs/moq-ffi/src/android.rs`)**:
  - Replace `JNI_OnLoad` and `discover_context_and_init` (`ActivityThread.currentApplication()` reflection) with the exported `#[unsafe(no_mangle)] pub extern "system" fn Java_dev_moq_ffi_...` JNI entry point receiving `env` and `context: JObject`, calling `moq_tokio::tls::init_android(&mut env, context)` directly (handling/clearing any Java exception cleanly and making repeated calls idempotent).
  - Grep the whole repository for stale `JNI_OnLoad` / `ActivityThread` references and update docs/checks accordingly (including `rs/moq-ffi/Cargo.toml:59`, `rs/moq-crypto/Cargo.toml:70`, `rs/moq-crypto/src/tls/mod.rs:1244`, `.github/workflows/android.yml`, and `sh/rs/`).
- **Verification**:
  - Verify `kt/moq-ffi` Android AAR packaging includes the merged `<provider>` manifest entry, compiled provider class, consumer keep rules, and `org.rustls.platformverifier.CertificateVerifier` (`just kt check` / Android Gradle build).
  - Verify on the existing Android emulator (or minimal Android instrumentation check; full multi-device coverage will follow once PR [#11986](https://github.com/moq-dev/moq/pull/11986)'s instrumentation harness lands) that loading the packaged `dev.moq:moq-ffi` AAR runs the provider, initializes `moq_crypto::tls`'s Android platform verifier, and completes a real TLS handshake using `org.rustls.platformverifier.CertificateVerifier` rather than falling back to bundled roots or failing class lookup.

Public API: none (internal Android startup provider and JNI entry point in `kt/moq-ffi` and `rs/moq-ffi`). Wire: none.

## Closes

- [#11987](https://github.com/moq-dev/moq/issues/11987)
