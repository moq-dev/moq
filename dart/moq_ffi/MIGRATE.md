# Migrating the Dart moq\_ffi package

## 0.4 -> 0.22

### Apple builds are arm64 only ([#10302](https://github.com/moq-dev/moq/pull/10302))

The package ships no native library for Intel Macs (`x86_64-apple-darwin`) or the x86\_64 iOS simulator (`x86_64-apple-ios`), and its build hook fails a build that includes `x86_64` with an unsupported-architecture error. That includes the default `flutter build macos --release`, which is universal, and simulator builds with `ONLY_ACTIVE_ARCH=NO`. Set `EXCLUDED_ARCHS = x86_64` on the macOS Runner target (`macos/Runner/Configs/Release.xcconfig` and `Debug.xcconfig`); for iOS simulator builds, build only the active arch or set `EXCLUDED_ARCHS[sdk=iphonesimulator*] = x86_64`, and use an arm64 simulator. Intel Macs are no longer a supported build or run target.

### Android requires API 26 ([#9908](https://github.com/moq-dev/moq/pull/9908))

The package's Android build requires Android 8.0 (API 26), since video encode and decode use MediaCodec. Raise the app's `minSdk` to 26, or stay on 0.4. The native library no longer bundles `libc++_shared.so`: an app whose own native code links `c++_shared` packages it itself, as the Android Gradle plugin already does for an app with C++ sources.

### Separate datagram tracks

Generated bindings expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through `MoqBroadcastProducer.createDatagrams(name:, info:)` and `MoqBroadcastConsumer.datagrams(name:)`, write with `MoqDatagramProducer.write(datagram:)`, and read with `recv()`; `MoqTrackProducer.appendDatagram` and `MoqTrackConsumer.recvDatagram` are removed. `MoqDatagram` is `{timestamp, payload}` with no `sequence`, keyed by its timestamp, so give each datagram on a track a unique one. Demand is aggregate subscriber priority, and the broadcast request handler has a separate `datagrams()` queue. Regenerate and rebuild native bindings together with your wrapper.

### `OutOfRangeMoqException` ([#7090](https://github.com/moq-dev/moq/pull/7090))

`MoqException` gains `OutOfRangeMoqException`, which `MoqViewers.watch`, `setTarget`, and `MoqViewer.update` throw for a viewer ceiling or PROBE target that would sum above 2^53 - 1 bps. Handle the new variant wherever you match the error exhaustively.

### Media setup refusals are typed

Audio and video subscribe setup now reports `UnsupportedConfigMoqException` when the decoder refuses a codec, layout, or description, or when every video decoder for the codec reports that this device cannot decode the stream. Handle this variant to try another rendition instead of inspecting an audio/video error message or `Unsupported`. Decoder faults, such as a missing driver or no device, and later peer and decode failures keep their existing errors. Regenerate bindings and rebuild the matching native library together.

### Follow the core API migration guide

These bindings are generated from moq-ffi. Apply every change in the
[moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md), using this language's generated casing.
Regenerate the bindings and rebuild the matching native library together; method metadata checksums are not a separate API migration.
The [hand-written wrapper](../moq/MIGRATE.md) has its own migration guide.

### Native futures support operation cancellation

Generated async calls return `UniffiRustFuture<T>`, which implements `Future<T>` and adds `Future<void> cancel()`.
Existing `await` and `Future<T>` assignments work unchanged; custom implementations of generated interfaces must return the new type.
Direct callers of `uniffiRustCallAsync` must pass the native cancel function before the free function.
Keep the original call to cancel it: futures returned by `then`, `timeout`, and other `Future` combinators do not propagate cancellation.
`cancel()` is idempotent and waits for native cleanup without closing the object that started the call.
The original future throws `UniffiCancelledException` if cancellation wins; a result already ready can still win the race.
Regenerate with the patched generator from `nix develop` and `just dart generate`; native symbols and UniFFI checksums are unchanged.
