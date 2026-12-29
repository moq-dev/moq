# Moq (Kotlin)

Ergonomic Kotlin wrappers around the [moq-ffi](https://github.com/moq-dev/moq/tree/main/rs/moq-ffi) UniFFI bindings for [Media over QUIC](https://datatracker.ietf.org/doc/draft-lcurley-moq-lite/).

Two Kotlin Multiplatform artifacts (JVM + Android variants under each coordinate):

- **`dev.moq:moq-ffi`**: the raw UniFFI bindings (`uniffi.moq.*`) plus the native libs. Released on every `moq-ffi-v*` tag, so its version tracks the `moq-ffi` crate (see [Publishing](#publishing)).
- **`dev.moq:moq`**: the ergonomic wrapper layered on top. Versioned independently and published only when its version changes. It depends on `moq-ffi` via a floating range, so adding the wrapper transitively pulls the newest bindings patch.

Most apps want `dev.moq:moq`. Reach for `dev.moq:moq-ffi` directly only if you want the raw FFI surface without the wrapper.

Both publish to the Maven repository at `https://maven.moq.dev`. Releases through `dev.moq:moq` 0.5.3 and `dev.moq:moq-ffi` 0.4.27 are also on Maven Central, which no longer receives new ones.

## Install

```kotlin ignore
// settings.gradle.kts. A build.gradle.kts with its own `repositories` block
// overrides this list by default, so add maven.moq.dev to that block instead.
dependencyResolutionManagement {
    repositories {
        maven("https://maven.moq.dev")
        mavenCentral()
    }
}

// build.gradle.kts
dependencies {
    implementation("dev.moq:moq:<version>")   // latest: https://maven.moq.dev/dev/moq/moq/maven-metadata.xml
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
}
```

The wrapper's POM declares `dev.moq:moq-ffi:[0.22.5,0.23)`, so Gradle resolves the latest `0.22.x` bindings automatically. Pin `dev.moq:moq-ffi` yourself if you need a reproducible bindings version.

## Quick start

```kotlin
import dev.moq.*
import dev.moq.media.*
import kotlinx.coroutines.flow.collect

// connect() wires up an internal origin and returns a live connection.
Moq.connect("https://relay.example.com") { moq ->
    moq.announced(AnnounceConfig(prefix = "demos")).updates().collect { event ->
        // The listing reports each path once while it stays present, even as its publisher
        // restarts; `moq.follow(path)` hands out each new run, or null once it goes offline.
        val announce = when (event) {
            is AnnounceEventPresent -> event.announce
            else -> return@collect
        }
        // Prefix stays origin-relative: every path at or beneath `demos`.
        println("got broadcast ${announce.prefix}")

        val catalog = dev.moq.media.catalog(moq.request(announce.prefix))
        println("catalog: $catalog")
    }
}
```

`Moq.connect(url, ClientConfig(...))` builds the `MoqClient` from the config record, wires the publish + consume origins, and hands back a `Moq`. Given a block, it drains finished tracks before returning, unless the block throws or is cancelled; `Moq.connect(...).use {}` and `Moq.close()` cancel immediately, so they are safe on a UI thread. However a Flow extension's collection ends, by cancellation, an exception, or the stream's end, its `onCompletion` hook calls the native consumer's `cancel()`, so collect each one once. `Server.requests()` and `Claim.requestedBroadcasts()` are the exceptions: ending them leaves the server listening and the claim advertised, except that cancelling `requestedBroadcasts()` while it waits retracts the claim, as in every binding.

### What the wrapper adds

The `dev.moq` package is intentionally thin: Kotlin has extension functions, so we keep the FFI objects and decorate them rather than re-wrapping every type.

- **`Moq.connect(...)`**: a connection facade (`Moq.kt`), so you never hand-wire a `MoqClient`.
- **Typealiases** (`Aliases.kt`): re-export the `Moq*`-prefixed FFI types under clean `dev.moq` names (`OriginProducer`, `BroadcastConsumer`, `Frame`, ...), so you import `dev.moq.*` only. `MoqException` is not aliased because Kotlin can't resolve its subtypes through a typealias; use `uniffi.moq.*` for it.
- **Flow extensions** (`Flows.kt`): `updates()`, `groups()`, and `frames()` turn the pull-based consumers into coroutine `Flow`s with cancellation wired through.
- **Media** (`dev.moq.media`): catalog, importers, and container consumers, with `catalog(broadcast)` for a one-shot catalog read and `frames()` for container-decoded media.
- **Fetched media**: `dev.moq.media.GroupConsumer.fetch(...).frames()` streams the decoded frames of one retained group, then completes. `dev.moq.media.GroupConsumer(group, rendition)` decodes a raw group with a catalog rendition's container and role instead, such as one from `recvGroup()` for arrival-order reads.
- **Timestamp conversions** (`Timestamp.kt`): media timestamps are exact `Timestamp(value, scale)` records. A scale-less track has no time, so its frames carry `Timestamp.unscaled(groupKey)` (a datagram, its key), whose `scale` is null. `Duration.toTimestamp()` builds one exactly at nanosecond scale, and `Timestamp.toDuration()` reads one back as a `kotlin.time.Duration`, rounded down to a whole nanosecond, throwing on an unscaled one. Durations such as `stats.rtt` are already `java.time.Duration`.
- **`logLevel(...)`**: sets the native Rust log level without importing the raw bindings package. Errors are logged until you call it.
- **Datagram tracks**: create with `BroadcastProducer.createDatagrams(name, info)` and subscribe with `BroadcastConsumer.datagrams(name)`. The separate producer uses `write(Datagram(timestamp, payload))`, where an unscaled timestamp is a bare key, and its consumer uses `recv()` / the `datagrams()` flow. Aggregate demand is `priority()` / `priorityChanged(last)`; on-demand requests come from `BroadcastRequests.datagrams()`. Keep payloads below the path MTU; delivery needs a datagram-capable transport and lite-05 or newer, with no stream fallback.
- **`MoqException.isShutdown`** (`Errors.kt`): true for the graceful `Cancelled`/`Closed` cases.

## Versioning

- `moqffi.version` (gradle.properties): the bindings version. CI overrides it from the `moq-ffi-v*` tag; only used for local dev otherwise.
- `moq.version` (gradle.properties): the wrapper version, the source of truth. **Bump this by hand** to ship a new wrapper. Each `moq-ffi-v*` tag publishes its own `moq.version` beside its bindings unless maven.moq.dev already lists it. A bump that lands on `release` between tags ships through `release-kt-lib.yml`, which publishes it if `rs/moq-ffi` is unchanged since its last tag and that tag's bindings are on maven.moq.dev; otherwise the next tag ships it. Must stay `>=` the last published wrapper version.

## Local development

`just kt check` builds `moq-ffi` for the host, regenerates the UniFFI Kotlin bindings, drops the host cdylib into the `:moq-ffi` JNA-resource layout, and runs `gradle :moq-ffi:jvmTest :moq:jvmTest`. The tests compile every Kotlin sample in this README and `doc/lib/kt` too, extracted by `doc/lib/samples.sh`. It needs `cargo`, a JDK, and Gradle, all provided by the `nix develop` shell. A missing toolchain is an error so Kotlin wrapper drift cannot slip past a green check.

The wrapper resolves `moq-ffi` from the sibling project (a Gradle `dependencySubstitution` in `kt/moq/build.gradle.kts`), so tests run against freshly-built bindings; the published metadata still carries the floating range.

`just kt generate` runs only the generation half (build `moq-ffi`, install the host native library, and regenerate the checked-in bindings). Use it in environments that intentionally lack Gradle; it needs only `cargo`.

The Android target is opt-in via `-Pandroid.enabled=true`. Without the flag the JVM variant builds without an Android SDK, though Gradle still resolves the AGP plugin marker against `google()` at sync time. CI sets the flag automatically when packaging.

`just kt android-test` runs the SDK on an Android device or emulator, from `nix develop .#android-test`, which carries the SDK, Gradle 9, and an x86_64 emulator image. It cross-compiles `libmoq_ffi.so` and `rs/moq-android-test`'s test library for the device's ABI, builds `:android-test`'s app and instrumentation APKs, and installs and runs them with `adb` (`am instrument`): each `rs/moq-android-test` test (moq-video's MediaCodec encoder and decoder) as its own JUnit case, beside Kotlin cases for a loopback relay and MediaCodec through the bindings. Nothing checks the platform TLS verifier on a device yet ([#11987](https://github.com/moq-dev/moq/issues/11987)). `--build-only` stops at the APKs, for the device's ABI or, with no `ANDROID_ABI` and no device, `arm64-v8a` for a device farm; `--run-only` then runs exactly that build on the device. `just rs android-test` runs the same Rust tests, plus moq-video's NDK unit test, as a shell process, the quicker loop when only Rust changed. The nightly `android.yml` emulator job runs both. To boot that image headless, create an AVD with `avdmanager create avd -n moq -k 'system-images;android-34;default;x86_64'` and run `emulator -avd moq -no-window -no-audio -no-snapshot -gpu swangle_indirect` (needs a writable `/dev/kvm`; if the emulator crashes while booting under `-gpu swiftshader_indirect`, this renderer avoids it).

## Layout

```
kt/
  build.gradle.kts          Root config (group only; version is per-module)
  settings.gradle.kts       include(":moq-ffi", ":moq"), pins AGP version
  gradle.properties         Defaults: moqffi.version, moq.version, ...
  moq-ffi/
    build.gradle.kts        Bindings + native libs; coordinates dev.moq:moq-ffi
    src/
      jvmAndAndroidMain/kotlin/uniffi/  UniFFI-generated kotlin (populated, gitignored)
      jvmMain/resources/                Native libs at JNA paths (populated, gitignored)
      androidMain/jniLibs/              JNI .so per ABI (populated, gitignored)
      jvmAndAndroidTest/                Binding smoke test
  moq/
    build.gradle.kts        Pure-Kotlin wrapper; coordinates dev.moq:moq
    src/
      jvmAndAndroidMain/kotlin/dev/moq/ Wrapper sources (Moq, Server, Aliases, Flows, Timestamp, Errors)
      jvmAndAndroidTest/                Facade smoke test
  android-test/             Test-only app (with -Pandroid.test=true): `just kt android-test`
    src/main/                           RustTests JNI bridge; jniLibs/ staged, gitignored
    src/androidTest/                    On-device JUnit cases
```

The native/UniFFI layer stays in a single `dev.moq:moq-ffi` artifact because uniffi-linked libraries can't be split across separately packaged artifacts (Python's `moq-ffi` wheel is a single native artifact for the same reason). That constraint is about the *native* layer; the pure-Kotlin `dev.moq:moq` wrapper (like Python's pure-Python `moq-rs` wrapper) sits cleanly on top of it as its own artifact because it ships no native code.

## Publishing

`https://maven.moq.dev` is a static Maven repository: the public `maven-moq-dev` Backblaze B2 bucket, served through Cloudflare (`infra/README.md`, Bootstrapping the Maven repository).

Every `moq-ffi-v*` tag's Release FFI run calls `release-kt-ffi.yml`, which stages `dev.moq:moq-ffi` and the tag's `dev.moq:moq` wrapper into one local Maven directory (`sh/kt/package.sh`), signed with the project's GPG key (`SIGNING_KEY`, `SIGNING_PASSWORD`). Its publish job then uploads that bundle with `infra/maven/upload.py`, using the bucket's write key (`MAVEN_B2_ACCESS_KEY_ID`, `MAVEN_B2_SECRET_ACCESS_KEY`), which can write but not delete. All four secrets live in the `publish` Environment.

The upload publishes one module at a time, `moq-ffi` before the wrapper that depends on it: a module's artifact files, with their checksums, go up before its `maven-metadata.xml` files, variants before the root. A version counts as published once its root's metadata lists it, and a wrapper that fails to upload never holds back the `moq-ffi` before it. A published file never changes: one the bucket already holds must match, so rerunning the failed publish job resumes the same staged bundle, even after its metadata. The wrapper is skipped when maven.moq.dev already lists its version. The daily Smoke on `main` has a Kotlin cell that builds against the newest stable wrapper and bindings on maven.moq.dev, resolved from there only, and fails if the newest `moq-ffi-v*` release or any version it checks is missing from their metadata.

Retry a failed publish only by rerunning that run's publish job: any other run restages the bundle with fresh signatures, which the bucket refuses for files it already holds. A module version an attempt left half-uploaded fails every other run's upload of it, before that run writes any of its files, until the attempt's publish job is rerun, which is the only way to finish that version. For the wrapper, bumping `moq.version` lets the next version publish, leaving the stuck one unlisted. Dispatching `release-kt-ffi.yml` on a tag runs that tag's own workflow, so publish a tag no run ever staged, such as one cut before this publisher existed, from `release` instead, naming it; the run stages the tag's `kt/` sources with the libraries and bindings its Release FFI run built:

```sh
gh workflow run release-kt-ffi.yml --repo moq-dev/moq --ref release -f tag=moq-ffi-v0.4.28
```

The same dispatch with `-f publish=false` from any branch stages without uploading. A tag built before the Android library carried its C++ runtime statically (0.4.28 and older) stages only from a ref whose packager still ships `libc++_shared.so`, such as `release` before the 0.22 cut; newer packagers refuse its Android libraries.
