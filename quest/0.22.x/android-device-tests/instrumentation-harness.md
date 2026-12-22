# [S] Platform TLS verifier check in the Android instrumentation harness

## Goal

`kt/android-test` asserts on a device that `libmoq_ffi.so`, loaded as an app loads it, verifies certificates through Android's platform verifier rather than silently falling back to bundled roots ([moq-dev/moq#11987](https://github.com/moq-dev/moq/issues/11987)), and `.github/workflows/android.yml`'s emulator job runs that check nightly. Non-goals: changing a device the developer didn't ask to provision, or testing against external relays.

## Plan

The rest of the harness shipped in [moq-dev/moq#12385](https://github.com/moq-dev/moq/pull/12385): `just kt android-test [--build-only | --run-only]` builds one APK pair and runs `rs/moq-android-test`'s MediaCodec tests and `SdkTest` (loopback relay, MediaCodec through the bindings) as JUnit cases, never changing the device beyond installing the APKs. This check was cut from it because it can't pass until the [ContentProvider](/quest/0.22.0/android-tls-content-provider.md) wires up the verifier.

Decided 2026-12-17 (advisor, `quest review` of #12385): verify TLS on a disposable emulator.

Implementation guidance (spiked in #12385's first revision, which passed 9/9 on an API 34 x86_64 emulator with [moq-dev/moq#12187](https://github.com/moq-dev/moq/pull/12187) merged in, and failed `UnknownIssuer` without it):

- **What the check proves:** `rustls-platform-verifier`'s Android `CertificateVerifier` trusts `AndroidCAStore` (system plus user CAs) and ignores an app's network security config, so the test server's CA has to be a user CA. A client with default `ClientTls()` connecting to `https://localhost:<port>` then succeeds only through the platform verifier.
- **Opt-in provisioning:** a `--provision-tls` flag on `sh/kt/android-test.sh`, meant only for disposable emulators, mints a throwaway CA (key deleted on exit) and a `localhost`/`127.0.0.1` leaf into the androidTest APK's gitignored `assets/tls/`, and installs the CA with `adb root` at `/data/misc/user/0/cacerts-added/<subject_hash_old>.0` (owner `system:system`, mode 644, `restorecon` on that file only), refusing to overwrite an existing file and failing the run if any step fails. Runs without the flag never touch the device's trust store.
- **Test gating:** the script passes an instrumentation argument (e.g. `-e moqTls provisioned` on its `am instrument` call) when it provisions. `TlsTest` with that argument requires the CA in `AndroidCAStore` and the handshake, failing otherwise; without it, the test skips.
- **CI:** `android.yml`'s emulator job builds the APK pair once with the CA minted, provisions that same CA on the AVD, and runs that build (`--run-only`), failing if provisioning fails.
- Land with or after #12187, so main never carries a failing or ignored check.

Public API: none. Wire: none.

## Required

- [Auto-initialize Android platform TLS verifier via manifest ContentProvider](/quest/0.22.0/android-tls-content-provider.md)

## Related

- [moq-dev/moq#11987](https://github.com/moq-dev/moq/issues/11987) - `JNI_OnLoad` never runs under JNA loading, leaving `tls::init_android` uninitialized
- [Firebase Test Lab nightly runs](/quest/0.22.x/android-device-tests/firebase-test-lab.md) - runs the same APKs on physical devices, where this check skips unprovisioned
