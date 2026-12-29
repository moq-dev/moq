# Migrating the Go moq-ffi module

## 0.22 -> 0.23

Generated Go bindings now use typed TLS and WebSocket variants. Regenerate bindings and use `MoqClientTrustSystem`, `MoqClientTrustRoots`, `MoqClientTrustFingerprints`, or `MoqClientTrustInsecure`, paired `MoqTlsKeyPair`, `MoqServerTlsFiles` or `MoqServerTlsGenerate`, and `MoqWebSocketConfigEnabled` or `MoqWebSocketConfigDisabled`. Empty selections fail during configuration.

`MoqServer` is created with `MoqServerListen(ctx, config)`. The returned server is already
bound, so use `LocalAddr()` and `CertFingerprints()` synchronously.

## 0.4 -> 0.22

### Separate datagram tracks

Generated bindings expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through `MoqBroadcastProducer.CreateDatagrams(name, info)` and `MoqBroadcastConsumer.Datagrams(name)`, write with `MoqDatagramProducer.Write(datagram)`, and read with `Recv()`; `MoqTrackProducer.AppendDatagram` and `MoqTrackConsumer.RecvDatagram` are removed. `MoqDatagram` is `{Timestamp, Payload}` with no `Sequence`, keyed by its timestamp, so give each datagram on a track a unique one. Demand is aggregate subscriber priority, and the broadcast request handler has a separate `Datagrams()` queue. Regenerate and rebuild native bindings together with your wrapper.

### `IsAuthError` is `IsAuth` ([#9920](https://github.com/moq-dev/moq/pull/9920))

The hand-written `moq.IsAuthError(err)` is `moq.IsAuth(err)`. Besides `Unauthorized` and `Forbidden`, it now matches an expired or malformed token, a protocol `Unauthorized` or `Expired` session close, and a track revocation.

### Follow the core API migration guide

These bindings are generated from moq-ffi. Apply every change in the
[moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md), using this language's generated casing.
Regenerate the bindings and rebuild the matching native library together; method metadata checksums are not a separate API migration.
The [hand-written wrapper](../wrapper/MIGRATE.md) has its own migration guide.
