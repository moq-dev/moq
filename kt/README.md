# Moq (Kotlin)

Ergonomic Kotlin wrappers around the [moq-ffi](../rs/moq-ffi) UniFFI bindings for [Media over QUIC](https://datatracker.ietf.org/doc/draft-lcurley-moq-lite/).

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
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.9.0")
}
```

The wrapper's POM declares `dev.moq:moq-ffi:[0.4.3,0.5)`, so Gradle resolves the latest `0.4.x` bindings automatically. Pin `dev.moq:moq-ffi` yourself if you need a reproducible bindings version.

## Quick start

```kotlin
import dev.moq.*
import kotlinx.coroutines.flow.collect

// connect() wires up an internal origin and returns a live connection.
Moq.connect("https://relay.example.com").use { moq ->
    moq.announcements(AnnounceConfig(prefix = "demos/", filter = "*/camera")).collect { announcement ->
        // Prefix stays origin-relative; captures reports what * matched.
        println("got broadcast ${announcement.prefix()}")
        println("captures ${announcement.captures()}")

        val catalog = moq.requestBroadcast(announcement.prefix()).catalog()
        println("catalog: $catalog")
    }
}
```

`Moq.connect` builds the `MoqClient`, applies TLS / bind options, wires the publish + subscribe origins, and hands back a `Moq` you can `use {}`. Cancelling the surrounding coroutine scope propagates through the Flow extensions to the native consumer's `cancel()` via their `onCompletion` hook.

### What the wrapper adds

The `dev.moq` package is intentionally thin: Kotlin has extension functions, so we keep the FFI objects and decorate them rather than re-wrapping every type.

- **`Moq.connect(...)`**: a connection facade (`Moq.kt`), so you never hand-wire a `MoqClient`.
- **Typealiases** (`Aliases.kt`): re-export the `Moq*`-prefixed FFI types under clean `dev.moq` names (`OriginProducer`, `BroadcastConsumer`, `Catalog`, `Frame`, ...), so you import `dev.moq.*` only. A couple of sealed types (`Container`, `MoqException`) are not aliased because Kotlin can't resolve their subtypes through a typealias; use `uniffi.moq.*` for those.
- **Flow extensions** (`Flows.kt`): `updates()`, `groups()`, `frames()`, `announcements()`, `catalog()` turn the pull-based consumers into coroutine `Flow`s with cancellation wired through. `frames()` covers the media, audio, and video consumers alike.
- **Fetched media**: `fetchMediaGroup(...).frames()` streams the decoded frames of one retained group, then completes.
- **Duration extensions** (`Durations.kt`): the FFI carries microseconds as integers, so `stats.rtt`, `backoff.initial`, `frame.timestamp`, and their siblings read back as a `kotlin.time.Duration`.
- **`logLevel(...)`**: configures native Rust tracing without importing the raw bindings package.
- **Raw datagrams**: `TrackProducer.appendDatagram(Frame(payload, timestampUs))` sends one best-effort frame and returns its sequence; `TrackConsumer.recvDatagram()` and `datagrams()` receive them. Payloads are capped at 1200 bytes, require a datagram-capable transport plus lite-05 or newer moq-lite or moq-transport, and have no stream fallback.
- **`MoqException.isShutdown`** (`Errors.kt`): true for the graceful `Cancelled`/`Closed` cases.

## Versioning

- `moqffi.version` (gradle.properties): the bindings version. CI overrides it from the `moq-ffi-v*` tag; only used for local dev otherwise.
- `moq.version` (gradle.properties): the wrapper version, the source of truth. **Bump this by hand** to ship a new wrapper. Each `moq-ffi-v*` tag publishes its own `moq.version` beside its bindings unless maven.moq.dev already lists it. A bump that lands on `release` between tags ships through `release-kt-lib.yml`, which publishes it if `rs/moq-ffi` is unchanged since its last tag and that tag's bindings are on maven.moq.dev; otherwise the next tag ships it. Must stay `>= 0.3.0` (the line continues from the pre-split `dev.moq:moq` releases).

## Local development

`just kt check` builds `moq-ffi` for the host, regenerates the UniFFI Kotlin bindings, drops the host cdylib into the `:moq-ffi` JNA-resource layout, and runs `gradle :moq-ffi:jvmTest :moq:jvmTest`. The tests compile every Kotlin sample in this README and `doc/lib/kt` too, extracted by `doc/lib/samples.sh`. It needs `cargo`, a JDK, and Gradle, all provided by the `nix develop` shell. A missing toolchain is an error so Kotlin wrapper drift cannot slip past a green check.

The wrapper resolves `moq-ffi` from the sibling project (a Gradle `dependencySubstitution` in `kt/moq/build.gradle.kts`), so tests run against freshly-built bindings; the published metadata still carries the floating range.

`just kt generate` runs only the generation half (build `moq-ffi`, install the host native library, and regenerate the checked-in bindings). Use it in environments that intentionally lack Gradle; it needs only `cargo`.

The Android target is opt-in via `-Pandroid.enabled=true`. Without the flag the JVM variant builds without an Android SDK, though Gradle still resolves the AGP plugin marker against `google()` at sync time. CI sets the flag automatically when packaging.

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
      jvmAndAndroidMain/kotlin/dev/moq/ Wrapper sources (Moq, Server, Aliases, Flows, Durations, Errors)
      jvmAndAndroidTest/                Facade smoke test
```

The native/UniFFI layer stays in a single `dev.moq:moq-ffi` artifact because uniffi-linked libraries can't be split across separately packaged artifacts (the Python `moq-rs` wheel is one umbrella for the same reason). That constraint is about the *native* layer; the pure-Kotlin `dev.moq:moq` wrapper sits cleanly on top of it as its own artifact because it ships no native code.

## Publishing

`https://maven.moq.dev` is a static Maven repository: the public `maven-moq-dev` Backblaze B2 bucket, served through Cloudflare (`infra/README.md`, Bootstrapping the Maven repository).

Every `moq-ffi-v*` tag's Release FFI run calls `release-kt-ffi.yml`, which stages `dev.moq:moq-ffi` and the tag's `dev.moq:moq` wrapper into one local Maven directory (`sh/kt/package.sh`), signed with the project's GPG key (`SIGNING_KEY`, `SIGNING_PASSWORD`). Its publish job then uploads that bundle with `infra/maven/upload.py`, using the bucket's write key (`MAVEN_B2_ACCESS_KEY_ID`, `MAVEN_B2_SECRET_ACCESS_KEY`), which can write but not delete. All four secrets live in the `publish` Environment.

The upload publishes one module at a time, `moq-ffi` before the wrapper that depends on it: a module's artifact files, with their checksums, go up before its `maven-metadata.xml` files, variants before the root. A version counts as published once its root's metadata lists it, and a wrapper that fails to upload never holds back the `moq-ffi` before it. A published file never changes: one the bucket already holds must match, so rerunning the failed publish job resumes the same staged bundle, even after its metadata. The wrapper is skipped when maven.moq.dev already lists its version. The daily Smoke on `main` has a Kotlin cell that builds against the newest stable wrapper and bindings on maven.moq.dev, resolved from there only, and fails if the newest `moq-ffi-v*` release or any version it checks is missing from their metadata.

Retry a failed publish only by rerunning that run's publish job: any other run restages the bundle with fresh signatures, which the bucket refuses for files it already holds. A module version an attempt left half-uploaded fails every other run's upload of it, before that run writes any of its files, until the attempt's publish job is rerun, which is the only way to finish that version. For the wrapper, bumping `moq.version` lets the next version publish, leaving the stuck one unlisted. Dispatching `release-kt-ffi.yml` on a tag runs that tag's own workflow, so publish a tag no run ever staged, such as one cut before this publisher existed, from `release` instead, naming it; the run stages the tag's `kt/` sources with the libraries and bindings its Release FFI run built:

```sh
gh workflow run release-kt-ffi.yml --repo moq-dev/moq --ref release -f tag=moq-ffi-v0.4.28
```

The same dispatch with `-f publish=false` from any branch stages without uploading.
