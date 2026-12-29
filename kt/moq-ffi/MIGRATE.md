# Migrating the Kotlin moq-ffi package

## 0.22 -> 0.23

Generated Kotlin bindings now use typed TLS and WebSocket variants. Regenerate bindings and use `MoqClientTrust.System`, `Roots`, `Fingerprints`, or `Insecure`, paired `MoqTlsKeyPair`, `MoqServerTls.Files` or `Generate`, and `MoqWebSocketConfig.Enabled` or `Disabled`. Empty selections fail during configuration.

## 0.4 -> 0.22

### Published on maven.moq.dev ([#9905](https://github.com/moq-dev/moq/pull/9905))

`dev.moq:moq-ffi` publishes only to `https://maven.moq.dev` from 0.4.28 on; 0.4.27 and earlier stay on Maven Central. Coming from Maven Central, add the repository, scoped to the group:

```kotlin
repositories {
    exclusiveContent {
        forRepository { maven("https://maven.moq.dev") }
        filter { includeGroup("dev.moq") }
    }
    mavenCentral()
}
```

### Android requires API 26 ([#9908](https://github.com/moq-dev/moq/pull/9908))

The Android AAR requires Android 8.0 (API 26): raise the app's `minSdk` to 26, or stay on 0.4. The AAR no longer bundles `libc++_shared.so`; an app whose own native code links `c++_shared` packages it itself, as AGP does for an app with C++ sources.

### Follow the core API migration guide

These bindings are generated from moq-ffi. Apply every change in the
[moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md), using this language's generated casing.
Regenerate the bindings and rebuild the matching native library together; method metadata checksums are not a separate API migration.
The [hand-written wrapper](../moq/MIGRATE.md) has its own migration guide.

### Separate datagram tracks ([#9965](https://github.com/moq-dev/moq/pull/9965))

Generated bindings now expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through the broadcast's datagram methods, write with `write(MoqDatagram(timestamp, payload))`, which carries no sequence, and read with `recv`; stream-track datagram methods are removed. Demand is aggregate subscriber priority, and the broadcast request handler has a separate `datagrams` queue.

### Media setup refusals are typed

Audio and video subscribe setup now reports `MoqException.UnsupportedConfig` when the decoder refuses a codec, layout, or description, or when every video decoder for the codec reports that this device cannot decode the stream. Handle this variant to try another rendition instead of inspecting an audio/video error message or `Unsupported`. Decoder faults, such as a missing driver or no device, and later peer and decode failures keep their existing errors.
