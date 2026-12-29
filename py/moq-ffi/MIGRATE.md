# Migrating the Python moq-ffi package

## 0.22 -> 0.23

Generated Python bindings now use typed TLS and WebSocket variants. Regenerate bindings and use `MoqClientTrust.SYSTEM`, `ROOTS`, `FINGERPRINTS`, or `INSECURE`, paired `MoqTlsKeyPair(cert=..., key=...)`, `MoqServerTls.FILES` or `GENERATE`, and `MoqWebSocketConfig.ENABLED` or `DISABLED`. Empty selections fail during configuration.

## 0.4 -> 0.22

### Follow the core API migration guide

These bindings are generated from moq-ffi. Apply every change in the
[moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md), using this language's generated casing.
Regenerate the bindings and rebuild the matching native library together; method metadata checksums are not a separate API migration.
The [hand-written wrapper](../moq-rs/MIGRATE.md) has its own migration guide.

### Separate datagram tracks ([#9965](https://github.com/moq-dev/moq/pull/9965))

Generated bindings now expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through the broadcast's datagram methods, write with `write(MoqDatagram(timestamp, payload))`, which carries no sequence, and read with `recv`; stream-track datagram methods are removed. Demand is aggregate subscriber priority, and the broadcast request handler has a separate `datagrams` queue.

### Media setup refusals are typed

Audio and video subscribe setup now reports `UnsupportedConfig` when the decoder refuses a codec, layout, or description, or when every video decoder for the codec reports that this device cannot decode the stream. Handle this variant to try another rendition instead of inspecting an audio/video error message or `Unsupported`. Decoder faults, such as a missing driver or no device, and later peer and decode failures keep their existing errors.
