# Migrating the Swift MoqFFI package

## 0.4 -> 0.22

### Requires iOS 16

The package requires iOS 16, up from iOS 15, since decoded video surfaces resize on the GPU with `VTPixelTransferSession`. Raise your app's iOS deployment target to 16; the macOS floor stays 12.3.

### Separate datagram tracks

Generated bindings expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through `MoqBroadcastProducer.createDatagrams(name:info:)` and `MoqBroadcastConsumer.datagrams(name:)`, write with `MoqDatagramProducer.write(datagram:)`, and read with `recv()`; `MoqTrackProducer.appendDatagram` and `MoqTrackConsumer.recvDatagram` are removed. `MoqDatagram` is `{timestamp, payload}` with no `sequence`, keyed by its timestamp, so give each datagram on a track a unique one. Demand is aggregate subscriber priority (`priority()` / `priorityChanged(last:)`), and the broadcast request handler has a separate `datagrams()` queue.

### Follow the core API migration guide

These bindings are generated from moq-ffi. Apply every change in the
[moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md), using this language's generated casing.
Regenerate the bindings and rebuild the matching native library together; method metadata checksums are not a separate API migration.
The [hand-written wrapper](../MIGRATE.md) has its own migration guide.
