# Moq (Kotlin)

Ergonomic Kotlin wrappers around the [moq-ffi](../rs/moq-ffi) UniFFI bindings for [Media over QUIC](https://datatracker.ietf.org/doc/draft-lcurley-moq-lite/).

Two Kotlin Multiplatform artifacts (JVM + Android variants under each coordinate):

- **`dev.moq:moq-ffi`**: the raw UniFFI bindings (`uniffi.moq.*`) plus the native libs. Released once a month from the newest `moq-ffi-v*` tag, so its version tracks the `moq-ffi` crate (see [Publishing to Maven Central](#publishing-to-maven-central)).
- **`dev.moq:moq`**: the ergonomic wrapper layered on top. Versioned independently and published only when its version changes. It depends on `moq-ffi` via a floating range, so adding the wrapper transitively pulls the newest bindings patch.

Most apps want `dev.moq:moq`. Reach for `dev.moq:moq-ffi` directly only if you want the raw FFI surface without the wrapper.

## Install

```kotlin ignore
// build.gradle.kts
dependencies {
    implementation("dev.moq:moq:0.5.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.9.0")
}
```

The wrapper's POM declares `dev.moq:moq-ffi:[0.4.3,0.5)`, so Gradle resolves the latest `0.4.x` bindings automatically. Pin `dev.moq:moq-ffi` yourself if you need a reproducible bindings version.

## Quick start

```kotlin
import dev.moq.*
import dev.moq.media.*
import kotlinx.coroutines.flow.collect

// connect() wires up an internal origin and returns a live connection.
Moq.connect("https://relay.example.com").use { moq ->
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

`Moq.connect(url, ClientConfig(...))` builds the `MoqClient` from the config record, wires the publish + consume origins, and hands back a `Moq` you can `use {}`. However a Flow extension's collection ends, by cancellation, an exception, or the stream's end, its `onCompletion` hook calls the native consumer's `cancel()`, so collect each one once. `Server.requests()` and `Claim.requestedBroadcasts()` are the exceptions: ending them leaves the server listening and the claim advertised, except that cancelling `requestedBroadcasts()` while it waits retracts the claim, as in every binding.

### What the wrapper adds

The `dev.moq` package is intentionally thin: Kotlin has extension functions, so we keep the FFI objects and decorate them rather than re-wrapping every type.

- **`Moq.connect(...)`**: a connection facade (`Moq.kt`), so you never hand-wire a `MoqClient`.
- **Typealiases** (`Aliases.kt`): re-export the `Moq*`-prefixed FFI types under clean `dev.moq` names (`OriginProducer`, `BroadcastConsumer`, `Frame`, ...), so you import `dev.moq.*` only. `MoqException` is not aliased because Kotlin can't resolve its subtypes through a typealias; use `uniffi.moq.*` for it.
- **Flow extensions** (`Flows.kt`): `updates()`, `groups()`, and `frames()` turn the pull-based consumers into coroutine `Flow`s with cancellation wired through.
- **Media** (`dev.moq.media`): catalog, importers, and container consumers, with `catalog(broadcast)` for a one-shot catalog read and `frames()` for container-decoded media.
- **Fetched media**: `dev.moq.media.GroupConsumer.fetch(...).frames()` streams the decoded frames of one retained group, then completes. `dev.moq.media.GroupConsumer(group, rendition)` decodes a raw group with a catalog rendition's container and role instead, such as one from `recvGroup()` for arrival-order reads.
- **Timestamp conversions** (`Timestamp.kt`): media timestamps are exact `Timestamp(value, scale)` records. A scale-less track has no time, so its frames carry `Timestamp.unscaled(groupKey)` (a datagram, its sequence), whose `scale` is null. `Duration.toTimestamp()` builds one exactly at nanosecond scale, and `Timestamp.toDuration()` reads one back as a `kotlin.time.Duration`, rounded down to a whole nanosecond, throwing on an unscaled one. Durations such as `stats.rtt` are already `java.time.Duration`.
- **`logLevel(...)`**: configures native Rust tracing without importing the raw bindings package.
- **Datagram tracks**: create with `BroadcastProducer.createDatagrams(name, info)` and subscribe with `BroadcastConsumer.datagrams(name)`. The separate producer uses `append(timestamp, payload)` / `insert(Datagram)`, where an unscaled timestamp names the sequence, and its consumer uses `recv()` / the `datagrams()` flow. Aggregate demand is `priority()` / `priorityChanged(last)`; on-demand requests come from `BroadcastRequests.datagrams()`. Keep payloads below the path MTU; delivery needs a datagram-capable transport and lite-05 or newer, with no stream fallback.
- **`MoqException.isShutdown`** (`Errors.kt`): true for the graceful `Cancelled`/`Closed` cases.

## Versioning

- `moqffi.version` (gradle.properties): the bindings version. CI overrides it from the `moq-ffi-v*` tag; only used for local dev otherwise.
- `moq.version` (gradle.properties): the wrapper version, the source of truth. **Bump this by hand** to ship a new wrapper. `release-kt-lib.yml` reads it, checks whether `dev.moq:moq:<version>` is already on Maven Central, and publishes only if it isn't. If `rs/moq-ffi` changed since its last `moq-ffi-v*` tag, or that tag's bindings are not on Maven Central yet, it waits: the monthly run publishes the newest tag's wrapper right after its bindings, and a bump made after that tag ships by dispatching `release-kt-lib.yml` on `release` once its bindings are on Maven Central. Must stay `>= 0.3.0` (the line continues from the pre-split `dev.moq:moq` releases).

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
      jvmAndAndroidMain/kotlin/dev/moq/ Wrapper sources (Moq, Server, Aliases, Flows, Timestamp, Errors)
      jvmAndAndroidTest/                Facade smoke test
```

The native/UniFFI layer stays in a single `dev.moq:moq-ffi` artifact because uniffi-linked libraries can't be split across separately packaged artifacts (the Python `moq-rs` wheel is one umbrella for the same reason). That constraint is about the *native* layer; the pure-Kotlin `dev.moq:moq` wrapper sits cleanly on top of it as its own artifact because it ships no native code.

## Publishing to Maven Central

Both `release-kt-ffi.yml` (bindings) and `release-kt-lib.yml` (wrapper) use [`com.vanniktech.maven.publish`](https://vanniktech.github.io/gradle-maven-publish-plugin/) to upload to the [Sonatype Central Portal](https://central.sonatype.com) and trigger the release automatically. Required setup (one-time):

1. Register at https://central.sonatype.com and claim the `dev.moq` namespace (TXT record on `moq.dev` with the verification key). The auto-verified alternative `io.github.moq-dev` works without DNS setup but changes artifact coordinates.
2. Account menu -> Generate User Token. Save the username/password (one-time view).
3. Create a GPG signing key (the passphrase becomes `SIGNING_PASSWORD`):
   ```
   gpg --full-generate-key                       # RSA 4096, 4y expiry
   gpg --list-secret-keys --keyid-format=long    # find <KEYID>
   gpg --armor --export-secret-keys <KEYID> > signing-key.asc
   gpg --keyserver keys.openpgp.org --send-keys <KEYID>
   gpg --keyserver keyserver.ubuntu.com --send-keys <KEYID>
   ```
4. In `moq-dev/moq` -> Settings -> Secrets and variables -> Actions:
   - Secret `MAVEN_CENTRAL_USERNAME`
   - Secret `MAVEN_CENTRAL_PASSWORD`
   - Secret `SIGNING_KEY` (full contents of `signing-key.asc`, including the BEGIN/END lines)
   - Secret `SIGNING_PASSWORD`

Both workflows wire the four secrets as `ORG_GRADLE_PROJECT_{mavenCentralUsername,mavenCentralPassword,signingInMemoryKey,signingInMemoryKeyPassword}` so the plugin picks them up automatically. The publish tasks are `:moq-ffi:publishAndReleaseToMavenCentral` and `:moq:publishAndReleaseToMavenCentral`.

Maven Central [limits each organization's monthly publishing](https://central.sonatype.org/publish/maven-central-publishing-limits/), and [Usage Center](https://central.sonatype.com/publishing/usage) shows `dev.moq`'s usage against its limits. A `moq-ffi` release carries seven native libraries: about 74 MB from `release` today, which the default limits (about 78 MB and 7 releases a month) fit once a month, and 91 MB from `main`, which unwinds panics, so after the next cut even one release a month needs a higher limit or a smaller package. Kotlin therefore publishes monthly rather than per tag: each `moq-ffi-v*` tag's Release FFI run only packages it. On the 1st, `release-kt.yml` dispatches `release-kt-ffi.yml` on the newest tag unless Maven Central has it. That run publishes the bindings and then calls `release-kt-lib.yml` for the tag's wrapper, which publishes its `moq.version` if it is missing; the run fails if either half does, and `alert.yml` reports it. Dispatching `release-kt.yml` yourself (`gh workflow run release-kt.yml --repo moq-dev/moq`) dispatches the newest tag even when its bindings are published, to ship a fix sooner or retry a failed half; it spends that month's budget when the bindings are missing, so check Usage Center first.

The plugin reports a deployment the portal rejects as `Failed to stop service 'maven-central-build-service'`; the portal's reason follows `Deployment <id> failed validation` in the same log. A rejected deployment publishes nothing. When validation rejects the upload's content, such as its POM, fix it and release a new version. When the cause lies outside the upload, such as a usage limit, upload again once it clears by dispatching `release-kt.yml`, or `release-kt-ffi.yml` on an older tag: the run skips bindings Maven Central already has, then publishes the wrapper if it is missing. A tag cut before `release-kt.yml` existed runs its own older `release-kt-ffi.yml`, which has no wrapper step: once its bindings are on Maven Central, dispatch `release-kt-lib.yml` on `release` (`gh workflow run release-kt-lib.yml --repo moq-dev/moq --ref release`) for the wrapper. A newer tag or `moq.version` since the refusal supersedes the refused one, which then never publishes.
